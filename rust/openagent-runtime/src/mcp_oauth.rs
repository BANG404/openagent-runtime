//! OAuth 2.1 support for Streamable HTTP MCP connectors.
//!
//! The MCP transport itself stays deliberately small: this module owns the
//! discovery, PKCE, token exchange, challenge parsing, and persistence rules
//! that must happen before a bearer header is attached to the transport.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use uuid::Uuid;

const TOKEN_REFRESH_SKEW_SECS: i64 = 60;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProtectedResourceMetadata {
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default, rename = "authorization_servers")]
    pub authorization_servers: Vec<String>,
    #[serde(default, rename = "scopes_supported")]
    pub scopes_supported: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AuthorizationServerMetadata {
    pub issuer: String,
    #[serde(rename = "authorization_endpoint")]
    pub authorization_endpoint: String,
    #[serde(rename = "token_endpoint")]
    pub token_endpoint: String,
    #[serde(default, rename = "registration_endpoint")]
    pub registration_endpoint: Option<String>,
    #[serde(default, rename = "code_challenge_methods_supported")]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default, rename = "token_endpoint_auth_methods_supported")]
    pub token_endpoint_auth_methods_supported: Vec<String>,
    /// RFC 9207: the server returns an `iss` parameter on every authorization
    /// response, including errors. When advertised, the callback must echo the
    /// exact metadata issuer or the response is rejected.
    #[serde(default, rename = "authorization_response_iss_parameter_supported")]
    pub authorization_response_iss_parameter_supported: bool,
    /// Advertises Client ID Metadata Documents. OpenAgent does not implement
    /// CIMD, so this is read only to produce an actionable diagnostic instead
    /// of a generic registration failure.
    #[serde(default, rename = "client_id_metadata_document_supported")]
    pub client_id_metadata_document_supported: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DynamicClientRegistration {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct StoredToken {
    pub access_token: String,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

impl StoredToken {
    pub fn valid_for(&self, now: i64) -> bool {
        !self.access_token.trim().is_empty()
            && self
                .expires_at
                .is_none_or(|expires_at| expires_at > now + TOKEN_REFRESH_SKEW_SECS)
    }

    pub fn expires_at_from_now(expires_in: Option<i64>) -> Option<i64> {
        expires_in.map(|seconds| unix_now().saturating_add(seconds.max(0)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BearerChallenge {
    pub resource_metadata: Option<String>,
    pub resource: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct OAuthAuthorizationStart {
    pub authorization_url: String,
    pub redirect_uri: String,
    pub state: String,
    pub client_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct OAuthAuthorizationStatus {
    pub authorized: bool,
    pub expires_at: Option<i64>,
    pub error: Option<String>,
}

/// Whether OAuth is usable for an MCP endpoint, as established by the
/// connection probe.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpOAuthCapability {
    /// The transport is not HTTP, so OAuth does not apply.
    NotApplicable,
    /// The endpoint accepts a connection without credentials.
    NotRequired,
    /// The endpoint demands OAuth and publishes usable metadata.
    Required,
    /// The endpoint demands credentials but does not offer usable OAuth.
    Unsupported,
    /// The requirement could not be established, so callers keep the
    /// pre-existing behavior of offering authorization.
    #[default]
    Unknown,
}

/// What an unauthenticated MCP handshake revealed about the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpAuthProbe {
    /// The endpoint answered without credentials.
    AnonymousOk,
    /// The endpoint answered `401` with a parseable Bearer challenge.
    BearerChallenge(BearerChallenge),
    /// The endpoint answered `401` without a usable Bearer challenge, which is
    /// how a plain API-key server responds.
    Unauthorized,
    /// The endpoint answered something else, which proves nothing either way.
    Other,
    /// The endpoint could not be reached.
    Unreachable,
}

#[derive(Clone, Debug)]
struct PendingAuthorization {
    epoch: u64,
    server_id: String,
    state: String,
    verifier: String,
    redirect_uri: String,
    resource: String,
    client_id: String,
    client_secret: Option<String>,
    metadata: AuthorizationServerMetadata,
}

static PENDING_AUTHORIZATIONS: OnceLock<Mutex<HashMap<String, PendingAuthorization>>> =
    OnceLock::new();
static TOKEN_EPOCHS: OnceLock<tokio::sync::Mutex<HashMap<String, u64>>> = OnceLock::new();
static AUTHORIZATION_ERRORS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
fn authorization_errors() -> &'static Mutex<HashMap<String, String>> {
    AUTHORIZATION_ERRORS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn token_epochs() -> &'static tokio::sync::Mutex<HashMap<String, u64>> {
    TOKEN_EPOCHS.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}
pub(crate) async fn token_epoch(server_id: &str) -> u64 {
    *token_epochs()
        .lock()
        .await
        .entry(server_id.into())
        .or_default()
}
pub(crate) async fn save_token_if_current(
    root: &Path,
    server_id: &str,
    token: &StoredToken,
    epoch: u64,
) -> Result<(), String> {
    let mut epochs = token_epochs().lock().await;
    if *epochs.entry(server_id.into()).or_default() != epoch {
        return Err("MCP authorization was cancelled or revoked".into());
    }
    save_token(root, server_id, token).await
}
pub async fn revoke_authorization(root: &Path, server_id: &str) -> Result<(), String> {
    let mut epochs = token_epochs().lock().await;
    let epoch = epochs.entry(server_id.into()).or_default();
    *epoch = epoch.wrapping_add(1);
    pending_authorizations()
        .lock()
        .map_err(|_| "OAuth pending state lock is poisoned")?
        .retain(|_, pending| pending.server_id != server_id);
    authorization_errors()
        .lock()
        .map_err(|_| "OAuth status lock is poisoned")?
        .remove(server_id);
    match tokio::fs::remove_file(token_path(root, server_id)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Cannot remove MCP authorization".into()),
    }
}

fn pending_authorizations() -> &'static Mutex<HashMap<String, PendingAuthorization>> {
    PENDING_AUTHORIZATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

pub fn create_pkce_pair() -> PkcePair {
    // Four UUIDs provide 512 bits of entropy and produce a verifier well
    // inside RFC 7636's 43..128 character range after base64url encoding.
    let mut entropy = Vec::with_capacity(64);
    for _ in 0..4 {
        entropy.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    let verifier = URL_SAFE_NO_PAD.encode(entropy);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    PkcePair {
        verifier,
        challenge,
    }
}

pub fn create_state() -> String {
    let mut entropy = Vec::with_capacity(32);
    entropy.extend_from_slice(Uuid::new_v4().as_bytes());
    entropy.extend_from_slice(Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(entropy)
}

pub fn parse_bearer_challenge(header: &str) -> Option<BearerChallenge> {
    let mut parts = header.trim().splitn(2, char::is_whitespace);
    if !parts.next()?.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let parameters = parts.next().unwrap_or_default();
    let mut result = BearerChallenge {
        resource_metadata: None,
        resource: None,
        scope: None,
        error: None,
    };
    for item in split_auth_parameters(parameters) {
        let Some((name, value)) = item.split_once('=') else {
            continue;
        };
        let value = unquote(value.trim());
        match name.trim().to_ascii_lowercase().as_str() {
            "resource_metadata" => result.resource_metadata = Some(value),
            "resource" => result.resource = Some(value),
            "scope" => result.scope = Some(value),
            "error" => result.error = Some(value),
            _ => {}
        }
    }
    Some(result)
}

fn split_auth_parameters(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        if quoted && character == '\\' {
            current.push(character);
            escaped = true;
            continue;
        }
        match character {
            '"' => {
                quoted = !quoted;
                current.push(character);
            }
            ',' if !quoted => {
                if !current.trim().is_empty() {
                    result.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        result.push(current.trim().to_string());
    }
    result
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].replace("\\\"", "\"")
    } else {
        value.to_string()
    }
}

/// Well-known metadata locations for one base URL, in discovery order.
///
/// RFC 9728 and RFC 8414 both insert the well-known segment between the
/// authority and the path, so `https://host/v2/mcp` is described at
/// `https://host/.well-known/oauth-protected-resource/v2/mcp`. Deployments
/// that instead append the segment to the full URL remain common, so the
/// canonical placement is returned first and the appended placement second.
/// A pathless base collapses to a single candidate.
fn well_known_candidates(base: &Url, segment: &str) -> Vec<Url> {
    let path = base.path().trim_end_matches('/');
    let mut candidates = Vec::with_capacity(2);
    for candidate_path in [
        format!("/.well-known/{segment}{path}"),
        format!("{path}/.well-known/{segment}"),
    ] {
        let mut url = base.clone();
        url.set_path(&candidate_path);
        url.set_query(None);
        url.set_fragment(None);
        if !candidates.contains(&url) {
            candidates.push(url);
        }
    }
    candidates
}

/// Every protected-resource metadata location to try for an MCP endpoint. A
/// configured resource stays the base, so it outranks the MCP URL.
pub fn protected_resource_metadata_urls(
    mcp_url: &str,
    resource: Option<&str>,
) -> Result<Vec<Url>, String> {
    let base = match resource.filter(|value| !value.trim().is_empty()) {
        Some(resource) => {
            Url::parse(resource).map_err(|error| format!("invalid OAuth resource URL: {error}"))?
        }
        None => Url::parse(mcp_url).map_err(|error| format!("invalid MCP URL: {error}"))?,
    };
    Ok(well_known_candidates(&base, "oauth-protected-resource"))
}

/// Every authorization-server metadata location to try for an issuer.
pub fn authorization_server_metadata_urls(issuer: &str) -> Result<Vec<Url>, String> {
    let base = Url::parse(issuer).map_err(|error| format!("invalid OAuth issuer URL: {error}"))?;
    Ok(well_known_candidates(&base, "oauth-authorization-server"))
}

/// Probe an MCP endpoint for an unauthenticated Bearer challenge. Servers
/// answer an unauthenticated JSON-RPC request with `401` and
/// `WWW-Authenticate: Bearer resource_metadata="..."`, which is the only way to
/// learn the metadata location when it does not sit at the derived well-known
/// path. A reachable endpoint without an auth requirement returns `None`.
/// Classify what an unauthenticated MCP handshake response demands.
fn classify_auth_probe(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> McpAuthProbe {
    if status != reqwest::StatusCode::UNAUTHORIZED {
        // Only a full success proves the endpoint needs no credentials; any
        // other status leaves the requirement unknown rather than settled.
        return if status.is_success() {
            McpAuthProbe::AnonymousOk
        } else {
            McpAuthProbe::Other
        };
    }
    match headers
        .get_all(reqwest::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(parse_bearer_challenge)
    {
        Some(challenge) => McpAuthProbe::BearerChallenge(challenge),
        None => McpAuthProbe::Unauthorized,
    }
}

/// Send one unauthenticated `initialize` and report what the endpoint demands.
pub async fn probe_mcp_auth_requirement(client: &reqwest::Client, mcp_url: &str) -> McpAuthProbe {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "OpenAgent", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    match client
        .post(mcp_url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(&body)
        .send()
        .await
    {
        Ok(response) => classify_auth_probe(response.status(), response.headers()),
        Err(_) => McpAuthProbe::Unreachable,
    }
}

/// Probe an MCP endpoint for an unauthenticated Bearer challenge. Servers
/// answer an unauthenticated JSON-RPC request with `401` and
/// `WWW-Authenticate: Bearer resource_metadata="..."`, which is the only way to
/// learn the metadata location when it does not sit at the derived well-known
/// path. A reachable endpoint without an auth requirement returns `None`.
pub async fn probe_bearer_challenge(
    client: &reqwest::Client,
    mcp_url: &str,
) -> Option<BearerChallenge> {
    match probe_mcp_auth_requirement(client, mcp_url).await {
        McpAuthProbe::BearerChallenge(challenge) => Some(challenge),
        _ => None,
    }
}

/// Decide whether offering OAuth authorization makes sense for an endpoint.
///
/// A challenge is only actionable when protected-resource metadata is actually
/// served, so a `401` whose advertised metadata is unreachable is reported as
/// unsupported instead of sending the user into a browser flow that cannot
/// complete. The detail string is diagnostic only and carries no credentials.
pub async fn detect_mcp_oauth_capability(
    client: &reqwest::Client,
    mcp_url: &str,
    resource: Option<&str>,
) -> (McpOAuthCapability, Option<String>) {
    match probe_mcp_auth_requirement(client, mcp_url).await {
        McpAuthProbe::BearerChallenge(challenge) => {
            match discover_protected_resource(client, mcp_url, resource, Some(&challenge)).await {
                Ok(_) => (McpOAuthCapability::Required, None),
                Err(error) => (McpOAuthCapability::Unsupported, Some(error)),
            }
        }
        McpAuthProbe::Unauthorized => (
            McpOAuthCapability::Unsupported,
            Some("endpoint requires credentials but sends no Bearer challenge".to_string()),
        ),
        McpAuthProbe::AnonymousOk => (McpOAuthCapability::NotRequired, None),
        McpAuthProbe::Other => (
            McpOAuthCapability::Unknown,
            Some("unauthenticated handshake neither succeeded nor returned 401".to_string()),
        ),
        McpAuthProbe::Unreachable => (
            McpOAuthCapability::Unknown,
            Some("endpoint could not be reached".to_string()),
        ),
    }
}

async fn fetch_protected_resource(
    client: &reqwest::Client,
    url: &Url,
) -> Result<ProtectedResourceMetadata, String> {
    client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| format!("MCP protected resource discovery failed: {error}"))?
        .error_for_status()
        .map_err(|error| format!("MCP protected resource discovery failed: {error}"))?
        .json()
        .await
        .map_err(|error| format!("invalid MCP protected resource metadata: {error}"))
}

async fn discover_protected_resource(
    client: &reqwest::Client,
    mcp_url: &str,
    resource: Option<&str>,
    challenge: Option<&BearerChallenge>,
) -> Result<ProtectedResourceMetadata, String> {
    let advertised = challenge
        .and_then(|challenge| challenge.resource_metadata.as_deref())
        .filter(|value| !value.trim().is_empty());
    let mut candidates: Vec<Url> = Vec::new();
    if let Some(advertised) = advertised {
        let url = Url::parse(advertised)
            .map_err(|error| format!("invalid challenge resource_metadata URL: {error}"))?;
        require_secure_endpoint(&url, "challenge resource_metadata")?;
        candidates.push(url);
    }
    // A server-advertised location stays authoritative, but a stale one must
    // not hide metadata that the derived well-known path does serve.
    for url in protected_resource_metadata_urls(mcp_url, resource)? {
        if !candidates.contains(&url) {
            candidates.push(url);
        }
    }
    let mut attempted = Vec::with_capacity(candidates.len());
    for url in candidates {
        attempted.push(url.to_string());
        match fetch_protected_resource(client, &url).await {
            Ok(metadata) => return Ok(metadata),
            Err(error) => {
                tracing::debug!(%url, %error, "protected resource metadata candidate rejected")
            }
        }
    }
    Err(format!(
        "MCP protected resource discovery failed for every candidate URL: {}",
        attempted.join(", ")
    ))
}

/// Reject an endpoint that would send a bearer token or authorization code
/// over cleartext, or that resolves to a non-loopback plain-HTTP host.
fn require_secure_endpoint(url: &Url, label: &str) -> Result<(), String> {
    if url.scheme() == "https" {
        return Ok(());
    }
    let loopback = url.scheme() == "http"
        && matches!(
            url.host_str(),
            Some("127.0.0.1") | Some("[::1]") | Some("localhost")
        );
    if loopback {
        return Ok(());
    }
    Err(format!(
        "OAuth {label} must use HTTPS (loopback HTTP is allowed for local development)"
    ))
}

/// The resolved RFC 8707 resource, authorization-server issuer, and scope set
/// for one MCP endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedOAuthTarget {
    pub resource: String,
    pub issuer: String,
    pub scope: Option<String>,
}

/// Resolve the audience and issuer boundary for an MCP endpoint. A configured
/// value is honored, but protected-resource metadata remains authoritative for
/// the canonical resource: a configured resource that disagrees with the
/// advertised one is rejected rather than silently minting a token for the
/// wrong audience.
pub async fn resolve_oauth_target(
    client: &reqwest::Client,
    mcp_url: &str,
    configured_resource: Option<&str>,
    configured_issuer: Option<&str>,
    configured_scope: Option<&str>,
) -> Result<ResolvedOAuthTarget, String> {
    let configured_resource = configured_resource.filter(|value| !value.trim().is_empty());
    let configured_issuer = configured_issuer.filter(|value| !value.trim().is_empty());
    let challenge = probe_bearer_challenge(client, mcp_url).await;
    let protected =
        discover_protected_resource(client, mcp_url, configured_resource, challenge.as_ref())
            .await?;
    let advertised = protected
        .resource
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    let resource = match (advertised, configured_resource) {
        (Some(advertised), Some(configured)) if advertised != configured => {
            return Err(format!(
                "MCP protected resource metadata advertises resource '{advertised}' but the connector is configured for '{configured}'"
            ));
        }
        (Some(advertised), _) => advertised.to_string(),
        (None, Some(configured)) => configured.to_string(),
        (None, None) => mcp_url.to_string(),
    };
    let issuer = match configured_issuer {
        Some(issuer) => issuer.to_string(),
        None => protected
            .authorization_servers
            .first()
            .cloned()
            .ok_or_else(|| {
                "MCP protected resource metadata did not advertise an authorization server"
                    .to_string()
            })?,
    };
    let scope = configured_scope
        .map(str::to_string)
        .or_else(|| {
            challenge
                .as_ref()
                .and_then(|challenge| challenge.scope.clone())
        })
        .or_else(|| {
            (!protected.scopes_supported.is_empty()).then(|| protected.scopes_supported.join(" "))
        });
    Ok(ResolvedOAuthTarget {
        resource,
        issuer,
        scope,
    })
}

async fn fetch_authorization_server(
    client: &reqwest::Client,
    url: &Url,
) -> Result<AuthorizationServerMetadata, String> {
    client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| format!("OAuth authorization server discovery failed: {error}"))?
        .error_for_status()
        .map_err(|error| format!("OAuth authorization server discovery failed: {error}"))?
        .json()
        .await
        .map_err(|error| format!("invalid OAuth authorization server metadata: {error}"))
}

pub async fn discover_authorization_server(
    client: &reqwest::Client,
    issuer: &str,
) -> Result<AuthorizationServerMetadata, String> {
    let mut attempted = Vec::new();
    for url in authorization_server_metadata_urls(issuer)? {
        attempted.push(url.to_string());
        // Metadata that parses but violates the issuer, PKCE, or transport
        // boundary is a configuration error worth surfacing, so validation
        // failures abort instead of falling through to the next candidate.
        match fetch_authorization_server(client, &url).await {
            Ok(metadata) => {
                validate_authorization_server_metadata(&metadata, issuer)?;
                return Ok(metadata);
            }
            Err(error) => {
                tracing::debug!(%url, %error, "authorization server metadata candidate rejected")
            }
        }
    }
    Err(format!(
        "OAuth authorization server discovery failed for every candidate URL: {}",
        attempted.join(", ")
    ))
}

/// Enforce the issuer, PKCE, and transport boundaries an authorization server
/// must satisfy before OpenAgent will start or complete a flow against it.
fn validate_authorization_server_metadata(
    metadata: &AuthorizationServerMetadata,
    issuer: &str,
) -> Result<(), String> {
    validate_metadata_issuer(metadata, issuer)?;
    if !metadata
        .code_challenge_methods_supported
        .iter()
        .any(|method| method.eq_ignore_ascii_case("S256"))
    {
        return Err(
            "OAuth authorization server metadata must advertise PKCE S256 in code_challenge_methods_supported"
                .to_string(),
        );
    }
    let authorization_endpoint = Url::parse(&metadata.authorization_endpoint)
        .map_err(|error| format!("invalid OAuth authorization endpoint: {error}"))?;
    require_secure_endpoint(&authorization_endpoint, "authorization_endpoint")?;
    let token_endpoint = Url::parse(&metadata.token_endpoint)
        .map_err(|error| format!("invalid OAuth token endpoint: {error}"))?;
    require_secure_endpoint(&token_endpoint, "token_endpoint")?;
    Ok(())
}

fn validate_metadata_issuer(
    metadata: &AuthorizationServerMetadata,
    expected: &str,
) -> Result<(), String> {
    let expected =
        Url::parse(expected).map_err(|error| format!("invalid OAuth issuer URL: {error}"))?;
    let issuer = Url::parse(&metadata.issuer)
        .map_err(|error| format!("invalid OAuth metadata issuer: {error}"))?;
    if issuer.scheme() != expected.scheme()
        || issuer.host_str() != expected.host_str()
        || issuer.port_or_known_default() != expected.port_or_known_default()
        || issuer.path().trim_end_matches('/') != expected.path().trim_end_matches('/')
    {
        return Err("OAuth metadata issuer does not match the discovered issuer".to_string());
    }
    Ok(())
}

/// RFC 9207: when the authorization server advertises `iss` support, every
/// authorization response — success or error — must carry the exact metadata
/// issuer. Comparison is byte-exact; trailing slashes, ports, and casing are
/// not normalized.
fn validate_authorization_response_iss(
    metadata: &AuthorizationServerMetadata,
    query: &HashMap<std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>>,
) -> Result<(), &'static str> {
    if !metadata.authorization_response_iss_parameter_supported {
        return Ok(());
    }
    match query.get("iss").map(|value| value.as_ref()) {
        Some(iss) if iss == metadata.issuer => Ok(()),
        Some(_) => Err("OAuth authorization response issuer did not match the metadata issuer"),
        None => Err("OAuth authorization response omitted the advertised iss parameter"),
    }
}

pub fn authorization_url(
    metadata: &AuthorizationServerMetadata,
    client_id: &str,
    redirect_uri: &str,
    resource: &str,
    scope: Option<&str>,
    state: &str,
    pkce: &PkcePair,
) -> Result<Url, String> {
    let mut url = Url::parse(&metadata.authorization_endpoint)
        .map_err(|error| format!("invalid OAuth authorization endpoint: {error}"))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", scope.unwrap_or(""))
            .append_pair("state", state)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", resource);
    }
    Ok(url)
}

pub async fn exchange_code(
    client: &reqwest::Client,
    metadata: &AuthorizationServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    resource: &str,
) -> Result<StoredToken, String> {
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("client_id", client_id.to_string()),
        ("code", code.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("code_verifier", verifier.to_string()),
        ("resource", resource.to_string()),
    ];
    let mut request = client.post(&metadata.token_endpoint).form(&form);
    if let Some(secret) = client_secret.filter(|value| !value.is_empty()) {
        form.retain(|(key, _)| *key != "client_id");
        request = client
            .post(&metadata.token_endpoint)
            .form(&form)
            .basic_auth(client_id, Some(secret));
    }
    token_response(
        request
            .send()
            .await
            .map_err(|error| format!("OAuth token exchange failed: {error}"))?,
    )
    .await
}

pub async fn refresh_token(
    client: &reqwest::Client,
    metadata: &AuthorizationServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
    resource: &str,
) -> Result<StoredToken, String> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("resource", resource),
    ];
    if client_secret.is_none_or(|secret| secret.is_empty()) {
        form.push(("client_id", client_id));
    }
    let mut request = client.post(&metadata.token_endpoint).form(&form);
    if let Some(secret) = client_secret.filter(|value| !value.is_empty()) {
        request = request.basic_auth(client_id, Some(secret));
    }
    token_response(
        request
            .send()
            .await
            .map_err(|error| format!("OAuth token refresh failed: {error}"))?,
    )
    .await
}

pub async fn register_public_client(
    client: &reqwest::Client,
    metadata: &AuthorizationServerMetadata,
    redirect_uri: &str,
) -> Result<DynamicClientRegistration, String> {
    let endpoint = metadata
        .registration_endpoint
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            if metadata.client_id_metadata_document_supported {
                "OAuth authorization server requires Client ID Metadata Documents (CIMD), which OpenAgent does not support; configure an OAuth client ID for this connector".to_string()
            } else {
                "OAuth authorization server does not support dynamic client registration".to_string()
            }
        })?;
    let response = client
        .post(endpoint)
        .json(&serde_json::json!({
            "client_name": "OpenAgent",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .map_err(|error| format!("OAuth dynamic client registration failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("failed to read OAuth client registration response: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "OAuth client registration returned {status}; check the registered client and provider requirements"
        ));
    }
    serde_json::from_str(&body)
        .map_err(|error| format!("invalid OAuth client registration response: {error}"))
}

pub async fn begin_loopback_authorization(
    server_id: &str,
    mcp_url: &str,
    resource: Option<&str>,
    authorization_server: Option<&str>,
    configured_client_id: Option<&str>,
    scope: Option<&str>,
) -> Result<OAuthAuthorizationStart, String> {
    // New attempts supersede earlier callbacks and in-flight token refreshes.
    let epoch = {
        let mut epochs = token_epochs().lock().await;
        let epoch = epochs.entry(server_id.into()).or_default();
        *epoch = epoch.wrapping_add(1);
        pending_authorizations()
            .lock()
            .map_err(|_| "OAuth pending state lock is poisoned")?
            .retain(|_, pending| pending.server_id != server_id);
        authorization_errors()
            .lock()
            .map_err(|_| "OAuth status lock is poisoned")?
            .remove(server_id);
        *epoch
    };
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("failed to build OAuth client: {error}"))?;
    let target =
        resolve_oauth_target(&client, mcp_url, resource, authorization_server, scope).await?;
    let resource = target.resource;
    let metadata = discover_authorization_server(&client, &target.issuer).await?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| format!("failed to bind OAuth loopback callback: {error}"))?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("failed to read OAuth callback address: {error}"))?;
    let redirect_uri = format!("http://127.0.0.1:{}/oauth/callback", address.port());
    let registration = match configured_client_id.filter(|value| !value.trim().is_empty()) {
        Some(client_id) => DynamicClientRegistration {
            client_id: client_id.to_string(),
            client_secret: None,
        },
        None => register_public_client(&client, &metadata, &redirect_uri).await?,
    };
    let pkce = create_pkce_pair();
    let state = create_state();
    let url = authorization_url(
        &metadata,
        &registration.client_id,
        &redirect_uri,
        &resource,
        target.scope.as_deref(),
        &state,
        &pkce,
    )?;
    let pending = PendingAuthorization {
        epoch,
        server_id: server_id.to_string(),
        state: state.clone(),
        verifier: pkce.verifier,
        redirect_uri: redirect_uri.clone(),
        resource,
        client_id: registration.client_id.clone(),
        client_secret: registration.client_secret.clone(),
        metadata,
    };
    let mut epochs = token_epochs().lock().await;
    if *epochs.entry(server_id.into()).or_default() != epoch {
        return Err("MCP authorization was cancelled".into());
    }
    authorization_errors()
        .lock()
        .map_err(|_| "OAuth status lock is poisoned")?
        .remove(server_id);
    pending_authorizations()
        .lock()
        .map_err(|_| "OAuth pending state lock is poisoned".to_string())?
        .insert(state.clone(), pending.clone());
    drop(epochs);
    tokio::spawn(wait_for_loopback_callback(listener, pending));
    Ok(OAuthAuthorizationStart {
        authorization_url: url.to_string(),
        redirect_uri,
        state,
        client_id: registration.client_id,
    })
}

pub async fn authorization_status(
    root: &Path,
    server_id: &str,
) -> Result<OAuthAuthorizationStatus, String> {
    if let Some(error) = authorization_errors()
        .lock()
        .map_err(|_| "OAuth status lock is poisoned")?
        .get(server_id)
        .cloned()
    {
        return Ok(OAuthAuthorizationStatus {
            authorized: false,
            expires_at: None,
            error: Some(error),
        });
    }
    if pending_authorizations()
        .lock()
        .map_err(|_| "OAuth pending state lock is poisoned")?
        .values()
        .any(|pending| pending.server_id == server_id)
    {
        return Ok(OAuthAuthorizationStatus {
            authorized: false,
            expires_at: None,
            error: None,
        });
    }
    let token = load_token(root, server_id).await?;
    Ok(match token {
        Some(token) if token.valid_for(unix_now()) => OAuthAuthorizationStatus {
            authorized: true,
            expires_at: token.expires_at,
            error: None,
        },
        Some(token) => OAuthAuthorizationStatus {
            authorized: false,
            expires_at: token.expires_at,
            error: token
                .refresh_token
                .is_none()
                .then_some("MCP OAuth token expired and has no refresh token".to_string()),
        },
        None => OAuthAuthorizationStatus {
            authorized: false,
            expires_at: None,
            error: None,
        },
    })
}

async fn wait_for_loopback_callback(listener: TcpListener, pending: PendingAuthorization) {
    let result = tokio::time::timeout(std::time::Duration::from_secs(600), listener.accept()).await;
    let Ok(Ok((mut stream, _))) = result else {
        if token_epoch(&pending.server_id).await == pending.epoch {
            if let Ok(mut errors) = authorization_errors().lock() {
                errors.insert(
                    pending.server_id.clone(),
                    "MCP authorization timed out".into(),
                );
            }
        }
        remove_pending(&pending.state);
        return;
    };
    let mut bytes = [0u8; 8192];
    let count = match tokio::io::AsyncReadExt::read(&mut stream, &mut bytes).await {
        Ok(count) => count,
        Err(error) => {
            remove_pending(&pending.state);
            tracing::warn!(%error, "failed to read MCP OAuth callback");
            return;
        }
    };
    let request = String::from_utf8_lossy(&bytes[..count]);
    let Some(target) = request
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("GET "))
        .and_then(|line| line.split_whitespace().next())
    else {
        remove_pending(&pending.state);
        return;
    };
    let callback = Url::parse(&format!("http://127.0.0.1{target}"));
    let (status, message) = match callback {
        Ok(callback) => {
            let query = callback.query_pairs().collect::<HashMap<_, _>>();
            if query.get("state").map(|value| value.as_ref()) != Some(pending.state.as_str()) {
                (400, "OAuth state validation failed")
            } else if let Err(message) =
                validate_authorization_response_iss(&pending.metadata, &query)
            {
                (400, message)
            } else if let Some(error) = query.get("error") {
                tracing::warn!(server_id = %pending.server_id, %error, "MCP OAuth authorization denied");
                (400, "MCP authorization was denied")
            } else if let Some(code) = query.get("code") {
                let client = reqwest::Client::new();
                match exchange_code(
                    &client,
                    &pending.metadata,
                    &pending.client_id,
                    pending.client_secret.as_deref(),
                    code,
                    &pending.redirect_uri,
                    &pending.verifier,
                    &pending.resource,
                )
                .await
                {
                    Ok(mut token) => {
                        token.client_id = Some(pending.client_id.clone());
                        token.client_secret = pending.client_secret.clone();
                        match save_token_if_current(
                            &crate::config::config_dir(),
                            &pending.server_id,
                            &token,
                            pending.epoch,
                        )
                        .await
                        {
                            Ok(()) => (
                                200,
                                "MCP authorization completed. You may close this window.",
                            ),
                            Err(error) => {
                                tracing::warn!(%error, "failed to persist MCP OAuth token");
                                (500, "MCP authorization completed but token storage failed")
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "MCP OAuth code exchange failed");
                        (500, "MCP authorization failed")
                    }
                }
            } else {
                (400, "MCP authorization response did not contain a code")
            }
        }
        Err(_) => (400, "Invalid MCP OAuth callback"),
    };
    let body = message.as_bytes();
    if status != 200 && token_epoch(&pending.server_id).await == pending.epoch {
        if let Ok(mut errors) = authorization_errors().lock() {
            errors.insert(pending.server_id.clone(), message.into());
        }
    }
    let response = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
        body.len()
    );
    let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes()).await;
    remove_pending(&pending.state);
}

fn remove_pending(state: &str) {
    if let Ok(mut pending) = pending_authorizations().lock() {
        pending.remove(state);
    }
}

async fn token_response(response: reqwest::Response) -> Result<StoredToken, String> {
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("failed to read OAuth token response: {error}"))?;
    if !status.is_success() {
        return Err(format!("OAuth token endpoint returned {status}; restart authorization or check the provider requirements"));
    }
    let value: serde_json::Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid OAuth token response: {error}"))?;
    let access_token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "OAuth token response is missing access_token".to_string())?;
    Ok(StoredToken {
        access_token: access_token.to_string(),
        token_type: value
            .get("token_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Bearer")
            .to_string(),
        refresh_token: value
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned),
        expires_at: StoredToken::expires_at_from_now(
            value.get("expires_in").and_then(serde_json::Value::as_i64),
        ),
        scope: value
            .get("scope")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned),
        client_id: None,
        client_secret: None,
    })
}

pub fn token_path(root: &Path, server_id: &str) -> PathBuf {
    let digest = Sha256::digest(server_id.as_bytes());
    root.join("mcp-oauth").join(format!("{:x}.json", digest))
}

pub async fn load_token(root: &Path, server_id: &str) -> Result<Option<StoredToken>, String> {
    let path = token_path(root, server_id);
    let bytes = tokio::task::spawn_blocking(move || crate::secret_store::read(&path))
        .await
        .map_err(|_| "MCP token read task failed")??;
    let Some(bytes) = bytes else { return Ok(None) };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("invalid MCP OAuth token store: {error}"))
}

pub async fn save_token(root: &Path, server_id: &str, token: &StoredToken) -> Result<(), String> {
    let path = token_path(root, server_id);
    let bytes = serde_json::to_vec(token)
        .map_err(|error| format!("failed to encode MCP OAuth token: {error}"))?;
    tokio::task::spawn_blocking(move || crate::secret_store::write(&path, &bytes))
        .await
        .map_err(|_| "MCP token write task failed".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn public_client_refresh_preserves_grant_token_and_resource() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let expected = url.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let count = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer)
                    .await
                    .unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
                if let Some(split) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..split]);
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if request.len() >= split + 4 + length {
                        let body = std::str::from_utf8(&request[split + 4..]).unwrap();
                        let parsed = Url::parse(&format!("http://localhost/?{body}")).unwrap();
                        let form: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
                        assert_eq!(form["grant_type"], "refresh_token");
                        assert_eq!(form["refresh_token"], "fixture-refresh");
                        assert_eq!(form["client_id"], "fixture-public");
                        assert_eq!(form["resource"], expected);
                        break;
                    }
                }
            }
            let body = r#"{"access_token":"fixture-new","token_type":"Bearer","expires_in":3600}"#;
            let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes())
                .await
                .unwrap();
        });
        let metadata: AuthorizationServerMetadata = serde_json::from_value(
            serde_json::json!({"issuer":url,"authorization_endpoint":url,"token_endpoint":url}),
        )
        .unwrap();
        let token = refresh_token(
            &reqwest::Client::new(),
            &metadata,
            "fixture-public",
            None,
            "fixture-refresh",
            &url,
        )
        .await
        .unwrap();
        assert_eq!(token.access_token, "fixture-new");
        server.await.unwrap();
    }
    #[tokio::test]
    async fn revocation_rejects_late_exchange_and_refresh_and_preserves_other_servers() {
        let root = tempfile::tempdir().unwrap();
        let token = StoredToken {
            access_token: "fixture-access".into(),
            token_type: "Bearer".into(),
            refresh_token: Some("fixture-refresh".into()),
            expires_at: None,
            scope: None,
            client_id: None,
            client_secret: None,
        };
        let server = "plugin:oauth-revoke:main";
        let epoch = token_epoch(server).await;
        save_token_if_current(root.path(), server, &token, epoch)
            .await
            .unwrap();
        save_token(root.path(), "plugin:other:main", &token)
            .await
            .unwrap();
        revoke_authorization(root.path(), server).await.unwrap();
        assert!(load_token(root.path(), server).await.unwrap().is_none());
        assert!(save_token_if_current(root.path(), server, &token, epoch)
            .await
            .is_err());
        assert!(load_token(root.path(), "plugin:other:main")
            .await
            .unwrap()
            .is_some());
        save_token_if_current(root.path(), server, &token, token_epoch(server).await)
            .await
            .unwrap();
        assert_eq!(
            load_token(root.path(), server)
                .await
                .unwrap()
                .unwrap()
                .access_token,
            "fixture-access"
        );
    }

    #[test]
    fn pkce_uses_s256_and_rfc_length() {
        let pair = create_pkce_pair();
        assert!((43..=128).contains(&pair.verifier.len()));
        assert_eq!(pair.challenge.len(), 43);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(pair.verifier.as_bytes())),
            pair.challenge
        );
    }

    #[test]
    fn parses_quoted_bearer_challenge_parameters() {
        let challenge = parse_bearer_challenge(
            r#"Bearer realm="mcp", resource_metadata="https://auth.example/.well-known/oauth-protected-resource", scope="read write""#,
        )
        .expect("bearer challenge");
        assert_eq!(
            challenge.resource_metadata.as_deref(),
            Some("https://auth.example/.well-known/oauth-protected-resource")
        );
        assert_eq!(challenge.scope.as_deref(), Some("read write"));
    }

    #[test]
    fn rejects_non_bearer_challenges() {
        assert!(parse_bearer_challenge("Basic realm=demo").is_none());
    }

    #[test]
    fn protected_resource_metadata_prefers_the_canonical_well_known_path() {
        let urls = protected_resource_metadata_urls("https://mcp.example.com/v2/mcp", None)
            .expect("candidates");
        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec![
                "https://mcp.example.com/.well-known/oauth-protected-resource/v2/mcp",
                "https://mcp.example.com/v2/mcp/.well-known/oauth-protected-resource",
            ]
        );
    }

    #[test]
    fn protected_resource_metadata_collapses_a_pathless_base_to_one_candidate() {
        for base in ["https://mcp.example.com", "https://mcp.example.com/"] {
            let urls = protected_resource_metadata_urls(base, None).expect("candidates");
            assert_eq!(
                urls.iter().map(Url::as_str).collect::<Vec<_>>(),
                vec!["https://mcp.example.com/.well-known/oauth-protected-resource"],
                "base {base}"
            );
        }
    }

    #[test]
    fn protected_resource_metadata_strips_query_and_prefers_a_configured_resource() {
        let urls = protected_resource_metadata_urls(
            "https://mcp.example.com/v2/mcp?token=1#frag",
            Some("https://resource.example.com/api"),
        )
        .expect("candidates");
        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec![
                "https://resource.example.com/.well-known/oauth-protected-resource/api",
                "https://resource.example.com/api/.well-known/oauth-protected-resource",
            ]
        );
    }

    #[test]
    fn authorization_server_metadata_prefers_the_canonical_well_known_path() {
        let urls = authorization_server_metadata_urls("https://auth.example.com/tenant/a")
            .expect("candidates");
        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant/a",
                "https://auth.example.com/tenant/a/.well-known/oauth-authorization-server",
            ]
        );
    }

    fn bearer_headers(value: &'static str) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::WWW_AUTHENTICATE,
            reqwest::header::HeaderValue::from_static(value),
        );
        headers
    }

    #[test]
    fn classifies_the_authentication_requirement_of_a_probe_response() {
        let empty = reqwest::header::HeaderMap::new();

        let challenge = classify_auth_probe(
            reqwest::StatusCode::UNAUTHORIZED,
            &bearer_headers(
                r#"Bearer realm="mcp", resource_metadata="https://auth.example/.well-known/oauth-protected-resource""#,
            ),
        );
        assert!(matches!(challenge, McpAuthProbe::BearerChallenge(_)));

        // A bare Bearer header still identifies OAuth even without a metadata
        // URL, because the derived well-known path can stand in for it.
        let bare =
            classify_auth_probe(reqwest::StatusCode::UNAUTHORIZED, &bearer_headers("Bearer"));
        assert_eq!(
            bare,
            McpAuthProbe::BearerChallenge(BearerChallenge {
                resource_metadata: None,
                resource: None,
                scope: None,
                error: None,
            })
        );

        // A plain API-key server answers 401 with no Bearer challenge at all.
        assert_eq!(
            classify_auth_probe(
                reqwest::StatusCode::UNAUTHORIZED,
                &bearer_headers("Basic realm=demo")
            ),
            McpAuthProbe::Unauthorized
        );
        assert_eq!(
            classify_auth_probe(reqwest::StatusCode::UNAUTHORIZED, &empty),
            McpAuthProbe::Unauthorized
        );
        assert_eq!(
            classify_auth_probe(reqwest::StatusCode::OK, &empty),
            McpAuthProbe::AnonymousOk
        );
        // Anything ambiguous must stay unknown so the caller keeps offering
        // authorization rather than hiding a working entry point.
        assert_eq!(
            classify_auth_probe(reqwest::StatusCode::INTERNAL_SERVER_ERROR, &empty),
            McpAuthProbe::Other
        );
        assert_eq!(
            classify_auth_probe(reqwest::StatusCode::FOUND, &empty),
            McpAuthProbe::Other
        );
    }

    #[test]
    fn oauth_capability_defaults_to_unknown_and_serializes_snake_case() {
        assert_eq!(McpOAuthCapability::default(), McpOAuthCapability::Unknown);
        assert_eq!(
            serde_json::to_string(&McpOAuthCapability::NotRequired).expect("serialize"),
            "\"not_required\""
        );
    }

    /// Serve an MCP endpoint whose metadata placement differs per route, and
    /// return the base URL.
    ///
    /// `/canonical` publishes metadata only at the standardized location, which
    /// inserts the well-known segment before the path. `/appended` publishes it
    /// only at the appended location that older deployments use. `/absent`
    /// publishes none, which is how a keyless or API-key endpoint answers.
    async fn serve_metadata_placement_fixture() -> String {
        use axum::http::{header, StatusCode};
        use axum::routing::{get, post};

        let challenge = || async {
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
            )
        };
        let metadata = || async { axum::Json(serde_json::json!({ "authorization_servers": [] })) };
        let router = axum::Router::new()
            .route("/canonical", post(challenge))
            .route("/appended", post(challenge))
            .route("/absent", post(challenge))
            .route(
                "/.well-known/oauth-protected-resource/canonical",
                get(metadata),
            )
            .route(
                "/appended/.well-known/oauth-protected-resource",
                get(metadata),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the metadata fixture");
        let base = format!("http://{}", listener.local_addr().expect("fixture address"));
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve the fixture");
        });
        base
    }

    /// The capability probe against a live endpoint. This is the only coverage
    /// that proves which well-known placement discovery actually reaches: a URL
    /// builder test can show the candidate order but not that a server is found.
    #[tokio::test]
    async fn oauth_capability_follows_the_metadata_a_live_endpoint_serves() {
        let base = serve_metadata_placement_fixture().await;
        let client = reqwest::Client::new();

        assert_eq!(
            detect_mcp_oauth_capability(&client, &format!("{base}/canonical"), None)
                .await
                .0,
            McpOAuthCapability::Required
        );
        // Deployments that append the segment to the full URL keep working.
        assert_eq!(
            detect_mcp_oauth_capability(&client, &format!("{base}/appended"), None)
                .await
                .0,
            McpOAuthCapability::Required
        );

        // An endpoint that demands credentials but serves no metadata must
        // report that OAuth is unavailable rather than send the user to a
        // browser flow that cannot complete.
        let (capability, detail) =
            detect_mcp_oauth_capability(&client, &format!("{base}/absent"), None).await;
        assert_eq!(capability, McpOAuthCapability::Unsupported);
        let detail = detail.expect("a rejected discovery explains itself");
        assert!(
            detail.contains("/.well-known/oauth-protected-resource/absent"),
            "the canonical candidate is missing from {detail}"
        );
        assert!(
            detail.contains("/absent/.well-known/oauth-protected-resource"),
            "the appended candidate is missing from {detail}"
        );
    }

    fn metadata_fixture() -> AuthorizationServerMetadata {
        AuthorizationServerMetadata {
            issuer: "https://auth.example.com".to_string(),
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: None,
            code_challenge_methods_supported: vec!["S256".to_string()],
            token_endpoint_auth_methods_supported: vec!["none".to_string()],
            authorization_response_iss_parameter_supported: false,
            client_id_metadata_document_supported: false,
        }
    }

    #[test]
    fn rejects_metadata_without_pkce_s256() {
        let mut missing = metadata_fixture();
        missing.code_challenge_methods_supported.clear();
        assert!(
            validate_authorization_server_metadata(&missing, "https://auth.example.com").is_err()
        );

        let mut plain = metadata_fixture();
        plain.code_challenge_methods_supported = vec!["plain".to_string()];
        assert!(
            validate_authorization_server_metadata(&plain, "https://auth.example.com").is_err()
        );
    }

    #[test]
    fn rejects_plaintext_oauth_endpoints_but_allows_loopback() {
        let mut cleartext = metadata_fixture();
        cleartext.token_endpoint = "http://auth.example.com/token".to_string();
        assert!(
            validate_authorization_server_metadata(&cleartext, "https://auth.example.com").is_err()
        );

        let mut loopback = metadata_fixture();
        loopback.authorization_endpoint = "http://127.0.0.1:8080/authorize".to_string();
        assert!(
            validate_authorization_server_metadata(&loopback, "https://auth.example.com").is_ok()
        );
    }

    #[test]
    fn validates_rfc9207_iss_only_when_advertised() {
        let mut metadata = metadata_fixture();
        let mut query = HashMap::new();
        query.insert(
            std::borrow::Cow::Borrowed("iss"),
            std::borrow::Cow::Borrowed("https://evil.example.com"),
        );
        assert!(validate_authorization_response_iss(&metadata, &query).is_ok());

        metadata.authorization_response_iss_parameter_supported = true;
        assert!(validate_authorization_response_iss(&metadata, &query).is_err());

        query.insert(
            std::borrow::Cow::Borrowed("iss"),
            std::borrow::Cow::Borrowed("https://auth.example.com"),
        );
        assert!(validate_authorization_response_iss(&metadata, &query).is_ok());

        query.remove("iss");
        assert!(validate_authorization_response_iss(&metadata, &query).is_err());
    }

    #[test]
    fn token_path_is_contained_and_not_server_named() {
        let path = token_path(Path::new("C:/openagent"), "../../secret");
        assert!(path.starts_with("C:/openagent/mcp-oauth"));
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".json"));
    }
}
