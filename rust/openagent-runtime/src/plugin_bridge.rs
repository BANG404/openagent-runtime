//! The generic host bridge exposed to standard Agent Plugin processes.
//!
//! Product plugins are separate processes and own their state machines.  They
//! still need a small, typed way to ask the Runtime to execute ordinary agent
//! turns, create child conversations, and publish events.  This module is that
//! boundary.  It deliberately exposes capability-shaped operations rather
//! than Goal, Graph, or Chat Groups APIs; the package decides how to compose
//! them.

use crate::checkpoint::{BranchMeta, SerializableContent};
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
#[derive(Default)]
pub struct PluginBridge {
    endpoint: OnceCell<PluginBridgeConfig>,
    start_lock: StdMutex<()>,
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

fn authorized(headers: &HeaderMap, token: Option<&str>) -> bool {
    let Some(token) = token else {
        return false;
    };
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value == token)
}

fn authorized_plugin(
    headers: &HeaderMap,
    tokens: &Arc<StdMutex<BTreeMap<String, String>>>,
    plugin_id: &str,
) -> bool {
    let expected = tokens
        .lock()
        .ok()
        .and_then(|tokens| tokens.get(plugin_id).cloned());
    authorized(headers, expected.as_deref())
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
    let requested_plugin = plugin_id(&request.args).ok();
    if !requested_plugin
        .as_deref()
        .is_some_and(|plugin| authorized_plugin(&headers, &state.tokens, plugin))
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(PluginResponse {
                ok: false,
                result: None,
                error: Some("plugin host bridge authorization failed".to_string()),
            }),
        );
    }
    response(dispatch(&state.runtime, request.operation, request.args).await)
}

fn arg<T: serde::de::DeserializeOwned>(args: &Value, name: &str) -> Result<T, String> {
    serde_json::from_value(args.get(name).cloned().unwrap_or(Value::Null))
        .map_err(|error| format!("plugin host argument '{name}' is invalid: {error}"))
}

fn plugin_id(args: &Value) -> Result<String, String> {
    let id: String = arg(args, "plugin_id")?;
    let id = id.trim().to_string();
    if id.is_empty() {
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
                | "conversation.cancel"
                | "agent.submit"
                | "agent.wake"
                | "roles.list"
                | "event.emit"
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
            flow_status: Some("running".to_string()),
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

async fn conversation_state(
    runtime: &Arc<OpenAgentRuntime>,
    args: &Value,
) -> Result<Value, String> {
    let conv_id: String = arg(args, "conv_id")?;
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
        let branch_id = branches
            .iter()
            .find(|branch| branch.head_checkpoint_id == active_tip)
            .or_else(|| branches.first())
            .map(|branch| branch.id.clone());
        let durable = match active_tip {
            Some(checkpoint_id) => memory
                .get_checkpoint(checkpoint_id)
                .await
                .map_err(|error| error.to_string())?,
            None => memory
                .get_latest_checkpoint(conv_id.clone())
                .await
                .map_err(|error| error.to_string())?,
        };
        (title, workspace, role_id, branch_id, durable)
    };
    let live = runtime
        .state()
        .conversation_snapshots
        .lock()
        .await
        .get(&conv_id)
        .cloned();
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

async fn dispatch(
    runtime: &Arc<OpenAgentRuntime>,
    operation: String,
    args: Value,
) -> Result<Value, String> {
    let plugin = plugin_id(&args)?;
    if !allowed(&plugin, &operation) {
        return Err(format!(
            "plugin '{plugin}' cannot call host operation '{operation}'"
        ));
    }
    match operation.as_str() {
        "conversation.create" => create_conversation(runtime, &args).await,
        "conversation.state" => conversation_state(runtime, &args).await,
        "conversation.cancel" => {
            let conv_id: String = arg(&args, "conv_id")?;
            OpenAgentFacade::new(runtime.clone())
                .cancel_conversation(conv_id)
                .await?;
            Ok(json!({}))
        }
        "agent.submit" | "agent.wake" => {
            let request: AgentInputRequest =
                serde_json::from_value(args.get("request").cloned().unwrap_or(Value::Null))
                    .map_err(|error| format!("agent.submit request is invalid: {error}"))?;
            let conv_id = request.conv_id.clone();
            let outcome = OpenAgentFacade::new(runtime.clone())
                .submit_agent_input(request)
                .await?;
            let state =
                conversation_state(runtime, &json!({ "plugin_id": plugin, "conv_id": conv_id }))
                    .await?;
            Ok(json!({ "outcome": outcome, "state": state }))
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
            if name.trim().is_empty() || name.len() > 128 || name.starts_with("runtime.") {
                return Err("event.emit name is invalid or reserved".to_string());
            }
            let payload = args.get("payload").cloned().unwrap_or(Value::Null);
            runtime
                .state()
                .events
                .emit(&name, payload)
                .map_err(|error| error.to_string())?;
            Ok(json!({}))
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
    use super::{allowed, PluginBridgeConfig, BRIDGE_ENV_TOKEN};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex as StdMutex};

    #[test]
    fn bridge_exposes_the_same_capability_surface_to_every_package() {
        assert!(allowed("graph", "agent.submit"));
        assert!(allowed("chat-groups", "roles.list"));
        assert!(allowed("goal", "agent.wake"));
        assert!(allowed("demo", "conversation.create"));
        assert!(!allowed("demo", "filesystem.read"));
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
}
