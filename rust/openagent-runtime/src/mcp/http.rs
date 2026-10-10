//! http responsibilities for MCP connections and tool composition.

use super::*;

pub(super) fn build_http_transport_config(
    cfg: &McpServerConfig,
) -> StreamableHttpClientTransportConfig {
    let mut custom_headers = HashMap::new();
    for (k, v) in &cfg.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::from_str(k), HeaderValue::from_str(v)) {
            custom_headers.insert(name, value);
        }
    }
    let mut transport_cfg = StreamableHttpClientTransportConfig::with_uri(cfg.url.as_str())
        .custom_headers(custom_headers);
    if !cfg.bearer_token.is_empty() {
        transport_cfg = transport_cfg.auth_header(&cfg.bearer_token);
    }
    transport_cfg
}

/// Name the discovered protected resource in an authorization-required error so
/// the settings surface can point the user at the right connector.
pub(super) fn oauth_authorization_required_message(
    cfg: &McpServerConfig,
    challenge: &crate::mcp_oauth::BearerChallenge,
) -> String {
    match challenge.resource_metadata.as_deref() {
        Some(metadata) => format!(
            "MCP server '{}' requires OAuth authorization (protected resource metadata: {metadata}); authorize the connector before connecting",
            cfg.name
        ),
        None => format!(
            "MCP server '{}' requires OAuth authorization; authorize the connector before connecting",
            cfg.name
        ),
    }
}

/// A client for OAuth discovery requests, which must follow the same bounded
/// redirect policy everywhere discovery happens.
pub(super) fn build_oauth_discovery_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("failed to build OAuth discovery client: {error}"))
}

pub(super) async fn prepare_oauth_http_config(
    cfg: &McpServerConfig,
) -> Result<McpServerConfig, String> {
    if cfg.transport != McpTransport::Http {
        return Ok(cfg.clone());
    }
    if !cfg.bearer_token.trim().is_empty() {
        return Ok(cfg.clone());
    }
    let token_root = crate::config::config_dir();
    let epoch = crate::mcp_oauth::token_epoch(&cfg.id).await;
    let stored_token = crate::mcp_oauth::load_token(&token_root, &cfg.id).await?;
    let oauth_configured = !cfg.oauth_resource.trim().is_empty()
        || !cfg.oauth_authorization_server.trim().is_empty()
        || !cfg.oauth_client_id.trim().is_empty();
    if !oauth_configured {
        match stored_token.as_ref() {
            Some(token) if token.valid_for(crate::mcp_oauth::unix_now()) => {
                let mut prepared = cfg.clone();
                prepared.bearer_token = token.access_token.clone();
                return Ok(prepared);
            }
            None => {
                // A 401 on the unauthenticated handshake means an anonymous
                // connect cannot succeed, so report the discovered protected
                // resource instead of an opaque transport failure.
                let client = build_oauth_discovery_client()?;
                if let Some(challenge) =
                    crate::mcp_oauth::probe_bearer_challenge(&client, &cfg.url).await
                {
                    return Err(oauth_authorization_required_message(cfg, &challenge));
                }
                return Ok(cfg.clone());
            }
            Some(_) => {}
        }
    }
    let client = build_oauth_discovery_client()?;
    let target = crate::mcp_oauth::resolve_oauth_target(
        &client,
        &cfg.url,
        Some(cfg.oauth_resource.as_str()),
        Some(cfg.oauth_authorization_server.as_str()),
        Some(cfg.oauth_scope.as_str()),
    )
    .await?;
    let metadata = crate::mcp_oauth::discover_authorization_server(&client, &target.issuer).await?;
    let token = match stored_token {
        Some(token) if token.valid_for(crate::mcp_oauth::unix_now()) => token,
        Some(token)
            if token.refresh_token.is_some()
                && (!cfg.oauth_client_id.trim().is_empty()
                    || token
                        .client_id
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())) =>
        {
            let client_id = if cfg.oauth_client_id.trim().is_empty() {
                token.client_id.as_deref().unwrap_or_default()
            } else {
                cfg.oauth_client_id.trim()
            };
            let mut refreshed = crate::mcp_oauth::refresh_token(
                &client,
                &metadata,
                client_id,
                token.client_secret.as_deref(),
                token.refresh_token.as_deref().unwrap_or_default(),
                &target.resource,
            )
            .await?;
            if refreshed.refresh_token.is_none() {
                refreshed.refresh_token = token.refresh_token.clone();
            }
            refreshed.client_id = Some(client_id.to_string());
            refreshed.client_secret = token.client_secret.clone();
            crate::mcp_oauth::save_token_if_current(&token_root, &cfg.id, &refreshed, epoch)
                .await?;
            refreshed
        }
        _ => {
            return Err(format!(
                "MCP server '{}' requires OAuth authorization at {}; authorize the connector before connecting",
                cfg.name, target.issuer
            ));
        }
    };
    let mut prepared = cfg.clone();
    prepared.bearer_token = token.access_token;
    Ok(prepared)
}

pub(super) fn build_same_origin_http_client() -> Result<reqwest_mcp::Client, String> {
    let policy = reqwest_mcp::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.stop();
        }
        let Some(original) = attempt.previous().first() else {
            return attempt.follow();
        };
        let destination = attempt.url();
        if original.scheme() == destination.scheme()
            && original.host_str() == destination.host_str()
            && original.port_or_known_default() == destination.port_or_known_default()
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    reqwest_mcp::Client::builder()
        .redirect(policy)
        .build()
        .map_err(|error| format!("failed to build MCP HTTP client: {error}"))
}

/// Whether an OAuth credential would already reach this connector, mirroring
/// the precedence [`prepare_oauth_http_config`] applies. Keep the two in step:
/// this decides whether the settings surface offers authorization, so a
/// disagreement would either hide a working entry point or offer a dead one.
pub(super) async fn oauth_is_engaged(cfg: &McpServerConfig) -> bool {
    let configured = !cfg.oauth_resource.trim().is_empty()
        || !cfg.oauth_authorization_server.trim().is_empty()
        || !cfg.oauth_client_id.trim().is_empty();
    if configured {
        return true;
    }
    matches!(
        crate::mcp_oauth::load_token(&crate::config::config_dir(), &cfg.id).await,
        Ok(Some(token)) if token.valid_for(crate::mcp_oauth::unix_now())
    )
}

/// Classify the capability behind a connection attempt that already failed.
pub(super) async fn failed_oauth_capability(
    cfg: &McpServerConfig,
) -> (McpOAuthCapability, Option<String>) {
    if cfg.transport != McpTransport::Http {
        return (McpOAuthCapability::NotApplicable, None);
    }
    // Configured OAuth that could not complete is an authorization problem,
    // not a missing capability, so it must keep the entry point visible.
    if oauth_is_engaged(cfg).await {
        return (McpOAuthCapability::Required, None);
    }
    let client = match build_oauth_discovery_client() {
        Ok(client) => client,
        Err(error) => return (McpOAuthCapability::Unknown, Some(error)),
    };
    let resource = (!cfg.oauth_resource.trim().is_empty()).then_some(cfg.oauth_resource.as_str());
    crate::mcp_oauth::detect_mcp_oauth_capability(&client, &cfg.url, resource).await
}
