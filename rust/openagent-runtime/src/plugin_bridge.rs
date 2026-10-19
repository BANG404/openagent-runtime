//! The generic host bridge exposed to standard Agent Plugin processes.
//!
//! Product plugins are separate processes and own their state machines.  They
//! still need a small, typed way to ask the Runtime to execute ordinary agent
//! turns, create child conversations, and publish events. This module is that
//! boundary. It deliberately exposes capability-shaped operations rather than
//! domain APIs; every package decides how to compose them.

use crate::checkpoint::{BranchMeta, CheckpointData, ConvPatch, SerializableContent};
use crate::commands::OpenAgentFacade;
use crate::state::OpenAgentRuntime;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use openagent_protocol::AgentInputRequest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::OnceCell;

const BRIDGE_ENV_URL: &str = "OPENAGENT_PLUGIN_HOST_URL";
const BRIDGE_ENV_TOKEN: &str = "OPENAGENT_PLUGIN_HOST_TOKEN";
const BRIDGE_ENV_ID: &str = "OPENAGENT_PLUGIN_ID";
const MAX_PLUGIN_ID_BYTES: usize = 128;
const MAX_EVENT_NAME_BYTES: usize = 128;
const MAX_EVENT_PAYLOAD_BYTES: usize = 512 * 1024;
const MAX_WAKE_RETRIES: u32 = 80;
const IDENTITY_MISMATCH_ERROR: &str = "plugin host bridge identity mismatch";

#[derive(Clone, Debug)]
pub struct PluginBridgeConfig {
    pub url: String,
    tokens: Arc<StdMutex<BTreeMap<String, String>>>,
}

impl PluginBridgeConfig {
    fn register_plugin(&self, plugin_id: &str) -> String {
        let mut tokens = self
            .tokens
            .lock()
            .expect("plugin bridge token lock poisoned");
        tokens
            .entry(plugin_id.to_string())
            .or_insert_with(|| {
                format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                )
            })
            .clone()
    }

    pub fn environment(&self, plugin_id: &str) -> Vec<(String, String)> {
        let token = self.register_plugin(plugin_id);
        vec![
            (BRIDGE_ENV_URL.to_string(), self.url.clone()),
            (BRIDGE_ENV_TOKEN.to_string(), token),
            (BRIDGE_ENV_ID.to_string(), plugin_id.to_string()),
        ]
    }
}

/// Lazily started because some embedders never install a plugin and should not
/// open a listener merely by constructing the Runtime.
pub struct PluginBridge {
    endpoint: OnceCell<PluginBridgeConfig>,
    start_lock: StdMutex<()>,
    pub(crate) embedding_slots: Arc<tokio::sync::Semaphore>,
}

impl Default for PluginBridge {
    fn default() -> Self {
        Self {
            endpoint: OnceCell::new(),
            start_lock: StdMutex::new(()),
            embedding_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl PluginBridge {
    pub fn ensure_started(
        &self,
        runtime: Option<Arc<OpenAgentRuntime>>,
    ) -> Option<PluginBridgeConfig> {
        if let Some(config) = self.endpoint.get() {
            return Some(config.clone());
        }
        let _guard = self.start_lock.lock().ok()?;
        if let Some(config) = self.endpoint.get() {
            return Some(config.clone());
        }
        let runtime = runtime?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
        listener.set_nonblocking(true).ok()?;
        let listener = tokio::net::TcpListener::from_std(listener).ok()?;
        let address = listener.local_addr().ok()?;
        let tokens = Arc::new(StdMutex::new(BTreeMap::new()));
        let state = BridgeState {
            runtime,
            tokens: tokens.clone(),
        };
        let _task = tokio::spawn(async move {
            let router = Router::new()
                .route("/v1/execute", post(execute))
                .with_state(state);
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "plugin host bridge stopped");
            }
        });
        let config = PluginBridgeConfig {
            url: format!("http://{address}/v1/execute"),
            tokens,
        };
        let _ = self.endpoint.set(config.clone());
        self.endpoint.get().cloned().or(Some(config))
    }

    pub fn register_plugin(&self, plugin_id: &str) {
        if let Some(config) = self.endpoint.get() {
            config.register_plugin(plugin_id);
        }
    }

    pub fn env_url() -> &'static str {
        BRIDGE_ENV_URL
    }

    pub fn env_token() -> &'static str {
        BRIDGE_ENV_TOKEN
    }
}

#[derive(Clone)]
struct BridgeState {
    runtime: Arc<OpenAgentRuntime>,
    tokens: Arc<StdMutex<BTreeMap<String, String>>>,
}

#[derive(Debug, Deserialize)]
struct PluginRequest {
    operation: String,
    #[serde(default)]
    args: Value,
}

#[derive(Debug, Serialize)]
struct PluginResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn authenticated_plugin(
    headers: &HeaderMap,
    tokens: &Arc<StdMutex<BTreeMap<String, String>>>,
) -> Option<String> {
    let bearer = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))?;
    tokens
        .lock()
        .ok()?
        .iter()
        .find(|(_, token)| token.as_str() == bearer)
        .map(|(plugin_id, _)| plugin_id.clone())
}

/// Bind the identity recovered from the bearer token to the request. Plugin
/// callers may omit `plugin_id` because the token already identifies them;
/// when they include it, it must agree with that authenticated identity.
fn bind_plugin_identity(authenticated: &str, args: Value) -> Result<Value, String> {
    let mut object = args
        .as_object()
        .cloned()
        .ok_or_else(|| "plugin host arguments must be a JSON object".to_string())?;
    if object.contains_key("plugin_id")
        && plugin_id(&Value::Object(object.clone())).ok().as_deref() != Some(authenticated)
    {
        return Err(IDENTITY_MISMATCH_ERROR.to_string());
    }
    object.insert(
        "plugin_id".to_string(),
        Value::String(authenticated.to_string()),
    );
    Ok(Value::Object(object))
}

fn response(result: Result<Value, String>) -> (StatusCode, Json<PluginResponse>) {
    match result {
        Ok(result) => (
            StatusCode::OK,
            Json(PluginResponse {
                ok: true,
                result: Some(result),
                error: None,
            }),
        ),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(PluginResponse {
                ok: false,
                result: None,
                error: Some(error),
            }),
        ),
    }
}

async fn execute(
    AxumState(state): AxumState<BridgeState>,
    headers: HeaderMap,
    Json(request): Json<PluginRequest>,
) -> impl IntoResponse {
    let Some(authenticated) = authenticated_plugin(&headers, &state.tokens) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(PluginResponse {
                ok: false,
                result: None,
                error: Some("plugin host bridge authorization failed".to_string()),
            }),
        );
    };
    let args = match bind_plugin_identity(&authenticated, request.args) {
        Ok(args) => args,
        Err(error) if error == IDENTITY_MISMATCH_ERROR => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(PluginResponse {
                    ok: false,
                    result: None,
                    error: Some(error),
                }),
            );
        }
        Err(error) => return response(Err(error)),
    };
    response(dispatch(&state.runtime, &authenticated, request.operation, args).await)
}

fn arg<T: serde::de::DeserializeOwned>(args: &Value, name: &str) -> Result<T, String> {
    serde_json::from_value(args.get(name).cloned().unwrap_or(Value::Null))
        .map_err(|error| format!("plugin host argument '{name}' is invalid: {error}"))
}

fn plugin_id(args: &Value) -> Result<String, String> {
    let id: String = arg(args, "plugin_id")?;
    let id = id.trim().to_string();
    if id.is_empty() || id.len() > MAX_PLUGIN_ID_BYTES {
        return Err("plugin host requires plugin_id".to_string());
    }
    Ok(id)
}

fn allowed(plugin: &str, operation: &str) -> bool {
    // Every enabled package receives the same capability-shaped host surface.
    // The package identity is authenticated by its launch token; operation
    // admission must therefore depend on the stable host API, not on a list of
    // product IDs that would make new plugins second-class citizens.
    !plugin.trim().is_empty()
        && matches!(
            operation,
            "conversation.create"
                | "conversation.state"
                | "conversation.children"
                | "conversation.update"
                | "conversation.cancel"
                | "conversation.delete"
                | "branch.create"
                | "branch.list"
                | "branch.head.set"
                | "branch.active.set"
                | "conversation.flow.set"
                | "conversation.ui.set"
                | "conversation.ui.capabilities"
                | "agent.submit"
                | "agent.wake"
                | "roles.list"
                | "event.emit"
                | "locale.get"
                | "mcp.mount"
                | "mcp.unmount"
                | "mcp.status"
                | "runtime.permissions"
                | "runtime.plugin_contract"
                | "embedding.status"
                | "embedding.embed"
        )
}

#[derive(Debug, Deserialize)]
struct CreatePluginConversation {
    title: String,
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    parent_conv_id: Option<String>,
    #[serde(default)]
    role_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PluginConversationPatch {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    title_source: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    updated_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct CreatePluginBranch {
    #[serde(default)]
    id: Option<String>,
    conv_id: String,
    #[serde(default)]
    parent_branch_id: Option<String>,
    #[serde(default)]
    forked_from_checkpoint_id: Option<String>,
    #[serde(default)]
    forked_from_message_id: Option<String>,
}

fn required_string(args: &Value, name: &str) -> Result<String, String> {
    let value: String = arg(args, name)?;
    let value = value.trim().to_string();
    if value.is_empty() || value.len() > 512 {
        return Err(format!(
            "plugin host argument '{name}' must be a non-empty string"
        ));
    }
    Ok(value)
}

async fn create_conversation(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
) -> Result<Value, String> {
    let request: CreatePluginConversation = serde_json::from_value(args.clone())
        .map_err(|error| format!("conversation.create arguments are invalid: {error}"))?;
    let id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let workspace = if request.workspace.trim().is_empty() {
        runtime
            .state()
            .current_workspace
            .lock()
            .await
            .clone()
            .unwrap_or_default()
    } else {
        request.workspace
    };
    let now = unix_secs();
    let memory = runtime.state().conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| "conversation storage is unavailable".to_string())?;
    if let Some(parent_id) = request.parent_conv_id.as_ref() {
        let parent = memory
            .get_conversation(parent_id.clone())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "conversation.create parent conversation was not found".to_string())?;
        if parent.workspace != workspace {
            return Err(
                "conversation.create parent is outside the requested workspace".to_string(),
            );
        }
    }
    if let Some(role_id) = request.role_id.as_ref() {
        let role = memory
            .get_agent_role(role_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "conversation.create saved role was not found".to_string())?;
        if role.scope != "global" && role.scope != workspace {
            return Err("conversation.create role is outside the requested workspace".to_string());
        }
    }
    memory
        .create_conversation(crate::checkpoint::ConversationMeta {
            id: id.clone(),
            title: request.title,
            workspace,
            created_at: now,
            updated_at: now,
            pinned: false,
            is_last_active: false,
            parent_conv_id: request.parent_conv_id,
            compacted_from_conv_id: None,
            flow_kind: None,
            // Package-owned orchestration is represented by the package's
            // checkpoint projection. A generic child conversation must not be
            // marked as a Runtime flow or inherit a host-owned status.
            flow_status: None,
            role_id: request.role_id,
        })
        .await
        .map_err(|error| error.to_string())?;
    memory
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: id.clone(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(json!({ "conv_id": id, "branch_id": branch_id }))
}

async fn conversation_children(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
) -> Result<Value, String> {
    let parent_conv_id = required_string(args, "parent_conv_id")?;
    let workspace: Option<String> = args
        .get("workspace")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("conversation.children workspace is invalid: {error}"))?;
    let children = OpenAgentFacade::new(runtime.clone())
        .child_conversations(parent_conv_id, workspace)
        .await?;
    serde_json::to_value(children).map_err(|error| error.to_string())
}

async fn conversation_update(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
) -> Result<Value, String> {
    let conv_id = required_string(args, "conv_id")?;
    let patch: PluginConversationPatch = serde_json::from_value(args.clone())
        .map_err(|error| format!("conversation.update arguments are invalid: {error}"))?;
    OpenAgentFacade::new(runtime.clone())
        .update_conversation(
            conv_id.clone(),
            ConvPatch {
                title: patch.title,
                title_source: patch.title_source,
                pinned: patch.pinned,
                updated_at: patch.updated_at,
            },
        )
        .await?;
    Ok(json!({ "conv_id": conv_id }))
}

async fn branch_create(runtime: &Arc<OpenAgentRuntime>, args: &Value) -> Result<Value, String> {
    let request: CreatePluginBranch = serde_json::from_value(args.clone())
        .map_err(|error| format!("branch.create arguments are invalid: {error}"))?;
    let branch_id = request
        .id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    OpenAgentFacade::new(runtime.clone())
        .create_branch(
            branch_id.clone(),
            request.conv_id.clone(),
            request.parent_branch_id,
            request.forked_from_checkpoint_id,
            request.forked_from_message_id,
        )
        .await?;
    let branch = OpenAgentFacade::new(runtime.clone())
        .branches(request.conv_id)
        .await?
        .into_iter()
        .find(|branch| branch.id == branch_id)
        .ok_or_else(|| "branch.create did not return the new branch".to_string())?;
    serde_json::to_value(branch).map_err(|error| error.to_string())
}

async fn branch_list(runtime: &Arc<OpenAgentRuntime>, args: &Value) -> Result<Value, String> {
    let conv_id = required_string(args, "conv_id")?;
    let branches = OpenAgentFacade::new(runtime.clone())
        .branches(conv_id)
        .await?;
    serde_json::to_value(branches).map_err(|error| error.to_string())
}

async fn branch_set_head(runtime: &Arc<OpenAgentRuntime>, args: &Value) -> Result<Value, String> {
    let branch_id = required_string(args, "branch_id")?;
    let checkpoint_id = required_string(args, "checkpoint_id")?;
    OpenAgentFacade::new(runtime.clone())
        .set_branch_head(branch_id.clone(), checkpoint_id.clone())
        .await?;
    Ok(json!({ "branch_id": branch_id, "checkpoint_id": checkpoint_id }))
}

async fn branch_set_active(runtime: &Arc<OpenAgentRuntime>, args: &Value) -> Result<Value, String> {
    let conv_id = required_string(args, "conv_id")?;
    let branch_id = args
        .get("branch_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let checkpoint_id = if let Some(branch_id) = branch_id.as_deref() {
        let branch = OpenAgentFacade::new(runtime.clone())
            .branches(conv_id.clone())
            .await?
            .into_iter()
            .find(|branch| branch.id == branch_id)
            .ok_or_else(|| "conversation branch was not found".to_string())?;
        branch
            .head_checkpoint_id
            .ok_or_else(|| "cannot activate a branch without a checkpoint head".to_string())?
    } else {
        required_string(args, "checkpoint_id")?
    };
    OpenAgentFacade::new(runtime.clone())
        .set_active_branch_tip(conv_id.clone(), checkpoint_id.clone())
        .await?;
    Ok(json!({
        "conv_id": conv_id,
        "branch_id": branch_id,
        "checkpoint_id": checkpoint_id
    }))
}

async fn conversation_flow_set(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
    plugin: &str,
) -> Result<Value, String> {
    let conv_id = required_string(args, "conv_id")?;
    let branch_id = required_string(args, "branch_id")?;
    let flow: crate::plugin_flow::FlowState = serde_json::from_value(
        args.get("flow")
            .cloned()
            .ok_or_else(|| "conversation.flow.set requires flow".to_string())?,
    )
    .map_err(|error| format!("conversation.flow.set flow is invalid: {error}"))?;
    let flow = validate_plugin_flow_projection(plugin, flow)?;

    // A projection emitted by a tool belongs to the turn that is currently
    // building its checkpoint. Merge it into that in-memory snapshot so the
    // final checkpoint carries the latest package state atomically with its
    // messages. The active branch map prevents a sibling branch from writing
    // through the conversation-keyed live cache.
    if runtime
        .state()
        .conversation_run_locks
        .is_active(&conv_id)
        .await
    {
        let active_branch = runtime
            .state()
            .active_run_branches
            .lock()
            .await
            .get(&conv_id)
            .cloned()
            .flatten();
        if active_branch.as_deref() != Some(branch_id.as_str()) {
            return Err("conversation.flow.set branch is not the active run branch".to_string());
        }
        let mut snapshots = runtime.state().conversation_snapshots.lock().await;
        let snapshot = snapshots
            .entry(conv_id.clone())
            .or_insert_with(|| CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: None,
                flow: None,
            });
        snapshot.flow = Some(flow);
        return Ok(json!({
            "conv_id": conv_id,
            "branch_id": branch_id,
            "checkpoint_id": Value::Null,
            "persisted_in_active_run": true,
        }));
    }

    let memory_guard = runtime.state().conversation_memory.lock().await;
    let Some(memory) = memory_guard.as_ref() else {
        return Err("conversation storage is unavailable".to_string());
    };
    let branch = memory
        .get_branches(conv_id.clone())
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|branch| branch.id == branch_id)
        .ok_or_else(|| "conversation branch was not found".to_string())?;
    let active_tip = memory
        .get_active_branch_tip(conv_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    let mut data = if let Some(head) = branch.head_checkpoint_id.clone() {
        memory
            .get_checkpoint(head)
            .await
            .map_err(|error| error.to_string())?
            .map(|(_, data)| data)
            .ok_or_else(|| "conversation branch head was not found".to_string())?
    } else {
        CheckpointData {
            messages: Vec::new(),
            file_change_ids: Vec::new(),
            phase: None,
            flow: None,
        }
    };
    data.flow = Some(flow);
    // A branch with no head cannot be identified by the active checkpoint
    // alone: a newly-created package branch and the conversation's root branch
    // both start empty. Only the root branch is selected while the
    // conversation has no active tip; a package child must keep its first flow
    // projection in the background branch until the package explicitly
    // activates it.
    let selected_branch = match active_tip.as_deref() {
        Some(active) => branch.head_checkpoint_id.as_deref() == Some(active),
        None => branch.parent_branch_id.is_none() && branch.forked_from_checkpoint_id.is_none(),
    };
    if let Some(head) = branch.head_checkpoint_id.clone() {
        let changed = memory
            .update_checkpoint_data(head.clone(), &data)
            .await
            .map_err(|error| error.to_string())?;
        if !changed {
            return Err("conversation branch head disappeared while saving projection".to_string());
        }
        drop(memory_guard);
        if selected_branch {
            runtime
                .state()
                .conversation_snapshots
                .lock()
                .await
                .insert(conv_id.clone(), data);
        }
        return Ok(json!({
            "conv_id": conv_id,
            "branch_id": branch_id,
            "checkpoint_id": head,
            "persisted_in_active_run": false,
        }));
    }
    let checkpoint_id = uuid::Uuid::new_v4().to_string();
    let parent_checkpoint_id = branch.forked_from_checkpoint_id.clone();
    let metadata = serde_json::to_string(&json!({
        "plugin_projection": true,
        "plugin_id": plugin,
        "step": data
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count(),
        "tools_used": [],
    }))
    .map_err(|error| error.to_string())?;
    memory
        .create_checkpoint(
            conv_id.clone(),
            checkpoint_id.clone(),
            parent_checkpoint_id,
            metadata,
            &data,
        )
        .await
        .map_err(|error| error.to_string())?;
    memory
        .set_branch_head(branch_id.clone(), checkpoint_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    if selected_branch {
        memory
            .set_active_branch_tip(conv_id.clone(), checkpoint_id.clone())
            .await
            .map_err(|error| error.to_string())?;
    }
    drop(memory_guard);
    if selected_branch {
        runtime
            .state()
            .conversation_snapshots
            .lock()
            .await
            .insert(conv_id.clone(), data);
    }
    Ok(json!({
        "conv_id": conv_id,
        "branch_id": branch_id,
        "checkpoint_id": checkpoint_id,
        "persisted_in_active_run": false,
    }))
}

pub(crate) async fn conversation_ui_set(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
    plugin: &str,
) -> Result<Value, String> {
    let conv_id = required_string(args, "conv_id")?;
    let branch_id = required_string(args, "branch_id")?;
    let local_id = required_string(args, "id")?;
    if !crate::agent_plugins::is_plugin_name(&local_id) {
        return Err("Conversation UI requires a stable local record id".into());
    }
    if !crate::config::agent_plugin_enabled(&*runtime.state().config.lock().await, plugin) {
        return Err("Agent Plugin is disabled".into());
    }
    let envelope = args
        .get("ui")
        .and_then(Value::as_object)
        .ok_or_else(|| "conversation.ui.set requires an object ui".to_string())?;
    if envelope.keys().any(|key| {
        !matches!(
            key.as_str(),
            "version" | "component" | "props" | "fallback" | "plugin_id" | "entry"
        )
    }) {
        return Err("Unknown conversation UI field".into());
    }
    let mut ui: crate::conversation_ui::ConversationUi = serde_json::from_value(
        args.get("ui")
            .cloned()
            .ok_or_else(|| "conversation.ui.set requires ui".to_string())?,
    )
    .map_err(|error| error.to_string())?;
    ui.validate_shape()?;
    if ui.plugin_id.as_deref().is_some_and(|id| id != plugin) || ui.entry.is_some() {
        return Err("Conversation UI owner and entry are assigned by Runtime".into());
    }
    ui.plugin_id = Some(plugin.to_string());
    let roots = runtime
        .state()
        .agent_plugin_roots
        .as_ref()
        .ok_or_else(|| "Plugin roots unavailable".to_string())?;
    let packages = crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await;
    let package = packages
        .iter()
        .find(|package| package.summary.id == plugin && package.summary.error.is_none())
        .ok_or_else(|| "Agent Plugin is not installed or invalid".to_string())?;
    if !matches!(ui.component.as_str(), "builtin.divider" | "builtin.notice") {
        let component = package
            .summary
            .ui_components
            .iter()
            .find(|component| component.id == ui.component && component.version == ui.version)
            .ok_or_else(|| {
                "Conversation UI component is not declared by this plugin".to_string()
            })?;
        ui.entry = Some(component.entry.clone());
    }
    ui.validate_shape()?;
    let id = format!("plugin:{plugin}:ui:{local_id}");
    // Taking the ordinary run guard makes the idle write mutually exclusive
    // with a new Agent turn. An active write uses that turn's serialized writer.
    let checkpoint_id = match runtime
        .state()
        .conversation_run_locks
        .try_acquire(&conv_id)
        .await
    {
        Ok(_guard) => {
            let memory_guard = runtime.state().conversation_memory.lock().await;
            let memory = memory_guard
                .as_ref()
                .ok_or_else(|| "Conversation storage unavailable".to_string())?;
            let branch = memory
                .get_branches(conv_id.clone())
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|branch| branch.id == branch_id)
                .ok_or_else(|| "Conversation branch not found".to_string())?;
            let parent = branch
                .head_checkpoint_id
                .clone()
                .or(branch.forked_from_checkpoint_id.clone());
            let (mut data, mut metadata) = if let Some(head) = parent.clone() {
                memory
                    .get_checkpoint(head)
                    .await
                    .map_err(|error| error.to_string())?
                    .map(|(meta, data)| {
                        (
                            data,
                            serde_json::from_str::<Value>(&meta.metadata)
                                .unwrap_or_else(|_| json!({"step": 0, "tools_used": []})),
                        )
                    })
                    .ok_or_else(|| "Conversation checkpoint not found".to_string())?
            } else {
                (
                    CheckpointData {
                        messages: vec![],
                        file_change_ids: vec![],
                        phase: None,
                        flow: None,
                    },
                    json!({"step": 0, "tools_used": []}),
                )
            };
            crate::conversation_ui::set_ui_message(
                &mut data.messages,
                id.clone(),
                ui,
                chrono::Utc::now().timestamp_millis(),
            )?;
            let active_tip = memory
                .get_active_branch_tip(conv_id.clone())
                .await
                .map_err(|error| error.to_string())?;
            let selected = match active_tip.as_deref() {
                Some(tip) => branch.head_checkpoint_id.as_deref() == Some(tip),
                None => {
                    branch.parent_branch_id.is_none() && branch.forked_from_checkpoint_id.is_none()
                }
            };
            let checkpoint_id = uuid::Uuid::new_v4().to_string();
            if !metadata.is_object() {
                metadata = json!({"step": 0, "tools_used": []});
            }
            metadata["plugin_ui"] = json!(true);
            metadata["plugin_id"] = json!(plugin);
            let metadata = serde_json::to_string(&metadata).unwrap();
            memory
                .create_checkpoint(
                    conv_id.clone(),
                    checkpoint_id.clone(),
                    parent,
                    metadata,
                    &data,
                )
                .await
                .map_err(|error| error.to_string())?;
            memory
                .set_branch_head(branch_id.clone(), checkpoint_id.clone())
                .await
                .map_err(|error| error.to_string())?;
            if selected {
                memory
                    .set_active_branch_tip(conv_id.clone(), checkpoint_id.clone())
                    .await
                    .map_err(|error| error.to_string())?;
            }
            drop(memory_guard);
            if selected {
                runtime
                    .state()
                    .conversation_snapshots
                    .lock()
                    .await
                    .insert(conv_id.clone(), data);
            }
            checkpoint_id
        }
        Err(()) => {
            let writer = runtime
                .state()
                .active_ui_writers
                .lock()
                .unwrap()
                .get(&conv_id)
                .map(|(_, writer)| writer.clone())
                .ok_or_else(|| {
                    "Conversation turn is starting or finishing; retry the UI update".to_string()
                })?;
            writer
                .set_conversation_ui(&branch_id, id.clone(), ui)
                .await?
        }
    };
    runtime
        .state()
        .events
        .emit(
            "chat-checkpoint",
            json!({"conv_id": conv_id, "branch_id": branch_id, "checkpoint_id": checkpoint_id}),
        )
        .map_err(|error| error.to_string())?;
    Ok(json!({"id": id, "checkpoint_id": checkpoint_id}))
}

async fn conversation_state(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
) -> Result<Value, String> {
    let conv_id = required_string(args, "conv_id")?;
    let requested_branch_id = match args.get("branch_id") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let branch_id = value
                .as_str()
                .ok_or_else(|| "plugin host argument 'branch_id' is invalid".to_string())?
                .trim()
                .to_string();
            if branch_id.is_empty() {
                return Err("plugin host argument 'branch_id' must be non-empty".to_string());
            }
            Some(branch_id)
        }
    };
    let (title, workspace, role_id, branch_id, durable) = {
        let memory = runtime.state().conversation_memory.lock().await;
        let Some(memory) = memory.as_ref() else {
            return Err("conversation storage is unavailable".to_string());
        };
        let conversation = memory
            .get_conversation(conv_id.clone())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "conversation not found".to_string())?;
        let title = conversation.title;
        let workspace = conversation.workspace;
        let role_id = conversation.role_id;
        let active_tip = memory
            .get_active_branch_tip(conv_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        let branches = memory
            .get_branches(conv_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        let selected_branch = if let Some(requested) = requested_branch_id.as_deref() {
            Some(
                branches
                    .iter()
                    .find(|branch| branch.id == requested)
                    .ok_or_else(|| "conversation branch was not found".to_string())?,
            )
        } else {
            branches
                .iter()
                .find(|branch| branch.head_checkpoint_id == active_tip)
                .or_else(|| branches.first())
        };
        let branch_id = selected_branch.map(|branch| branch.id.clone());
        let durable = if let Some(branch) = selected_branch {
            memory
                .get_interrupt_resume_checkpoint(conv_id.clone(), Some(branch.id.clone()))
                .await
                .map_err(|error| error.to_string())?
        } else if requested_branch_id.is_some() {
            None
        } else {
            match active_tip {
                Some(checkpoint_id) => memory
                    .get_checkpoint(checkpoint_id)
                    .await
                    .map_err(|error| error.to_string())?,
                None => memory
                    .get_latest_checkpoint(conv_id.clone())
                    .await
                    .map_err(|error| error.to_string())?,
            }
        };
        (title, workspace, role_id, branch_id, durable)
    };
    // The live cache is keyed only by conversation for the provider's active
    // run. Once a package asks for an explicit branch, that cache cannot prove
    // it belongs to the requested branch, so use the branch head's durable
    // checkpoint instead of combining sibling-branch state.
    let live = if requested_branch_id.is_none() {
        runtime
            .state()
            .conversation_snapshots
            .lock()
            .await
            .get(&conv_id)
            .cloned()
    } else {
        None
    };
    let (checkpoint_id, snapshot) = match (durable, live) {
        (Some((meta, _)), Some(snapshot)) => (Some(meta.checkpoint_id), Some(snapshot)),
        (Some((meta, snapshot)), None) => (Some(meta.checkpoint_id), Some(snapshot)),
        (None, snapshot) => (None, snapshot),
    };
    let messages = snapshot
        .as_ref()
        .map(|snapshot| {
            snapshot
                .messages
                .iter()
                .filter(|message| message.role == "user" || message.role == "assistant")
                .map(message_projection)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(json!({
        "conv_id": conv_id,
        "title": title,
        "workspace": workspace,
        "role_id": role_id,
        "branch_id": branch_id,
        "checkpoint_id": checkpoint_id,
        "phase": snapshot.as_ref().and_then(|value| value.phase),
        "flow": snapshot.as_ref().and_then(|value| value.flow.clone()),
        "messages": messages,
    }))
}

fn message_projection(message: &crate::checkpoint::CheckpointMessage) -> Value {
    let content = message
        .content
        .iter()
        .filter_map(|item| match item {
            SerializableContent::Text { text } => Some(text.clone()),
            SerializableContent::Reasoning { text, .. } => Some(text.clone()),
            SerializableContent::RuntimeError { reason }
            | SerializableContent::RuntimeInterrupted { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    json!({
        "id": message.id,
        "role": message.role,
        "text": content,
        "tags": message.tags,
        "plugin_tags": message.plugin_tags,
    })
}

fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Debug, Deserialize)]
struct PluginAgentInput {
    #[serde(alias = "convId", alias = "conversation_id")]
    conv_id: String,
    text: String,
    #[serde(default, alias = "parentCheckpointId")]
    parent_checkpoint_id: Option<String>,
    #[serde(default, alias = "branchId")]
    branch_id: Option<String>,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    contexts: Vec<openagent_protocol::UserMessageContext>,
    #[serde(default, alias = "modelBinding")]
    model_binding: Option<openagent_protocol::ChatModelBinding>,
    #[serde(default, alias = "userMessageId")]
    user_message_id: Option<String>,
    #[serde(default, alias = "assistantMessageId")]
    assistant_message_id: Option<String>,
    /// A package-owned display projection. The Runtime stores and transports
    /// it opaquely; it never applies domain semantics to this value.
    #[serde(default)]
    flow: Option<crate::plugin_flow::FlowState>,
    /// Continuation prompts are model-visible but hidden from the normal
    /// transcript. Only the authenticated package can request this boundary.
    #[serde(default)]
    hidden: bool,
}

impl PluginAgentInput {
    fn into_request(
        self,
    ) -> Result<
        (
            AgentInputRequest,
            bool,
            Option<crate::plugin_flow::FlowState>,
        ),
        String,
    > {
        let hidden = self.hidden;
        let flow = self.flow;
        let conv_id = self.conv_id.trim().to_string();
        let text = self.text.trim().to_string();
        if conv_id.is_empty() || text.is_empty() {
            return Err("agent request requires non-empty conv_id and text".to_string());
        }
        Ok((
            AgentInputRequest {
                conv_id,
                text,
                parent_checkpoint_id: self.parent_checkpoint_id,
                branch_id: self.branch_id,
                attachments: self.attachments,
                contexts: self.contexts,
                model_binding: self.model_binding,
                user_message_id: self.user_message_id,
                assistant_message_id: self.assistant_message_id,
            },
            hidden,
            flow,
        ))
    }
}

fn parse_agent_input(
    args: &Value,
    operation: &str,
    plugin: &str,
) -> Result<
    (
        AgentInputRequest,
        bool,
        bool,
        Option<crate::plugin_flow::FlowState>,
    ),
    String,
> {
    let source = args.get("request").cloned().unwrap_or_else(|| args.clone());
    let request: PluginAgentInput = serde_json::from_value(source)
        .map_err(|error| format!("{operation} request is invalid: {error}"))?;
    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
    let (request, hidden, flow) = request.into_request()?;
    let flow = flow
        .map(|flow| validate_plugin_flow_projection(plugin, flow))
        .transpose()?;
    Ok((request, wait, hidden, flow))
}

fn validate_plugin_flow_projection(
    plugin: &str,
    flow: crate::plugin_flow::FlowState,
) -> Result<crate::plugin_flow::FlowState, String> {
    match &flow {
        crate::plugin_flow::FlowState::Plugin(state) if state.plugin_id == plugin => Ok(flow),
        crate::plugin_flow::FlowState::Plugin(_) => {
            Err("agent request flow projection belongs to another plugin".to_string())
        }
        crate::plugin_flow::FlowState::Legacy { .. } => {
            Err("agent request flow projection must use kind 'plugin'".to_string())
        }
    }
}

fn plugin_event_name(plugin: &str, requested: &str) -> Result<String, String> {
    let name = requested.trim();
    if name.is_empty()
        || name.len() > MAX_EVENT_NAME_BYTES
        || name.starts_with("runtime.")
        || name
            .chars()
            .any(|character| matches!(character, ' ' | '\t' | '\r' | '\n'))
    {
        return Err("event.emit name is invalid or reserved".to_string());
    }
    // These are transport-neutral lifecycle events consumed by the common
    // frontend. All other plugin events are namespaced so one package cannot
    // impersonate another package's event stream.
    if matches!(
        name,
        "plugin-flow-updated" | "plugin-flow-iteration-started" | "subagent-started"
    ) {
        return Ok(name.to_string());
    }
    let prefix = format!("plugin:{plugin}:");
    if name.starts_with("plugin:") {
        return name
            .strip_prefix(&prefix)
            .filter(|rest| !rest.is_empty())
            .map(|_| name.to_string())
            .ok_or_else(|| "event.emit name belongs to another plugin".to_string());
    }
    Ok(format!("{prefix}{name}"))
}

/// Shared lifecycle events are consumed by the host UI, so their payload must
/// carry the same authenticated identity as the bearer token.  The nested
/// projection identity is checked when present as well; the Runtime still
/// leaves every other field opaque to the package.
fn validate_plugin_event_payload(
    plugin: &str,
    event_name: &str,
    payload: Value,
) -> Result<Value, String> {
    if !matches!(
        event_name,
        "plugin-flow-updated" | "plugin-flow-iteration-started" | "subagent-started"
    ) {
        return Ok(payload);
    }
    let object = payload
        .as_object()
        .ok_or_else(|| "shared plugin event payload must be a JSON object".to_string())?;
    let payload_plugin = object
        .get("plugin_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if payload_plugin != Some(plugin) {
        return Err("shared plugin event payload identity mismatch".to_string());
    }
    let branch_id = object
        .get("branch_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if branch_id.is_none() {
        return Err("shared plugin event payload requires branch_id".to_string());
    }
    if event_name == "plugin-flow-updated" {
        for field in ["flow_id", "status"] {
            let value = object
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if value.is_none() {
                return Err(format!("plugin-flow-updated payload requires {field}"));
            }
        }
        let flow = object
            .get("flow")
            .and_then(Value::as_object)
            .ok_or_else(|| "plugin-flow-updated payload requires flow".to_string())?;
        if flow.get("kind").and_then(Value::as_str) != Some("plugin") {
            return Err("plugin-flow-updated payload must use kind 'plugin'".to_string());
        }
        let state = flow
            .get("state")
            .and_then(Value::as_object)
            .ok_or_else(|| "plugin-flow-updated payload requires an object state".to_string())?;
        let state_plugin = state
            .get("plugin_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if state_plugin != Some(plugin) {
            return Err("plugin flow event projection belongs to another plugin".to_string());
        }
    }
    Ok(payload)
}

async fn submit_plugin_wake(
    runtime: Arc<OpenAgentRuntime>,
    request: AgentInputRequest,
    plugin_id: String,
    hidden: bool,
    flow: Option<crate::plugin_flow::FlowState>,
) -> Result<openagent_protocol::SubmissionOutcome, String> {
    let mut attempts = 0u32;
    loop {
        let mut submission = request.clone();
        resolve_plugin_branch_parent(&runtime, &mut submission).await?;
        let result = OpenAgentFacade::new(runtime.clone())
            .submit_plugin_agent_input(
                submission,
                crate::commands::PluginAgentOptions {
                    run_guard: None,
                    cancellation: None,
                    plugin_id: plugin_id.clone(),
                    hidden,
                    flow: flow.clone(),
                    display_text: None,
                },
            )
            .await;
        match result {
            Err(error) if error.contains("already active") => {
                let Some((next_attempt, delay)) = next_busy_wake_retry(attempts) else {
                    return Err(error);
                };
                attempts = next_attempt;
                tokio::time::sleep(delay).await;
            }
            other => return other,
        }
    }
}

/// A package may omit `parent_checkpoint_id` when it names a branch. Resolve
/// that branch's current head at the last possible moment, after any busy-run
/// retry, so a queued wake continues the turn that just finished instead of
/// replaying an older branch tip. A branch without a head is a valid root turn.
async fn resolve_plugin_branch_parent(
    runtime: &Arc<OpenAgentRuntime>,
    request: &mut AgentInputRequest,
) -> Result<(), String> {
    if request.parent_checkpoint_id.is_some() {
        return Ok(());
    }
    let Some(branch_id) = request.branch_id.as_deref() else {
        return Ok(());
    };
    let memory = runtime.state().conversation_memory.lock().await;
    let Some(memory) = memory.as_ref() else {
        return Err("conversation storage is unavailable".to_string());
    };
    let branch = memory
        .get_branches(request.conv_id.clone())
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|branch| branch.id == branch_id)
        .ok_or_else(|| "agent request branch was not found".to_string())?;
    apply_branch_head(request, branch.head_checkpoint_id);
    Ok(())
}

fn apply_branch_head(request: &mut AgentInputRequest, branch_head: Option<String>) {
    if request.parent_checkpoint_id.is_none() {
        request.parent_checkpoint_id = branch_head;
    }
}

fn next_busy_wake_retry(attempts: u32) -> Option<(u32, std::time::Duration)> {
    if attempts >= MAX_WAKE_RETRIES {
        return None;
    }
    let next_attempt = attempts + 1;
    Some((
        next_attempt,
        std::time::Duration::from_millis((100 + next_attempt * 100).min(1500) as u64),
    ))
}

async fn mcp_lifecycle(
    runtime: &Arc<OpenAgentRuntime>,
    plugin: &str,
    operation: &str,
    args: &Value,
) -> Result<Value, String> {
    let state = runtime.state();
    let config = state.config.lock().await.clone();
    if !crate::config::agent_plugin_enabled(&config, plugin) {
        return Err("Agent Plugin is disabled".into());
    }
    let roots = state
        .agent_plugin_roots
        .as_ref()
        .ok_or("No installed plugin roots")?;
    let loaded = crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .find(|loaded| loaded.summary.id == plugin && loaded.summary.error.is_none())
        .ok_or("Agent Plugin is not installed")?;
    let requested = args.get("server").and_then(Value::as_str);
    if args.get("server").is_some() && requested.is_none_or(str::is_empty) {
        return Err("MCP server must be a non-empty string".into());
    }
    if operation != "mcp.status" && requested.is_none() {
        return Err("MCP lifecycle requires a declared server name".into());
    }
    let servers = loaded
        .mcp_servers
        .iter()
        .filter(|server| {
            requested.is_none_or(|name| server.id == format!("plugin:{plugin}:{name}"))
        })
        .collect::<Vec<_>>();
    if requested.is_some() && servers.is_empty() {
        return Err("MCP server is not declared by this plugin".into());
    }
    let mut statuses = Vec::new();
    for server in servers {
        let gate = state.plugin_mcp_mounts.gate(&server.id);
        if operation == "mcp.mount" {
            let mut request = args
                .as_object()
                .cloned()
                .ok_or("MCP lifecycle arguments must be an object")?;
            request.remove("plugin_id");
            let request: crate::plugin_mcp_lifecycle::MountRequest =
                serde_json::from_value(Value::Object(request))
                    .map_err(|error| format!("Invalid MCP mount request: {error}"))?;
            if request.server != requested.unwrap_or_default() {
                return Err("MCP mount server mismatch".into());
            }
            gate.mount(request.mode, request.ttl_secs)?;
        } else if operation == "mcp.unmount" {
            gate.unmount();
        }
        let effective_mode = config
            .agent_plugins_mcp_tool_modes
            .get(plugin)
            .copied()
            .or(gate.mode())
            .or(server.tool_mode)
            .unwrap_or(crate::config::McpToolMode::Direct);
        statuses.push(json!({"server_id":server.id,"effective_mode":effective_mode,"lease":gate.status(server.id.strip_prefix(&format!("plugin:{plugin}:")).unwrap_or(&server.id).to_string())}));
    }
    Ok(json!({"version":1,"applies_at":"next_tool_assembly","servers":statuses}))
}

async fn dispatch(
    runtime: &Arc<OpenAgentRuntime>,
    authenticated_plugin: &str,
    operation: String,
    args: Value,
) -> Result<Value, String> {
    let plugin = plugin_id(&args)?;
    if plugin != authenticated_plugin {
        return Err(IDENTITY_MISMATCH_ERROR.to_string());
    }
    if !allowed(&plugin, &operation) {
        return Err(format!(
            "plugin '{plugin}' cannot call host operation '{operation}'"
        ));
    }
    match operation.as_str() {
        "runtime.plugin_contract" => Ok(crate::plugin_compatibility::runtime_contract()),
        "embedding.status" | "embedding.embed" => {
            crate::plugin_embedding::execute(runtime, &plugin, &operation, args).await
        }
        "runtime.permissions" => Ok(
            json!({"version":1,"permission_profile":runtime.state().config.lock().await.permission_profile}),
        ),
        "mcp.mount" | "mcp.unmount" | "mcp.status" => {
            mcp_lifecycle(runtime, &plugin, &operation, &args).await
        }
        "locale.get" => {
            let config = runtime.state().config.lock().await;
            Ok(
                json!({"version": 1, "locale": crate::plugin_i18n::application_locale(&config.language)}),
            )
        }
        "conversation.create" => create_conversation(runtime, &args).await,
        "conversation.state" => conversation_state(runtime, &args).await,
        "conversation.children" => conversation_children(runtime, &args).await,
        "conversation.update" => conversation_update(runtime, &args).await,
        "conversation.cancel" => {
            let conv_id = required_string(&args, "conv_id")?;
            OpenAgentFacade::new(runtime.clone())
                .cancel_conversation(conv_id)
                .await?;
            Ok(json!({}))
        }
        "conversation.delete" => {
            let conv_id = required_string(&args, "conv_id")?;
            OpenAgentFacade::new(runtime.clone())
                .delete_conversation(conv_id)
                .await?;
            Ok(json!({}))
        }
        "branch.create" => branch_create(runtime, &args).await,
        "branch.list" => branch_list(runtime, &args).await,
        "branch.head.set" => branch_set_head(runtime, &args).await,
        "branch.active.set" => branch_set_active(runtime, &args).await,
        "conversation.flow.set" => conversation_flow_set(runtime, &args, &plugin).await,
        "conversation.ui.set" => conversation_ui_set(runtime, &args, &plugin).await,
        "conversation.ui.capabilities" => Ok(
            json!({"version": 1, "components": ["builtin.divider", "builtin.notice"], "max_bytes": 65536}),
        ),
        "agent.submit" | "agent.wake" => {
            let (request, wait, hidden, flow) = parse_agent_input(&args, &operation, &plugin)?;
            let conv_id = request.conv_id.clone();
            let branch_id = request.branch_id.clone();
            if operation == "agent.wake" && !wait {
                let runtime = runtime.clone();
                let wake_conv_id = conv_id.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        submit_plugin_wake(runtime, request, plugin, hidden, flow).await
                    {
                        tracing::warn!(%error, conv_id = %wake_conv_id, "plugin agent wake failed");
                    }
                });
                Ok(json!({ "accepted": true, "conv_id": conv_id }))
            } else {
                let outcome =
                    submit_plugin_wake(runtime.clone(), request, plugin.clone(), hidden, flow)
                        .await?;
                let state = conversation_state(
                    runtime,
                    &json!({
                        "plugin_id": plugin,
                        "conv_id": conv_id,
                        "branch_id": branch_id,
                    }),
                )
                .await?;
                Ok(json!({ "accepted": true, "outcome": outcome, "state": state }))
            }
        }
        "roles.list" => {
            let workspace: Option<String> = args
                .get("workspace")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| format!("roles.list workspace is invalid: {error}"))?;
            let roles = crate::commands::list_agent_roles_for_workspace(
                runtime.state(),
                workspace.unwrap_or_default(),
            )
            .await?;
            serde_json::to_value(roles).map_err(|error| error.to_string())
        }
        "event.emit" => {
            let name: String = arg(&args, "name")?;
            let name = plugin_event_name(&plugin, &name)?;
            let payload = validate_plugin_event_payload(
                &plugin,
                &name,
                args.get("payload").cloned().unwrap_or(Value::Null),
            )?;
            if serde_json::to_vec(&payload)
                .map_err(|error| error.to_string())?
                .len()
                > MAX_EVENT_PAYLOAD_BYTES
            {
                return Err("event.emit payload is too large".to_string());
            }
            runtime
                .state()
                .events
                .emit(&name, payload)
                .map_err(|error| error.to_string())?;
            Ok(json!({ "name": name }))
        }
        _ => Err(format!("unknown plugin host operation '{operation}'")),
    }
}

/// Add the bridge values to an environment after the trusted package loader
/// has already supplied `PLUGIN_ROOT` and `PLUGIN_DATA`.
pub fn append_environment(
    environment: &mut Vec<(String, String)>,
    plugin_id: &str,
    bridge: Option<&PluginBridgeConfig>,
) {
    if let Some(bridge) = bridge {
        environment.extend(bridge.environment(plugin_id));
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn plugin_conversations_bind_saved_roles_and_real_parents_only() {
        let storage = tempfile::tempdir().unwrap();
        let runtime = crate::OpenAgentRuntime::builder(crate::config::Config::default())
            .sqlite_store(storage.path())
            .unwrap()
            .workspace("workspace")
            .build()
            .unwrap()
            .runtime;
        let parent = super::create_conversation(
            &runtime,
            &serde_json::json!({
                "title":"Owner", "workspace":"workspace"
            }),
        )
        .await
        .unwrap();
        let role = {
            let memory = runtime.state().conversation_memory.lock().await;
            memory
                .as_ref()
                .unwrap()
                .save_agent_role(
                    None,
                    "global".into(),
                    "Reviewer".into(),
                    "Review".into(),
                    vec![],
                    vec![],
                    None,
                )
                .await
                .unwrap()
        };
        let created = super::create_conversation(&runtime, &serde_json::json!({
            "title":"Participant", "workspace":"workspace", "parent_conv_id":parent["conv_id"], "role_id":role.id
        })).await.unwrap();
        let children = super::conversation_children(
            &runtime,
            &serde_json::json!({
                "parent_conv_id":parent["conv_id"], "workspace":"workspace"
            }),
        )
        .await
        .unwrap();
        assert_eq!(children.as_array().unwrap().len(), 1);
        let state =
            super::conversation_state(&runtime, &serde_json::json!({"conv_id":created["conv_id"]}))
                .await
                .unwrap();
        assert_eq!(state["role_id"], role.id);
        assert_eq!(state["branch_id"], created["branch_id"]);
        for args in [
            serde_json::json!({"title":"Invalid", "workspace":"workspace", "parent_conv_id":"package-group-id"}),
            serde_json::json!({"title":"Invalid", "workspace":"elsewhere", "parent_conv_id":parent["conv_id"]}),
            serde_json::json!({"title":"Invalid", "workspace":"workspace", "role_id":"missing-role"}),
        ] {
            assert!(super::create_conversation(&runtime, &args).await.is_err());
        }
        let children = super::conversation_children(
            &runtime,
            &serde_json::json!({
                "parent_conv_id":parent["conv_id"], "workspace":"workspace"
            }),
        )
        .await
        .unwrap();
        assert_eq!(children.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn conversation_ui_persists_idle_and_active_snapshots_with_branch_and_owner_isolation() {
        use crate::checkpoint::{
            checkpoint_agent_messages, CheckpointPhase, SerializableContent, SerializableMessage,
        };
        let storage = tempfile::tempdir().unwrap();
        let roots = crate::agent_plugins::AgentPluginRoots::under(storage.path());
        let package = roots.packages.join("ui-demo");
        std::fs::create_dir_all(package.join("ui")).unwrap();
        std::fs::write(package.join("ui/card.html"), "<p>Card</p>").unwrap();
        std::fs::write(package.join("plugin.json"),serde_json::json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"ui-demo","version":"1.0.0","extensions":{"openagent":{"ui_components":[{"id":"card","version":1,"title":"Card","entry":"ui/card.html"}]}}}).to_string()).unwrap();
        let runtime = crate::OpenAgentRuntime::builder(crate::config::Config::default())
            .agent_plugin_roots(roots)
            .sqlite_store(storage.path().join("store"))
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        let created = super::create_conversation(
            &runtime,
            &serde_json::json!({"title":"UI test","workspace":""}),
        )
        .await
        .unwrap();
        let conv = created["conv_id"].as_str().unwrap().to_string();
        let branch = created["branch_id"].as_str().unwrap().to_string();
        let request = serde_json::json!({"conv_id":conv,"branch_id":branch,"id":"status","ui":{"version":1,"component":"plugin:ui-demo:card","props":{"count":1},"fallback":"Count: 1"}});
        let first = super::conversation_ui_set(&runtime, &request, "ui-demo")
            .await
            .unwrap();
        let first_ck = first["checkpoint_id"].as_str().unwrap().to_string();
        let mut update = request.clone();
        update["ui"]["props"]["count"] = serde_json::json!(2);
        let second = super::conversation_ui_set(&runtime, &update, "ui-demo")
            .await
            .unwrap();
        let second_ck = second["checkpoint_id"].as_str().unwrap().to_string();
        assert_ne!(first_ck, second_ck);
        let memory = runtime.state().conversation_memory.lock().await;
        let memory_ref = memory.as_ref().unwrap();
        let (_, old) = memory_ref
            .get_checkpoint(first_ck.clone())
            .await
            .unwrap()
            .unwrap();
        let (meta, data) = memory_ref
            .get_checkpoint(second_ck.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            meta.parent_checkpoint_id.as_deref(),
            Some(first_ck.as_str())
        );
        assert_eq!(data.messages.len(), 1);
        assert_eq!(data.messages[0].id, first["id"].as_str().unwrap());
        assert_eq!(data.messages[0].timestamp, old.messages[0].timestamp);
        assert!(checkpoint_agent_messages(&data.messages).is_empty());
        let SerializableContent::Ui { ui } = &old.messages[0].content[0] else {
            panic!("UI missing")
        };
        assert_eq!(ui.props["count"], 1, "older checkpoint stays immutable");
        assert_eq!(
            memory_ref
                .get_active_branch_tip(conv.clone())
                .await
                .unwrap(),
            Some(second_ck.clone())
        );
        drop(memory);
        // A sibling update is durable but never selects that sibling.
        let sibling=super::branch_create(&runtime,&serde_json::json!({"conv_id":conv,"parent_branch_id":branch,"forked_from_checkpoint_id":second_ck})).await.unwrap();
        update["branch_id"] = sibling["id"].clone();
        let sibling_ck = super::conversation_ui_set(&runtime, &update, "ui-demo")
            .await
            .unwrap();
        assert_ne!(sibling_ck["checkpoint_id"], second["checkpoint_id"]);
        assert_eq!(
            runtime
                .state()
                .conversation_memory
                .lock()
                .await
                .as_ref()
                .unwrap()
                .get_active_branch_tip(conv.clone())
                .await
                .unwrap(),
            Some(second_ck.clone())
        );
        // Run writes share the canonical writer and remain provider-independent.
        let run_guard = runtime.state().conversation_run_locks.acquire(&conv).await;
        let writer = crate::chat_lifecycle::PromptCheckpointWriter::new(
            runtime.state().conversation_memory.clone(),
            runtime.state().conversation_histories.clone(),
            runtime.state().conversation_snapshots.clone(),
            conv.clone(),
            Some(second_ck),
            Vec::new(),
        )
        .with_branch_id(Some(branch.clone()))
        .with_assistant_message_id(Some("response".into()));
        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "Continue".into(),
                }],
                tag: None,
            })
            .await;
        let registration = crate::conversation_ui::ActiveUiWriter::register(
            runtime.state().active_ui_writers.clone(),
            conv.clone(),
            writer.clone(),
        );
        assert!(
            super::conversation_ui_set(&runtime, &update, "ui-demo")
                .await
                .is_err(),
            "active writes cannot target a sibling"
        );
        update["branch_id"] = serde_json::json!(branch);
        update["ui"]["props"]["count"] = serde_json::json!(3);
        let active = super::conversation_ui_set(&runtime, &update, "ui-demo")
            .await
            .unwrap();
        assert!(active["checkpoint_id"].is_string());
        writer
            .append_stream_message(SerializableMessage::Assistant {
                provider_state: None,
                id: None,
                content: vec![SerializableContent::Text {
                    text: "Done".into(),
                }],
                tag: None,
            })
            .await;
        let (_, terminal, _) = writer
            .persist_terminal_snapshot(CheckpointPhase::FinalCompleted, None, vec![], vec![])
            .await
            .unwrap();
        assert_eq!(
            terminal
                .messages
                .iter()
                .filter(|message| message.role == "ui")
                .count(),
            1
        );
        let provider =
            serde_json::to_string(&checkpoint_agent_messages(&terminal.messages)).unwrap();
        assert!(provider.contains("Continue") && provider.contains("Done"));
        assert!(!provider.contains("count") && !provider.contains("ui-demo"));
        assert!(
            super::conversation_ui_set(&runtime, &update, "ui-demo")
                .await
                .is_err(),
            "terminal writer cannot revert lifecycle phase"
        );
        drop(registration);
        drop(run_guard);
        assert!(runtime.state().active_ui_writers.lock().unwrap().is_empty());
        let mut invalid = update.clone();
        invalid["ui"]["plugin_id"] = serde_json::json!("foreign");
        assert!(super::conversation_ui_set(&runtime, &invalid, "ui-demo")
            .await
            .is_err());
        invalid = update.clone();
        invalid["ui"]["entry"] = serde_json::json!("ui/card.html");
        assert!(super::conversation_ui_set(&runtime, &invalid, "ui-demo")
            .await
            .is_err());
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_enabled
            .insert("ui-demo".into(), false);
        assert!(super::conversation_ui_set(&runtime, &update, "ui-demo")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn mcp_bridge_uses_declared_ownership_and_live_user_policy() {
        let temp = tempfile::tempdir().unwrap();
        let roots = crate::agent_plugins::AgentPluginRoots::under(temp.path());
        let package = roots.packages.join("lease");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("plugin.json"), serde_json::json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"lease","version":"1.0.0"}).to_string()).unwrap();
        std::fs::write(package.join("mcp.json"), serde_json::json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json","mcpServers":{"search":{"type":"stdio","command":"node","args":[]}}}).to_string()).unwrap();
        let runtime = crate::OpenAgentRuntime::builder(crate::config::Config::default())
            .agent_plugin_roots(roots)
            .build()
            .unwrap()
            .runtime;
        let request =
            serde_json::json!({"plugin_id":"lease","server":"search","mode":"relay","ttl_secs":60});
        let status = super::mcp_lifecycle(&runtime, "lease", "mcp.mount", &request)
            .await
            .unwrap();
        assert_eq!(status["servers"][0]["effective_mode"], "relay");
        assert_eq!(status["servers"][0]["lease"]["mounted"], true);
        assert!(super::mcp_lifecycle(
            &runtime,
            "lease",
            "mcp.mount",
            &serde_json::json!({"server":"foreign","mode":"direct","ttl_secs":60})
        )
        .await
        .is_err());
        assert!(super::mcp_lifecycle(
            &runtime,
            "lease",
            "mcp.mount",
            &serde_json::json!({"server":"search","mode":"direct","ttl_secs":0})
        )
        .await
        .is_err());
        assert!(super::dispatch(
            &runtime,
            "lease",
            "mcp.status".into(),
            serde_json::json!({"plugin_id":"foreign"})
        )
        .await
        .is_err());
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_mcp_tool_modes
            .insert("lease".into(), crate::config::McpToolMode::Direct);
        let status = super::mcp_lifecycle(&runtime, "lease", "mcp.status", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(status["servers"][0]["effective_mode"], "direct");
        super::mcp_lifecycle(
            &runtime,
            "lease",
            "mcp.unmount",
            &serde_json::json!({"server":"search"}),
        )
        .await
        .unwrap();
        assert!(!runtime
            .state()
            .plugin_mcp_mounts
            .gate("plugin:lease:search")
            .active());
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_enabled
            .insert("lease".into(), false);
        assert!(
            super::mcp_lifecycle(&runtime, "lease", "mcp.mount", &request)
                .await
                .is_err()
        );
    }

    use super::{
        allowed, apply_branch_head, authenticated_plugin, bind_plugin_identity,
        next_busy_wake_retry, parse_agent_input, plugin_event_name, validate_plugin_event_payload,
        PluginBridgeConfig, BRIDGE_ENV_TOKEN, IDENTITY_MISMATCH_ERROR, MAX_WAKE_RETRIES,
    };
    use axum::http::{HeaderMap, HeaderValue};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex as StdMutex};

    #[test]
    fn bridge_exposes_the_same_capability_surface_to_every_package() {
        assert!(allowed("plugin-a", "agent.submit"));
        assert!(allowed("plugin-b", "roles.list"));
        assert!(allowed("plugin-c", "agent.wake"));
        assert!(allowed("plugin-d", "conversation.create"));
        assert!(allowed("plugin-e", "conversation.flow.set"));
        assert!(allowed("plugin-f", "locale.get"));
        assert!(allowed("plugin-g", "embedding.status"));
        assert!(allowed("plugin-g", "embedding.embed"));
        assert!(allowed("plugin-g", "runtime.plugin_contract"));
        assert!(!allowed("plugin-d", "filesystem.read"));
    }

    #[test]
    fn bridge_allocates_independent_tokens_for_new_plugins() {
        let config = PluginBridgeConfig {
            url: "http://127.0.0.1:1/v1/execute".to_string(),
            tokens: Arc::new(StdMutex::new(BTreeMap::new())),
        };
        let goal = config.environment("goal");
        let demo = config.environment("demo");
        let goal_token = goal
            .iter()
            .find(|(name, _)| name == BRIDGE_ENV_TOKEN)
            .map(|(_, value)| value.clone())
            .unwrap();
        let demo_token = demo
            .iter()
            .find(|(name, _)| name == BRIDGE_ENV_TOKEN)
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(!goal_token.is_empty());
        assert!(!demo_token.is_empty());
        assert_ne!(goal_token, demo_token);
    }

    #[test]
    fn bridge_rejects_missing_or_unknown_tokens() {
        let tokens = Arc::new(StdMutex::new(BTreeMap::from([(
            "demo".to_string(),
            "demo-token".to_string(),
        )])));
        assert!(authenticated_plugin(&HeaderMap::new(), &tokens).is_none());

        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer wrong"));
        assert!(authenticated_plugin(&headers, &tokens).is_none());
    }

    #[test]
    fn bridge_binds_token_identity_and_rejects_a_mismatched_plugin_id() {
        let bound = bind_plugin_identity("demo", json!({ "conv_id": "conversation" }))
            .expect("the bearer identity should be injected");
        assert_eq!(bound["plugin_id"], "demo");

        let error = bind_plugin_identity("demo", json!({ "plugin_id": "other" }))
            .expect_err("a plugin cannot claim another token identity");
        assert_eq!(error, IDENTITY_MISMATCH_ERROR);
    }

    #[test]
    fn bridge_accepts_snake_case_agent_wake_requests_and_async_wait() {
        let (request, wait, hidden, flow) = parse_agent_input(
            &json!({
                "conv_id": "child",
                "text": "continue",
                "branch_id": "branch",
                "parent_checkpoint_id": "checkpoint",
                "wait": false,
            }),
            "agent.wake",
            "demo",
        )
        .expect("snake_case requests are part of the plugin contract");
        assert_eq!(request.conv_id, "child");
        assert_eq!(request.branch_id.as_deref(), Some("branch"));
        assert_eq!(request.parent_checkpoint_id.as_deref(), Some("checkpoint"));
        assert!(!wait, "wait=false must select the asynchronous wake path");
        assert!(!hidden);
        assert!(flow.is_none());
    }

    #[test]
    fn branch_wake_uses_the_latest_head_only_when_parent_is_omitted() {
        let mut request = openagent_protocol::AgentInputRequest {
            conv_id: "conversation".into(),
            text: "continue".into(),
            parent_checkpoint_id: None,
            branch_id: Some("branch".into()),
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        };
        apply_branch_head(&mut request, Some("latest".into()));
        assert_eq!(request.parent_checkpoint_id.as_deref(), Some("latest"));

        let mut explicit = request.clone();
        explicit.parent_checkpoint_id = Some("explicit".into());
        apply_branch_head(&mut explicit, Some("newer".into()));
        assert_eq!(explicit.parent_checkpoint_id.as_deref(), Some("explicit"));

        let mut root = request;
        root.parent_checkpoint_id = None;
        apply_branch_head(&mut root, None);
        assert!(root.parent_checkpoint_id.is_none());
    }

    #[test]
    fn bridge_accepts_hidden_owned_package_projections() {
        let (request, wait, hidden, flow) = parse_agent_input(
            &json!({
                "request": {
                    "conversation_id": "child",
                    "text": "continue privately",
                    "hidden": true,
                    "flow": {
                        "kind": "plugin",
                        "state": {
                            "plugin_id": "demo",
                            "flow_id": "plugin:demo:run",
                            "title": "Demo",
                            "status": "running",
                            "items": []
                        }
                    }
                },
                "wait": false
            }),
            "agent.wake",
            "demo",
        )
        .expect("a package may carry its own hidden continuation projection");
        assert_eq!(request.conv_id, "child");
        assert!(!wait);
        assert!(hidden);
        assert!(flow.is_some());
    }

    #[test]
    fn bridge_rejects_cross_package_and_legacy_projections() {
        let cross_package = parse_agent_input(
            &json!({
                "conv_id": "child",
                "text": "continue",
                "flow": {
                    "kind": "plugin",
                    "state": {
                        "plugin_id": "other",
                        "flow_id": "plugin:other:run",
                        "title": "Other",
                        "status": "running"
                    }
                }
            }),
            "agent.submit",
            "demo",
        )
        .expect_err("a package cannot project another package's state");
        assert!(cross_package.contains("belongs to another plugin"));

        let legacy = parse_agent_input(
            &json!({
                "conv_id": "child",
                "text": "continue",
                "flow": { "kind": "graph", "state": { "status": "running" } }
            }),
            "agent.submit",
            "demo",
        )
        .expect_err("new package calls must use the generic projection shape");
        assert!(legacy.contains("must use kind 'plugin'"));
    }

    #[test]
    fn busy_wake_retry_stops_at_the_documented_boundary() {
        let mut attempts = 0;
        for expected in 1..=MAX_WAKE_RETRIES {
            let (next, delay) = next_busy_wake_retry(attempts).expect("retry remains available");
            assert_eq!(next, expected);
            assert!(delay >= std::time::Duration::from_millis(200));
            assert!(delay <= std::time::Duration::from_millis(1500));
            attempts = next;
        }
        assert!(next_busy_wake_retry(attempts).is_none());
    }

    #[test]
    fn bridge_namespaces_plugin_events_and_preserves_shared_lifecycle_events() {
        assert_eq!(
            plugin_event_name("demo", "progress").unwrap(),
            "plugin:demo:progress"
        );
        assert_eq!(
            plugin_event_name("demo", "plugin:demo:progress").unwrap(),
            "plugin:demo:progress"
        );
        assert!(plugin_event_name("demo", "plugin:other:progress").is_err());
        assert_eq!(
            plugin_event_name("demo", "subagent-started").unwrap(),
            "subagent-started"
        );
    }

    #[test]
    fn shared_plugin_events_require_authenticated_payload_identity() {
        let payload = validate_plugin_event_payload(
            "demo",
            "plugin-flow-updated",
            json!({
                "plugin_id": "demo",
                "branch_id": "branch",
                "flow_id": "plugin:demo:run",
                "status": "running",
                "flow": { "kind": "plugin", "state": { "plugin_id": "demo", "opaque": true } }
            }),
        )
        .expect("matching identities are accepted");
        assert_eq!(payload["plugin_id"], "demo");

        let missing = validate_plugin_event_payload(
            "demo",
            "plugin-flow-updated",
            json!({ "plugin_id": "demo" }),
        )
        .expect_err("shared events cannot omit their branch");
        assert!(missing.contains("branch_id"));

        let missing_plugin = validate_plugin_event_payload(
            "demo",
            "plugin-flow-updated",
            json!({ "branch_id": "branch" }),
        )
        .expect_err("shared events cannot omit their owner");
        assert!(missing_plugin.contains("identity"));

        let nested = validate_plugin_event_payload(
            "demo",
            "plugin-flow-updated",
            json!({
                "plugin_id": "demo",
                "branch_id": "branch",
                "flow_id": "plugin:demo:run",
                "status": "running",
                "flow": { "kind": "plugin", "state": { "plugin_id": "other" } }
            }),
        )
        .expect_err("a package cannot project another package's state");
        assert!(nested.contains("another plugin"));
    }

    #[test]
    fn bridge_admission_includes_conversation_and_branch_modules_for_any_plugin() {
        for operation in [
            "conversation.children",
            "conversation.update",
            "conversation.delete",
            "branch.create",
            "branch.list",
            "branch.head.set",
            "branch.active.set",
        ] {
            assert!(allowed("demo", operation), "{operation}");
        }
    }
}
