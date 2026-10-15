//! Loopback-only API for driving a running debug build from a local coding agent.
//!
//! This deliberately calls the same runtime submission path as the webview. It is
//! compiled out of release builds, binds only to localhost, and requires the
//! per-process bearer token written beside the normal OpenAgent configuration.

use super::*;
use crate::checkpoint::{
    checkpoint_message_text, is_context_compaction_system_message, AgentMessageTag, CheckpointMeta,
    SerializableContent,
};
use axum::{
    extract::{Path as AxumPath, State as AxumState},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use openagent_protocol::{AgentInputRequest, ResumeInterruptRequest};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::SocketAddr, sync::Arc};

#[derive(Clone)]
struct DevApiState {
    runtime: Arc<OpenAgentRuntime>,
    token: Arc<str>,
}

#[derive(Serialize)]
struct DevApiManifest {
    version: u8,
    pid: u32,
    base_url: String,
    token: String,
}

#[derive(Deserialize)]
struct ChatRequest {
    text: String,
    #[serde(default)]
    conv_id: Option<String>,
    #[serde(default)]
    parent_checkpoint_id: Option<String>,
}

/// Package-relative staging directory for the committed MCP Apps fixture. The
/// black-box runner copies `tests/fixtures/mcp-app-demo/` here before seeding.
const MCP_APP_FIXTURE_DIR: &str = "mcp-app-fixture";
const MCP_APP_FIXTURE_SERVER_ID: &str = "mcp-app-fixture";
const MCP_APP_FIXTURE_TOOL: &str = "render_demo_app";

#[derive(Serialize)]
struct McpAppConversationDiagnostic {
    conv_id: String,
    server_id: String,
    tool_name: String,
    resource_uri: String,
    tool_use_id: String,
}

/// Optional body for the MCP Apps seeding route. `close` asks the fixture widget
/// to exercise the app-initiated `ui/request-close` teardown, which the
/// black-box scenario observes as the host hiding the mounted frame.
#[derive(Default, Deserialize)]
struct McpAppConversationRequest {
    #[serde(default)]
    close: bool,
}

const CONTEXT_COMPACTION_TRIGGER_TEXT: &str =
    "Context compaction diagnostic: confirm that this user message was processed after pre-flight context compaction.";

#[derive(Serialize)]
struct ContextCompactionDiagnosticResult {
    #[serde(flatten)]
    run: RunResult,
    configured_threshold_tokens: usize,
    seeded_estimated_tokens: usize,
    seeded_user_chars: usize,
    seeded_assistant_chars: usize,
}

#[derive(Deserialize)]
struct InterruptRequest {
    conv_id: String,
    interrupt_id: String,
    response: String,
}

/// Deliberately explicit raw snapshot replacement for replay and recovery
/// diagnostics. This API is only registered by the debug-only dev server.
#[derive(Deserialize)]
struct CheckpointReplacementRequest {
    data: CheckpointData,
    /// Must equal the checkpoint in the URL. This prevents a copied command
    /// from silently replacing a different durable record.
    confirm_checkpoint_id: String,
}

#[derive(Serialize)]
struct CheckpointReplacementResult {
    conv_id: String,
    checkpoint_id: String,
    phase: Option<CheckpointPhase>,
    message_count: usize,
    renderability: RenderabilityReport,
}

#[derive(Serialize)]
struct RunResult {
    conv_id: String,
    phase: Option<CheckpointPhase>,
    latest_checkpoint_id: Option<String>,
    assistant_text: Option<String>,
    tools: Vec<DevTool>,
    interrupt: Option<DevInterrupt>,
    trace_summary: Option<TraceSummary>,
}

#[derive(Serialize)]
struct DevTool {
    id: String,
    name: String,
    status: &'static str,
}

#[derive(Serialize, Clone)]
struct DevInterrupt {
    id: String,
    kind: &'static str,
    tool_name: String,
    arguments: serde_json::Value,
    fields: Vec<serde_json::Value>,
    suggested_response: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct TraceSummary {
    status: String,
    error: Option<String>,
    task_kind: String,
}

#[derive(Serialize)]
struct DiagnoseResult {
    conv_id: String,
    phase: Option<CheckpointPhase>,
    latest_checkpoint_id: Option<String>,
    compaction_boundaries: usize,
    tool_results_after_latest_boundary: usize,
    unresolved_tool_calls: Vec<String>,
    latest_provider_error: Option<String>,
    renderability: RenderabilityReport,
    warnings: Vec<String>,
}

#[derive(Serialize, Default)]
struct RenderabilityReport {
    checked_checkpoints: usize,
    self_contained_snapshots: usize,
    active_tip_checkpoint_id: Option<String>,
    active_tip_matches_a_branch_head: Option<bool>,
    errors: Vec<String>,
    warnings: Vec<String>,
}

struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    next_action: Option<&'static str>,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_request",
            message: message.into(),
            next_action: None,
        }
    }

    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: "missing or invalid bearer token".to_string(),
            next_action: None,
        }
    }

    fn not_interrupted() -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "not_interrupted",
            message: "Latest checkpoint is not interrupted".to_string(),
            next_action: Some("Run conversation <conv-id> to inspect the current phase."),
        }
    }

    fn no_conversation() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "conversation_not_found",
            message: "No checkpoint exists for this conversation".to_string(),
            next_action: Some(
                "Run a chat or an enabled package command first, or verify the conversation id.",
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(serde_json::json!({ "error": self.code, "message": self.message, "next_action": self.next_action }))).into_response()
    }
}

/// Start the agent-facing debug API and publish its ephemeral discovery record.
/// The process lifetime is the server lifetime, so a stale record is harmless:
/// clients must pass the health check before using it.
pub fn start_dev_api(runtime: Arc<OpenAgentRuntime>) -> Result<(), String> {
    let token = uuid::Uuid::new_v4().to_string();
    let state = DevApiState {
        runtime,
        token: Arc::from(token.as_str()),
    };

    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "failed to bind OpenAgent dev API to loopback");
                return;
            }
        };
        let address = match listener.local_addr() {
            Ok(address) => address,
            Err(error) => {
                tracing::warn!(%error, "failed to determine OpenAgent dev API address");
                return;
            }
        };
        if let Err(error) = write_manifest(address, &state.token).await {
            tracing::warn!(%error, "failed to publish OpenAgent dev API discovery record");
            return;
        }

        let router = Router::new()
            .route("/v1/health", get(health))
            .route("/v1/commands", get(agent_commands))
            .route("/v1/input/resolve", post(resolve_input_contract))
            .route("/v1/chat", post(chat))
            .route(
                "/v1/diagnostics/context-compaction",
                post(context_compaction_diagnostic),
            )
            .route(
                "/v1/diagnostics/mcp-app-conversation",
                post(mcp_app_conversation_diagnostic),
            )
            .route("/v1/interrupts", post(resume_interrupt))
            .route("/v1/conversations/{conv_id}/state", get(conversation_state))
            .route("/v1/conversations/{conv_id}/interrupts", get(interrupts))
            .route(
                "/v1/conversations/{conv_id}/interrupts/{interrupt_id}/approve",
                post(approve_interrupt),
            )
            .route(
                "/v1/conversations/{conv_id}/interrupts/{interrupt_id}/deny",
                post(deny_interrupt),
            )
            .route("/v1/conversations/{conv_id}/diagnose", get(diagnose))
            .route(
                "/v1/conversations/{conv_id}/renderability",
                get(renderability),
            )
            .route(
                "/v1/conversations/{conv_id}/checkpoints/{checkpoint_id}",
                axum::routing::put(replace_checkpoint),
            )
            .route("/v1/traces/{conv_id}", get(traces))
            .route("/v1/checkpoints/{conv_id}", get(checkpoints))
            .with_state(state);

        tracing::info!(address = %address, "OpenAgent dev API ready on loopback");
        if let Err(error) = axum::serve(listener, router).await {
            tracing::warn!(%error, "OpenAgent dev API stopped");
        }
    });
    Ok(())
}

async fn write_manifest(address: SocketAddr, token: &str) -> Result<(), String> {
    let path = crate::config::config_dir().join("dev-api.json");
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| error.to_string())?;
    }
    let manifest = DevApiManifest {
        version: 1,
        pid: std::process::id(),
        base_url: format!("http://{address}"),
        token: token.to_string(),
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| error.to_string())?;
    tokio::fs::write(path, bytes)
        .await
        .map_err(|error| error.to_string())
}

fn authorize(headers: &HeaderMap, state: &DevApiState) -> Result<(), ApiError> {
    let expected = format!("Bearer {}", state.token);
    match headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        Some(value) if value == expected => Ok(()),
        _ => Err(ApiError::unauthorized()),
    }
}

async fn health(
    AxumState(state): AxumState<DevApiState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    authorize(&headers, &state)?;
    Ok(Json(
        serde_json::json!({ "status": "ok", "pid": std::process::id() }),
    ))
}

async fn agent_commands(
    AxumState(state): AxumState<DevApiState>,
    headers: HeaderMap,
) -> Result<Json<Vec<openagent_protocol::CommandSpec>>, ApiError> {
    authorize(&headers, &state)?;
    Ok(Json(
        super::agent_commands_for_state(state.runtime.state()).await,
    ))
}

async fn resolve_input_contract(
    AxumState(state): AxumState<DevApiState>,
    headers: HeaderMap,
    Json(request): Json<ChatRequest>,
) -> Result<Json<openagent_protocol::ResolvedInput>, ApiError> {
    authorize(&headers, &state)?;
    openagent_protocol::resolve_input(&request.text)
        .map(Json)
        .map_err(|error| ApiError::bad_request(error.to_string()))
}

async fn chat(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    Json(request): Json<ChatRequest>,
) -> Result<Json<RunResult>, ApiError> {
    authorize(&headers, &api)?;
    if request.text.trim().is_empty() {
        return Err(ApiError::bad_request("text must not be empty"));
    }
    let conv_id = request
        .conv_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let branch_id = ensure_dev_conversation_branch(
        &api.runtime,
        &conv_id,
        "Debug API chat",
        request.parent_checkpoint_id.as_deref(),
    )
    .await?;
    OpenAgentFacade::new(api.runtime.clone())
        .submit_agent_input(AgentInputRequest {
            conv_id: conv_id.clone(),
            text: request.text,
            parent_checkpoint_id: request.parent_checkpoint_id,
            branch_id: Some(branch_id),
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        })
        .await
        .map_err(ApiError::bad_request)?;
    Ok(Json(run_result(&api.runtime, conv_id).await))
}

/// Seed an isolated conversation whose live stream carries a real MCP Apps tool
/// invocation. The runtime connects the staged fixture MCP server through the
/// normal stdio boundary, reads its `ui://` resource, and emits the same
/// `chat-tool-call`/`chat-tool-result` events a provider round would. A
/// committed black-box scenario can therefore verify the MCP App iframe
/// deterministically without a provider or a model turn.
async fn mcp_app_conversation_diagnostic(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    body: Option<Json<McpAppConversationRequest>>,
) -> Result<Json<McpAppConversationDiagnostic>, ApiError> {
    authorize(&headers, &api)?;
    let state = api.runtime.state();
    let close = body.map(|Json(request)| request.close).unwrap_or(false);

    let fixture = crate::config::config_dir()
        .join(MCP_APP_FIXTURE_DIR)
        .join("server.mjs");
    if !tokio::fs::try_exists(&fixture).await.unwrap_or(false) {
        return Err(ApiError::bad_request(format!(
            "the MCP Apps fixture is not staged at {}",
            fixture.display()
        )));
    }

    let conv_id = uuid::Uuid::new_v4().to_string();
    let title = if close {
        "MCP Apps diagnostic close"
    } else {
        "MCP Apps diagnostic"
    };
    ensure_dev_conversation_branch(&api.runtime, &conv_id, title, None).await?;

    let cfg: crate::config::McpServerConfig = serde_json::from_value(serde_json::json!({
        "id": MCP_APP_FIXTURE_SERVER_ID,
        "name": "OpenAgent MCP Apps fixture",
        "enabled": true,
        "transport": "stdio",
        "command": "bun",
        "args": [fixture.to_string_lossy()],
    }))
    .map_err(|error| ApiError::bad_request(error.to_string()))?;
    // The diagnostic fixture is a developer-authored server, not a plugin
    // process, so it spawns exactly as it always has and carries no policy.
    let handles =
        crate::mcp::connect_mcp_servers_for_runtime(state, std::slice::from_ref(&cfg), None);
    let mut arguments = serde_json::json!({ "label": "blackbox" });
    if close {
        arguments["close"] = serde_json::Value::Bool(true);
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut invocation = None;
    while invocation.is_none() && std::time::Instant::now() < deadline {
        invocation = crate::mcp::ui_invocation_for_tool(
            &handles,
            Some(conv_id.as_str()),
            MCP_APP_FIXTURE_TOOL,
            arguments.clone(),
            Vec::new(),
            None,
        )
        .await;
        if invocation.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    let invocation = invocation.ok_or_else(|| {
        ApiError::bad_request(format!(
            "the fixture MCP server at {} never exposed an MCP Apps tool",
            fixture.display()
        ))
    })?;

    // Keep the connection mounted so the widget's own `tools/call` requests
    // resolve through the same runtime boundary as a live conversation.
    state.mcp_join_handles.lock().await.extend(handles);

    let resource_uri = invocation.descriptor.resource_uri.clone();
    let tool_use_id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
    state
        .events
        .emit(
            "chat-response-started",
            serde_json::json!({ "conv_id": &conv_id }),
        )
        .ok();
    state
        .events
        .emit(
            "chat-tool-call",
            serde_json::json!({
                "conv_id": &conv_id,
                "tool_use_id": &tool_use_id,
                "name": MCP_APP_FIXTURE_TOOL,
                "args": &arguments,
                "mcp_ui": &invocation,
            }),
        )
        .ok();
    state
        .events
        .emit(
            "chat-tool-result",
            serde_json::json!({
                "conv_id": &conv_id,
                "tool_use_id": &tool_use_id,
                "name": MCP_APP_FIXTURE_TOOL,
                "result": "Rendered the OpenAgent MCP Apps demo widget.",
                "mcp_ui": &invocation,
            }),
        )
        .ok();

    Ok(Json(McpAppConversationDiagnostic {
        conv_id,
        server_id: MCP_APP_FIXTURE_SERVER_ID.to_string(),
        tool_name: MCP_APP_FIXTURE_TOOL.to_string(),
        resource_uri,
        tool_use_id,
    }))
}

/// Seed a complete, isolated checkpoint at the configured compaction size,
/// then submit a normal user message against that checkpoint. This deliberately
/// exercises pre-flight compaction through the same path as the product UI.
async fn context_compaction_diagnostic(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
) -> Result<Json<ContextCompactionDiagnosticResult>, ApiError> {
    authorize(&headers, &api)?;
    let state = api.runtime.state();
    let config = state.config.lock().await.clone();
    if !config.context_compaction_enabled {
        return Err(ApiError::bad_request(
            "context compaction is disabled in the running application configuration",
        ));
    }

    let threshold = config.context_compaction_threshold;
    let conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = ensure_dev_conversation_branch(
        &api.runtime,
        &conv_id,
        "Context compaction pre-flight diagnostic",
        None,
    )
    .await?;
    let seed = build_context_compaction_seed(threshold, CONTEXT_COMPACTION_TRIGGER_TEXT);
    let seeded_estimated_tokens = crate::context_compaction::estimate_tokens(
        &checkpoint_agent_messages(&seed.messages),
        CONTEXT_COMPACTION_TRIGGER_TEXT,
    );
    let seeded_user_chars = seed
        .messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| checkpoint_message_text(&message.content).chars().count())
        .unwrap_or_default();
    let seeded_assistant_chars = seed
        .messages
        .iter()
        .find(|message| message.role == "assistant")
        .map(|message| checkpoint_message_text(&message.content).chars().count())
        .unwrap_or_default();
    let seed_checkpoint_id = uuid::Uuid::new_v4().to_string();
    let metadata = serde_json::to_string(&CheckpointMetadataFields {
        step: 1,
        tools_used: Vec::new(),
        turn: None,
    })
    .map_err(|error| ApiError::bad_request(error.to_string()))?;
    {
        let memory = state.conversation_memory.lock().await;
        let Some(memory) = memory.as_ref() else {
            return Err(ApiError::bad_request("Conversation storage is unavailable"));
        };
        memory
            .create_checkpoint(
                conv_id.clone(),
                seed_checkpoint_id.clone(),
                None,
                metadata,
                &seed,
            )
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        memory
            .set_branch_head(branch_id.clone(), seed_checkpoint_id.clone())
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        memory
            .set_active_branch_tip(conv_id.clone(), seed_checkpoint_id.clone())
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    }

    OpenAgentFacade::new(api.runtime.clone())
        .submit_agent_input(AgentInputRequest {
            conv_id: conv_id.clone(),
            text: CONTEXT_COMPACTION_TRIGGER_TEXT.to_string(),
            parent_checkpoint_id: Some(seed_checkpoint_id),
            branch_id: Some(branch_id),
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        })
        .await
        .map_err(ApiError::bad_request)?;

    Ok(Json(ContextCompactionDiagnosticResult {
        run: run_result(&api.runtime, conv_id).await,
        configured_threshold_tokens: threshold,
        seeded_estimated_tokens,
        seeded_user_chars,
        seeded_assistant_chars,
    }))
}

fn build_context_compaction_seed(threshold_tokens: usize, pending_text: &str) -> CheckpointData {
    let total_random_chars = threshold_tokens.saturating_mul(4).max(2);
    let user_chars = total_random_chars / 2;
    let assistant_chars = total_random_chars - user_chars;
    let now = now_millis();
    let make_message = |role: &str, text: String| CheckpointMessage {
        provider_state: None,
        id: uuid::Uuid::new_v4().to_string(),
        role: role.to_string(),
        content: vec![SerializableContent::Text { text }],
        items: None,
        status: crate::checkpoint::CheckpointMessageStatus::default(),
        timestamp: now,
        first_token_at: None,
        completed_at: Some(now),
        tags: Vec::new(),
        plugin_tags: Vec::new(),
        plugin_user_visible: true,
        plugin_model_visible: true,
        metadata: None,
    };
    let mut seed = CheckpointData {
        // plan_compaction requires at least three historical provider messages.
        // The diagnostic marker is intentionally small; the two requested text
        // records carry the random threshold-sized payload.
        messages: vec![
            make_message(
                "system",
                "Development-only context compaction threshold diagnostic seed.".to_string(),
            ),
            make_message("user", random_text(user_chars)),
            make_message("assistant", random_text(assistant_chars)),
        ],
        file_change_ids: Vec::new(),
        phase: Some(CheckpointPhase::FinalCompleted),
        flow: None,
    };

    // Serialized message envelopes affect the same estimate used by runtime.
    // Normally the initial allocation already exceeds the threshold; retain a
    // guard so changes to serialization cannot make this diagnostic flaky.
    while crate::context_compaction::estimate_tokens(
        &checkpoint_agent_messages(&seed.messages),
        pending_text,
    ) < threshold_tokens
    {
        if let Some(SerializableContent::Text { text }) = seed.messages[1].content.first_mut() {
            text.push_str(&random_text(64));
        }
    }
    seed
}

fn random_text(char_count: usize) -> String {
    let mut output = String::with_capacity(char_count);
    while output.len() < char_count {
        output.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    output.truncate(char_count);
    output
}

/// The webview creates its conversation and initial visible branch before it
/// sends a chat request. The loopback API bypasses that UI layer, so it must
/// establish the same durable ownership before writing checkpoints.
async fn ensure_dev_conversation_branch(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: &str,
    title: &str,
    forked_from_checkpoint_id: Option<&str>,
) -> Result<String, ApiError> {
    let state = runtime.state();
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let memory = state.conversation_memory.lock().await;
    let Some(memory) = memory.as_ref() else {
        return Err(ApiError::bad_request("Conversation storage is unavailable"));
    };

    if memory
        .get_conversation(conv_id.to_string())
        .await
        .map_err(|error| ApiError::bad_request(error.to_string()))?
        .is_none()
    {
        let now = now_secs();
        memory
            .create_conversation(ConversationMeta {
                id: conv_id.to_string(),
                title: title.to_string(),
                workspace,
                created_at: now,
                updated_at: now,
                pinned: false,
                is_last_active: false,
                parent_conv_id: None,
                compacted_from_conv_id: None,
                flow_kind: Some("debug_api".to_string()),
                flow_status: Some("running".to_string()),
                role_id: None,
            })
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    }

    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    if forked_from_checkpoint_id.is_none() {
        if let Some(active_tip) = memory
            .get_active_branch_tip(conv_id.to_string())
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?
        {
            if let Some(branch) = branches
                .iter()
                .find(|branch| branch.head_checkpoint_id.as_deref() == Some(active_tip.as_str()))
            {
                return Ok(branch.id.clone());
            }
        }
        if let Some(branch) = branches.last() {
            return Ok(branch.id.clone());
        }
    }

    let now = now_secs();
    let branch_id = uuid::Uuid::new_v4().to_string();
    memory
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: conv_id.to_string(),
            parent_branch_id: None,
            forked_from_checkpoint_id: forked_from_checkpoint_id.map(str::to_string),
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(branch_id)
}

async fn resume_interrupt(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    Json(request): Json<InterruptRequest>,
) -> Result<Json<RunResult>, ApiError> {
    authorize(&headers, &api)?;
    validate_interrupt_response(
        &api.runtime,
        &request.conv_id,
        &request.interrupt_id,
        &request.response,
    )
    .await?;
    resume(
        &api.runtime,
        request.conv_id.clone(),
        request.interrupt_id,
        request.response,
    )
    .await?;
    Ok(Json(run_result(&api.runtime, request.conv_id).await))
}

async fn conversation_state(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<RunResult>, ApiError> {
    authorize(&headers, &api)?;
    Ok(Json(run_result(&api.runtime, conv_id).await))
}

async fn interrupts(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<Vec<DevInterrupt>>, ApiError> {
    authorize(&headers, &api)?;
    let (_, snapshot) = latest_snapshot(&api.runtime, &conv_id).await;
    Ok(Json(
        snapshot.as_ref().map(interrupts_from).unwrap_or_default(),
    ))
}

async fn approve_interrupt(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath((conv_id, interrupt_id)): AxumPath<(String, String)>,
) -> Result<Json<RunResult>, ApiError> {
    authorize(&headers, &api)?;
    let response = r#"{"values":{"approved":true}}"#.to_string();
    validate_interrupt_response(&api.runtime, &conv_id, &interrupt_id, &response).await?;
    resume(&api.runtime, conv_id.clone(), interrupt_id, response).await?;
    Ok(Json(run_result(&api.runtime, conv_id).await))
}

async fn deny_interrupt(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath((conv_id, interrupt_id)): AxumPath<(String, String)>,
) -> Result<Json<RunResult>, ApiError> {
    authorize(&headers, &api)?;
    let response = r#"{"values":{"approved":false}}"#.to_string();
    validate_interrupt_response(&api.runtime, &conv_id, &interrupt_id, &response).await?;
    resume(&api.runtime, conv_id.clone(), interrupt_id, response).await?;
    Ok(Json(run_result(&api.runtime, conv_id).await))
}

async fn traces(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<Vec<TaskTrace>>, ApiError> {
    authorize(&headers, &api)?;
    Ok(Json(traces_for(&api.runtime, &conv_id).await))
}

async fn checkpoints(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<Vec<crate::checkpoint::RenderableCheckpoint>>, ApiError> {
    authorize(&headers, &api)?;
    let state = api.runtime.state();
    get_renderable_checkpoints(state, conv_id)
        .await
        .map(Json)
        .map_err(ApiError::bad_request)
}

async fn diagnose(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<DiagnoseResult>, ApiError> {
    authorize(&headers, &api)?;
    let (meta, snapshot) = latest_snapshot(&api.runtime, &conv_id).await;
    let snapshot = snapshot.ok_or_else(ApiError::no_conversation)?;
    let boundaries = context_compaction_boundary_indices(&snapshot);
    let boundary = boundaries.last().copied().unwrap_or(0);
    let tool_results_after_latest_boundary = snapshot.messages[boundary..]
        .iter()
        .filter(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, SerializableContent::ToolResult { .. }))
        })
        .count();
    let pending = interrupts_from(&snapshot)
        .into_iter()
        .map(|item| item.id)
        .collect::<Vec<_>>();
    let traces = traces_for(&api.runtime, &conv_id).await;
    let renderability = renderability_for(&api.runtime, &conv_id).await;
    let latest_provider_error = traces.iter().find_map(|trace| trace.error.clone());
    let mut warnings = Vec::new();
    let compaction_tasks = traces
        .iter()
        .filter(|trace| trace.task_kind.contains("compaction"))
        .count();
    if compaction_tasks >= 2 {
        warnings.push(format!(
            "{compaction_tasks} context-compaction tasks occurred in this conversation."
        ));
    }
    if boundaries.len() > 1 && tool_results_after_latest_boundary == 0 {
        warnings.push("Multiple durable compaction boundaries exist with no tool result after the latest boundary; inspect runtime history projection.".to_string());
    }
    if !pending.is_empty() {
        warnings.push(
            "Unresolved tool calls require approve, deny, or answer before the turn can continue."
                .to_string(),
        );
    }
    warnings.extend(
        renderability
            .errors
            .iter()
            .map(|error| format!("Checkpoint rendering error: {error}")),
    );
    warnings.extend(
        renderability
            .warnings
            .iter()
            .map(|warning| format!("Checkpoint rendering warning: {warning}")),
    );
    Ok(Json(DiagnoseResult {
        conv_id,
        phase: snapshot.phase,
        latest_checkpoint_id: meta.map(|meta| meta.checkpoint_id),
        compaction_boundaries: boundaries.len(),
        tool_results_after_latest_boundary,
        unresolved_tool_calls: pending,
        latest_provider_error,
        renderability,
        warnings,
    }))
}

fn context_compaction_boundary_indices(snapshot: &CheckpointData) -> Vec<usize> {
    snapshot
        .messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let tagged = message.tags.contains(&AgentMessageTag::ContextCompaction);
            let inline_user_boundary = message.role == "user"
                && message.content.iter().any(|content| {
                    matches!(content, SerializableContent::Text { text } if is_context_compaction_system_message(text))
                });
            (tagged && (message.role == "system" || inline_user_boundary)).then_some(index)
        })
        .collect()
}

async fn renderability(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<RenderabilityReport>, ApiError> {
    authorize(&headers, &api)?;
    Ok(Json(renderability_for(&api.runtime, &conv_id).await))
}

/// Replace one complete checkpoint snapshot for a reproducible debug replay.
/// Keep this behind the authenticated loopback-only development API: normal
/// product code must continue to treat checkpoints as user data.
async fn replace_checkpoint(
    AxumState(api): AxumState<DevApiState>,
    headers: HeaderMap,
    AxumPath((conv_id, checkpoint_id)): AxumPath<(String, String)>,
    Json(request): Json<CheckpointReplacementRequest>,
) -> Result<Json<CheckpointReplacementResult>, ApiError> {
    authorize(&headers, &api)?;
    if request.confirm_checkpoint_id != checkpoint_id {
        return Err(ApiError::bad_request(
            "confirm_checkpoint_id must exactly match the checkpoint in the URL",
        ));
    }

    let state = api.runtime.state();
    {
        let memory = state.conversation_memory.lock().await;
        let Some(memory) = memory.as_ref() else {
            return Err(ApiError::no_conversation());
        };
        let Some((meta, _)) = memory
            .get_checkpoint(checkpoint_id.clone())
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?
        else {
            return Err(ApiError::no_conversation());
        };
        if meta.thread_id != conv_id {
            return Err(ApiError::bad_request(
                "checkpoint does not belong to the requested conversation",
            ));
        }
        memory
            .update_checkpoint_data(checkpoint_id.clone(), &request.data)
            .await
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    }

    // The cache is a projection of the selected tip. Refresh it only when the
    // edited checkpoint is that tip, so a subsequent resume uses the edited
    // durable state while other branch selections remain untouched.
    if get_active_branch_tip(state, conv_id.clone())
        .await
        .map_err(ApiError::bad_request)?
        .as_deref()
        == Some(checkpoint_id.as_str())
    {
        state
            .conversation_snapshots
            .lock()
            .await
            .insert(conv_id.clone(), request.data.clone());
        state.conversation_histories.lock().await.insert(
            conv_id.clone(),
            checkpoint_agent_messages(&request.data.messages),
        );
    }

    let renderability = renderability_for(&api.runtime, &conv_id).await;
    Ok(Json(CheckpointReplacementResult {
        conv_id,
        checkpoint_id,
        phase: request.data.phase,
        message_count: request.data.messages.len(),
        renderability,
    }))
}

async fn run_result(runtime: &Arc<OpenAgentRuntime>, conv_id: String) -> RunResult {
    let (meta, snapshot) = latest_snapshot(runtime, &conv_id).await;
    let traces = traces_for(runtime, &conv_id).await;
    let tools = snapshot.as_ref().map(tool_states).unwrap_or_default();
    let interrupt = snapshot
        .as_ref()
        .and_then(|snapshot| interrupts_from(snapshot).into_iter().next());
    let assistant_text = snapshot.as_ref().and_then(latest_assistant_text);
    let phase = snapshot.as_ref().and_then(|snapshot| snapshot.phase);
    let trace_summary = traces.first().map(|trace| TraceSummary {
        status: trace.status.clone(),
        error: trace.error.clone(),
        task_kind: trace.task_kind.clone(),
    });
    RunResult {
        conv_id,
        phase,
        latest_checkpoint_id: meta.map(|meta| meta.checkpoint_id),
        assistant_text,
        tools,
        interrupt,
        trace_summary,
    }
}

async fn latest_snapshot(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: &str,
) -> (Option<CheckpointMeta>, Option<CheckpointData>) {
    let state = runtime.state();
    let memory = state.conversation_memory.lock().await;
    if let Some(memory) = memory.as_ref() {
        if let Ok(Some((meta, snapshot))) = memory.get_latest_checkpoint(conv_id.to_string()).await
        {
            return (Some(meta), Some(snapshot));
        }
    }
    drop(memory);
    let snapshot = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .cloned();
    (None, snapshot)
}

async fn renderability_for(runtime: &Arc<OpenAgentRuntime>, conv_id: &str) -> RenderabilityReport {
    let state = runtime.state();
    let checkpoints = get_renderable_checkpoints(state, conv_id.to_string())
        .await
        .unwrap_or_default();
    let active_tip_checkpoint_id = get_active_branch_tip(state, conv_id.to_string())
        .await
        .ok()
        .flatten();
    let branches = get_branches(state, conv_id.to_string())
        .await
        .unwrap_or_default();
    let active_tip_matches_a_branch_head = active_tip_checkpoint_id.as_ref().map(|tip| {
        branches
            .iter()
            .any(|branch| branch.head_checkpoint_id.as_deref() == Some(tip))
    });
    let mut report = RenderabilityReport {
        checked_checkpoints: checkpoints.len(),
        active_tip_checkpoint_id: active_tip_checkpoint_id.clone(),
        active_tip_matches_a_branch_head,
        ..Default::default()
    };
    let by_id = checkpoints
        .iter()
        .map(|checkpoint| (&checkpoint.meta.checkpoint_id, checkpoint))
        .collect::<std::collections::HashMap<_, _>>();
    for checkpoint in &checkpoints {
        let id = &checkpoint.meta.checkpoint_id;
        let records = &checkpoint.data.messages;
        let parent = checkpoint
            .meta
            .parent_checkpoint_id
            .as_ref()
            .and_then(|parent_id| by_id.get(parent_id));
        if checkpoint.meta.parent_checkpoint_id.is_some() && parent.is_none() {
            report.errors.push(format!(
                "{id}: parent checkpoint is not present in the renderable checkpoint set"
            ));
        }
        if parent.is_none()
            || records.len() >= parent.map(|parent| parent.data.messages.len()).unwrap_or(0)
        {
            report.self_contained_snapshots += 1;
        }
        let visible = records
            .iter()
            .filter(|record| record.role != "system")
            .collect::<Vec<_>>();
        let mut ids = HashSet::new();
        for record in &visible {
            if record.id.is_empty() {
                report
                    .errors
                    .push(format!("{id}: visible message has an empty id"));
            }
            if !ids.insert(record.id.as_str()) {
                report.errors.push(format!(
                    "{id}: duplicate visible message id {} would break keyed rendering",
                    record.id
                ));
            }
        }
        let tool_calls = records
            .iter()
            .flat_map(|record| record.content.iter())
            .filter_map(|content| match content {
                SerializableContent::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        for record in records {
            for tool_use_id in record.content.iter().filter_map(|content| match content {
                SerializableContent::ToolResult { tool_use_id, .. } => Some(tool_use_id),
                _ => None,
            }) {
                if !tool_calls.contains(tool_use_id.as_str()) {
                    report.warnings.push(format!("{id}: tool result {tool_use_id} has no matching tool call; frontend renders it as a standalone record"));
                }
            }
        }
        for (index, _) in records.iter().enumerate().filter(|(_, record)| {
            record.role == "system" && record.tags.contains(&AgentMessageTag::ContextCompaction)
        }) {
            let replayed = records.get(index + 1).is_some_and(|next| {
                next.role == "user" && next.tags.contains(&AgentMessageTag::ContextCompaction)
            });
            if !replayed {
                report.errors.push(format!("{id}: compaction system boundary lacks the immediately following tagged user replay"));
            }
        }
        for (index, record) in records.iter().enumerate().filter(|(_, record)| {
            record.role == "user" && record.tags.contains(&AgentMessageTag::ContextCompaction)
        }) {
            let is_inline_boundary = record.content.iter().any(|content| {
                matches!(content, SerializableContent::Text { text } if is_context_compaction_system_message(text))
            });
            let is_legacy_replay = index > 0
                && records[index - 1].role == "system"
                && records[index - 1]
                    .tags
                    .contains(&AgentMessageTag::ContextCompaction);
            if !is_inline_boundary && !is_legacy_replay {
                report.errors.push(format!(
                    "{id}: tagged compaction user boundary lacks compacted context"
                ));
            }
        }
    }
    if let Some(tip) = active_tip_checkpoint_id {
        if !by_id.contains_key(&tip) {
            // Live tool UI can select a hidden recovery tip. Validate through
            // the same ancestry/ownership boundary as desktop and remote views.
            if let Err(error) = get_checkpoint_view(state, conv_id.to_string(), None).await {
                report.errors.push(format!(
                    "active tip {tip} cannot produce a product checkpoint view: {error}"
                ));
            }
        }
        if report.active_tip_matches_a_branch_head == Some(false) {
            report.warnings.push(format!("active tip {tip} does not match any branch head; restoration uses the active tip while branch navigation may show a different head"));
        }
    }
    report
}

fn tool_states(snapshot: &CheckpointData) -> Vec<DevTool> {
    let resolved = snapshot
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            SerializableContent::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    snapshot
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            SerializableContent::ToolUse { id, name, .. } => Some(DevTool {
                id: id.clone(),
                name: name.clone(),
                status: if resolved.contains(id.as_str()) {
                    "completed"
                } else {
                    "pending"
                },
            }),
            _ => None,
        })
        .collect()
}

fn interrupts_from(snapshot: &CheckpointData) -> Vec<DevInterrupt> {
    if snapshot.phase != Some(CheckpointPhase::Interrupted) {
        return Vec::new();
    }
    let resolved = snapshot
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            SerializableContent::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    snapshot
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            SerializableContent::ToolUse {
                id, name, input, ..
            } if !resolved.contains(id.as_str()) => {
                let (kind, fields, suggested_response) = if name == "ask_user" {
                    let fields = serde_json::from_value::<AskUserArgs>(input.clone())
                        .ok()
                        .and_then(|args| serde_json::to_value(args.fields).ok())
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default();
                    ("ask_user", fields, None)
                } else if name == "render_mermaid" {
                    // Mermaid is rendered by the frontend and must never be
                    // surfaced as a tool-approval interrupt.  The frontend
                    // submits the rendered result directly, after which the
                    // runtime resumes the interrupted turn.
                    ("render_mermaid", Vec::new(), None)
                } else {
                    (
                        "tool_approval",
                        vec![serde_json::json!({"name":"approved","type":"confirm"})],
                        Some(serde_json::json!({"values":{"approved":true}})),
                    )
                };
                Some(DevInterrupt {
                    id: id.clone(),
                    kind,
                    tool_name: name.clone(),
                    arguments: input.clone(),
                    fields,
                    suggested_response,
                })
            }
            _ => None,
        })
        .collect()
}

fn latest_assistant_text(snapshot: &CheckpointData) -> Option<String> {
    snapshot
        .messages
        .iter()
        .rev()
        .find_map(|message| {
            (message.role == "assistant").then(|| checkpoint_message_text(&message.content))
        })
        .filter(|text| !text.is_empty())
}

async fn validate_interrupt_response(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: &str,
    interrupt_id: &str,
    response: &str,
) -> Result<(), ApiError> {
    let (_, snapshot) = latest_snapshot(runtime, conv_id).await;
    let Some(snapshot) = snapshot else {
        return Err(ApiError::not_interrupted());
    };
    let interrupt = interrupts_from(&snapshot)
        .into_iter()
        .find(|item| item.id == interrupt_id)
        .ok_or_else(ApiError::not_interrupted)?;
    let value: serde_json::Value = serde_json::from_str(response)
        .map_err(|_| ApiError::bad_request("Invalid interrupt response: expected JSON object"))?;
    if interrupt.kind == "tool_approval"
        && value
            .pointer("/values/approved")
            .and_then(serde_json::Value::as_bool)
            .is_none()
    {
        return Err(ApiError::bad_request(
            "Invalid approval response: expected {\"values\":{\"approved\":boolean}}",
        ));
    }
    if interrupt.kind == "ask_user"
        && !value
            .get("cancelled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        && !value
            .get("values")
            .is_some_and(serde_json::Value::is_object)
    {
        return Err(ApiError::bad_request(
            "Invalid answer response: expected {\"values\":{...}} or {\"cancelled\":true}",
        ));
    }
    Ok(())
}

async fn resume(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: String,
    interrupt_id: String,
    response: String,
) -> Result<(), ApiError> {
    OpenAgentFacade::new(runtime.clone())
        .resume_interrupt(ResumeInterruptRequest {
            conv_id,
            interrupt_id,
            response,
            branch_id: None,
            assistant_message_id: uuid::Uuid::new_v4().to_string(),
            model_binding: None,
        })
        .await
        .map_err(ApiError::bad_request)
}

async fn traces_for(runtime: &Arc<OpenAgentRuntime>, conv_id: &str) -> Vec<TaskTrace> {
    let state = runtime.state();
    let memory = state.conversation_memory.lock().await;
    let Some(memory) = memory.as_ref() else {
        return Vec::new();
    };
    memory
        .get_conversation_task_traces(conv_id.to_owned(), 200)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::{CheckpointMessage, CheckpointMessageStatus};

    #[tokio::test]
    async fn renderability_accepts_hidden_recovery_tips_and_rejects_invalid_ancestry() {
        let root = tempfile::tempdir().unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .sqlite_store(root.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        create_conversation(
            runtime.state(),
            "conversation".into(),
            "Recovery".into(),
            String::new(),
            None,
            None,
        )
        .await
        .unwrap();
        {
            let guard = runtime.state().conversation_memory.lock().await;
            let memory = guard.as_ref().unwrap();
            for (id, parent, phase) in [
                ("visible", None, CheckpointPhase::FinalCompleted),
                (
                    "recovery",
                    Some("visible"),
                    CheckpointPhase::BeforeCompletion,
                ),
                ("initial", None, CheckpointPhase::BeforeCompletion),
            ] {
                memory
                    .create_checkpoint(
                        "conversation".into(),
                        id.into(),
                        parent.map(str::to_owned),
                        "{}".into(),
                        &CheckpointData {
                            messages: Vec::new(),
                            file_change_ids: Vec::new(),
                            phase: Some(phase),
                            flow: None,
                        },
                    )
                    .await
                    .unwrap();
            }
        }
        for tip in ["recovery", "initial"] {
            runtime
                .state()
                .conversation_memory
                .lock()
                .await
                .as_ref()
                .unwrap()
                .set_active_branch_tip("conversation".into(), tip.into())
                .await
                .unwrap();
            assert!(renderability_for(&runtime, "conversation")
                .await
                .errors
                .is_empty());
        }
        let conn = rusqlite::Connection::open(root.path().join("messages.db")).unwrap();
        conn.execute(
            "UPDATE conversations SET active_tip_checkpoint_id='recovery' WHERE id='conversation'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE checkpoints SET parent_checkpoint_id='recovery' WHERE checkpoint_id='recovery'",
            [],
        )
        .unwrap();
        assert!(renderability_for(&runtime, "conversation")
            .await
            .errors
            .iter()
            .any(|error| error.contains("cycle")));
        conn.execute("UPDATE checkpoints SET parent_checkpoint_id='outside-conversation' WHERE checkpoint_id='recovery'", []).unwrap();
        assert!(renderability_for(&runtime, "conversation")
            .await
            .errors
            .iter()
            .any(|error| error.contains("outside this conversation")));
    }

    #[test]
    fn context_compaction_seed_matches_runtime_threshold() {
        let threshold = 1_000;
        let seed = build_context_compaction_seed(threshold, CONTEXT_COMPACTION_TRIGGER_TEXT);
        let messages = checkpoint_agent_messages(&seed.messages);

        assert_eq!(messages.len(), 3);
        assert!(
            crate::context_compaction::estimate_tokens(&messages, CONTEXT_COMPACTION_TRIGGER_TEXT)
                >= threshold
        );
        assert!(crate::context_compaction::plan_compaction(
            &messages,
            CONTEXT_COMPACTION_TRIGGER_TEXT,
            threshold,
        )
        .is_some());
    }

    #[test]
    fn context_compaction_seed_text_is_random_and_exact_length() {
        let first = random_text(65);
        let second = random_text(65);

        assert_eq!(first.chars().count(), 65);
        assert_eq!(second.chars().count(), 65);
        assert_ne!(first, second);
    }

    #[test]
    fn compaction_diagnosis_counts_legacy_and_inline_user_boundaries() {
        let tagged = |role: &str, text: &str| CheckpointMessage {
            provider_state: None,
            id: uuid::Uuid::new_v4().to_string(),
            role: role.to_string(),
            content: vec![SerializableContent::Text {
                text: text.to_string(),
            }],
            items: None,
            status: CheckpointMessageStatus::default(),
            timestamp: 1,
            first_token_at: None,
            completed_at: None,
            tags: vec![AgentMessageTag::ContextCompaction],
            plugin_tags: Vec::new(),
            plugin_user_visible: true,
            plugin_model_visible: true,
            metadata: None,
        };
        let snapshot = CheckpointData {
            messages: vec![
                tagged("system", "legacy summary"),
                tagged("user", "legacy replay"),
                tagged("user", "## Compacted Conversation Context\n\nnew summary"),
            ],
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::FinalCompleted),
            flow: None,
        };

        assert_eq!(context_compaction_boundary_indices(&snapshot), vec![0, 2]);
    }

    #[test]
    fn pending_tool_call_has_a_safe_approval_payload() {
        let snapshot = CheckpointData {
            messages: vec![CheckpointMessage {
                provider_state: None,
                id: "assistant".to_string(),
                role: "assistant".to_string(),
                content: vec![SerializableContent::ToolUse {
                    id: "call_1".to_string(),
                    call_id: None,
                    name: "read_file".to_string(),
                    input: serde_json::json!({"url":"https://example.com"}),
                    signature: None,
                    additional_params: None,
                }],
                items: None,
                status: CheckpointMessageStatus::default(),
                timestamp: 1,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::Interrupted),
            flow: None,
        };
        let interrupt = interrupts_from(&snapshot).pop().expect("pending tool call");
        assert_eq!(interrupt.kind, "tool_approval");
        assert_eq!(interrupt.id, "call_1");
        assert_eq!(
            interrupt.suggested_response,
            Some(serde_json::json!({"values":{"approved":true}}))
        );
        assert_eq!(tool_states(&snapshot)[0].status, "pending");
    }

    #[test]
    fn pending_mermaid_call_is_frontend_interrupt_not_approval() {
        let snapshot = CheckpointData {
            messages: vec![CheckpointMessage {
                provider_state: None,
                id: "assistant".to_string(),
                role: "assistant".to_string(),
                content: vec![SerializableContent::ToolUse {
                    id: "mermaid_1".to_string(),
                    call_id: None,
                    name: "render_mermaid".to_string(),
                    input: serde_json::json!({"source":"flowchart LR\nA-->B"}),
                    signature: None,
                    additional_params: None,
                }],
                items: None,
                status: CheckpointMessageStatus::default(),
                timestamp: 1,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::Interrupted),
            flow: None,
        };
        let interrupt = interrupts_from(&snapshot)
            .pop()
            .expect("pending Mermaid call");
        assert_eq!(interrupt.kind, "render_mermaid");
        assert!(interrupt.fields.is_empty());
        assert!(interrupt.suggested_response.is_none());
    }
}
