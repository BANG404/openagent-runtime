//! Public MCP contracts, connection handles, and composed domain owners.

use crate::config::{Config, McpServerConfig, McpToolMode, McpTransport};
use crate::conversation_memory::ConversationMemory;
use crate::file_tools::{CreateTextFileTool, EditTextFileTool};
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
    AskUserTool, ManageChatHooksTool, RenderMermaidTool, ScheduleChatHookTool,
    SearchAgentMemoryTool, SearchConversationMessagesTool, UpdateAgentMemoryTool, ViewImageTool,
    WorkspaceArc,
};
use ::http::{HeaderName, HeaderValue};
use base64::Engine;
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

#[derive(Clone, Debug)]
struct McpUiToolEntry {
    descriptor: McpUiToolDescriptor,
    peer: Arc<Mutex<Option<Peer<RoleClient>>>>,
}

/// The confinement the kernel will apply to this entry's process.
struct StdioConfinement<'a> {
    identity: &'a PluginProcessIdentity,
    policy: ManagedPluginProcess,
    sandbox: SharedProcessSandbox,
}

// rmcp drops connecting transports by spawning unjoined process cleanup. Keep
// our own completion signal so shutdown also reaps a cancelled handshake.
#[derive(Clone)]
struct StdioCleanup(tokio::sync::watch::Sender<Option<Result<(), String>>>);

struct ReapedStdioTransport {
    inner: Option<TokioChildProcess>,
    cleanup: StdioCleanup,
}

#[derive(Clone)]
pub struct McpConnectionHandle {
    connection_id: String,
    server_id: String,
    plugin_owned: bool,
    tool_mode: Option<McpToolMode>,
    tool_source: McpToolSource,
    ui_tools: Arc<Mutex<HashMap<String, McpUiToolEntry>>>,
    peer: Arc<Mutex<Option<Peer<RoleClient>>>>,
    lease: ConnectionLease,
    specification: Option<ConnectionSpecification>,
    registry_context: Option<ConnectionRegistryContext>,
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
        if !self.lease.available() || !self.tool_source.mount_gate.active() {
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

    pub(crate) fn with_runtime_registry(mut self, state: &crate::state::AppState) -> Self {
        self.registry_context = Some(ConnectionRegistryContext {
            refresh: state.mcp_refresh_lock.clone(),
            retired: state.retired_mcp_connections.clone(),
        });
        self.with_application_config(state.config.clone())
            .with_mount_registry(&state.plugin_mcp_mounts)
    }

    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub(crate) fn revoke(&self) {
        self.lease.revoke();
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

    pub async fn shutdown(self) -> Result<(), String> {
        let started = std::time::Instant::now();
        tracing::info!(
            server_id = %self.server_id, connection_id = %self.connection_id,
            "MCP connection shutdown requested"
        );
        let result = self.lease.shutdown().await;
        tracing::info!(
            server_id = %self.server_id, connection_id = %self.connection_id,
            elapsed_ms = started.elapsed().as_millis() as u64,
            cleanup_succeeded = result.is_ok(),
            "MCP connection shutdown completed"
        );
        result
    }
}

#[derive(Clone)]
enum ToolProxyContext {
    BuiltIn,
    Mcp {
        lease: ConnectionLease,
        connection_id: String,
        locale_config: Option<Arc<Mutex<Config>>>,
        mount_gate: crate::plugin_mcp_lifecycle::MountGate,
        server_id: String,
    },
}

#[derive(Clone)]
struct DeferredTool {
    lease: ConnectionLease,
    connection_id: String,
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
    mounted: Arc<Mutex<HashSet<String>>>,
}

pub(crate) fn tool_context(server: &ToolServerHandle) -> rig::tool::ToolContext {
    let mut context = rig::tool::ToolContext::new();
    context.insert(server.clone());
    context
}

#[derive(Clone)]
struct DeferredMountRequest {
    server_id: String,
    score: Option<f32>,
    /// Empty means every currently eligible tool from the server. This keeps
    /// metadata written by older runtimes forward-compatible.
    tools: Vec<String>,
}

#[cfg(test)]
#[path = "mcp_approval_tests.rs"]
mod approval_tests;

mod apps;
use apps::*;
pub use apps::{app_state_key, call_ui_tool, read_ui_resource_for_server, ui_invocation_for_tool};
mod probe;
#[cfg(test)]
use probe::*;
pub use probe::{probe_mcp_server, probe_mcp_server_outcome};
mod builtins;
pub use builtins::build_base_tool_server;
mod http;
use http::*;
mod stdio;
use stdio::*;
mod operations;
pub use operations::{
    call_tool_for_server, get_prompt_for_server, list_prompts_for_server,
    list_resource_templates_for_server, list_resources_for_server, read_resource_for_server,
    server_for_plugin_tool,
};
mod connections;
mod lifecycle;
pub(crate) use lifecycle::RetiredConnection;
use lifecycle::*;
mod reconcile;
pub use connections::{connect_mcp_servers, connect_mcp_servers_for_runtime};
pub(crate) use reconcile::{
    connection_snapshot, reconcile_connections, revoke_retired_connections,
};
use reconcile::{ConnectionRegistryContext, ConnectionSpecification};
mod proxy;
use proxy::*;
mod arguments;
pub(crate) use arguments::validate_tool_arguments;
mod deferred;
pub use deferred::load_tool_metadata_from_result;
use deferred::*;
mod composition;
pub use composition::{
    compose_tool_server, compose_tool_server_for_role, compose_tool_server_for_role_with_embedding,
    compose_tool_server_for_role_with_embedding_and_mounts,
};

#[cfg(test)]
mod tests;
