use crate::agent_plugins::AgentPluginRoots;
use crate::config::{Config, McpServerConfig, McpToolMode, McpTransport};
use crate::conversation_memory::ConversationMemory;
use crate::mcp_oauth::McpOAuthCapability;
use crate::multi_agent_v2::{
    FollowupTaskTool, InterruptAgentTool, ListAgentsTool, MultiAgentV2ToolContext, SendMessageTool,
    SpawnAgentTool, WaitAgentTool,
};
use crate::plugin_process_policy::{
    reserved_plugin_process_exemption, ManagedPluginProcess, PluginProcessIdentity,
    PluginProcessLaunch, PluginProcessPolicy,
};
use crate::process_sandbox::SharedProcessSandbox;
use crate::state::{ChatCancellation, EmbeddingModel, InterruptChannels, SharedRuntimeHandle};
use crate::sub_agent::{CreateRoleTool, SearchRolesTool};
use crate::terminal::{ExecCommandTool, TerminalApprovalGrants, TerminalSessions, WriteStdinTool};
use crate::tools::{
    ApplyPatchTool, AskUserTool, GetSkillDescriptionsTool, RenderMermaidTool, ScheduleChatHookTool,
    SearchAgentMemoryTool, SearchConversationMessagesTool, UpdateAgentMemoryTool, ViewImageTool,
    WorkspaceArc,
};
use base64::Engine;
use http::{HeaderName, HeaderValue};
use rig::tool::rmcp::McpClientHandler;
use rig::tool::server::{ToolServer, ToolServerHandle};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rmcp::model::{ClientCapabilities, ClientInfo, ExtensionCapabilities, ResourceContents};
use rmcp::service::{Peer, RoleClient};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess, Transport};
use rmcp::ServiceExt;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Mutex};

const EXECUTION_TIMEOUT_PARAMETER: &str = "execution_timeout_secs";
const DEFAULT_TOOL_EXECUTION_TIMEOUT_SECS: u64 = 60;
const MAX_TOOL_EXECUTION_TIMEOUT_SECS: u64 = 600;
const TOOL_LOAD_NAME: &str = "load_tool";
const DEFAULT_TOOL_LOAD_LIMIT: usize = 8;
const MAX_TOOL_LOAD_LIMIT: usize = 20;
const MIN_TOOL_LOAD_SCORE: f32 = 0.35;
const MCP_APPS_EXTENSION: &str = "io.modelcontextprotocol/ui";
const MCP_UI_RESOURCE_MIME: &str = "text/html;profile=mcp-app";

#[derive(serde::Serialize)]
pub struct McpProbeResult {
    pub tools: Vec<String>,
    pub resources: Vec<String>,
    pub fingerprint: String,
}

/// The outcome of probing one server: the connected probe when it succeeded,
/// the failure message when it did not, and the OAuth capability the attempt
/// revealed either way.
///
/// A connector that needs authorization cannot describe itself through
/// [`McpProbeResult`] alone, because [`probe_mcp_server`] fails outright in
/// that case. Pairing the message with its capability is what lets the settings
/// surface offer authorization only where it can actually complete.
#[derive(serde::Serialize)]
pub struct McpProbeOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<McpProbeResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub oauth: McpOAuthCapability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_detail: Option<String>,
}

const MCP_UI_MAX_RESOURCE_BYTES: usize = 4 * 1024 * 1024;

fn mcp_apps_client_info() -> ClientInfo {
    let mut extensions = ExtensionCapabilities::new();
    extensions.insert(
        MCP_APPS_EXTENSION.to_string(),
        serde_json::json!({ "mimeTypes": [MCP_UI_RESOURCE_MIME] })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    let mut info = ClientInfo::default();
    info.capabilities = ClientCapabilities::builder()
        .enable_extensions_with(extensions)
        .build();
    info
}

/// Metadata needed to associate a model tool call with an MCP Apps resource.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct McpUiToolDescriptor {
    pub server_id: String,
    pub tool_name: String,
    pub resource_uri: String,
    pub visibility: Vec<String>,
    pub meta: Option<serde_json::Value>,
}

/// A fetched MCP Apps HTML resource. The raw metadata is retained so the host
/// can enforce CSP and permission policy without interpreting server HTML.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct McpUiResource {
    pub uri: String,
    pub mime_type: String,
    pub text: Option<String>,
    pub blob: Option<String>,
    pub meta: Option<serde_json::Value>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct McpUiInvocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub descriptor: McpUiToolDescriptor,
    pub resource: Option<McpUiResource>,
    pub arguments: serde_json::Value,
    pub content: Vec<serde_json::Value>,
    pub structured_content: Option<serde_json::Value>,
    pub meta: Option<serde_json::Value>,
    /// `_meta` attached to the tool result, kept separate from descriptor metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_meta: Option<serde_json::Value>,
    /// The complete MCP CallToolResult envelope. Keeping this alongside the
    /// projected fields lets hosts expose `_meta` and `isError` without
    /// reconstructing a result from model-facing text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<serde_json::Value>,
    #[serde(default)]
    pub is_error: bool,
    /// Stable key used by the host to persist widget state for this app view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct McpAppState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub widget_state: Option<serde_json::Value>,
}

pub fn app_state_key(conversation_id: Option<&str>, server_id: &str, resource_uri: &str) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        conversation_id.unwrap_or(""),
        server_id,
        resource_uri
    )
}

#[derive(Clone, Debug)]
struct McpUiToolEntry {
    descriptor: McpUiToolDescriptor,
    peer: Arc<Mutex<Option<Peer<RoleClient>>>>,
}

fn discovery_fingerprint(tools: &[String], resources: &[String]) -> String {
    let mut tools = tools.to_vec();
    let mut resources = resources.to_vec();
    tools.sort();
    resources.sort();
    let payload = serde_json::to_vec(&(tools, resources)).unwrap_or_default();
    format!("sha256:{:x}", Sha256::digest(payload))
}

pub fn build_base_tool_server(
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    interrupt_channels: InterruptChannels,
    runtime_handle: SharedRuntimeHandle,
    terminal_sessions: TerminalSessions,
    terminal_approval_grants: TerminalApprovalGrants,
    process_sandbox: Option<SharedProcessSandbox>,
    conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    embedding_model: EmbeddingModel,
    conversation_recall_enabled: bool,
    _cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
    agent_plugin_roots: Option<AgentPluginRoots>,
) -> ToolServerHandle {
    let server = ToolServer::new()
        .tool(ApplyPatchTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(ViewImageTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(GetSkillDescriptionsTool {
            workspace: workspace.clone(),
            plugin_roots: agent_plugin_roots.clone(),
        });
    let multi_agent_context = MultiAgentV2ToolContext {
        config: config.clone(),
        workspace: workspace.clone(),
        runtime_handle: runtime_handle.clone(),
        conversation_memory: conversation_memory.clone(),
        cancel_flags: _cancel_flags.clone(),
    };
    let server = server
        .tool(RenderMermaidTool {
            runtime_handle: runtime_handle.clone(),
            interrupt_channels: interrupt_channels.clone(),
        })
        .tool(SearchAgentMemoryTool {
            conversation_memory: conversation_memory.clone(),
            workspace: workspace.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(ScheduleChatHookTool {
            runtime_handle: runtime_handle.clone(),
        })
        .tool(UpdateAgentMemoryTool {
            conversation_memory: conversation_memory.clone(),
            workspace: workspace.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(SearchRolesTool {
            conversation_memory: conversation_memory.clone(),
            workspace: workspace.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(CreateRoleTool {
            conversation_memory: conversation_memory.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(SpawnAgentTool(multi_agent_context.clone()))
        .tool(ListAgentsTool(multi_agent_context.clone()))
        .tool(WaitAgentTool(multi_agent_context.clone()))
        .tool(InterruptAgentTool(multi_agent_context.clone()))
        .tool(SendMessageTool(multi_agent_context.clone()))
        .tool(FollowupTaskTool(multi_agent_context))
        .tool(AskUserTool {
            runtime_handle: runtime_handle.clone(),
            interrupt_channels: interrupt_channels.clone(),
        })
        .tool(ExecCommandTool {
            config: config.clone(),
            workspace: workspace.clone(),
            sessions: terminal_sessions.clone(),
            runtime_handle: runtime_handle.clone(),
            approval_grants: terminal_approval_grants.clone(),
            process_sandbox: process_sandbox.clone(),
        })
        .tool(WriteStdinTool {
            sessions: terminal_sessions.clone(),
        });
    if conversation_recall_enabled {
        server
            .tool(SearchConversationMessagesTool {
                conversation_memory,
            })
            .run()
    } else {
        server.run()
    }
}

fn build_http_transport_config(cfg: &McpServerConfig) -> StreamableHttpClientTransportConfig {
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
fn oauth_authorization_required_message(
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
fn build_oauth_discovery_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("failed to build OAuth discovery client: {error}"))
}

async fn prepare_oauth_http_config(cfg: &McpServerConfig) -> Result<McpServerConfig, String> {
    if cfg.transport != McpTransport::Http {
        return Ok(cfg.clone());
    }
    let token_root = crate::config::config_dir();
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
            crate::mcp_oauth::save_token(&token_root, &cfg.id, &refreshed).await?;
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

fn build_same_origin_http_client() -> Result<reqwest_mcp::Client, String> {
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

/// Whether this entry belongs to a plugin capability surface.
fn is_plugin_owned_server(cfg: &McpServerConfig) -> bool {
    cfg.plugin_owned || cfg.id.starts_with("plugin:")
}

/// The confinement the kernel will apply to this entry's process.
struct StdioConfinement<'a> {
    identity: &'a PluginProcessIdentity,
    policy: ManagedPluginProcess,
    sandbox: SharedProcessSandbox,
}

/// Decide how a plugin-owned stdio server may start.
///
/// The identity is stamped only by the trusted package loader, so a plugin-owned
/// entry without one did not come from a package walk and there is no policy to
/// enforce; refusing it is what keeps "no plugin process starts unconfined by
/// omission" true rather than aspirational. User-authored entries and recorded
/// exemptions still spawn exactly as before.
fn resolve_stdio_confinement<'a>(
    cfg: &'a McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
) -> Result<Option<StdioConfinement<'a>>, String> {
    if let Some(reason) = reserved_plugin_process_exemption(&cfg.id) {
        tracing::info!(
            "[MCP] '{}' launches outside the process sandbox: {}",
            cfg.id,
            reason
        );
        return Ok(None);
    }

    let Some(identity) = cfg.plugin_process.as_ref() else {
        if is_plugin_owned_server(cfg) {
            return Err(format!(
                "plugin-owned MCP server '{}' carries no kernel process identity, \
                 so its confinement policy cannot be resolved",
                cfg.id
            ));
        }
        return Ok(None);
    };

    let Some(launch) = launch else {
        return Err(format!(
            "MCP server '{}' from plugin '{}' cannot start: this runtime exposes no process sandbox",
            cfg.id,
            identity.plugin_id()
        ));
    };

    match launch.resolve(identity) {
        PluginProcessPolicy::Unmanaged { reason, .. } => {
            tracing::warn!(
                "[MCP] '{}' from plugin '{}' launches outside the process sandbox: {}",
                cfg.id,
                identity.plugin_id(),
                reason
            );
            Ok(None)
        }
        PluginProcessPolicy::Managed(policy) => {
            let Some(sandbox) = launch.sandbox() else {
                return Err(format!(
                    "plugin '{}' MCP server '{}' cannot be confined: this runtime exposes no process sandbox",
                    identity.plugin_id(),
                    cfg.id
                ));
            };
            Ok(Some(StdioConfinement {
                identity,
                policy,
                sandbox: sandbox.clone(),
            }))
        }
    }
}

// rmcp drops connecting transports by spawning unjoined process cleanup. Keep
// our own completion signal so shutdown also reaps a cancelled handshake.
#[derive(Clone)]
struct StdioCleanup(tokio::sync::watch::Sender<Option<Result<(), String>>>);

impl Default for StdioCleanup {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(Some(Ok(()))).0)
    }
}

impl StdioCleanup {
    async fn wait(&self) -> Result<(), String> {
        let mut result = self.0.subscribe();
        loop {
            if let Some(result) = result.borrow_and_update().clone() {
                return result;
            }
            result.changed().await.map_err(|error| error.to_string())?;
        }
    }
}

struct ReapedStdioTransport {
    inner: Option<TokioChildProcess>,
    cleanup: StdioCleanup,
}

impl ReapedStdioTransport {
    fn start_cleanup(&mut self) {
        let Some(transport) = self.inner.take() else {
            return;
        };
        // Taking the child drops its pipes immediately, signalling stdin EOF.
        // The independent task survives cancellation of rmcp's close future.
        let child = transport.into_inner();
        let cleanup = self.cleanup.clone();
        tokio::spawn(async move {
            let result = if let Some(mut child) = child {
                match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
                    Ok(result) => result.map(|_| ()),
                    Err(_) => Box::into_pin(child.kill()).await,
                }
                .map_err(|error| format!("failed to reap MCP process: {error}"))
            } else {
                Ok(())
            };
            cleanup.0.send_replace(Some(result));
        });
    }
}

impl Drop for ReapedStdioTransport {
    fn drop(&mut self) {
        self.start_cleanup();
    }
}

impl Transport<RoleClient> for ReapedStdioTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.as_mut().expect("open MCP transport").send(item)
    }

    async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<RoleClient>> {
        self.inner.as_mut()?.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.start_cleanup();
        self.cleanup.wait().await.map_err(std::io::Error::other)
    }
}

async fn build_stdio_transport(
    cfg: &McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
    cleanup: &StdioCleanup,
) -> Result<ReapedStdioTransport, String> {
    if cfg.command.trim().is_empty() {
        return Err("command is empty".to_string());
    }

    let confinement = resolve_stdio_confinement(cfg, launch)?;

    // Resolve the executable via PATH so Windows .cmd shims work correctly.
    let mut cmd = rmcp::transport::which_command(&cfg.command)
        .map_err(|e| format!("command '{}' not found: {e}", cfg.command))?;

    cmd.args(&cfg.args);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    let cwd = resolve_stdio_cwd(cfg, confinement.as_ref());
    if let Some(cwd) = &cwd {
        cmd.current_dir(cwd);
    }

    if let Some(confinement) = &confinement {
        let policy = &confinement.policy;
        let confinement_cwd = cwd
            .clone()
            .unwrap_or_else(|| policy.policy_root().to_path_buf());
        cmd = policy
            .confine_command(cmd, confinement_cwd, &confinement.sandbox)
            .await
            .map_err(|error| {
                format!(
                    "plugin '{}' MCP server '{}' could not be confined: {error}",
                    policy.plugin_id(),
                    cfg.id
                )
            })?;
    }

    // The backends replace the command, so this must follow the preparation.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let inner = TokioChildProcess::new(cmd)
        .map_err(|e| format!("Failed to spawn '{}': {e}", cfg.command))?;
    cleanup.0.send_replace(None);
    Ok(ReapedStdioTransport {
        inner: Some(inner),
        cleanup: cleanup.clone(),
    })
}

/// Working directory for a stdio server.
///
/// Portable manifests declare `cwd` relative to the package, so the package
/// root is the consistent default for a confined entry: confining a process
/// that would otherwise inherit the application's working directory, which no
/// permission entry needs to cover, would make the launch depend on where the
/// app happened to start. User-authored entries keep inheriting it.
fn resolve_stdio_cwd(
    cfg: &McpServerConfig,
    confinement: Option<&StdioConfinement<'_>>,
) -> Option<PathBuf> {
    if !cfg.cwd.trim().is_empty() {
        return Some(Path::new(&cfg.cwd).to_path_buf());
    }
    confinement.map(|confinement| confinement.identity.package_root().to_path_buf())
}

pub struct McpConnectionHandle {
    server_id: String,
    plugin_owned: bool,
    tool_mode: Option<McpToolMode>,
    tool_source: McpToolSource,
    ui_tools: Arc<Mutex<HashMap<String, McpUiToolEntry>>>,
    peer: Arc<Mutex<Option<Peer<RoleClient>>>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    process_cleanup: StdioCleanup,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct McpToolSource {
    mount_gate: crate::plugin_mcp_lifecycle::MountGate,
    locale_config: Option<Arc<Mutex<Config>>>,
    tool_server: ToolServerHandle,
    disabled_tools: HashSet<String>,
}

impl McpConnectionHandle {
    pub(crate) fn with_mount_registry(
        mut self,
        registry: &crate::plugin_mcp_lifecycle::PluginMcpMounts,
    ) -> Self {
        if self.is_plugin_owned() {
            self.tool_source.mount_gate = registry.gate(&self.server_id);
        }
        self
    }

    async fn tools_active(&self) -> bool {
        if !self.tool_source.mount_gate.active() {
            return false;
        }
        if let Some(config) = &self.tool_source.locale_config {
            let plugin = self
                .server_id
                .strip_prefix("plugin:")
                .and_then(|id| id.split(':').next())
                .unwrap_or(&self.server_id);
            return crate::config::agent_plugin_enabled(&*config.lock().await, plugin);
        }
        true
    }
    pub(crate) fn with_application_config(mut self, config: Arc<Mutex<Config>>) -> Self {
        if self.is_plugin_owned() {
            self.tool_source.locale_config = Some(config);
        }
        self
    }
    /// Stable server identity used by role/plugin composition. Exposing the
    /// identity keeps callers generic; they need not know a product plugin's
    /// name to decide which declared MCP servers a child may use.
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn is_plugin_owned(&self) -> bool {
        self.plugin_owned || self.server_id.starts_with("plugin:")
    }

    async fn mounts_directly(&self) -> bool {
        let mut mode = self.tool_source.mount_gate.mode().or(self.tool_mode);
        if let Some(config) = &self.tool_source.locale_config {
            let plugin = self
                .server_id
                .strip_prefix("plugin:")
                .and_then(|id| id.split(':').next())
                .unwrap_or(&self.server_id);
            if let Some(override_mode) =
                config.lock().await.agent_plugins_mcp_tool_modes.get(plugin)
            {
                mode = Some(*override_mode);
            }
        }
        mode.unwrap_or(if self.is_plugin_owned() {
            McpToolMode::Direct
        } else {
            McpToolMode::Relay
        }) == McpToolMode::Direct
    }

    fn allowed_for_role(&self, allowed_server_ids: Option<&[String]>) -> bool {
        self.is_plugin_owned() || allowed_server_ids.is_none_or(|ids| ids.contains(&self.server_id))
    }

    async fn ui_tool(&self, exposed_name: &str) -> Option<McpUiToolEntry> {
        self.ui_tools.lock().await.get(exposed_name).cloned()
    }

    pub async fn shutdown(mut self) -> Result<(), String> {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }

        let mut task = self.task;
        if tokio::time::timeout(std::time::Duration::from_secs(10), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.process_cleanup.wait().await
    }
}

fn ui_tool_visible_to_model(entry: &McpUiToolEntry) -> bool {
    entry
        .descriptor
        .visibility
        .iter()
        .any(|value| value == "model")
}

fn ui_resource_uri(meta: &rmcp::model::Meta) -> Option<String> {
    let nested = meta
        .get("ui")
        .and_then(serde_json::Value::as_object)
        .and_then(|ui| ui.get("resourceUri"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            meta.get("ui/resourceUri")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            meta.get("openai/outputTemplate")
                .and_then(serde_json::Value::as_str)
        });
    nested
        .filter(|uri| uri.starts_with("ui://"))
        .map(ToOwned::to_owned)
}

fn resource_to_ui(resource: ResourceContents) -> Result<McpUiResource, String> {
    match resource {
        ResourceContents::TextResourceContents {
            uri,
            mime_type,
            text,
            meta,
        } => {
            if text.len() > MCP_UI_MAX_RESOURCE_BYTES {
                return Err("MCP UI resource exceeds the 4 MiB limit".to_string());
            }
            let mime_type = mime_type.unwrap_or_else(|| MCP_UI_RESOURCE_MIME.to_string());
            if mime_type != MCP_UI_RESOURCE_MIME {
                return Err(format!(
                    "unsupported MCP UI resource MIME type: {mime_type}"
                ));
            }
            Ok(McpUiResource {
                uri,
                mime_type,
                text: Some(text),
                blob: None,
                meta: meta.map(|value| serde_json::to_value(value).unwrap_or_default()),
            })
        }
        ResourceContents::BlobResourceContents {
            uri,
            mime_type,
            blob,
            meta,
        } => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&blob)
                .map_err(|error| format!("invalid MCP UI resource base64: {error}"))?;
            if decoded.len() > MCP_UI_MAX_RESOURCE_BYTES {
                return Err("MCP UI resource exceeds the 4 MiB limit".to_string());
            }
            let mime_type = mime_type.unwrap_or_else(|| MCP_UI_RESOURCE_MIME.to_string());
            if mime_type != MCP_UI_RESOURCE_MIME {
                return Err(format!(
                    "unsupported MCP UI resource MIME type: {mime_type}"
                ));
            }
            Ok(McpUiResource {
                uri,
                mime_type,
                text: None,
                blob: Some(blob),
                meta: meta.map(|value| serde_json::to_value(value).unwrap_or_default()),
            })
        }
        _ => Err("unsupported MCP UI resource content variant".to_string()),
    }
}

async fn read_ui_resource(entry: &McpUiToolEntry) -> Result<McpUiResource, String> {
    let peer = entry
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let result = peer
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            entry.descriptor.resource_uri.clone(),
        ))
        .await
        .map_err(|error| format!("failed to read MCP UI resource: {error}"))?;
    let content = result
        .contents
        .into_iter()
        .find(|content| match content {
            ResourceContents::TextResourceContents { uri, .. }
            | ResourceContents::BlobResourceContents { uri, .. } => {
                uri == &entry.descriptor.resource_uri
            }
            _ => false,
        })
        .ok_or_else(|| "MCP UI resource response did not contain the requested URI".to_string())?;
    resource_to_ui(content)
}

pub async fn ui_invocation_for_tool(
    connections: &[McpConnectionHandle],
    conversation_id: Option<&str>,
    tool_name: &str,
    arguments: serde_json::Value,
    content: Vec<serde_json::Value>,
    structured_content: Option<serde_json::Value>,
) -> Option<McpUiInvocation> {
    for connection in connections {
        let Some(entry) = connection.ui_tool(tool_name).await else {
            continue;
        };
        let resource = read_ui_resource(&entry).await.ok();
        let meta = entry.descriptor.meta.clone();
        let state_key = app_state_key(
            conversation_id,
            &entry.descriptor.server_id,
            &entry.descriptor.resource_uri,
        );
        return Some(McpUiInvocation {
            conversation_id: conversation_id.map(ToOwned::to_owned),
            descriptor: entry.descriptor,
            resource,
            arguments,
            content,
            structured_content,
            meta,
            result_meta: None,
            tool_result: None,
            is_error: false,
            state_key: Some(state_key),
        });
    }
    None
}

pub async fn call_ui_tool(
    connections: &[McpConnectionHandle],
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(connection) = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
    else {
        return Err("unknown MCP server".to_string());
    };
    if !connection.tools_active().await {
        return Err("MCP tools are unmounted, expired or disabled".into());
    }
    if connection.tool_source.disabled_tools.contains(tool_name) {
        return Err("MCP tool is disabled".into());
    }
    let Some(entry) = connection.ui_tool(tool_name).await else {
        return Err("tool is not exposed to MCP Apps".to_string());
    };
    if !entry
        .descriptor
        .visibility
        .iter()
        .any(|value| value == "app")
    {
        return Err("tool is not app-callable".to_string());
    }
    let peer = entry
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "MCP Apps tool arguments must be an object".to_string())?;
    let result = peer
        .call_tool(
            rmcp::model::CallToolRequestParams::new(tool_name.to_string())
                .with_arguments(arguments),
        )
        .await
        .map_err(|error| format!("MCP Apps tool call failed: {error}"))?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize MCP Apps result: {error}"))
}

/// Call a tool supplied by an installed Agent Plugin. This is the generic
/// application/plugin boundary; unlike `call_ui_tool` it does not require an
/// MCP Apps resource declaration, so a native frontend panel can use the same
/// package-owned tools as the model.
pub async fn server_for_plugin_tool(
    connections: &Mutex<Vec<McpConnectionHandle>>,
    plugin_id: &str,
    tool_name: &str,
) -> Result<String, String> {
    let prefix = format!("plugin:{plugin_id}:");
    let sources = {
        let connections = connections.lock().await;
        connections
            .iter()
            .filter(|connection| {
                connection.server_id.starts_with(&prefix)
                    || (plugin_id == crate::agent_plugins::CUA_DRIVER_ID
                        && connection.server_id == plugin_id)
            })
            .map(|connection| {
                (
                    connection.server_id.clone(),
                    connection.tool_source.tool_server.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let mut matching = Vec::new();
    for (server_id, source) in sources {
        let tools = source
            .get_tool_defs(None)
            .await
            .map_err(|error| format!("plugin tool discovery failed: {error}"))?;
        if tools.iter().any(|tool| tool.name == tool_name) {
            matching.push(server_id);
        }
    }
    match matching.as_slice() {
        [server] => Ok(server.clone()),
        [] => Err("plugin tool is not connected or not declared".into()),
        _ => Err("plugin tool name is ambiguous across declared servers".into()),
    }
}

pub async fn call_tool_for_server(
    connections: &Mutex<Vec<McpConnectionHandle>>,
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Clone the live peer while holding the registry, then release the registry
    // before calling package code. A tool may submit an Agent through the Host
    // Bridge, which needs the same registry to assemble that Agent's tools.
    let peer = {
        let connections = connections.lock().await;
        let connection = connections
            .iter()
            .find(|connection| connection.server_id == server_id)
            .ok_or_else(|| "unknown MCP server".to_string())?;
        if !connection.tools_active().await {
            return Err("MCP tools are unmounted, expired or disabled".into());
        }
        if connection.tool_source.disabled_tools.contains(tool_name) {
            return Err("MCP tool is disabled".into());
        }
        if !connection.plugin_owned && !server_id.starts_with("plugin:") {
            return Err("application plugin calls require a plugin-owned MCP server".to_string());
        }
        let peer = connection.peer.lock().await.clone();
        peer.ok_or_else(|| "MCP server is not connected".to_string())?
    };
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "plugin tool arguments must be an object".to_string())?;
    let result = peer
        .call_tool(
            rmcp::model::CallToolRequestParams::new(tool_name.to_string())
                .with_arguments(arguments),
        )
        .await
        .map_err(|error| format!("plugin tool call failed: {error}"))?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize plugin result: {error}"))
}

pub async fn read_ui_resource_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
    uri: &str,
) -> Result<McpUiResource, String> {
    let Some(connection) = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
    else {
        return Err("unknown MCP server".to_string());
    };
    let entry = connection
        .ui_tools
        .lock()
        .await
        .values()
        .find(|entry| entry.descriptor.resource_uri == uri)
        .cloned()
        .ok_or_else(|| "resource is not associated with an MCP App tool".to_string())?;
    read_ui_resource(&entry).await
}

/// Forward the standard MCP discovery methods to a connected server. These
/// helpers deliberately return the rmcp result envelope unchanged so clients
/// can consume pagination, `_meta`, and future fields without a lossy projection.
pub async fn list_prompts_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let prompts = peer
        .list_all_prompts()
        .await
        .map_err(|error| format!("failed to list MCP prompts: {error}"))?;
    serde_json::to_value(serde_json::json!({ "prompts": prompts }))
        .map_err(|error| format!("failed to serialize MCP prompts: {error}"))
}

pub async fn get_prompt_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let params = if let Some(arguments) = arguments.as_object() {
        rmcp::model::GetPromptRequestParams::new(name).with_arguments(arguments.clone())
    } else {
        rmcp::model::GetPromptRequestParams::new(name)
    };
    let result = peer
        .get_prompt(params)
        .await
        .map_err(|error| format!("failed to get MCP prompt: {error}"))?;
    serde_json::to_value(result).map_err(|error| format!("failed to serialize MCP prompt: {error}"))
}

pub async fn list_resources_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let resources = peer
        .list_all_resources()
        .await
        .map_err(|error| format!("failed to list MCP resources: {error}"))?;
    serde_json::to_value(serde_json::json!({ "resources": resources }))
        .map_err(|error| format!("failed to serialize MCP resources: {error}"))
}

pub async fn list_resource_templates_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let resource_templates = peer
        .list_all_resource_templates()
        .await
        .map_err(|error| format!("failed to list MCP resource templates: {error}"))?;
    serde_json::to_value(serde_json::json!({ "resourceTemplates": resource_templates }))
        .map_err(|error| format!("failed to serialize MCP resource templates: {error}"))
}

pub async fn read_resource_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
    uri: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let result = peer
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.to_string()))
        .await
        .map_err(|error| format!("failed to read MCP resource: {error}"))?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize MCP resource: {error}"))
}

/// Connect every enabled server, confining plugin-owned stdio processes.
///
/// `launch` carries the launch-time facts a plugin process policy needs; a
/// caller that has none passes `None` and plugin-owned entries fail closed.
pub fn connect_mcp_servers(
    servers: &[McpServerConfig],
    launch: Option<&PluginProcessLaunch>,
) -> Vec<McpConnectionHandle> {
    let launch = launch.cloned();
    servers
        .iter()
        .filter(|s| s.enabled)
        .map(|cfg| {
            let cfg = cfg.clone();
            let launch = launch.clone();
            let server_id = cfg.id.clone();
            let plugin_owned = cfg.plugin_owned;
            let tool_mode = cfg.tool_mode;
            let tool_server = ToolServer::new().run();
            let ui_tools = Arc::new(Mutex::new(HashMap::new()));
            let peer = Arc::new(Mutex::new(None));
            let tool_source = McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: tool_server.clone(),
                disabled_tools: cfg.disabled_tools.iter().cloned().collect(),
            };
            let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
            let task_ui_tools = ui_tools.clone();
            let task_peer = peer.clone();
            let process_cleanup = StdioCleanup::default();
            let task_cleanup = process_cleanup.clone();

            let task = tokio::spawn(async move {
                let name = cfg.name.clone();
                // A confined plugin server that cannot start has to be as loud as
                // the missing tools are: the agent silently loses them otherwise.
                let plugin_server = is_plugin_owned_server(&cfg);
                let handler = McpClientHandler::new(mcp_apps_client_info(), tool_server);

                let connect = async {
                    match cfg.transport {
                        McpTransport::Http => {
                            if cfg.url.trim().is_empty() {
                                return Err("no URL configured".to_string());
                            }
                            let http_cfg = prepare_oauth_http_config(&cfg).await?;
                            let transport = StreamableHttpClientTransport::with_client(
                                build_same_origin_http_client()?,
                                build_http_transport_config(&http_cfg),
                            );
                            handler.connect(transport).await.map_err(|e| e.to_string())
                        }
                        McpTransport::Stdio => {
                            match build_stdio_transport(&cfg, launch.as_ref(), &task_cleanup).await
                            {
                                Ok(transport) => {
                                    handler.connect(transport).await.map_err(|e| e.to_string())
                                }
                                Err(e) => Err(e),
                            }
                        }
                    }
                };
                tokio::pin!(connect);
                let result = tokio::select! {
                    result = &mut connect => result,
                    _ = &mut shutdown_rx => return,
                };

                match result {
                    Ok(service) => {
                        tracing::info!("[MCP] '{}' connected", name);
                        *task_peer.lock().await = Some(service.peer().clone());
                        if let Ok(tools) = service.list_all_tools().await {
                            let mut descriptors = task_ui_tools.lock().await;
                            for tool in tools {
                                if let Some(resource_uri) =
                                    tool.meta.as_ref().and_then(ui_resource_uri)
                                {
                                    let visibility = tool
                                        .meta
                                        .as_ref()
                                        .and_then(|meta| meta.get("ui"))
                                        .and_then(serde_json::Value::as_object)
                                        .and_then(|ui| ui.get("visibility"))
                                        .and_then(serde_json::Value::as_array)
                                        .map(|values| {
                                            values
                                                .iter()
                                                .filter_map(serde_json::Value::as_str)
                                                .map(ToOwned::to_owned)
                                                .collect::<Vec<_>>()
                                        })
                                        .unwrap_or_else(|| {
                                            vec!["model".to_string(), "app".to_string()]
                                        });
                                    descriptors.insert(
                                        tool.name.to_string(),
                                        McpUiToolEntry {
                                            descriptor: McpUiToolDescriptor {
                                                server_id: cfg.id.clone(),
                                                tool_name: tool.name.to_string(),
                                                resource_uri,
                                                visibility,
                                                meta: tool.meta.as_ref().map(|meta| {
                                                    serde_json::to_value(meta).unwrap_or_default()
                                                }),
                                            },
                                            peer: task_peer.clone(),
                                        },
                                    );
                                }
                            }
                        }
                        let cancellation = service.cancellation_token();
                        let mut waiting = Box::pin(service.waiting());
                        tokio::select! {
                            _ = &mut waiting => {}
                            _ = &mut shutdown_rx => {
                                cancellation.cancel();
                                let _ = waiting.await;
                            }
                        }
                        tracing::info!("[MCP] '{}' disconnected", name);
                    }
                    Err(e) if plugin_server => {
                        tracing::error!(
                            "[MCP] '{}' plugin server did not start, its tools are unavailable: {}",
                            name,
                            e
                        );
                    }
                    Err(e) => {
                        tracing::warn!("[MCP] '{}' connection failed: {}", name, e);
                    }
                }
            });

            McpConnectionHandle {
                server_id,
                plugin_owned,
                tool_mode,
                tool_source,
                ui_tools,
                peer,
                shutdown_tx: Some(shutdown_tx),
                process_cleanup,
                task,
            }
        })
        .collect()
}

fn tool_uses_runtime_execution_timeout(name: &str) -> bool {
    !name.starts_with("terminal_")
        && !matches!(
            name,
            "ask_user" | "render_mermaid" | "exec_command" | "write_stdin"
        )
}

fn add_execution_timeout_parameter(
    definition: &mut rig::completion::ToolDefinition,
) -> Result<(), String> {
    if !tool_uses_runtime_execution_timeout(&definition.name) {
        return Ok(());
    }
    let parameters = definition
        .parameters
        .as_object_mut()
        .ok_or_else(|| format!("tool '{}' parameters must be an object", definition.name))?;
    let properties = parameters
        .entry("properties")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("tool '{}' properties must be an object", definition.name))?;
    properties.insert(
        EXECUTION_TIMEOUT_PARAMETER.to_string(),
        serde_json::json!({
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_TOOL_EXECUTION_TIMEOUT_SECS,
            "description": format!(
                "Stop this tool if it has not completed after this many seconds (default {DEFAULT_TOOL_EXECUTION_TIMEOUT_SECS}, max {MAX_TOOL_EXECUTION_TIMEOUT_SECS})."
            )
        }),
    );
    Ok(())
}

fn take_execution_timeout(
    arguments: &mut serde_json::Value,
) -> Result<Duration, ToolExecutionError> {
    let value = arguments
        .as_object_mut()
        .and_then(|arguments| arguments.remove(EXECUTION_TIMEOUT_PARAMETER));
    let seconds = match value {
        None => DEFAULT_TOOL_EXECUTION_TIMEOUT_SECS,
        Some(serde_json::Value::Number(value)) => value.as_u64().ok_or_else(|| {
            ToolExecutionError::invalid_args(format!(
                "{EXECUTION_TIMEOUT_PARAMETER} must be an integer between 1 and {MAX_TOOL_EXECUTION_TIMEOUT_SECS}"
            ))
        })?,
        Some(_) => {
            return Err(ToolExecutionError::invalid_args(format!(
                "{EXECUTION_TIMEOUT_PARAMETER} must be an integer between 1 and {MAX_TOOL_EXECUTION_TIMEOUT_SECS}"
            )))
        }
    };
    if !(1..=MAX_TOOL_EXECUTION_TIMEOUT_SECS).contains(&seconds) {
        return Err(ToolExecutionError::invalid_args(format!(
            "{EXECUTION_TIMEOUT_PARAMETER} must be between 1 and {MAX_TOOL_EXECUTION_TIMEOUT_SECS}"
        )));
    }
    Ok(Duration::from_secs(seconds))
}

#[derive(Clone)]
enum ToolProxyContext {
    BuiltIn,
    Mcp {
        locale_config: Option<Arc<Mutex<Config>>>,
        mount_gate: crate::plugin_mcp_lifecycle::MountGate,
        server_id: String,
    },
}

fn proxy_tool(
    definition: rig::completion::ToolDefinition,
    source: ToolServerHandle,
) -> Result<DynamicTool, String> {
    proxy_tool_with_source_name(definition, source, None, false, ToolProxyContext::BuiltIn)
}

fn proxy_tool_with_source_name(
    mut definition: rig::completion::ToolDefinition,
    source: ToolServerHandle,
    source_name: Option<String>,
    validate_arguments: bool,
    proxy_context: ToolProxyContext,
) -> Result<DynamicTool, String> {
    add_execution_timeout_parameter(&mut definition)?;
    let exposed_name = definition.name.clone();
    let source_name = source_name.unwrap_or_else(|| exposed_name.clone());
    let uses_runtime_timeout = tool_uses_runtime_execution_timeout(&exposed_name);
    let parameters = definition.parameters.clone();
    Ok(DynamicTool::new(
        definition.name,
        definition.description,
        definition.parameters,
        move |context, mut arguments| {
            let source = source.clone();
            let exposed_name = exposed_name.clone();
            let source_name = source_name.clone();
            let parameters = parameters.clone();
            let proxy_context = proxy_context.clone();
            Box::pin(async move {
                if let ToolProxyContext::Mcp {
                    locale_config,
                    mount_gate,
                    server_id,
                } = &proxy_context
                {
                    if !mount_gate.active() {
                        return Err(ToolExecutionError::invalid_args(
                            "MCP tools are unmounted or expired",
                        ));
                    }
                    if let Some(config) = locale_config {
                        let plugin = server_id
                            .strip_prefix("plugin:")
                            .and_then(|id| id.split(':').next())
                            .unwrap_or(server_id);
                        if !crate::config::agent_plugin_enabled(&*config.lock().await, plugin) {
                            return Err(ToolExecutionError::invalid_args(
                                "Agent Plugin is disabled",
                            ));
                        }
                    }
                }
                if validate_arguments {
                    validate_tool_arguments(&parameters, &arguments)?;
                }
                // MCP servers are shared across conversations, while the
                // Runtime's task-local execution identity is per turn. Pass
                // that identity in a reserved envelope after provider
                // validation so a standard plugin can scope its own state
                // without learning any Runtime-internal task locals.
                if let (ToolProxyContext::Mcp { locale_config, .. }, Some(object)) =
                    (proxy_context, arguments.as_object_mut())
                {
                    let conversation_id = crate::tools::ACTIVE_CONV_ID.try_with(Clone::clone).ok();
                    let branch_id = crate::tools::ACTIVE_BRANCH_ID
                        .try_with(Clone::clone)
                        .ok()
                        .flatten();
                    let workspace = crate::tools::ACTIVE_WORKSPACE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten();
                    let locale = match locale_config {
                        Some(config) => Some(crate::plugin_i18n::application_locale(
                            &config.lock().await.language,
                        )),
                        None => None,
                    };
                    if conversation_id.is_some()
                        || branch_id.is_some()
                        || workspace.is_some()
                        || locale.is_some()
                    {
                        object.insert(
                            "_openagent".to_string(),
                            serde_json::json!({
                                "conversation_id": conversation_id,
                                "branch_id": branch_id,
                                "workspace": workspace,
                                "locale": locale,
                            }),
                        );
                    }
                }
                let timeout = uses_runtime_timeout
                    .then(|| take_execution_timeout(&mut arguments))
                    .transpose()?;
                let arguments = serde_json::to_string(&arguments).map_err(|error| {
                    ToolExecutionError::invalid_args(format!(
                        "failed to serialize MCP tool arguments: {error}"
                    ))
                    .with_source(error)
                })?;
                let execute = source.execute(&source_name, &arguments, context);
                let result = if let Some(timeout) = timeout {
                    tokio::time::timeout(timeout, execute).await.map_err(|_| {
                        ToolExecutionError::timeout(format!(
                            "Tool '{exposed_name}' timed out after {} seconds",
                            timeout.as_secs()
                        ))
                    })?
                } else {
                    execute.await
                };
                if let Some(error) = result.error().or_else(|| result.refusal()) {
                    Err(error.clone())
                } else {
                    Ok(result.output().clone())
                }
            })
        },
    ))
}

fn schema_type_matches(value: &serde_json::Value, schema_type: &str) -> bool {
    match schema_type {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn schema_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Validate the JSON subset used by MCP tool schemas before dispatching it to
/// a remote server. MCP schemas are model-facing data, so a serde decode alone
/// cannot reject unknown fields or provide a useful path to a malformed value.
fn validate_schema_value(
    schema: &serde_json::Value,
    value: &serde_json::Value,
    path: &str,
) -> Result<(), String> {
    if let Some(expected) = schema.get("enum").and_then(serde_json::Value::as_array) {
        if !expected.iter().any(|candidate| candidate == value) {
            return Err(format!("{path} must be one of {expected:?}"));
        }
    }
    if let Some(expected) = schema.get("const") {
        if expected != value {
            return Err(format!("{path} must equal {expected}"));
        }
    }

    for keyword in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(keyword).and_then(serde_json::Value::as_array) {
            if !variants
                .iter()
                .any(|variant| validate_schema_value(variant, value, path).is_ok())
            {
                return Err(format!("{path} does not match any allowed schema variant"));
            }
        }
    }
    if let Some(variants) = schema.get("allOf").and_then(serde_json::Value::as_array) {
        for variant in variants {
            validate_schema_value(variant, value, path)?;
        }
    }

    if let Some(expected) = schema.get("type") {
        let matches = match expected {
            serde_json::Value::String(expected) => schema_type_matches(value, expected),
            serde_json::Value::Array(expected) => expected
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|expected| schema_type_matches(value, expected)),
            _ => true,
        };
        if !matches {
            return Err(format!(
                "{path} must be {}, got {}",
                expected,
                schema_type_name(value)
            ));
        }
    }

    if let Some(properties) = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
    {
        let object = value
            .as_object()
            .ok_or_else(|| format!("{path} must be an object"))?;
        if let Some(required) = schema.get("required").and_then(serde_json::Value::as_array) {
            for name in required.iter().filter_map(serde_json::Value::as_str) {
                if !object.contains_key(name) {
                    return Err(format!("{path}.{name} is required"));
                }
            }
        }
        let additional = schema.get("additionalProperties");
        for (name, child) in object {
            let child_path = format!("{path}.{name}");
            if let Some(child_schema) = properties.get(name) {
                validate_schema_value(child_schema, child, &child_path)?;
            } else if additional == Some(&serde_json::Value::Bool(false)) {
                return Err(format!("{child_path} is not a recognized argument"));
            } else if let Some(child_schema) = additional.filter(|value| value.is_object()) {
                validate_schema_value(child_schema, child, &child_path)?;
            }
        }
        for (name, child_schema) in properties {
            if let Some(child) = object.get(name) {
                validate_schema_value(child_schema, child, &format!("{path}.{name}"))?;
            }
        }
    }

    if let Some(items) = schema.get("items") {
        let array = value
            .as_array()
            .ok_or_else(|| format!("{path} must be an array"))?;
        for (index, child) in array.iter().enumerate() {
            validate_schema_value(items, child, &format!("{path}[{index}]"))?;
        }
    }

    if let Some(string) = value.as_str() {
        if let Some(minimum) = schema.get("minLength").and_then(serde_json::Value::as_u64) {
            if string.chars().count() < minimum as usize {
                return Err(format!("{path} must contain at least {minimum} characters"));
            }
        }
        if let Some(maximum) = schema.get("maxLength").and_then(serde_json::Value::as_u64) {
            if string.chars().count() > maximum as usize {
                return Err(format!("{path} must contain at most {maximum} characters"));
            }
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(minimum) = schema.get("minimum").and_then(serde_json::Value::as_f64) {
            if number < minimum {
                return Err(format!("{path} must be at least {minimum}"));
            }
        }
        if let Some(maximum) = schema.get("maximum").and_then(serde_json::Value::as_f64) {
            if number > maximum {
                return Err(format!("{path} must be at most {maximum}"));
            }
        }
    }
    Ok(())
}

fn validate_tool_arguments(
    schema: &serde_json::Value,
    arguments: &serde_json::Value,
) -> Result<(), ToolExecutionError> {
    validate_schema_value(schema, arguments, "arguments").map_err(ToolExecutionError::invalid_args)
}

#[derive(Clone)]
struct DeferredTool {
    mount_gate: crate::plugin_mcp_lifecycle::MountGate,
    locale_config: Option<Arc<Mutex<Config>>>,
    definition: rig::completion::ToolDefinition,
    source: ToolServerHandle,
    server_id: String,
    ui_tools: Arc<Mutex<HashMap<String, McpUiToolEntry>>>,
    search_text: String,
    embedding: Option<Vec<f32>>,
}

#[derive(Clone, Default)]
struct DeferredToolCatalog {
    tools: Arc<Vec<DeferredTool>>,
}

#[derive(serde::Deserialize)]
struct ToolLoadArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    semantic: Option<bool>,
}

#[derive(Clone)]
struct ToolLoadState {
    server: Arc<Mutex<Option<ToolServerHandle>>>,
    mounted: Arc<Mutex<HashSet<String>>>,
}

/// Decode the durable result produced by `load_tool` into checkpoint metadata.
/// The result remains ordinary model-facing text; this projection is only for
/// rebuilding the next turn's in-memory tool registry.
pub fn load_tool_metadata_from_result(text: &str) -> Option<crate::checkpoint::ToolResultMeta> {
    #[derive(serde::Deserialize)]
    struct LoadResult {
        #[serde(default)]
        servers: Vec<ServerResult>,
    }
    #[derive(serde::Deserialize)]
    struct ServerResult {
        server_id: String,
        #[serde(default)]
        tools: Vec<String>,
    }

    let result = serde_json::from_str::<LoadResult>(text).ok()?;
    if result.servers.is_empty() {
        return None;
    }
    Some(crate::checkpoint::ToolResultMeta {
        load_tool: Some(crate::checkpoint::ToolLoadMetadata {
            servers: result
                .servers
                .into_iter()
                .filter(|server| !server.server_id.trim().is_empty())
                .map(|server| crate::checkpoint::ToolLoadServerMetadata {
                    server_id: server.server_id,
                    tools: server.tools,
                })
                .collect(),
        }),
    })
}

fn disambiguated_tool_name(name: &str, server_id: &str, exposed: &HashSet<String>) -> String {
    if !exposed.contains(name) {
        return name.to_string();
    }
    let server_prefix = server_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let base = format!("{server_prefix}__{name}");
    if !exposed.contains(&base) {
        return base;
    }
    (2..)
        .map(|index| format!("{base}_{index}"))
        .find(|candidate| !exposed.contains(candidate))
        .unwrap_or_else(|| format!("{base}_{}", exposed.len()))
}

#[derive(Clone)]
struct DeferredMountRequest {
    server_id: String,
    score: Option<f32>,
    /// Empty means every currently eligible tool from the server. This keeps
    /// metadata written by older runtimes forward-compatible.
    tools: Vec<String>,
}

/// Mount selected deferred tools into a freshly composed ToolServer. Every
/// request is resolved against the current catalog, so disconnected servers,
/// role-disallowed servers, disabled tools, and removed tools are ignored.
async fn mount_deferred_tools(
    catalog: &DeferredToolCatalog,
    state: &ToolLoadState,
    server: &ToolServerHandle,
    requests: &[DeferredMountRequest],
) -> Vec<crate::checkpoint::ToolLoadServerMetadata> {
    let mut exposed = server
        .get_tool_defs(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|definition| definition.name)
        .collect::<HashSet<_>>();
    let mut mounted = state.mounted.lock().await;
    let mut result = Vec::new();

    for request in requests {
        let requested = request.tools.iter().collect::<HashSet<_>>();
        let mut server_tools = Vec::new();
        for tool in catalog.tools.iter().filter(|tool| {
            tool.server_id == request.server_id
                && tool.mount_gate.active()
                && (requested.is_empty() || requested.contains(&tool.definition.name))
        }) {
            let key = format!("{}\0{}", tool.server_id, tool.definition.name);
            let source_name = tool.definition.name.clone();
            let mounted_name = disambiguated_tool_name(&source_name, &tool.server_id, &exposed);
            if !mounted.contains(&key) {
                let mut definition = tool.definition.clone();
                definition.name = mounted_name.clone();
                if mounted_name != source_name {
                    definition.description = format!(
                        "MCP server `{}` tool `{}`. {}",
                        tool.server_id, source_name, definition.description
                    );
                }
                match proxy_tool_with_source_name(
                    definition,
                    tool.source.clone(),
                    Some(source_name.clone()),
                    true,
                    ToolProxyContext::Mcp {
                        locale_config: tool.locale_config.clone(),
                        mount_gate: tool.mount_gate.clone(),
                        server_id: tool.server_id.clone(),
                    },
                ) {
                    Ok(dynamic_tool) => {
                        server.add_dynamic_tool(dynamic_tool).await;
                        if let Some(ui_entry) =
                            tool.ui_tools.lock().await.get(&source_name).cloned()
                        {
                            tool.ui_tools
                                .lock()
                                .await
                                .insert(mounted_name.clone(), ui_entry);
                        }
                        mounted.insert(key);
                        exposed.insert(mounted_name);
                    }
                    Err(error) => {
                        tracing::warn!(error, "skipping invalid loaded MCP tool")
                    }
                }
            }
            server_tools.push(source_name);
        }
        if !server_tools.is_empty() {
            result.push(crate::checkpoint::ToolLoadServerMetadata {
                server_id: request.server_id.clone(),
                tools: server_tools,
            });
        }
    }
    result
}

fn load_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "query": {
                "type": "string",
                "description": "Describe the capability you need, not the final answer. Examples: `search today's technology news`, `read this webpage`, `query GitHub issues`, or `send a Slack message`."
            },
            "server_id": {
                "type": "string",
                "description": "Optional exact MCP server id filter."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_TOOL_LOAD_LIMIT,
                "default": DEFAULT_TOOL_LOAD_LIMIT,
                "description": "Maximum number of matching MCP servers to mount."
            },
            "semantic": {
                "type": "boolean",
                "description": "Use the bundled embedding model when available (default true)."
            }
        }
    })
}

fn search_text(definition: &rig::completion::ToolDefinition, server_id: &str) -> String {
    format!(
        "{} {} {} {}",
        server_id,
        definition.name,
        definition.name.replace('_', " "),
        definition.description,
    )
    .to_lowercase()
}

fn lexical_score(query: &str, text: &str) -> f32 {
    let terms = query
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return 0.0;
    }
    terms
        .iter()
        .filter(|term| text.contains(&term.to_lowercase()))
        .count() as f32
        / terms.len() as f32
}

fn cosine_similarity(left: &[f32], right: &[f32]) -> f32 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let (mut dot, mut left_norm, mut right_norm) = (0.0, 0.0, 0.0);
    for (&a, &b) in left.iter().zip(right) {
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        0.0
    } else {
        (dot / (left_norm.sqrt() * right_norm.sqrt())).max(0.0)
    }
}

async fn embed_text(embedding_model: &EmbeddingModel, text: &str) -> Option<Vec<f32>> {
    let model = embedding_model.lock().await.clone()?;
    let text = text.to_string();
    tokio::task::spawn_blocking(move || {
        model
            .embed(vec![text.as_str()], None)
            .ok()
            .and_then(|mut embeddings| embeddings.pop())
    })
    .await
    .ok()
    .flatten()
}

async fn build_deferred_catalog(
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
    embedding_model: &EmbeddingModel,
) -> DeferredToolCatalog {
    let mut tools = Vec::new();
    for connection in connections {
        if !connection.tools_active().await
            || connection.mounts_directly().await
            || !connection.allowed_for_role(allowed_server_ids)
        {
            continue;
        }
        let definitions = connection
            .tool_source
            .tool_server
            .get_tool_defs(None)
            .await
            .unwrap_or_default();
        for definition in definitions {
            if definition.name == TOOL_LOAD_NAME
                || connection
                    .tool_source
                    .disabled_tools
                    .contains(&definition.name)
            {
                continue;
            }
            if let Some(ui_entry) = connection.ui_tool(&definition.name).await {
                if !ui_tool_visible_to_model(&ui_entry) {
                    continue;
                }
            }
            let search_text = search_text(&definition, &connection.server_id);
            let embedding = embed_text(embedding_model, &search_text).await;
            tools.push(DeferredTool {
                mount_gate: connection.tool_source.mount_gate.clone(),
                locale_config: connection.tool_source.locale_config.clone(),
                definition,
                source: connection.tool_source.tool_server.clone(),
                server_id: connection.server_id.clone(),
                ui_tools: connection.ui_tools.clone(),
                search_text,
                embedding,
            });
        }
    }
    DeferredToolCatalog {
        tools: Arc::new(tools),
    }
}

fn build_tool_load_tool(
    catalog: DeferredToolCatalog,
    embedding_model: EmbeddingModel,
    state: ToolLoadState,
) -> DynamicTool {
    DynamicTool::new(
        TOOL_LOAD_NAME,
        "MCP capability loader. Describe the web search, webpage content, external data, or other connected MCP capability you need in natural language. Matching MCP server tools are mounted into the active tool set, and the result contains their exact names and schemas for direct use in subsequent requests.",
        load_schema(),
        move |_context, arguments| {
            let catalog = catalog.clone();
            let embedding_model = embedding_model.clone();
            let state = state.clone();
            Box::pin(async move {
                let args: ToolLoadArgs = serde_json::from_value(arguments).map_err(|error| {
                    ToolExecutionError::invalid_args(format!("invalid load arguments: {error}"))
                })?;
                let query = args.query.unwrap_or_default().trim().to_string();
                let server_id = args
                    .server_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                if query.is_empty() && server_id.is_none() {
                    return Err(ToolExecutionError::invalid_args(
                        "load_tool requires query or server_id".to_string(),
                    ));
                }
                let limit = args.limit.unwrap_or(DEFAULT_TOOL_LOAD_LIMIT);
                if !(1..=MAX_TOOL_LOAD_LIMIT).contains(&limit) {
                    return Err(ToolExecutionError::invalid_args(format!(
                        "limit must be between 1 and {MAX_TOOL_LOAD_LIMIT}"
                    )));
                }
                let query_lower = query.to_lowercase();
                let query_embedding = if !query.is_empty() && args.semantic.unwrap_or(true) {
                    embed_text(&embedding_model, &query).await
                } else {
                    None
                };
                let mut matches = catalog
                    .tools
                    .iter()
                    .filter(|tool| server_id.as_deref().is_none_or(|id| id == tool.server_id))
                    .map(|tool| {
                        let score = if query.is_empty() {
                            1.0
                        } else {
                            let lexical = lexical_score(&query_lower, &tool.search_text);
                            let semantic = query_embedding
                                .as_deref()
                                .zip(tool.embedding.as_deref())
                                .map_or(0.0, |(left, right)| cosine_similarity(left, right));
                            (0.4 * lexical + 0.6 * semantic).max(lexical)
                        };
                        (score, tool)
                    })
                    .filter(|(score, _)| server_id.is_some() || *score >= MIN_TOOL_LOAD_SCORE)
                    .collect::<Vec<_>>();
                matches.sort_by(|(left_score, left), (right_score, right)| {
                    right_score
                        .partial_cmp(left_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| left.server_id.cmp(&right.server_id))
                        .then_with(|| left.definition.name.cmp(&right.definition.name))
                });
                let mut servers = HashMap::<String, f32>::new();
                for (score, tool) in matches {
                    servers
                        .entry(tool.server_id.clone())
                        .and_modify(|current| *current = current.max(score))
                        .or_insert(score);
                }
                let mut servers = servers.into_iter().collect::<Vec<_>>();
                servers.sort_by(|(left_id, left_score), (right_id, right_score)| {
                    right_score
                        .partial_cmp(left_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| left_id.cmp(right_id))
                });

                let Some(server) = state.server.lock().await.clone() else {
                    return Err(ToolExecutionError::new(
                        rig::tool::ToolErrorKind::Other,
                        "load tool server is not ready".to_string(),
                    ));
                };
                let requests = servers
                    .into_iter()
                    .take(limit)
                    .map(|(server_id, score)| DeferredMountRequest {
                        server_id,
                        score: Some(score),
                        tools: Vec::new(),
                    })
                    .collect::<Vec<_>>();
                let loaded_servers = mount_deferred_tools(&catalog, &state, &server, &requests).await;
                let loaded_tool_count = loaded_servers
                    .iter()
                    .map(|server| server.tools.len())
                    .sum::<usize>();
                Ok(ToolOutput::text(
                    serde_json::json!({
                        "servers": loaded_servers.iter().map(|server| serde_json::json!({
                            "server_id": server.server_id,
                            "score": requests.iter().find(|request| request.server_id == server.server_id).and_then(|request| request.score),
                            "tool_count": server.tools.len(),
                            "tools": server.tools,
                        })).collect::<Vec<_>>(),
                        "loaded_server_count": loaded_servers.len(),
                        "loaded_tool_count": loaded_tool_count,
                    })
                    .to_string(),
                ))
            })
        },
    )
}

/// Build a turn-scoped tool registry. Ordinary MCP tools stay in a deferred
/// catalog until `load_tool` selects a matching server. Plugin declarations can
/// choose relay or direct mounting without changing ownership or permissions.
pub async fn compose_tool_server(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
) -> ToolServerHandle {
    compose_tool_server_for_role_with_embedding(base, connections, None, Arc::new(Mutex::new(None)))
        .await
}

pub async fn compose_tool_server_for_role(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
) -> ToolServerHandle {
    compose_tool_server_for_role_with_embedding(
        base,
        connections,
        allowed_server_ids,
        Arc::new(Mutex::new(None)),
    )
    .await
}

pub async fn compose_tool_server_for_role_with_embedding(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
    embedding_model: EmbeddingModel,
) -> ToolServerHandle {
    compose_tool_server_for_role_with_embedding_and_mounts(
        base,
        connections,
        allowed_server_ids,
        embedding_model,
        &[],
    )
    .await
}

/// Compose a role-scoped tool server and restore the deferred MCP tools saved
/// in prior checkpoint messages. Requests are revalidated against the current
/// connection catalog before anything is exposed to the provider.
pub async fn compose_tool_server_for_role_with_embedding_and_mounts(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
    embedding_model: EmbeddingModel,
    restored_mounts: &[crate::checkpoint::ToolLoadServerMetadata],
) -> ToolServerHandle {
    let catalog = build_deferred_catalog(connections, allowed_server_ids, &embedding_model).await;
    let load_state = ToolLoadState {
        server: Arc::new(Mutex::new(None)),
        mounted: Arc::new(Mutex::new(HashSet::new())),
    };
    // A published product package is the owner of its declared MCP names. A
    // matching built-in descriptor may still be present for compatibility, but
    // it must not win the name collision or make the package implementation
    // unreachable. Collect the enabled plugin names before composing the base
    // registry so the package tool is mounted directly below.
    let mut plugin_owned_names = HashSet::new();
    for connection in connections {
        if !connection.tools_active().await
            || !connection.is_plugin_owned()
            || !connection.mounts_directly().await
        {
            continue;
        }
        let definitions = connection
            .tool_source
            .tool_server
            .get_tool_defs(None)
            .await
            .unwrap_or_default();
        plugin_owned_names.extend(
            definitions
                .into_iter()
                .filter(|definition| {
                    definition.name != TOOL_LOAD_NAME
                        && !connection
                            .tool_source
                            .disabled_tools
                            .contains(&definition.name)
                })
                .map(|definition| definition.name),
        );
    }
    let mut composed = ToolServer::new();
    for definition in base.get_tool_defs(None).await.unwrap_or_default() {
        if plugin_owned_names.contains(&definition.name) {
            continue;
        }
        match proxy_tool(definition, base.clone()) {
            Ok(tool) => composed = composed.dynamic_tool(tool),
            Err(error) => tracing::warn!(error, "skipping invalid built-in tool definition"),
        }
    }
    let composed = composed.run();
    *load_state.server.lock().await = Some(composed.clone());
    let mut exposed = composed
        .get_tool_defs(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|definition| definition.name)
        .collect::<HashSet<_>>();
    for connection in connections {
        if !connection.tools_active().await
            || !connection.mounts_directly().await
            || !connection.allowed_for_role(allowed_server_ids)
        {
            continue;
        }
        let definitions = connection
            .tool_source
            .tool_server
            .get_tool_defs(None)
            .await
            .unwrap_or_default();
        for definition in definitions {
            if definition.name == TOOL_LOAD_NAME
                || connection
                    .tool_source
                    .disabled_tools
                    .contains(&definition.name)
            {
                continue;
            }
            if let Some(ui_entry) = connection.ui_tool(&definition.name).await {
                if !ui_tool_visible_to_model(&ui_entry) {
                    continue;
                }
            }
            if !exposed.insert(definition.name.clone()) {
                continue;
            }
            match proxy_tool_with_source_name(
                definition,
                connection.tool_source.tool_server.clone(),
                None,
                false,
                ToolProxyContext::Mcp {
                    locale_config: connection.tool_source.locale_config.clone(),
                    mount_gate: connection.tool_source.mount_gate.clone(),
                    server_id: connection.server_id.clone(),
                },
            ) {
                Ok(tool) => composed.add_dynamic_tool(tool).await,
                Err(error) => tracing::warn!(error, "skipping invalid plugin tool definition"),
            }
        }
    }
    let restored_requests = restored_mounts
        .iter()
        .map(|mount| DeferredMountRequest {
            server_id: mount.server_id.clone(),
            score: None,
            tools: mount.tools.clone(),
        })
        .collect::<Vec<_>>();
    if !restored_requests.is_empty() {
        let _ = mount_deferred_tools(&catalog, &load_state, &composed, &restored_requests).await;
    }
    composed
        .add_dynamic_tool(build_tool_load_tool(catalog, embedding_model, load_state))
        .await;
    composed
}

/// Probe one server through the same launch path the connection uses, so a
/// reported result cannot disagree with what the runtime will actually start.
pub async fn probe_mcp_server(
    cfg: &McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
) -> Result<McpProbeResult, String> {
    let cleanup = StdioCleanup::default();
    let service = match cfg.transport {
        McpTransport::Http => {
            if cfg.url.trim().is_empty() {
                return Err("URL is empty".to_string());
            }
            let http_cfg = prepare_oauth_http_config(cfg).await?;
            let transport = StreamableHttpClientTransport::with_client(
                build_same_origin_http_client()?,
                build_http_transport_config(&http_cfg),
            );
            mcp_apps_client_info()
                .serve(transport)
                .await
                .map_err(|e| format!("Connection failed: {e}"))?
        }
        McpTransport::Stdio => {
            let transport = build_stdio_transport(cfg, launch, &cleanup).await?;
            mcp_apps_client_info()
                .serve(transport)
                .await
                .map_err(|e| format!("Connection failed: {e}"))?
        }
    };

    let capabilities = &service
        .peer_info()
        .ok_or_else(|| "MCP server did not return initialization information".to_string())?
        .capabilities;
    let tools = if capabilities.tools.is_some() {
        service
            .list_all_tools()
            .await
            .map_err(|e| format!("Failed to list tools: {e}"))?
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let resources = if capabilities.resources.is_some() {
        service
            .list_all_resources()
            .await
            .map_err(|e| format!("Failed to list resources: {e}"))?
            .into_iter()
            .map(|resource| resource.uri.clone())
            .collect()
    } else {
        Vec::new()
    };
    let _ = service.cancel().await;
    cleanup.wait().await?;
    let fingerprint = discovery_fingerprint(&tools, &resources);
    Ok(McpProbeResult {
        tools,
        resources,
        fingerprint,
    })
}

/// Whether an OAuth credential would already reach this connector, mirroring
/// the precedence [`prepare_oauth_http_config`] applies. Keep the two in step:
/// this decides whether the settings surface offers authorization, so a
/// disagreement would either hide a working entry point or offer a dead one.
async fn oauth_is_engaged(cfg: &McpServerConfig) -> bool {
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
async fn failed_oauth_capability(cfg: &McpServerConfig) -> (McpOAuthCapability, Option<String>) {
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

/// Probe one server and report the OAuth capability the attempt revealed.
///
/// Classification happens here rather than inside the connection path, so tool
/// mounting and the authorization-required message stay byte-identical for
/// every existing caller of [`probe_mcp_server`].
pub async fn probe_mcp_server_outcome(
    cfg: &McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
) -> McpProbeOutcome {
    match probe_mcp_server(cfg, launch).await {
        Ok(probe) => McpProbeOutcome {
            probe: Some(probe),
            error: None,
            oauth: if oauth_is_engaged(cfg).await {
                McpOAuthCapability::Required
            } else {
                // An anonymous handshake that completed is proof that this
                // endpoint needs no OAuth, which is the keyless case.
                McpOAuthCapability::NotRequired
            },
            oauth_detail: None,
        },
        Err(error) => {
            let (oauth, oauth_detail) = failed_oauth_capability(cfg).await;
            McpProbeOutcome {
                probe: None,
                error: Some(error),
                oauth,
                oauth_detail,
            }
        }
    }
}

#[cfg(test)]
#[path = "mcp_approval_tests.rs"]
mod approval_tests;

#[cfg(test)]
mod tests {
    use super::{
        build_base_tool_server, compose_tool_server, compose_tool_server_for_role,
        compose_tool_server_for_role_with_embedding_and_mounts, discovery_fingerprint,
        load_tool_metadata_from_result, resolve_stdio_confinement, resolve_stdio_cwd,
        McpConnectionHandle, McpProbeOutcome, McpProbeResult, McpToolSource, StdioCleanup,
        EXECUTION_TIMEOUT_PARAMETER, TOOL_LOAD_NAME,
    };
    use crate::config::{Config, McpServerConfig, McpToolMode};
    use crate::mcp_oauth::McpOAuthCapability;
    use crate::plugin_process_policy::{PluginProcessIdentity, PluginProcessLaunch};
    use crate::state::SharedRuntimeHandle;
    use rig::tool::rmcp::McpClientHandler;
    use rig::tool::server::ToolServer;
    use rig::tool::{DynamicTool, ToolContext, ToolOutput};
    use rmcp::model::{
        ClientInfo, Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerInfo, Tool as McpTool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::{ErrorData, ServerHandler, ServiceExt};

    #[cfg(windows)]
    #[tokio::test]
    async fn shutdown_reaps_a_process_during_the_mcp_handshake() {
        let temp = tempfile::tempdir().unwrap();
        let held = temp.path().join("held.txt");
        let ready = temp.path().join("ready.txt");
        let script = format!(
            "$f=[IO.File]::Open('{}', 'Create', 'Write', 'None'); \
             [IO.File]::WriteAllText('{}', 'ready'); Start-Sleep -Seconds 60",
            held.display(),
            ready.display()
        );
        let cfg: McpServerConfig = serde_json::from_value(serde_json::json!({
            "id": "handshake-fixture", "name": "handshake-fixture",
            "command": "powershell.exe", "args": ["-NoProfile", "-Command", script],
            "enabled": true, "transport": "stdio"
        }))
        .unwrap();
        let mut connections = super::connect_mcp_servers(&[cfg], None);
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !ready.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            std::fs::remove_file(&held).is_err(),
            "fixture must hold a Windows file lock"
        );
        connections.pop().unwrap().shutdown().await.unwrap();
        std::fs::remove_file(held).expect("shutdown must release the process's file locks");
    }

    #[test]
    fn discovery_fingerprint_is_order_independent() {
        assert_eq!(
            discovery_fingerprint(
                &["z".to_string(), "a".to_string()],
                &["resource://z".to_string(), "resource://a".to_string()]
            ),
            discovery_fingerprint(
                &["a".to_string(), "z".to_string()],
                &["resource://a".to_string(), "resource://z".to_string()]
            )
        );
    }

    #[test]
    fn a_probe_outcome_omits_absent_fields_and_carries_the_capability() {
        let connected = serde_json::to_value(McpProbeOutcome {
            probe: Some(McpProbeResult {
                tools: vec!["search".to_string()],
                resources: Vec::new(),
                fingerprint: "abc".to_string(),
            }),
            error: None,
            oauth: McpOAuthCapability::NotRequired,
            oauth_detail: None,
        })
        .expect("serialize a successful probe");
        assert_eq!(connected["oauth"], "not_required");
        assert_eq!(connected["probe"]["tools"][0], "search");
        assert!(connected.get("error").is_none());
        assert!(connected.get("oauth_detail").is_none());

        let failed = serde_json::to_value(McpProbeOutcome {
            probe: None,
            error: Some("Connection failed".to_string()),
            oauth: McpOAuthCapability::Unsupported,
            oauth_detail: Some("no metadata".to_string()),
        })
        .expect("serialize a failed probe");
        assert_eq!(failed["oauth"], "unsupported");
        assert_eq!(failed["error"], "Connection failed");
        assert_eq!(failed["oauth_detail"], "no metadata");
        assert!(failed.get("probe").is_none());
    }

    #[test]
    fn ui_metadata_accepts_standard_and_openai_resource_aliases() {
        let mut standard = rmcp::model::Meta::new();
        standard.insert(
            "ui".to_string(),
            serde_json::json!({"resourceUri": "ui://widget/standard.html"}),
        );
        assert_eq!(
            super::ui_resource_uri(&standard).as_deref(),
            Some("ui://widget/standard.html")
        );

        let mut openai = rmcp::model::Meta::new();
        openai.insert(
            "openai/outputTemplate".to_string(),
            serde_json::json!("ui://widget/legacy.html"),
        );
        assert_eq!(
            super::ui_resource_uri(&openai).as_deref(),
            Some("ui://widget/legacy.html")
        );
    }

    #[test]
    fn mcp_apps_client_advertises_html_extension() {
        let json = serde_json::to_value(super::mcp_apps_client_info()).expect("client info JSON");
        assert_eq!(
            json["capabilities"]["extensions"]["io.modelcontextprotocol/ui"]["mimeTypes"],
            serde_json::json!(["text/html;profile=mcp-app"])
        );
    }

    #[test]
    fn ui_resource_requires_mcp_apps_mime_type_and_size_limit() {
        let accepted = super::resource_to_ui(rmcp::model::ResourceContents::TextResourceContents {
            uri: "ui://widget/test.html".to_string(),
            mime_type: Some("text/html;profile=mcp-app".to_string()),
            text: "<p>ok</p>".to_string(),
            meta: None,
        })
        .expect("valid MCP Apps resource");
        assert_eq!(accepted.mime_type, "text/html;profile=mcp-app");

        let wrong_mime =
            super::resource_to_ui(rmcp::model::ResourceContents::TextResourceContents {
                uri: "ui://widget/test.html".to_string(),
                mime_type: Some("text/html".to_string()),
                text: "<p>no</p>".to_string(),
                meta: None,
            });
        assert!(wrong_mime.is_err());

        let oversized =
            super::resource_to_ui(rmcp::model::ResourceContents::TextResourceContents {
                uri: "ui://widget/test.html".to_string(),
                mime_type: Some("text/html;profile=mcp-app".to_string()),
                text: "x".repeat(super::MCP_UI_MAX_RESOURCE_BYTES + 1),
                meta: None,
            });
        assert!(oversized.is_err());
    }
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    fn assert_portable_schema(schema: &serde_json::Value, path: &str) {
        if let Some(properties) = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            for (name, property) in properties {
                let property_path = format!("{path}.properties.{name}");
                assert!(
                    property
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|schema_type| !schema_type.is_empty()),
                    "{property_path} must declare a non-empty portable type"
                );
                assert_portable_schema(property, &property_path);
            }
        }
        if let Some(items) = schema.get("items") {
            assert_portable_schema(items, &format!("{path}.items"));
        }
    }

    fn assert_no_empty_provider_types(schema: &serde_json::Value, path: &str) {
        if schema.get("type").and_then(serde_json::Value::as_str) == Some("") {
            panic!("{path}.type must not be empty");
        }
        match schema {
            serde_json::Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    assert_no_empty_provider_types(value, &format!("{path}[{index}]"));
                }
            }
            serde_json::Value::Object(object) => {
                for (name, value) in object {
                    assert_no_empty_provider_types(value, &format!("{path}.{name}"));
                }
            }
            _ => {}
        }
    }

    #[derive(Clone)]
    struct SingleToolServer;

    impl ServerHandler for SingleToolServer {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
                .with_protocol_version(ProtocolVersion::LATEST)
                .with_server_info(Implementation::new("mirror-test", "0.1.0"))
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            Ok(ListToolsResult::with_all_items(vec![McpTool::new(
                "mirrored_tool".to_string(),
                "Available through both tool servers".to_string(),
                Arc::new(serde_json::Map::new()),
            )]))
        }
    }

    fn stdio_entry(id: &str, plugin_owned: bool) -> McpServerConfig {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "enabled": true,
            "transport": "stdio",
            "command": "bun",
            "plugin_owned": plugin_owned,
        }))
        .expect("a minimal stdio entry must deserialize")
    }

    fn plugin_identity(root: &std::path::Path) -> PluginProcessIdentity {
        PluginProcessIdentity::new(
            "example".to_string(),
            root.join("plugins").join("example"),
            root.join("plugin-data").join("example"),
        )
    }

    fn confinement_error(cfg: &McpServerConfig, launch: Option<&PluginProcessLaunch>) -> String {
        match resolve_stdio_confinement(cfg, launch) {
            Ok(_) => panic!("expected the plugin process to be refused"),
            Err(error) => error,
        }
    }

    #[test]
    fn a_plugin_identity_is_never_persisted_with_the_entry() {
        let temp = tempfile::tempdir().unwrap();
        let mut cfg = stdio_entry("plugin:example:tools", true);
        cfg.plugin_process = Some(plugin_identity(temp.path()));

        let persisted = serde_json::to_value(&cfg).expect("an entry must serialize");
        assert!(persisted.get("plugin_process").is_none());

        let restored: McpServerConfig =
            serde_json::from_value(persisted).expect("a persisted entry must deserialize");
        assert!(
            restored.plugin_process.is_none(),
            "identity comes from the package loader, never from stored configuration"
        );
    }

    #[test]
    fn a_plugin_owned_entry_without_an_identity_is_refused() {
        let cfg = stdio_entry("plugin:example:tools", true);

        let error = confinement_error(&cfg, None);

        assert!(error.contains("no kernel process identity"), "{error}");
    }

    #[test]
    fn user_authored_entries_are_unmanaged_but_reserved_plugin_entries_require_identity() {
        let user = stdio_entry("user-server", false);
        assert!(resolve_stdio_confinement(&user, None)
            .expect("a user-authored entry is not a plugin process")
            .is_none());

        // The persisted Cua entry is plugin-owned. Its package mount supplies
        // the identity at launch; a bare stored entry must fail closed like any
        // other plugin process rather than start without a policy.
        let reserved = stdio_entry("cua-driver", true);
        let error = confinement_error(&reserved, None);
        assert!(error.contains("no kernel process identity"), "{error}");
    }

    #[test]
    fn a_confined_plugin_entry_carries_the_plugin_data_write_grant() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let identity = plugin_identity(temp.path());
        let mut cfg = stdio_entry("plugin:example:tools", true);
        cfg.plugin_process = Some(identity.clone());
        let launch = PluginProcessLaunch::new(
            crate::permissions::PermissionProfile::workspace_write(),
            Some(workspace.clone()),
            Some(Arc::new(RecordingSandbox)),
        );

        let confinement = resolve_stdio_confinement(&cfg, Some(&launch))
            .expect("a managed session must confine the plugin process")
            .expect("a plugin-owned entry is confined rather than exempt");

        assert_eq!(confinement.identity.plugin_id(), "example");
        assert_eq!(confinement.policy.policy_root(), workspace.as_path());
        let crate::permissions::PermissionProfile::Managed { file_system, .. } =
            confinement.policy.profile()
        else {
            panic!("a confined policy must have a managed profile");
        };
        assert!(file_system.entries.iter().any(|entry| {
            entry.access == crate::permissions::FileSystemAccess::Write
                && matches!(&entry.path,
                    crate::permissions::FileSystemPermissionPath::Absolute { path }
                        if std::path::Path::new(path) == identity.data_root())
        }));
        assert_eq!(
            resolve_stdio_cwd(&cfg, Some(&confinement)),
            Some(identity.package_root().to_path_buf()),
            "a confined plugin server must not inherit the application working directory"
        );
    }

    #[test]
    fn a_disabled_session_profile_records_the_exemption_instead_of_confining() {
        let temp = tempfile::tempdir().unwrap();
        let mut cfg = stdio_entry("plugin:example:tools", true);
        cfg.plugin_process = Some(plugin_identity(temp.path()));
        let launch = PluginProcessLaunch::new(
            crate::permissions::PermissionProfile::disabled(),
            None,
            None,
        );

        assert!(resolve_stdio_confinement(&cfg, Some(&launch))
            .expect("a disabled session profile is a recorded exemption")
            .is_none());
    }

    #[test]
    fn a_runtime_without_a_sandbox_refuses_to_start_a_plugin_process() {
        let temp = tempfile::tempdir().unwrap();
        let mut cfg = stdio_entry("plugin:example:tools", true);
        cfg.plugin_process = Some(plugin_identity(temp.path()));
        let launch = PluginProcessLaunch::new(
            crate::permissions::PermissionProfile::workspace_write(),
            Some(temp.path().to_path_buf()),
            None,
        );

        let error = confinement_error(&cfg, Some(&launch));

        assert!(error.contains("no process sandbox"), "{error}");
    }

    struct RecordingSandbox;

    #[async_trait::async_trait]
    impl crate::process_sandbox::ProcessSandbox for RecordingSandbox {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn capabilities(&self) -> crate::process_sandbox::ProcessSandboxCapabilities {
            crate::process_sandbox::ProcessSandboxCapabilities {
                managed_file_system: true,
                restricted_network: true,
            }
        }

        async fn prepare(
            &self,
            request: crate::process_sandbox::ProcessSandboxRequest,
        ) -> Result<tokio::process::Command, crate::process_sandbox::ProcessSandboxError> {
            Ok(request.command)
        }
    }

    #[tokio::test]
    async fn one_mcp_connection_registers_tools_in_both_tool_servers() {
        let normal = ToolServer::new().run();
        let (client_to_server, server_from_client) = tokio::io::duplex(8192);
        let (server_to_client, client_from_server) = tokio::io::duplex(8192);

        tokio::spawn(async move {
            let service = SingleToolServer
                .serve((server_from_client, server_to_client))
                .await
                .expect("server failed to start");
            service.waiting().await.expect("server failed");
        });

        let handler = McpClientHandler::new(ClientInfo::default(), normal.clone());
        let _service = handler
            .connect((client_from_server, client_to_server))
            .await
            .expect("client failed to connect");

        let definitions = normal
            .get_tool_defs(None)
            .await
            .expect("failed to read tool definitions");
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].name, "mirrored_tool");
    }

    #[tokio::test]
    async fn plugin_tool_can_reenter_the_connection_registry() {
        struct ReentrantTool(Arc<Mutex<Vec<McpConnectionHandle>>>);
        impl ServerHandler for ReentrantTool {
            fn get_info(&self) -> ServerInfo {
                SingleToolServer.get_info()
            }

            async fn call_tool(
                &self,
                _request: rmcp::model::CallToolRequestParams,
                _context: RequestContext<RoleServer>,
            ) -> Result<rmcp::model::CallToolResult, ErrorData> {
                let registry = self.0.lock().await;
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(registry.len().to_string()),
                ]))
            }
        }
        let registry = Arc::new(Mutex::new(Vec::new()));
        let (client_io, server_io) = tokio::io::duplex(8192);
        let server_registry = registry.clone();
        let server = tokio::spawn(async move {
            ReentrantTool(server_registry)
                .serve(server_io)
                .await
                .unwrap()
                .waiting()
                .await
                .unwrap();
        });
        let client = ().serve(client_io).await.unwrap();
        registry.lock().await.push(McpConnectionHandle {
            server_id: "plugin:fixture:fixture".into(),
            plugin_owned: true,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: ToolServer::new().run(),
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(Some(client.peer().clone()))),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            super::call_tool_for_server(
                &registry,
                "plugin:fixture:fixture",
                "reenter",
                serde_json::json!({}),
            ),
        )
        .await
        .expect("plugin callbacks must not deadlock tool assembly or uninstall")
        .unwrap();
        assert_eq!(result["content"][0]["text"], "1");
        client.cancel().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn composed_tool_server_excludes_disabled_mcp_tools_from_definition_and_dispatch() {
        let base = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "built_in",
                "Built in",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("base")) }),
            ))
            .run();
        let mcp_tools = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "allowed_tool",
                "Allowed",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("allowed")) }),
            ))
            .dynamic_tool(DynamicTool::new(
                "blocked_tool",
                "Blocked",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("blocked")) }),
            ))
            .dynamic_tool(DynamicTool::new(
                "other_tool",
                "Separate operation",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("other")) }),
            ))
            .run();
        let connection = McpConnectionHandle {
            server_id: "test-server".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: mcp_tools,
                disabled_tools: HashSet::from(["blocked_tool".to_string()]),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        };

        let filtered = compose_tool_server_for_role(
            base.clone(),
            std::slice::from_ref(&connection),
            Some(&["other-server".into()]),
        )
        .await;
        assert_eq!(
            filtered
                .get_tool_defs(None)
                .await
                .expect("filtered definitions")
                .iter()
                .map(|definition| definition.name.as_str())
                .collect::<Vec<_>>(),
            vec!["built_in", "load_tool"]
        );

        let composed = compose_tool_server(base, std::slice::from_ref(&connection)).await;
        let definitions = composed
            .get_tool_defs(None)
            .await
            .expect("composed definitions");
        assert_eq!(
            definitions
                .iter()
                .map(|definition| definition.name.as_str())
                .collect::<Vec<_>>(),
            vec!["built_in", "load_tool"]
        );
        let loaded = composed
            .execute(
                TOOL_LOAD_NAME,
                r#"{"query":"allowed"}"#,
                &mut ToolContext::new(),
            )
            .await;
        assert!(loaded.is_success());
        let loaded_payload: serde_json::Value =
            serde_json::from_str(&loaded.output().render()).expect("load result JSON");
        assert_eq!(loaded_payload["loaded_server_count"], 1);
        assert_eq!(loaded_payload["loaded_tool_count"], 2);
        assert_eq!(loaded_payload["servers"][0]["server_id"], "test-server");
        assert_eq!(loaded_payload["servers"][0]["tool_count"], 2);
        assert!(loaded_payload.get("query").is_none());
        assert!(loaded_payload.get("mounted_tools").is_none());
        assert_eq!(
            loaded_payload["servers"][0]["tools"],
            serde_json::json!(["allowed_tool", "other_tool"])
        );
        let load_meta = load_tool_metadata_from_result(&loaded_payload.to_string())
            .expect("load result metadata");
        assert_eq!(
            load_meta.load_tool.expect("load metadata").servers[0].tools,
            vec!["allowed_tool", "other_tool"]
        );
        let definitions = composed
            .get_tool_defs(None)
            .await
            .expect("loaded definitions");
        assert!(definitions
            .iter()
            .any(|definition| definition.name == "allowed_tool"));
        assert!(definitions
            .iter()
            .any(|definition| definition.name == "other_tool"));
        assert!(!definitions
            .iter()
            .any(|definition| definition.name == "blocked_tool"));
        let allowed = composed
            .execute("allowed_tool", "{}", &mut ToolContext::new())
            .await;
        assert!(allowed.is_success());
        assert_eq!(allowed.output().render(), "allowed");
        let blocked = composed
            .execute("blocked_tool", "{}", &mut ToolContext::new())
            .await;
        assert!(blocked.is_error());

        let restored = compose_tool_server_for_role_with_embedding_and_mounts(
            ToolServer::new()
                .dynamic_tool(DynamicTool::new(
                    "built_in",
                    "Built in",
                    serde_json::json!({"type": "object"}),
                    |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("base")) }),
                ))
                .run(),
            std::slice::from_ref(&connection),
            None,
            Arc::new(Mutex::new(None)),
            &[crate::checkpoint::ToolLoadServerMetadata {
                server_id: "test-server".into(),
                tools: vec!["allowed_tool".into(), "other_tool".into()],
            }],
        )
        .await;
        let restored_names = restored
            .get_tool_defs(None)
            .await
            .expect("restored definitions")
            .into_iter()
            .map(|definition| definition.name)
            .collect::<HashSet<_>>();
        assert!(restored_names.contains("allowed_tool"));
        assert!(restored_names.contains("other_tool"));
        assert!(!restored_names.contains("blocked_tool"));

        let plugin_tools = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "plugin_tool",
                "Plugin tool",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("plugin")) }),
            ))
            .run();
        let plugin_connection = McpConnectionHandle {
            server_id: "plugin:example:tools".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: plugin_tools,
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        };
        let role_tools = compose_tool_server_for_role(
            ToolServer::new().run(),
            &[plugin_connection],
            Some(&["unrelated-server".into()]),
        )
        .await;
        let role_definitions = role_tools
            .get_tool_defs(None)
            .await
            .expect("role tool definitions");
        assert_eq!(
            role_definitions
                .iter()
                .map(|definition| definition.name.as_str())
                .collect::<Vec<_>>(),
            vec!["plugin_tool", "load_tool"]
        );
        let plugin = role_tools
            .execute("plugin_tool", "{}", &mut ToolContext::new())
            .await;
        assert!(plugin.is_success());
        assert_eq!(plugin.output().render(), "plugin");
    }

    #[tokio::test]
    async fn builtin_proxy_preserves_strict_spawn_arguments_with_active_context() {
        let source = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "spawn_agent",
                "Strict spawn argument probe",
                serde_json::json!({"type":"object"}),
                |_context, arguments| {
                    Box::pin(async move {
                        let args = serde_json::from_value::<crate::multi_agent_v2::SpawnAgentArgs>(
                            arguments,
                        )
                        .map_err(|error| {
                            rig::tool::ToolExecutionError::invalid_args(error.to_string())
                        })?;
                        Ok(ToolOutput::text(args.task_name))
                    })
                },
            ))
            .run();
        let server = compose_tool_server(source, &[]).await;
        crate::tools::ACTIVE_CONV_ID
            .scope(
                "parent-conversation".into(),
                crate::tools::ACTIVE_BRANCH_ID.scope(
                    Some("parent-branch".into()),
                    crate::tools::ACTIVE_WORKSPACE.scope(Some("workspace".into()), async {
                        let result = server
                            .execute(
                                "spawn_agent",
                                r#"{"message":"Inspect the workspace","task_name":"research","execution_timeout_secs":5}"#,
                                &mut ToolContext::new(),
                            )
                            .await;
                        assert!(result.is_success(), "{result:?}");
                        assert_eq!(result.output().render(), "research");
                        let rejected = server
                            .execute(
                                "spawn_agent",
                                r#"{"message":"Inspect the workspace","task_name":"research","unexpected":true}"#,
                                &mut ToolContext::new(),
                            )
                            .await;
                        assert!(!rejected.is_success());
                        assert!(rejected.error().unwrap().to_string().contains("unexpected"));
                    }),
                ),
            )
            .await;
    }

    #[tokio::test]
    async fn relay_plugin_loads_and_restores_with_live_locale_and_role_exemption() {
        let config = Arc::new(Mutex::new(Config::default()));
        config.lock().await.language = "en".into();
        let source = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "relay_probe",
                "Probe plugin relay context",
                serde_json::json!({"type":"object"}),
                |_context, args| Box::pin(async move { Ok(ToolOutput::text(args.to_string())) }),
            ))
            .dynamic_tool(DynamicTool::new(
                "blocked_probe",
                "Disabled fixture tool",
                serde_json::json!({"type":"object"}),
                |_context, _args| Box::pin(async { Ok(ToolOutput::text("blocked")) }),
            ))
            .run();
        let mut connection = McpConnectionHandle {
            server_id: "plugin:relay:tools".into(),
            plugin_owned: true,
            tool_mode: Some(McpToolMode::Relay),
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: Some(config.clone()),
                tool_server: source,
                disabled_tools: HashSet::from(["blocked_probe".into()]),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        };
        let allowed = Vec::<String>::new();
        let composed = compose_tool_server_for_role(
            ToolServer::new().run(),
            std::slice::from_ref(&connection),
            Some(&allowed),
        )
        .await;
        assert_eq!(composed.get_tool_defs(None).await.unwrap().len(), 1);
        let loaded = composed
            .execute(
                "load_tool",
                r#"{"server_id":"plugin:relay:tools"}"#,
                &mut ToolContext::new(),
            )
            .await;
        assert!(loaded.is_success(), "{loaded:?}");
        let mounts = load_tool_metadata_from_result(&loaded.output().render())
            .unwrap()
            .load_tool
            .unwrap()
            .servers;
        assert_eq!(mounts[0].tools, vec!["relay_probe"]);
        let restored = compose_tool_server_for_role_with_embedding_and_mounts(
            ToolServer::new().run(),
            std::slice::from_ref(&connection),
            Some(&allowed),
            Arc::new(Mutex::new(None)),
            &mounts,
        )
        .await;
        let defs = restored.get_tool_defs(None).await.unwrap();
        assert!(defs.iter().any(|tool| tool.name == "relay_probe"));
        assert!(!defs.iter().any(|tool| tool.name == "blocked_probe"));
        for language in ["en", "zh"] {
            config.lock().await.language = language.into();
            let result = restored
                .execute("relay_probe", "{}", &mut ToolContext::new())
                .await;
            assert!(result.is_success(), "{result:?}");
            let args: serde_json::Value = serde_json::from_str(&result.output().render()).unwrap();
            assert_eq!(args["_openagent"]["locale"], language);
        }
        connection.tool_mode = Some(McpToolMode::Direct);
        let direct = compose_tool_server_for_role_with_embedding_and_mounts(
            ToolServer::new().run(),
            std::slice::from_ref(&connection),
            Some(&allowed),
            Arc::new(Mutex::new(None)),
            &mounts,
        )
        .await;
        let defs = direct.get_tool_defs(None).await.unwrap();
        assert_eq!(
            defs.iter()
                .filter(|tool| tool.name == "relay_probe")
                .count(),
            1
        );
        assert_eq!(defs.len(), 2);
        assert!(direct
            .execute("relay_probe", "{}", &mut ToolContext::new())
            .await
            .is_success());
    }

    #[tokio::test]
    async fn mcp_proxy_preserves_active_context_and_live_locale_for_direct_and_deferred_tools() {
        let config = Arc::new(Mutex::new(Config::default()));
        config.lock().await.language = "zh".into();
        let source = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "locale_probe",
                "Locale probe",
                serde_json::json!({
                    "type":"object", "additionalProperties": false,
                    "properties": {"value": {"type":"string"}}, "required": ["value"]
                }),
                |_context, arguments| {
                    Box::pin(async move { Ok(ToolOutput::text(arguments.to_string())) })
                },
            ))
            .run();
        for (plugin_owned, locale_config) in [
            (true, Some(config.clone())),
            (false, Some(config.clone())),
            (true, None),
            (false, None),
        ] {
            let connection = McpConnectionHandle {
                server_id: "context-fixture".into(),
                plugin_owned,
                tool_mode: None,
                tool_source: McpToolSource {
                    mount_gate: Default::default(),
                    locale_config: locale_config.clone(),
                    tool_server: source.clone(),
                    disabled_tools: HashSet::new(),
                },
                ui_tools: Arc::new(Mutex::new(HashMap::new())),
                peer: Arc::new(Mutex::new(None)),
                shutdown_tx: None,
                process_cleanup: StdioCleanup::default(),
                task: tokio::spawn(async {}),
            };
            let server = compose_tool_server_for_role_with_embedding_and_mounts(
                ToolServer::new().run(),
                &[connection],
                None,
                Arc::new(Mutex::new(None)),
                &[crate::checkpoint::ToolLoadServerMetadata {
                    server_id: "context-fixture".into(),
                    tools: vec!["locale_probe".into()],
                }],
            )
            .await;
            crate::tools::ACTIVE_CONV_ID
                .scope(
                    "parent-conversation".into(),
                    crate::tools::ACTIVE_BRANCH_ID.scope(
                        Some("parent-branch".into()),
                        crate::tools::ACTIVE_WORKSPACE.scope(Some("workspace".into()), async {
                            for language in ["zh", "en", "zh"] {
                                config.lock().await.language = language.into();
                                let result = server
                                    .execute(
                                        "locale_probe",
                                        r#"{"value":"payload","execution_timeout_secs":5}"#,
                                        &mut ToolContext::new(),
                                    )
                                    .await;
                                assert!(result.is_success(), "{result:?}");
                                let arguments: serde_json::Value =
                                    serde_json::from_str(&result.output().render()).unwrap();
                                assert_eq!(
                                    arguments,
                                    serde_json::json!({
                                        "value": "payload",
                                        "_openagent": {
                                            "conversation_id": "parent-conversation",
                                            "branch_id": "parent-branch",
                                            "workspace": "workspace",
                                            "locale": locale_config.as_ref().map(|_| language),
                                        }
                                    })
                                );
                            }
                        }),
                    ),
                )
                .await;
        }
    }

    #[tokio::test]
    async fn plugin_owned_tool_replaces_a_legacy_builtin_with_the_same_name() {
        let base = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "legacy_tool",
                "Legacy plugin tool",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("legacy")) }),
            ))
            .run();
        let plugin_tools = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "legacy_tool",
                "Package plugin tool",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("package")) }),
            ))
            .run();
        let plugin_connection = McpConnectionHandle {
            server_id: "plugin:goal:goal".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: plugin_tools,
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        };

        let composed = compose_tool_server(base, &[plugin_connection]).await;
        let definitions = composed
            .get_tool_defs(None)
            .await
            .expect("composed definitions");
        assert_eq!(
            definitions
                .iter()
                .filter(|definition| definition.name == "legacy_tool")
                .count(),
            1,
            "the package owns the name without a disambiguated legacy copy"
        );
        let result = composed
            .execute("legacy_tool", "{}", &mut ToolContext::new())
            .await;
        assert!(result.is_success());
        assert_eq!(result.output().render(), "package");
    }

    #[tokio::test]
    async fn dynamic_leases_control_composition_and_existing_proxies() {
        let config = Arc::new(Mutex::new(crate::config::Config::default()));
        let mounts = crate::plugin_mcp_lifecycle::PluginMcpMounts::default();
        let gate = mounts.gate("plugin:lease:separate-server");
        let source = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "leased_tool",
                "Lease probe",
                serde_json::json!({"type":"object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("called")) }),
            ))
            .run();
        let connection = McpConnectionHandle {
            server_id: "plugin:lease:separate-server".into(),
            plugin_owned: true,
            tool_mode: Some(crate::config::McpToolMode::Direct),
            tool_source: McpToolSource {
                mount_gate: gate.clone(),
                locale_config: Some(config.clone()),
                tool_server: source,
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        };
        let connections = vec![connection];
        let base = ToolServer::new().run();
        let direct = compose_tool_server(base.clone(), &connections).await;
        assert!(direct
            .execute("leased_tool", "{}", &mut ToolContext::new())
            .await
            .is_success());
        gate.unmount();
        assert!(!direct
            .execute("leased_tool", "null", &mut ToolContext::new())
            .await
            .is_success());
        let inactive = compose_tool_server(base.clone(), &connections).await;
        assert!(!inactive
            .get_tool_defs(None)
            .await
            .unwrap()
            .iter()
            .any(|definition| definition.name == "leased_tool"));
        gate.mount(crate::config::McpToolMode::Relay, 60).unwrap();
        let relay = compose_tool_server(base.clone(), &connections).await;
        assert!(!relay
            .get_tool_defs(None)
            .await
            .unwrap()
            .iter()
            .any(|definition| definition.name == "leased_tool"));
        assert!(relay
            .execute(
                "load_tool",
                r#"{"server_id":"plugin:lease:separate-server"}"#,
                &mut ToolContext::new()
            )
            .await
            .is_success());
        assert!(relay
            .execute("leased_tool", "{}", &mut ToolContext::new())
            .await
            .is_success());
        config
            .lock()
            .await
            .agent_plugins_mcp_tool_modes
            .insert("lease".into(), crate::config::McpToolMode::Direct);
        let overridden = compose_tool_server(base, &connections).await;
        assert!(overridden
            .get_tool_defs(None)
            .await
            .unwrap()
            .iter()
            .any(|definition| definition.name == "leased_tool"));
        config
            .lock()
            .await
            .agent_plugins_enabled
            .insert("lease".into(), false);
        assert!(!overridden
            .execute("leased_tool", "{}", &mut ToolContext::new())
            .await
            .is_success());
        let registry = Mutex::new(connections);
        assert_eq!(
            super::server_for_plugin_tool(&registry, "lease", "leased_tool")
                .await
                .unwrap(),
            "plugin:lease:separate-server"
        );
        assert!(
            super::server_for_plugin_tool(&registry, "foreign", "leased_tool")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn app_only_mcp_ui_tools_are_hidden_from_model_catalog() {
        let base = ToolServer::new().run();
        let mcp_tools = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "render_widget",
                "Render widget",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("rendered")) }),
            ))
            .run();
        let ui_tools = Arc::new(Mutex::new(HashMap::from([(
            "render_widget".to_string(),
            super::McpUiToolEntry {
                descriptor: super::McpUiToolDescriptor {
                    server_id: "ui-server".to_string(),
                    tool_name: "render_widget".to_string(),
                    resource_uri: "ui://widget/render.html".to_string(),
                    visibility: vec!["app".to_string()],
                    meta: None,
                },
                peer: Arc::new(Mutex::new(None)),
            },
        )])));
        let connection = McpConnectionHandle {
            server_id: "ui-server".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: mcp_tools,
                disabled_tools: HashSet::new(),
            },
            ui_tools,
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        };

        let composed = compose_tool_server(base, &[connection]).await;
        let names = composed
            .get_tool_defs(None)
            .await
            .expect("tool definitions")
            .into_iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>();
        assert_eq!(names, vec![TOOL_LOAD_NAME]);
    }

    #[tokio::test]
    async fn model_only_mcp_ui_tools_are_not_app_callable() {
        fn handle(tool_name: &str, visibility: &[&str]) -> McpConnectionHandle {
            let ui_tools = Arc::new(Mutex::new(HashMap::from([(
                tool_name.to_string(),
                super::McpUiToolEntry {
                    descriptor: super::McpUiToolDescriptor {
                        server_id: "ui-server".to_string(),
                        tool_name: tool_name.to_string(),
                        resource_uri: "ui://widget/render.html".to_string(),
                        visibility: visibility.iter().map(|value| value.to_string()).collect(),
                        meta: None,
                    },
                    peer: Arc::new(Mutex::new(None)),
                },
            )])));
            McpConnectionHandle {
                server_id: "ui-server".into(),
                plugin_owned: false,
                tool_mode: None,
                tool_source: McpToolSource {
                    mount_gate: Default::default(),
                    locale_config: None,
                    tool_server: ToolServer::new().run(),
                    disabled_tools: HashSet::new(),
                },
                ui_tools,
                peer: Arc::new(Mutex::new(None)),
                shutdown_tx: None,
                process_cleanup: StdioCleanup::default(),
                task: tokio::spawn(async {}),
            }
        }

        let model_only = handle("model_only_tool", &["model"]);
        assert_eq!(
            super::call_ui_tool(
                &[model_only],
                "ui-server",
                "model_only_tool",
                serde_json::json!({})
            )
            .await
            .expect_err("a model-only app tool must not be app-callable"),
            "tool is not app-callable"
        );

        // An app-visible tool clears the visibility boundary and only then
        // reaches the connection check, so the fixture cannot mask a regression
        // in the guard above.
        let app_visible = handle("app_tool", &["app"]);
        assert_eq!(
            super::call_ui_tool(
                &[app_visible],
                "ui-server",
                "app_tool",
                serde_json::json!({})
            )
            .await
            .expect_err("an app tool without a live connection cannot be called"),
            "MCP server is not connected"
        );
    }

    #[tokio::test]
    async fn role_allowlist_is_exhaustive_for_ordinary_mcp_servers() {
        async fn connection(
            server_id: &str,
            plugin_owned: bool,
            tool: &str,
        ) -> McpConnectionHandle {
            let tools = ToolServer::new()
                .dynamic_tool(DynamicTool::new(
                    tool,
                    "Fixture tool",
                    serde_json::json!({"type": "object"}),
                    |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("fixture")) }),
                ))
                .run();
            McpConnectionHandle {
                server_id: server_id.into(),
                plugin_owned,
                tool_mode: None,
                tool_source: McpToolSource {
                    mount_gate: Default::default(),
                    locale_config: None,
                    tool_server: tools,
                    disabled_tools: HashSet::new(),
                },
                ui_tools: Arc::new(Mutex::new(HashMap::new())),
                peer: Arc::new(Mutex::new(None)),
                shutdown_tx: None,
                process_cleanup: StdioCleanup::default(),
                task: tokio::spawn(async {}),
            }
        }

        async fn composed_names(allowed: Option<&[String]>) -> Vec<String> {
            let base = ToolServer::new()
                .dynamic_tool(DynamicTool::new(
                    "built_in",
                    "Built in",
                    serde_json::json!({"type": "object"}),
                    |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("base")) }),
                ))
                .run();
            let connections = vec![
                connection("user-server", false, "user_tool").await,
                // A product host marks a reserved built-in capability without
                // namespacing its id.
                connection("cua-driver", true, "cua_tool").await,
                connection("plugin:example:tools", false, "plugin_tool").await,
            ];
            compose_tool_server_for_role(base, &connections, allowed)
                .await
                .get_tool_defs(None)
                .await
                .expect("composed definitions")
                .iter()
                .map(|definition| definition.name.clone())
                .collect()
        }

        // No active role keeps plugin-owned tools mounted and ordinary MCP tools deferred.
        assert_eq!(
            composed_names(None).await,
            vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
        );
        // An empty association list means the role has no MCP servers of its
        // own; built-ins and plugin-owned capabilities stay.
        assert_eq!(
            composed_names(Some(&[])).await,
            vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
        );
        assert_eq!(
            composed_names(Some(&["user-server".to_string()])).await,
            vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
        );
        assert_eq!(
            composed_names(Some(&["unrelated-server".to_string()])).await,
            vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
        );
    }

    #[tokio::test]
    async fn composed_tool_server_strips_execution_timeout_before_dispatch() {
        let observed = Arc::new(Mutex::new(None));
        let tool_observed = observed.clone();
        let base = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "bounded_tool",
                "Bounded",
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": { "value": { "type": "string" } }
                }),
                move |_context, arguments| {
                    let observed = tool_observed.clone();
                    Box::pin(async move {
                        *observed.lock().await = Some(arguments);
                        Ok(ToolOutput::text("done"))
                    })
                },
            ))
            .run();

        let composed = compose_tool_server(base, &[]).await;
        let definitions = composed.get_tool_defs(None).await.expect("definitions");
        assert!(definitions[0]
            .parameters
            .get("properties")
            .and_then(|value| value.get(EXECUTION_TIMEOUT_PARAMETER))
            .is_some());

        let result = composed
            .execute(
                "bounded_tool",
                r#"{"value":"kept","execution_timeout_secs":1}"#,
                &mut ToolContext::new(),
            )
            .await;
        assert!(result.is_success());
        assert_eq!(
            observed.lock().await.as_ref(),
            Some(&serde_json::json!({ "value": "kept" }))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn composed_tool_server_stops_a_tool_at_its_selected_timeout() {
        let base = ToolServer::new()
            .dynamic_tool(DynamicTool::new(
                "slow_tool",
                "Slow",
                serde_json::json!({"type": "object", "properties": {}}),
                |_context, _arguments| {
                    Box::pin(async {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Ok(ToolOutput::text("too late"))
                    })
                },
            ))
            .run();
        let composed = compose_tool_server(base, &[]).await;

        let result = composed
            .execute(
                "slow_tool",
                r#"{"execution_timeout_secs":1}"#,
                &mut ToolContext::new(),
            )
            .await;

        assert!(result.is_error());
        assert!(result
            .error()
            .is_some_and(|error| error.to_string().contains("timed out after 1 seconds")));
    }

    #[tokio::test]
    async fn interrupt_and_terminal_tools_keep_their_own_waiting_contracts() {
        let mut server = ToolServer::new();
        for name in [
            "ask_user",
            "render_mermaid",
            "exec_command",
            "write_stdin",
            "terminal_read",
        ] {
            server = server.dynamic_tool(DynamicTool::new(
                name,
                name,
                serde_json::json!({"type": "object", "properties": {}}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("done")) }),
            ));
        }
        let composed = compose_tool_server(server.run(), &[]).await;

        for definition in composed.get_tool_defs(None).await.expect("definitions") {
            assert!(definition
                .parameters
                .get("properties")
                .and_then(|value| value.get(EXECUTION_TIMEOUT_PARAMETER))
                .is_none());
        }
    }

    #[tokio::test]
    async fn all_built_in_tools_convert_through_rig_provider_schema_families() {
        let server = build_base_tool_server(
            Arc::new(Mutex::new(Config::default())),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            SharedRuntimeHandle::default(),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashSet::new())),
            None,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            true,
            Arc::new(Mutex::new(HashMap::new())),
            None,
        );
        let definitions = server
            .get_tool_defs(None)
            .await
            .expect("built-in tool definitions should be available");

        let mut names = HashSet::new();
        for definition in &definitions {
            assert!(
                names.insert(definition.name.as_str()),
                "duplicate built-in tool"
            );
            assert_portable_schema(&definition.parameters, &definition.name);
        }
        assert!(names.contains("search_conversation_messages"));
        for name in [
            "read_file",
            "write_file",
            "edit_file",
            "ls",
            "glob",
            "grep",
            "terminal_exec",
            "terminal_start",
            "terminal_read",
            "terminal_write",
            "terminal_kill",
            "terminal_list",
        ] {
            assert!(!names.contains(name), "legacy tool remains exposed: {name}");
        }
        for name in ["exec_command", "write_stdin", "apply_patch", "view_image"] {
            assert!(names.contains(name), "new tool is not exposed: {name}");
        }
        assert!(
            !names.contains("chat_group_start"),
            "Chat Groups tools must come from the plugin MCP server"
        );
        assert!(
            !names.contains("chat_group_create"),
            "Chat Groups tools must not be registered by Runtime"
        );

        let gemini = rig::providers::gemini::completion::gemini_api_types::Tool::try_from(
            definitions.clone(),
        )
        .expect("all built-in tools should convert through Rig's Gemini adapter");
        let gemini = serde_json::to_value(gemini).expect("Gemini tools should serialize");
        assert_no_empty_provider_types(&gemini, "gemini.tools[0]");

        for definition in definitions {
            serde_json::to_value(rig::providers::openai::completion::ToolDefinition::from(
                definition.clone(),
            ))
            .expect("OpenAI-compatible tool should serialize");
            serde_json::to_value(
                rig::providers::openai::responses_api::ResponsesToolDefinition::from(
                    definition.clone(),
                ),
            )
            .expect("OpenAI Responses tool should serialize");
            serde_json::to_value(rig::providers::cohere::completion::Tool::from(
                definition.clone(),
            ))
            .expect("Cohere tool should serialize");
            serde_json::to_value(rig::providers::ollama::ToolDefinition::from(definition))
                .expect("Ollama tool should serialize");
        }
    }
}
