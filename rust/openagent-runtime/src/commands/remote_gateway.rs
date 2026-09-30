//! Authenticated web gateway for paired remote devices.
//!
//! TLS termination is intentionally left to a local trusted proxy or private
//! overlay (for example Tailscale Serve). Direct LAN requests are rejected
//! unless explicitly enabled, and workspace execution is forwarded to the
//! existing per-workspace process instead of mutating `current_workspace`.

use super::*;
use crate::checkpoint::CheckpointMessage;
#[cfg(debug_assertions)]
use axum::extract::{
    ws::{Message as WebSocketMessage, WebSocket, WebSocketUpgrade},
    FromRequestParts,
};
#[cfg(debug_assertions)]
use axum::http::Uri;
use axum::{
    body::Body,
    extract::{
        ConnectInfo, DefaultBodyLimit, Path as AxumPath, Query, Request, State as AxumState,
    },
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware,
    middleware::Next,
    response::{sse::Event, IntoResponse, Redirect, Response, Sse},
    routing::{get, post},
    Json, Router,
};
#[cfg(debug_assertions)]
use futures::{SinkExt, StreamExt};
use openagent_protocol::{AgentInputRequest, ChatModelBinding, ResumeInterruptRequest};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex};
#[cfg(debug_assertions)]
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as TungsteniteMessage};
use tokio_util::io::ReaderStream;

use super::workspace::{
    send_remote_workspace_action, workspace_identity, RemoteAttachmentInput, RemoteWorkspaceAction,
};

const GATEWAY_PORT: u16 = 32_123;
#[cfg(debug_assertions)]
const DEFAULT_VITE_DEV_ORIGIN: &str = "http://127.0.0.1:14221";
const SESSION_COOKIE: &str = "openagent_remote_session";
const SESSION_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);
static GATEWAY: OnceLock<GatewayState> = OnceLock::new();
static REMOTE_ACTIVE_CONVERSATIONS: OnceLock<Arc<Mutex<HashSet<String>>>> = OnceLock::new();

#[derive(Clone)]
struct GatewayState {
    runtime: Arc<OpenAgentRuntime>,
    headless_token_hash: Option<String>,
    workspace_authorization: WorkspaceAuthorization,
    allow_browser_api: bool,
    require_remote_enabled: bool,
    allow_lan_access: Option<bool>,
    pairing_lock: Arc<Mutex<()>>,
    sessions: Arc<Mutex<HashMap<String, GatewaySession>>>,
    failed_pairings: Arc<Mutex<VecDeque<Instant>>>,
    asset_grants: Arc<Mutex<HashMap<String, RemoteAssetGrant>>>,
    harness_runs: Arc<Mutex<HashMap<String, HarnessRunRecord>>>,
    harness_idempotency: Arc<Mutex<HashMap<String, String>>>,
    harness_sessions: Arc<Mutex<HashSet<String>>>,
    draining: Arc<AtomicBool>,
}

#[derive(Clone)]
enum WorkspaceAuthorization {
    RemoteConfig,
    Fixed(Arc<Vec<String>>),
    RuntimeSelected,
}

/// Runtime options for an embedded, authenticated HTTP gateway. Desktop callers
/// use [`start_remote_gateway`]; headless hosts use these options to bind an
/// ephemeral loopback port without changing the user's Remote Gateway settings.
#[derive(Clone, Debug)]
pub struct RemoteGatewayOptions {
    pub listen: SocketAddr,
    pub bearer_token: String,
    pub workspace_authorization: HeadlessWorkspaceAuthorization,
    pub expose_product_api: bool,
}

/// Workspace boundary for a loopback headless gateway. External harnesses use
/// a fixed canonical allowlist, while the supervised desktop server follows
/// the workspace selected by its Runtime.
#[derive(Clone, Debug)]
pub enum HeadlessWorkspaceAuthorization {
    Fixed(Vec<String>),
    RuntimeSelected,
}

/// A running headless gateway. Dropping the handle does not stop the server;
/// callers should invoke [`RemoteGatewayHandle::shutdown`] for a clean exit.
pub struct RemoteGatewayHandle {
    local_addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl RemoteGatewayHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.task.await;
    }
}

#[derive(Clone)]
struct GatewaySession {
    csrf: String,
    expires_at: Instant,
}

#[derive(Clone)]
struct RemoteAssetGrant {
    file: PathBuf,
    expires_at: Instant,
}

#[derive(Clone)]
struct HarnessRunRecord {
    session_id: String,
    created_at: i64,
    user_message_id: String,
    assistant_message_id: String,
}

#[derive(Serialize)]
pub struct RemoteGatewayStatus {
    pub enabled: bool,
    pub url: String,
    pub lan_url: Option<String>,
    pub pairing_code: String,
}

#[derive(Deserialize)]
struct PairRequest {
    code: String,
}

#[derive(Serialize)]
struct SessionResponse {
    csrf: String,
    protocol_version: u32,
}

#[derive(Serialize)]
struct RemoteWorkspace {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct WorkspaceFilesQuery {
    query: Option<String>,
}

#[derive(Serialize)]
struct RemotePreferences {
    theme: String,
    language: String,
    message_layout: String,
    message_double_column_min_width: usize,
    book_mode_font_size: usize,
}

#[derive(Deserialize)]
struct DesktopDrainRequest {
    #[serde(default)]
    cancel: bool,
}

#[derive(Deserialize)]
struct DesktopProductOperationRequest {
    operation: String,
    #[serde(default)]
    args: Value,
}

#[derive(Serialize)]
struct DesktopDrainResponse {
    drained: bool,
    active_conversations: Vec<String>,
}

#[derive(Debug, Serialize)]
struct DesktopHealthResponse {
    status: &'static str,
    pid: u32,
}

#[derive(Deserialize)]
struct CreateConversationRequest {
    workspace_id: String,
    #[serde(default)]
    role_id: Option<String>,
}

#[derive(Serialize)]
struct CreateConversationResponse {
    conv_id: String,
    branch_id: String,
}

#[derive(Deserialize)]
struct RunRequest {
    text: String,
    user_message_id: String,
    assistant_message_id: String,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    contexts: Vec<UserMessageContext>,
    #[serde(default)]
    model_binding: Option<ChatModelBinding>,
}

#[derive(Serialize)]
struct HarnessCapabilities {
    protocol_version: u32,
    server_version: &'static str,
    capabilities: Vec<&'static str>,
}

#[derive(Deserialize)]
struct CreateHarnessSessionRequest {
    workspace_id: String,
    #[serde(default)]
    role_id: Option<String>,
}

#[derive(Serialize)]
struct HarnessSessionResponse {
    session_id: String,
}

#[derive(Serialize)]
struct HarnessSessionState {
    session_id: String,
    title: Option<String>,
    status: String,
}

#[derive(Deserialize)]
struct CreateHarnessRunRequest {
    input: String,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    model: Option<ChatModelBinding>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Serialize)]
struct HarnessRunAccepted {
    run_id: String,
    session_id: String,
    status: &'static str,
}

#[derive(Clone, Serialize)]
struct HarnessMessage {
    id: String,
    role: String,
    text: String,
    status: String,
    timestamp: i64,
}

#[derive(Clone, Serialize)]
struct HarnessRunState {
    run_id: String,
    session_id: String,
    status: String,
    checkpoint_id: Option<String>,
    messages: Vec<HarnessMessage>,
    interrupts: Vec<RemoteInterrupt>,
    created_at: i64,
}

#[derive(Serialize)]
struct HarnessEventEnvelope {
    protocol_version: u32,
    run_id: String,
    sequence: u64,
    event_type: &'static str,
    data: HarnessRunState,
}

#[derive(Deserialize)]
struct ForkRunRequest {
    text: String,
    source_checkpoint_id: String,
    #[serde(default)]
    parent_checkpoint_id: Option<String>,
    forked_from_message_id: String,
    #[serde(default)]
    attachments: Vec<RemoteAttachmentInput>,
    #[serde(default)]
    contexts: Vec<UserMessageContext>,
    #[serde(default)]
    model_binding: Option<ChatModelBinding>,
    user_message_id: String,
    assistant_message_id: String,
}

#[derive(Deserialize)]
struct UpdateConversationRequest {
    patch: RemoteConversationPatch,
}

#[derive(Deserialize)]
struct RemoteConversationPatch {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
}

#[derive(Deserialize)]
struct UploadAttachmentRequest {
    name: String,
    content_base64: String,
}

#[derive(Deserialize)]
struct RepairAttachmentRequest {
    name: String,
    content_base64: String,
}

#[derive(Deserialize)]
struct AttachmentPreviewQuery {
    name: String,
}

#[derive(Serialize)]
struct RemoteAttachment {
    path: String,
    name: String,
    kind: String,
    mime_type: String,
}

#[derive(Serialize)]
struct RemoteModel {
    provider_id: String,
    provider_name: String,
    model: String,
    is_default: bool,
}

#[derive(Serialize)]
struct RemoteConversationMeta {
    id: String,
    title: String,
    created_at: i64,
    updated_at: i64,
    pinned: bool,
    parent_conv_id: Option<String>,
    compacted_from_conv_id: Option<String>,
    flow_kind: Option<String>,
    flow_status: Option<String>,
    role_id: Option<String>,
}

impl From<ConversationMeta> for RemoteConversationMeta {
    fn from(value: ConversationMeta) -> Self {
        Self {
            id: value.id,
            title: value.title,
            created_at: value.created_at,
            updated_at: value.updated_at,
            pinned: value.pinned,
            parent_conv_id: value.parent_conv_id,
            compacted_from_conv_id: value.compacted_from_conv_id,
            flow_kind: value.flow_kind,
            flow_status: value.flow_status,
            role_id: value.role_id,
        }
    }
}

#[derive(Deserialize)]
struct InterruptResponseRequest {
    response: serde_json::Value,
    #[serde(default)]
    assistant_message_id: Option<String>,
    #[serde(default)]
    model_binding: Option<ChatModelBinding>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RemoteInterrupt {
    id: String,
    kind: String,
    tool_name: String,
    arguments: serde_json::Value,
    fields: Vec<crate::tools::AskUserField>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RemoteConversationState {
    conv_id: String,
    title: Option<String>,
    phase: Option<CheckpointPhase>,
    checkpoint_id: Option<String>,
    messages: Vec<CheckpointMessage>,
    interrupts: Vec<RemoteInterrupt>,
}

#[derive(Serialize)]
struct RemoteConversationHistory {
    checkpoints: Vec<crate::checkpoint::RenderableCheckpoint>,
    branches: Vec<BranchMeta>,
    active_branch_tip: Option<String>,
    file_changes: Vec<FileChange>,
}

#[derive(Deserialize)]
struct SwitchBranchRequest {
    checkpoint_id: String,
}

#[derive(Deserialize)]
struct WorkspacePathRequest {
    path: String,
}

#[derive(Deserialize)]
struct WorkspaceTextSnippetRequest {
    path: String,
    start_line: usize,
    end_line: usize,
}

#[derive(Serialize)]
struct RemoteWorkspaceTextSnippet {
    start_line: usize,
    lines: Vec<String>,
}

#[derive(Deserialize)]
struct WorkspaceMediaRequest {
    path: String,
    kind: String,
}

#[derive(Serialize)]
struct RemoteWorkspaceMediaSource {
    url: String,
    mime_type: String,
}

#[derive(Debug)]
struct GatewayError {
    status: StatusCode,
    message: String,
}

impl GatewayError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: "Authentication required".to_string(),
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

pub fn start_remote_gateway(runtime: Arc<OpenAgentRuntime>) -> Result<(), String> {
    let state = gateway_state(
        runtime,
        None,
        WorkspaceAuthorization::RemoteConfig,
        true,
        true,
        None,
    );
    GATEWAY
        .set(state.clone())
        .map_err(|_| "Remote gateway is already initialized".to_string())?;
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("0.0.0.0", GATEWAY_PORT)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "failed to bind remote gateway");
                return;
            }
        };
        let router = gateway_router(state);
        tracing::info!(address = %format!("0.0.0.0:{GATEWAY_PORT}"), "OpenAgent remote gateway ready");
        if let Err(error) = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            tracing::warn!(%error, "OpenAgent remote gateway stopped");
        }
    });
    Ok(())
}

/// Start a machine-authenticated gateway for an external harness. This does not
/// enable LAN access or mutate the persisted Remote Gateway configuration.
pub async fn start_headless_gateway(
    runtime: Arc<OpenAgentRuntime>,
    options: RemoteGatewayOptions,
) -> Result<RemoteGatewayHandle, String> {
    if options.bearer_token.len() < 32 {
        return Err("Harness bearer token must contain at least 32 bytes".to_string());
    }
    let workspace_authorization = match options.workspace_authorization {
        HeadlessWorkspaceAuthorization::Fixed(workspaces) => {
            let allowed_workspaces = workspaces
                .iter()
                .map(|workspace| canonical_workspace(workspace))
                .collect::<Result<Vec<_>, _>>()?;
            if allowed_workspaces.is_empty() {
                return Err("At least one harness workspace is required".to_string());
            }
            WorkspaceAuthorization::Fixed(Arc::new(allowed_workspaces))
        }
        HeadlessWorkspaceAuthorization::RuntimeSelected => WorkspaceAuthorization::RuntimeSelected,
    };
    if !options.listen.ip().is_loopback() {
        return Err("Headless gateway must listen on a loopback address".to_string());
    }
    let listener = tokio::net::TcpListener::bind(options.listen)
        .await
        .map_err(|error| error.to_string())?;
    let local_addr = listener.local_addr().map_err(|error| error.to_string())?;
    let state = gateway_state(
        runtime,
        Some(hash_secret(&options.bearer_token)),
        workspace_authorization,
        false,
        false,
        Some(false),
    );
    let router = if options.expose_product_api {
        gateway_router(state)
    } else {
        harness_gateway_router(state)
    };
    let (shutdown, wait_for_shutdown) = oneshot::channel();
    let task = tokio::spawn(async move {
        let result = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = wait_for_shutdown.await;
        })
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "OpenAgent headless gateway stopped");
        }
    });
    Ok(RemoteGatewayHandle {
        local_addr,
        shutdown: Some(shutdown),
        task,
    })
}

fn gateway_state(
    runtime: Arc<OpenAgentRuntime>,
    headless_token_hash: Option<String>,
    workspace_authorization: WorkspaceAuthorization,
    allow_browser_api: bool,
    require_remote_enabled: bool,
    allow_lan_access: Option<bool>,
) -> GatewayState {
    GatewayState {
        runtime,
        headless_token_hash,
        workspace_authorization,
        allow_browser_api,
        require_remote_enabled,
        allow_lan_access,
        pairing_lock: Arc::new(Mutex::new(())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        failed_pairings: Arc::new(Mutex::new(VecDeque::new())),
        asset_grants: Arc::new(Mutex::new(HashMap::new())),
        harness_runs: Arc::new(Mutex::new(HashMap::new())),
        harness_idempotency: Arc::new(Mutex::new(HashMap::new())),
        harness_sessions: Arc::new(Mutex::new(HashSet::new())),
        draining: Arc::new(AtomicBool::new(false)),
    }
}

fn gateway_router(state: GatewayState) -> Router {
    Router::new()
        .route("/api/pair", post(pair))
        .route("/api/session", get(session))
        .route("/api/workspaces", get(workspaces))
        .route("/api/workspaces/{workspace_id}/roles", get(roles))
        .route("/api/workspaces/{workspace_id}/files", get(workspace_files))
        .route(
            "/api/workspaces/{workspace_id}/conversations",
            get(conversations),
        )
        .route("/api/models", get(models))
        .route("/api/commands", get(agent_commands))
        .route("/api/preferences", get(remote_preferences))
        .route("/api/desktop/health", get(desktop_health))
        .route("/api/desktop/bootstrap", get(desktop_bootstrap))
        .route("/api/desktop/operations", post(desktop_product_operation))
        .route("/api/desktop/drain", post(desktop_drain))
        .route("/api/desktop/resume", post(desktop_resume))
        .route("/api/events", get(runtime_events))
        .route("/api/attachments", post(upload_attachment))
        .route(
            "/api/attachments/{blob_id}",
            get(remote_attachment_preview).post(repair_remote_attachment),
        )
        .route("/api/media-assets/{token}", get(remote_media_asset))
        .route("/api/conversations", post(create_conversation))
        .route(
            "/api/conversations/{conv_id}",
            get(conversation_state)
                .patch(update_conversation_remote)
                .delete(delete_conversation_remote),
        )
        .route(
            "/api/conversations/{conv_id}/events",
            get(conversation_events),
        )
        .route(
            "/api/conversations/{conv_id}/history",
            get(conversation_history),
        )
        .route(
            "/api/conversations/{conv_id}/active-tip",
            post(switch_conversation_branch),
        )
        .route("/api/conversations/{conv_id}/runs", post(run))
        .route("/api/conversations/{conv_id}/fork-runs", post(fork_run))
        .route("/api/conversations/{conv_id}/cancel", post(cancel_run))
        .route(
            "/api/conversations/{conv_id}/stream/pause",
            post(set_run_stream_paused),
        )
        .route(
            "/api/conversations/{conv_id}/memory-retrieval/skip",
            post(skip_run_memory_retrieval),
        )
        .route(
            "/api/conversations/{conv_id}/workspace/open",
            post(open_remote_workspace_path),
        )
        .route(
            "/api/conversations/{conv_id}/workspace/text-snippet",
            post(read_remote_workspace_text_snippet),
        )
        .route(
            "/api/conversations/{conv_id}/workspace/media",
            post(resolve_remote_workspace_media),
        )
        .route(
            "/api/conversations/{conv_id}/file-changes/{change_id}/revert",
            post(revert_remote_file_change),
        )
        .route(
            "/api/conversations/{conv_id}/interrupts/{interrupt_id}",
            post(resume_interrupt),
        )
        .route(
            "/api/conversations/{conv_id}/interrupts/{interrupt_id}/response",
            post(submit_remote_interrupt_response),
        )
        .merge(harness_router())
        .fallback(get(frontend_asset))
        .layer(DefaultBodyLimit::max(28 * 1024 * 1024))
        .layer(middleware::map_response(apply_security_headers))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_writes_while_draining,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_network_scope,
        ))
        .with_state(state)
}

fn harness_gateway_router(state: GatewayState) -> Router {
    harness_router()
        .layer(DefaultBodyLimit::max(28 * 1024 * 1024))
        .layer(middleware::map_response(apply_security_headers))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_writes_while_draining,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_network_scope,
        ))
        .with_state(state)
}

fn harness_router() -> Router<GatewayState> {
    Router::new()
        .route("/v1/capabilities", get(harness_capabilities))
        .route("/v1/workspaces", get(harness_workspaces))
        .route("/v1/attachments", post(harness_upload_attachment))
        .route("/v1/sessions", post(create_harness_session))
        .route(
            "/v1/sessions/{session_id}",
            get(get_harness_session).delete(delete_harness_session),
        )
        .route("/v1/sessions/{session_id}/runs", post(create_harness_run))
        .route("/v1/runs/{run_id}", get(get_harness_run))
        .route("/v1/runs/{run_id}/events", get(harness_run_events))
        .route("/v1/runs/{run_id}/cancel", post(cancel_harness_run))
        .route(
            "/v1/runs/{run_id}/interrupts/{interrupt_id}/response",
            post(respond_harness_interrupt),
        )
}

fn authorize_harness(state: &GatewayState, headers: &HeaderMap) -> Result<(), GatewayError> {
    if authenticate_bearer(state, headers) {
        Ok(())
    } else {
        Err(GatewayError::unauthorized())
    }
}

fn desktop_operation_arg<T: serde::de::DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<T, String> {
    serde_json::from_value(args.get(name).cloned().unwrap_or(Value::Null))
        .map_err(|error| format!("Desktop product operation argument {name} was invalid: {error}"))
}

fn desktop_operation_value<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value)
        .map_err(|error| format!("Desktop product operation response was invalid: {error}"))
}

async fn desktop_product_operation(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<DesktopProductOperationRequest>,
) -> Result<Json<Value>, GatewayError> {
    authorize_harness(&state, &headers)?;
    let runtime_state = state.runtime.state();
    let result: Result<Value, String> = async {
        match request.operation.as_str() {
            "resolve_agent_input" => {
                let text = desktop_operation_arg(&request.args, "text")?;
                let resolved = super::resolve_agent_input_text(text).map_err(|error| {
                    serde_json::to_string(&error).unwrap_or_else(|_| error.to_string())
                })?;
                desktop_operation_value(resolved)
            }
            "get_conversations" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(super::get_conversations(runtime_state, workspace).await?)
            }
            "get_conversation_page" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let cursor = desktop_operation_arg(&request.args, "cursor")?;
                let limit = desktop_operation_arg(&request.args, "limit")?;
                let search_query = desktop_operation_arg(&request.args, "searchQuery")?;
                let filter_by_role = desktop_operation_arg(&request.args, "filterByRole")?;
                let role_id = desktop_operation_arg(&request.args, "roleId")?;
                desktop_operation_value(
                    super::get_conversation_page(
                        runtime_state,
                        workspace,
                        cursor,
                        limit,
                        search_query,
                        filter_by_role,
                        role_id,
                    )
                    .await?,
                )
            }
            "get_conversation_meta" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::get_conversation_meta(runtime_state, conv_id).await?)
            }
            "get_child_conversations" => {
                let parent_conv_id = desktop_operation_arg(&request.args, "parentConvId")?;
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    super::get_child_conversations(runtime_state, parent_conv_id, workspace)
                        .await?,
                )
            }
            "create_conversation" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let title = desktop_operation_arg(&request.args, "title")?;
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let parent_conv_id = desktop_operation_arg(&request.args, "parentConvId")?;
                let role_id = desktop_operation_arg(&request.args, "roleId")?;
                desktop_operation_value(
                    super::create_conversation(
                        runtime_state,
                        id,
                        title,
                        workspace,
                        parent_conv_id,
                        role_id,
                    )
                    .await?,
                )
            }
            "update_conversation" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let patch = desktop_operation_arg(&request.args, "patch")?;
                desktop_operation_value(
                    super::update_conversation(runtime_state, conv_id, patch).await?,
                )
            }
            "create_branch" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let parent_branch_id = desktop_operation_arg(&request.args, "parentBranchId")?;
                let forked_from_checkpoint_id =
                    desktop_operation_arg(&request.args, "forkedFromCheckpointId")?;
                let forked_from_message_id =
                    desktop_operation_arg(&request.args, "forkedFromMessageId")?;
                desktop_operation_value(
                    super::create_branch(
                        runtime_state,
                        id,
                        conv_id,
                        parent_branch_id,
                        forked_from_checkpoint_id,
                        forked_from_message_id,
                    )
                    .await?,
                )
            }
            "get_branches" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::get_branches(runtime_state, conv_id).await?)
            }
            "set_active_branch_tip" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    super::set_active_branch_tip(runtime_state, conv_id, checkpoint_id).await?,
                )
            }
            "get_active_branch_tip" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::get_active_branch_tip(runtime_state, conv_id).await?)
            }
            "delete_conversation" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::delete_conversation(runtime_state, conv_id).await?)
            }
            "get_task_traces" => {
                desktop_operation_value(super::get_task_traces(runtime_state).await?)
            }
            "debug_disconnect_model_requests" => {
                if !cfg!(debug_assertions) {
                    return Err(
                        "Debug model controls are unavailable in release builds".to_string()
                    );
                }
                desktop_operation_value(
                    super::debug_disconnect_model_requests(runtime_state).await?,
                )
            }
            "debug_create_context_compaction_diagnostic" => {
                if !cfg!(debug_assertions) {
                    return Err("Debug diagnostics are unavailable in release builds".to_string());
                }
                desktop_operation_value(
                    super::create_context_compaction_diagnostic(
                        state.runtime.clone(),
                        runtime_state,
                    )
                    .await?,
                )
            }
            "inspector_database_overview" => {
                if !cfg!(debug_assertions) {
                    return Err("Database inspection is unavailable in release builds".to_string());
                }
                desktop_operation_value(super::inspector_database_overview(runtime_state).await?)
            }
            "inspector_table_data" => {
                if !cfg!(debug_assertions) {
                    return Err("Database inspection is unavailable in release builds".to_string());
                }
                let table_name = desktop_operation_arg(&request.args, "tableName")?;
                let search = desktop_operation_arg(&request.args, "search")?;
                let sort_column = desktop_operation_arg(&request.args, "sortColumn")?;
                let sort_direction = desktop_operation_arg(&request.args, "sortDirection")?;
                let offset = desktop_operation_arg(&request.args, "offset")?;
                let limit = desktop_operation_arg(&request.args, "limit")?;
                desktop_operation_value(
                    super::inspector_table_data(
                        runtime_state,
                        table_name,
                        search,
                        sort_column,
                        sort_direction,
                        offset,
                        limit,
                    )
                    .await?,
                )
            }
            "get_chat_task_usages" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::get_chat_task_usages(runtime_state, conv_id).await?)
            }
            "get_renderable_checkpoints" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    super::get_renderable_checkpoints(runtime_state, conv_id).await?,
                )
            }
            "rollback_to_checkpoint" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    super::rollback_to_checkpoint(runtime_state, conv_id, checkpoint_id).await?,
                )
            }
            "restore_agent_history" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    super::restore_agent_history(runtime_state, conv_id, checkpoint_id).await?,
                )
            }
            "get_file_changes" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::get_file_changes(runtime_state, conv_id).await?)
            }
            "revert_file_change" => {
                let change_id = desktop_operation_arg(&request.args, "changeId")?;
                desktop_operation_value(super::revert_file_change(runtime_state, change_id).await?)
            }
            "revert_file_change_keep" => {
                let change_id = desktop_operation_arg(&request.args, "changeId")?;
                desktop_operation_value(
                    super::revert_file_change_keep(runtime_state, change_id).await?,
                )
            }
            "apply_file_change_forward" => {
                let change_id = desktop_operation_arg(&request.args, "changeId")?;
                desktop_operation_value(
                    super::apply_file_change_forward(runtime_state, change_id).await?,
                )
            }
            "cancel_chat_message" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(super::cancel_chat_message(runtime_state, conv_id).await?)
            }
            "set_chat_queue_pending" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let pending = desktop_operation_arg(&request.args, "pending")?;
                desktop_operation_value(
                    super::set_chat_queue_pending(runtime_state, conv_id, pending).await?,
                )
            }
            "save_workspace_prefs" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let recent_workspaces = desktop_operation_arg(&request.args, "recentWorkspaces")?;
                desktop_operation_value(
                    super::save_workspace_prefs(runtime_state, workspace, recent_workspaces)
                        .await?,
                )
            }
            "set_active_conversation" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    super::set_active_conversation(runtime_state, conv_id, workspace).await?,
                )
            }
            "get_active_conv_id" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(super::get_active_conv_id(runtime_state, workspace).await?)
            }
            "get_new_conversation_suggestions" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let language = desktop_operation_arg(&request.args, "language")?;
                desktop_operation_value(
                    super::get_new_conversation_suggestions(runtime_state, workspace, language)
                        .await?,
                )
            }
            "set_workspace" => {
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(super::set_workspace(state.runtime.clone(), path).await?)
            }
            "get_workspace_context" => {
                desktop_operation_value(super::get_workspace_context(runtime_state).await?)
            }
            "list_background_terminals" => {
                desktop_operation_value(super::list_background_terminals(runtime_state).await?)
            }
            "read_background_terminal" => {
                let session_id = desktop_operation_arg(&request.args, "sessionId")?;
                let from_byte = desktop_operation_arg(&request.args, "fromByte")?;
                desktop_operation_value(
                    super::read_background_terminal(runtime_state, session_id, from_byte).await?,
                )
            }
            "write_background_terminal" => {
                let session_id = desktop_operation_arg(&request.args, "sessionId")?;
                let data = desktop_operation_arg(&request.args, "data")?;
                let append_newline = desktop_operation_arg(&request.args, "appendNewline")?;
                desktop_operation_value(
                    super::write_background_terminal(
                        runtime_state,
                        session_id,
                        data,
                        append_newline,
                    )
                    .await?,
                )
            }
            "kill_background_terminal" => {
                let session_id = desktop_operation_arg(&request.args, "sessionId")?;
                desktop_operation_value(
                    super::kill_background_terminal(runtime_state, session_id).await?,
                )
            }
            "list_chat_groups" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(super::list_chat_groups(runtime_state, workspace).await?)
            }
            "create_chat_group" => {
                let title = desktop_operation_arg(&request.args, "title")?;
                desktop_operation_value(super::create_chat_group(runtime_state, title).await?)
            }
            "list_chat_group_members" => {
                let group_id = desktop_operation_arg(&request.args, "groupId")?;
                desktop_operation_value(
                    super::list_chat_group_members(runtime_state, group_id).await?,
                )
            }
            "add_chat_group_member" => {
                let group_id = desktop_operation_arg(&request.args, "groupId")?;
                let conversation_id = desktop_operation_arg(&request.args, "conversationId")?;
                let role_id = desktop_operation_arg(&request.args, "roleId")?;
                let role_name = desktop_operation_arg(&request.args, "roleName")?;
                desktop_operation_value(
                    super::add_chat_group_member(
                        runtime_state,
                        group_id,
                        conversation_id,
                        role_id,
                        role_name,
                    )
                    .await?,
                )
            }
            "send_chat_group_message" => {
                let group_id = desktop_operation_arg(&request.args, "groupId")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                let mentions = desktop_operation_arg(&request.args, "mentions")?;
                desktop_operation_value(
                    super::send_chat_group_message(runtime_state, group_id, content, mentions)
                        .await?,
                )
            }
            "read_chat_group_messages" => {
                let group_id = desktop_operation_arg(&request.args, "groupId")?;
                let from_seq = desktop_operation_arg(&request.args, "fromSeq")?;
                let wait_secs = desktop_operation_arg(&request.args, "waitSecs")?;
                let limit = desktop_operation_arg(&request.args, "limit")?;
                desktop_operation_value(
                    super::read_chat_group_messages(
                        runtime_state,
                        group_id,
                        from_seq,
                        wait_secs,
                        limit,
                    )
                    .await?,
                )
            }
            "get_workspace_launch_context" => {
                desktop_operation_value(super::get_workspace_launch_context())
            }
            "get_embedding_resource_status" => {
                desktop_operation_value(state.runtime.embedding_resource_status().await?)
            }
            "prepare_embedding_resource" => {
                desktop_operation_value(state.runtime.prepare_embedding_resource().await?)
            }
            "resolve_open_path" => {
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(super::resolve_open_path(path, runtime_state).await?)
            }
            "get_settings" => desktop_operation_value(super::get_settings(runtime_state).await?),
            "save_settings" => {
                let config = desktop_operation_arg(&request.args, "config")?;
                let base_config = desktop_operation_arg(&request.args, "baseConfig")?;
                desktop_operation_value(
                    super::save_settings(runtime_state, config, base_config).await?,
                )
            }
            "set_default_chat_model" => {
                let binding = desktop_operation_arg(&request.args, "binding")?;
                desktop_operation_value(
                    super::set_default_chat_model(runtime_state, binding).await?,
                )
            }
            "set_model_reasoning_effort" => {
                let provider_id = desktop_operation_arg(&request.args, "providerId")?;
                let model = desktop_operation_arg(&request.args, "model")?;
                let effort = desktop_operation_arg(&request.args, "effort")?;
                desktop_operation_value(
                    super::set_model_reasoning_effort(runtime_state, provider_id, model, effort)
                        .await?,
                )
            }
            "test_provider_connection" => {
                let probe = desktop_operation_arg(&request.args, "request")?;
                desktop_operation_value(
                    super::test_provider_connection(state.runtime.as_ref(), probe).await?,
                )
            }
            "fetch_provider_models" => {
                let probe = desktop_operation_arg(&request.args, "request")?;
                desktop_operation_value(
                    super::fetch_provider_models(state.runtime.as_ref(), probe).await?,
                )
            }
            "get_chatgpt_auth_status" => {
                desktop_operation_value(super::get_chatgpt_auth_status().await?)
            }
            "logout_chatgpt" => desktop_operation_value(super::logout_chatgpt().await?),
            "get_channel_statuses" => {
                desktop_operation_value(crate::channels::get_channel_statuses(runtime_state).await)
            }
            "get_wechat_channel_status" => desktop_operation_value(
                crate::channels::get_wechat_channel_status(runtime_state).await,
            ),
            "reset_wechat_channel" => {
                desktop_operation_value(crate::channels::reset_wechat_channel(runtime_state).await?)
            }
            "get_remote_gateway_status" => {
                desktop_operation_value(super::get_remote_gateway_status().await?)
            }
            "rotate_remote_gateway_pairing_code" => {
                desktop_operation_value(super::rotate_remote_gateway_pairing_code().await?)
            }
            "list_scheduled_chat_hooks" => {
                desktop_operation_value(super::list_scheduled_chat_hooks(runtime_state).await?)
            }
            "cancel_scheduled_chat_hook" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(super::cancel_scheduled_chat_hook(runtime_state, id).await?)
            }
            "schedule_chat_hook" => {
                let args = desktop_operation_arg(&request.args, "args")?;
                desktop_operation_value(super::schedule_chat_hook(runtime_state, args).await?)
            }
            "update_scheduled_chat_hook" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let args = desktop_operation_arg(&request.args, "args")?;
                desktop_operation_value(
                    super::update_scheduled_chat_hook(runtime_state, id, args).await?,
                )
            }
            "list_agent_roles" => {
                desktop_operation_value(super::list_agent_roles(runtime_state).await?)
            }
            "list_agent_roles_for_workspace" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    super::list_agent_roles_for_workspace(runtime_state, workspace).await?,
                )
            }
            "list_skills" => desktop_operation_value(super::list_skills(runtime_state).await?),
            "list_agent_plugins" => {
                desktop_operation_value(super::list_agent_plugins(runtime_state).await?)
            }
            "list_agent_plugin_marketplaces" => {
                desktop_operation_value(super::list_agent_plugin_marketplaces(runtime_state).await?)
            }
            "check_agent_plugin_updates" => {
                desktop_operation_value(super::check_agent_plugin_updates(runtime_state).await?)
            }
            "update_agent_plugin" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(super::update_agent_plugin(runtime_state, id).await?)
            }
            "install_agent_plugin" => {
                let source = desktop_operation_arg(&request.args, "source")?;
                desktop_operation_value(super::install_agent_plugin(runtime_state, source).await?)
            }
            "install_marketplace_agent_plugin" => {
                let marketplace_path = desktop_operation_arg(&request.args, "marketplace_path")?;
                let plugin_name = desktop_operation_arg(&request.args, "plugin_name")?;
                desktop_operation_value(
                    super::install_marketplace_agent_plugin(
                        runtime_state,
                        marketplace_path,
                        plugin_name,
                    )
                    .await?,
                )
            }
            "uninstall_agent_plugin" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(super::uninstall_agent_plugin(runtime_state, id).await?)
            }
            "read_agent_plugin_asset" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let entry = desktop_operation_arg(&request.args, "entry")?;
                desktop_operation_value(
                    super::read_agent_plugin_asset(runtime_state, plugin_id, entry).await?,
                )
            }
            "save_agent_role" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                let description = desktop_operation_arg(&request.args, "description")?;
                let skill_ids = desktop_operation_arg(&request.args, "skillIds")?;
                let mcp_server_ids = desktop_operation_arg(&request.args, "mcpServerIds")?;
                desktop_operation_value(
                    super::save_agent_role(
                        runtime_state,
                        id,
                        name,
                        description,
                        skill_ids,
                        mcp_server_ids,
                    )
                    .await?,
                )
            }
            "delete_agent_role" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(super::delete_agent_role(runtime_state, id).await?)
            }
            "trigger_memory_agent" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    super::trigger_memory_agent(state.runtime.as_ref(), runtime_state, conv_id)
                        .await?,
                )
            }
            "get_memory_status" => {
                desktop_operation_value(super::get_memory_status(runtime_state).await?)
            }
            "get_memory" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    super::get_memory(state.runtime.as_ref(), runtime_state, scope).await?,
                )
            }
            "save_memory" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                desktop_operation_value(
                    super::save_memory(state.runtime.as_ref(), runtime_state, scope, content)
                        .await?,
                )
            }
            "get_agent_memories" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                let query = desktop_operation_arg(&request.args, "query")?;
                desktop_operation_value(
                    super::get_agent_memories(runtime_state, scope, query).await?,
                )
            }
            "delete_agent_memory" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(super::delete_agent_memory(runtime_state, id).await?)
            }
            "export_memory_backup" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    super::export_memory_backup(state.runtime.as_ref(), runtime_state, scope)
                        .await?,
                )
            }
            "import_memory_backup" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                let replace = desktop_operation_arg(&request.args, "replace")?;
                desktop_operation_value(
                    super::import_memory_backup(
                        state.runtime.as_ref(),
                        runtime_state,
                        scope,
                        content,
                        replace,
                    )
                    .await?,
                )
            }
            "clear_memory" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    super::clear_memory(state.runtime.as_ref(), runtime_state, scope).await?,
                )
            }
            "list_project_drafts" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    super::list_project_drafts(state.runtime.as_ref(), runtime_state, scope)
                        .await?,
                )
            }
            "list_workspace_files" => {
                let query = desktop_operation_arg(&request.args, "query")?;
                desktop_operation_value(super::list_workspace_files(runtime_state, query).await?)
            }
            "test_mcp_server" => {
                let server = desktop_operation_arg(&request.args, "server")?;
                desktop_operation_value(super::test_mcp_server(runtime_state, server).await?)
            }
            "begin_mcp_oauth" => {
                let server = desktop_operation_arg(&request.args, "server")?;
                desktop_operation_value(super::begin_mcp_oauth(server).await?)
            }
            "get_mcp_oauth_status" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(super::get_mcp_oauth_status(server_id).await?)
            }
            "refresh_mcp_servers" => {
                super::skills_files_mcp::refresh_mcp_servers(runtime_state).await?;
                desktop_operation_value(())
            }
            "call_mcp_tool" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let tool_name = desktop_operation_arg(&request.args, "tool_name")?;
                let arguments = desktop_operation_arg(&request.args, "arguments")?;
                desktop_operation_value(
                    super::call_mcp_ui_tool(runtime_state, server_id, tool_name, arguments).await?,
                )
            }
            "call_agent_plugin_tool" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let tool_name = desktop_operation_arg(&request.args, "tool_name")?;
                let arguments = desktop_operation_arg(&request.args, "arguments")?;
                desktop_operation_value(
                    super::call_agent_plugin_tool(runtime_state, plugin_id, tool_name, arguments)
                        .await?,
                )
            }
            "read_mcp_resource" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let uri = desktop_operation_arg(&request.args, "uri")?;
                desktop_operation_value(
                    super::read_mcp_resource(runtime_state, server_id, uri).await?,
                )
            }
            "list_mcp_prompts" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(super::list_mcp_prompts(runtime_state, server_id).await?)
            }
            "get_mcp_prompt" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                let arguments = request
                    .args
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                desktop_operation_value(
                    super::get_mcp_prompt(runtime_state, server_id, name, arguments).await?,
                )
            }
            "list_mcp_resources" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(super::list_mcp_resources(runtime_state, server_id).await?)
            }
            "list_mcp_resource_templates" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(
                    super::list_mcp_resource_templates(runtime_state, server_id).await?,
                )
            }
            "get_mcp_app_state" => {
                let conversation_id = desktop_operation_arg(&request.args, "conversation_id")?;
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let resource_uri = desktop_operation_arg(&request.args, "resource_uri")?;
                desktop_operation_value(
                    super::get_mcp_app_state(
                        runtime_state,
                        conversation_id,
                        server_id,
                        resource_uri,
                    )
                    .await?,
                )
            }
            "set_mcp_app_state" => {
                let conversation_id = desktop_operation_arg(&request.args, "conversation_id")?;
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let resource_uri = desktop_operation_arg(&request.args, "resource_uri")?;
                let widget_state = desktop_operation_arg(&request.args, "widget_state")?;
                super::set_mcp_app_state(
                    runtime_state,
                    conversation_id,
                    server_id,
                    resource_uri,
                    widget_state,
                )
                .await?;
                desktop_operation_value(())
            }
            "update_mcp_app_model_context" => {
                let conversation_id = desktop_operation_arg(&request.args, "conversation_id")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                let structured_content =
                    desktop_operation_arg(&request.args, "structured_content")?;
                super::update_mcp_app_model_context(
                    runtime_state,
                    conversation_id,
                    content,
                    structured_content,
                )
                .await?;
                desktop_operation_value(())
            }
            "mcp_app_import_file" => {
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(super::mcp_app_import_file(runtime_state, path).await?)
            }
            "mcp_app_upload_file" => {
                let name = desktop_operation_arg(&request.args, "name")?;
                let mime_type = desktop_operation_arg(&request.args, "mime_type")?;
                let content_base64 = desktop_operation_arg(&request.args, "content_base64")?;
                desktop_operation_value(
                    super::mcp_app_upload_file(runtime_state, name, mime_type, content_base64)
                        .await?,
                )
            }
            "mcp_app_get_file_download_url" => {
                let file_id = desktop_operation_arg(&request.args, "file_id")?;
                desktop_operation_value(
                    super::mcp_app_get_file_download_url(runtime_state, file_id).await?,
                )
            }
            "save_pasted_attachment" => {
                let name = desktop_operation_arg(&request.args, "name")?;
                let content_base64 = desktop_operation_arg(&request.args, "contentBase64")?;
                desktop_operation_value(super::save_pasted_attachment(name, content_base64).await?)
            }
            "materialize_attachment_blob" => {
                let blob_id = desktop_operation_arg(&request.args, "blobId")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                desktop_operation_value(
                    super::materialize_attachment_blob(runtime_state, blob_id, name).await?,
                )
            }
            "repair_attachment_blob" => {
                let blob_id = desktop_operation_arg(&request.args, "blobId")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(
                    super::repair_attachment_blob(runtime_state, blob_id, name, path).await?,
                )
            }
            "read_attachment_preview" => {
                let locator = desktop_operation_arg(&request.args, "locator")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                desktop_operation_value(
                    super::read_attachment_preview(runtime_state, locator, name).await?,
                )
            }
            "submit_quick_chat" => {
                let submission = desktop_operation_arg(&request.args, "request")?;
                desktop_operation_value(
                    super::submit_quick_chat(state.runtime.clone(), submission).await?,
                )
            }
            _ => Err("Desktop product operation is not supported".to_string()),
        }
    }
    .await;
    result.map(Json).map_err(GatewayError::bad_request)
}

async fn harness_capabilities(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<HarnessCapabilities>, GatewayError> {
    authorize_harness(&state, &headers)?;
    Ok(Json(HarnessCapabilities {
        protocol_version: openagent_protocol::SDK_PROTOCOL_VERSION,
        server_version: env!("CARGO_PKG_VERSION"),
        capabilities: vec![
            "sessions",
            "runs",
            "sse",
            "interrupts",
            "attachments",
            "cancellation",
            "mcp",
        ],
    }))
}

async fn harness_workspaces(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteWorkspace>>, GatewayError> {
    authorize_harness(&state, &headers)?;
    let values = allowed_workspace_paths(&state)
        .await?
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .map(|path| RemoteWorkspace {
            id: workspace_id(&path),
            name: Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_string(),
        })
        .collect();
    Ok(Json(values))
}

async fn harness_upload_attachment(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    payload: Json<UploadAttachmentRequest>,
) -> Result<Json<RemoteAttachment>, GatewayError> {
    authorize_harness(&state, &headers)?;
    store_remote_attachment(payload.0).await
}

async fn create_harness_session(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<CreateHarnessSessionRequest>,
) -> Result<(StatusCode, Json<HarnessSessionResponse>), GatewayError> {
    authorize_harness(&state, &headers)?;
    let response = create_conversation_record(
        &state,
        CreateConversationRequest {
            workspace_id: request.workspace_id,
            role_id: request.role_id,
        },
        "Harness session",
        "harness",
    )
    .await?
    .0;
    state
        .harness_sessions
        .lock()
        .await
        .insert(response.conv_id.clone());
    Ok((
        StatusCode::CREATED,
        Json(HarnessSessionResponse {
            session_id: response.conv_id,
        }),
    ))
}

async fn get_harness_session(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<HarnessSessionState>, GatewayError> {
    authorize_harness(&state, &headers)?;
    ensure_harness_session(&state, &session_id).await?;
    conversation_route(&state, &session_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &session_id).await;
    let status = match snapshot.phase {
        Some(CheckpointPhase::Interrupted) => "interrupted",
        Some(CheckpointPhase::FinalCompleted) => "idle",
        Some(CheckpointPhase::FinalCancelled) => "idle",
        Some(CheckpointPhase::FinalFailed) => "idle",
        Some(CheckpointPhase::BeforeCompletion) => "running",
        None => "idle",
    };
    Ok(Json(HarnessSessionState {
        session_id,
        title: snapshot.title,
        status: status.to_string(),
    }))
}

async fn delete_harness_session(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_harness(&state, &headers)?;
    ensure_harness_session(&state, &session_id).await?;
    let (workspace, _, _) = conversation_route(&state, &session_id).await?;
    if is_remote_conversation_active(&session_id).await {
        return Err(GatewayError::bad_request(
            "Cancel the active run before deleting this session",
        ));
    }
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Delete {
            conv_id: session_id.clone(),
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    state
        .harness_runs
        .lock()
        .await
        .retain(|_, run| run.session_id != session_id);
    state
        .harness_idempotency
        .lock()
        .await
        .retain(|key, _| !key.starts_with(&format!("{session_id}:")));
    state.harness_sessions.lock().await.remove(&session_id);
    Ok(StatusCode::NO_CONTENT)
}

async fn create_harness_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Json(request): Json<CreateHarnessRunRequest>,
) -> Result<(StatusCode, Json<HarnessRunAccepted>), GatewayError> {
    authorize_harness(&state, &headers)?;
    ensure_harness_session(&state, &session_id).await?;
    conversation_route(&state, &session_id).await?;
    let idempotency = request
        .idempotency_key
        .as_ref()
        .map(|key| {
            if key.is_empty() || key.len() > 128 {
                return Err(GatewayError::bad_request(
                    "Idempotency key must contain 1 to 128 bytes",
                ));
            }
            Ok(format!("{session_id}:{key}"))
        })
        .transpose()?;
    let run_id = uuid::Uuid::new_v4().to_string();
    if let Some(composite) = idempotency.as_ref() {
        let mut keys = state.harness_idempotency.lock().await;
        if let Some(run_id) = keys.get(composite).cloned() {
            return Ok((
                StatusCode::OK,
                Json(HarnessRunAccepted {
                    run_id,
                    session_id,
                    status: "accepted",
                }),
            ));
        }
        keys.insert(composite.clone(), run_id.clone());
    }

    let user_message_id = uuid::Uuid::new_v4().to_string();
    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let run_request = RunRequest {
        text: request.input,
        user_message_id: user_message_id.clone(),
        assistant_message_id: assistant_message_id.clone(),
        attachments: request.attachments,
        contexts: Vec::new(),
        model_binding: request.model,
    };
    if let Err(error) = submit_run(&state, session_id.clone(), run_request).await {
        if let Some(composite) = idempotency {
            let mut keys = state.harness_idempotency.lock().await;
            if keys.get(&composite) == Some(&run_id) {
                keys.remove(&composite);
            }
        }
        return Err(error);
    }
    {
        let mut runs = state.harness_runs.lock().await;
        if runs.len() >= 1024 {
            if let Some(oldest) = runs
                .iter()
                .min_by_key(|(_, run)| run.created_at)
                .map(|(id, _)| id.clone())
            {
                runs.remove(&oldest);
            }
        }
        runs.insert(
            run_id.clone(),
            HarnessRunRecord {
                session_id: session_id.clone(),
                created_at: now_secs(),
                user_message_id,
                assistant_message_id,
            },
        );
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(HarnessRunAccepted {
            run_id,
            session_id,
            status: "accepted",
        }),
    ))
}

async fn harness_run_record(
    state: &GatewayState,
    run_id: &str,
) -> Result<HarnessRunRecord, GatewayError> {
    state
        .harness_runs
        .lock()
        .await
        .get(run_id)
        .cloned()
        .ok_or_else(|| GatewayError {
            status: StatusCode::NOT_FOUND,
            message: "Harness run not found".to_string(),
        })
}

async fn ensure_harness_session(
    state: &GatewayState,
    session_id: &str,
) -> Result<(), GatewayError> {
    if state.harness_sessions.lock().await.contains(session_id) {
        Ok(())
    } else {
        Err(GatewayError {
            status: StatusCode::NOT_FOUND,
            message: "Harness session not found".to_string(),
        })
    }
}

fn project_harness_run(
    run_id: &str,
    record: &HarnessRunRecord,
    state: RemoteConversationState,
) -> HarnessRunState {
    let user_index = state
        .messages
        .iter()
        .position(|message| message.id == record.user_message_id);
    let assistant_index = state
        .messages
        .iter()
        .position(|message| message.id == record.assistant_message_id);
    let is_latest = assistant_index.is_none_or(|index| index + 1 == state.messages.len());
    let assistant_aborted = assistant_index.is_some_and(|index| {
        state.messages[index].status == crate::checkpoint::CheckpointMessageStatus::Aborted
    });
    let status = if !is_latest {
        if assistant_aborted {
            "cancelled"
        } else {
            "completed"
        }
    } else {
        match state.phase {
            Some(CheckpointPhase::Interrupted) => "interrupted",
            Some(CheckpointPhase::FinalCompleted) => "completed",
            Some(CheckpointPhase::FinalCancelled) => "cancelled",
            Some(CheckpointPhase::FinalFailed) => "failed",
            Some(CheckpointPhase::BeforeCompletion) => "running",
            None if user_index.is_none() => "accepted",
            None => "running",
        }
    };
    let start = user_index.unwrap_or(state.messages.len());
    let end = assistant_index
        .map(|index| index + 1)
        .unwrap_or(state.messages.len());
    HarnessRunState {
        run_id: run_id.to_string(),
        session_id: record.session_id.clone(),
        status: status.to_string(),
        checkpoint_id: state.checkpoint_id,
        messages: state
            .messages
            .into_iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .map(|message| {
                let text = crate::checkpoint::checkpoint_message_display_text(&message);
                HarnessMessage {
                    id: message.id,
                    role: message.role,
                    text,
                    status: match message.status {
                        crate::checkpoint::CheckpointMessageStatus::Completed => {
                            "completed".to_string()
                        }
                        crate::checkpoint::CheckpointMessageStatus::Aborted => {
                            "aborted".to_string()
                        }
                    },
                    timestamp: message.timestamp,
                }
            })
            .collect(),
        interrupts: state.interrupts,
        created_at: record.created_at,
    }
}

async fn get_harness_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
) -> Result<Json<HarnessRunState>, GatewayError> {
    authorize_harness(&state, &headers)?;
    let record = harness_run_record(&state, &run_id).await?;
    conversation_route(&state, &record.session_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &record.session_id).await;
    Ok(Json(project_harness_run(&run_id, &record, snapshot)))
}

async fn harness_run_events(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    authorize_harness(&state, &headers)?;
    let record = harness_run_record(&state, &run_id).await?;
    let (workspace, _, _) = conversation_route(&state, &record.session_id).await?;
    let stream = open_remote_workspace_state_stream(&workspace, &record.session_id)
        .await
        .map_err(GatewayError::unavailable)?;
    let events = futures::stream::unfold(
        (BufReader::new(stream).lines(), 0_u64, run_id, record),
        |(mut lines, sequence, run_id, record)| async move {
            match lines.next_line().await {
                Ok(Some(json)) => {
                    let snapshot = match serde_json::from_str::<RemoteConversationState>(&json) {
                        Ok(snapshot) => snapshot,
                        Err(_) => return None,
                    };
                    let next_sequence = sequence + 1;
                    let envelope = HarnessEventEnvelope {
                        protocol_version: openagent_protocol::SDK_PROTOCOL_VERSION,
                        run_id: run_id.clone(),
                        sequence: next_sequence,
                        event_type: "run.state",
                        data: project_harness_run(&run_id, &record, snapshot),
                    };
                    let data = match serde_json::to_string(&envelope) {
                        Ok(data) => data,
                        Err(_) => return None,
                    };
                    Some((
                        Ok(Event::default()
                            .id(next_sequence.to_string())
                            .event("run.state")
                            .data(data)),
                        (lines, next_sequence, run_id, record),
                    ))
                }
                Ok(None) | Err(_) => None,
            }
        },
    );
    Ok(Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn cancel_harness_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_harness(&state, &headers)?;
    let record = harness_run_record(&state, &run_id).await?;
    let (workspace, _, _) = conversation_route(&state, &record.session_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Cancel {
            conv_id: record.session_id,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

async fn respond_harness_interrupt(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((run_id, interrupt_id)): AxumPath<(String, String)>,
    Json(request): Json<InterruptResponseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_harness(&state, &headers)?;
    let record = harness_run_record(&state, &run_id).await?;
    let (workspace, _, _) = conversation_route(&state, &record.session_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &record.session_id).await;
    let interrupt = snapshot
        .interrupts
        .iter()
        .find(|interrupt| interrupt.id == interrupt_id)
        .ok_or_else(|| GatewayError::bad_request("Interrupt is stale or already resolved"))?;
    validate_interrupt_value(interrupt, &request.response)?;
    let response = serde_json::to_string(&request.response)
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Resume {
            conv_id: record.session_id,
            interrupt_id,
            response,
            branch_id: None,
            assistant_message_id: uuid::Uuid::new_v4().to_string(),
            model_binding: None,
            await_outcome: false,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub async fn get_remote_gateway_status() -> Result<RemoteGatewayStatus, String> {
    let config = load_remote_gateway_config().await?;
    Ok(RemoteGatewayStatus {
        enabled: config.enabled,
        url: format!("http://127.0.0.1:{GATEWAY_PORT}/remote"),
        lan_url: discover_lan_url().await,
        pairing_code: load_or_create_pairing_code().await?,
    })
}

async fn enforce_network_scope(
    AxumState(state): AxumState<GatewayState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Result<Response, GatewayError> {
    let allow_lan_access = match state.allow_lan_access {
        Some(value) => value,
        None => {
            load_remote_gateway_config()
                .await
                .map_err(GatewayError::unavailable)?
                .allow_lan_access
        }
    };
    if remote_peer_allowed(peer, allow_lan_access) {
        Ok(next.run(request).await)
    } else {
        Err(GatewayError::forbidden("LAN access is disabled"))
    }
}

async fn reject_writes_while_draining(
    AxumState(state): AxumState<GatewayState>,
    request: Request,
    next: Next,
) -> Result<Response, GatewayError> {
    if write_blocked_while_draining(
        request.method(),
        request.uri().path(),
        state.draining.load(Ordering::Acquire),
    ) {
        return Err(GatewayError::unavailable(
            "Runtime is draining for a supervised restart",
        ));
    }
    Ok(next.run(request).await)
}

fn write_blocked_while_draining(method: &Method, path: &str, draining: bool) -> bool {
    draining
        && path != "/api/desktop/drain"
        && path != "/api/desktop/resume"
        && matches!(
            *method,
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
        )
}

fn remote_peer_allowed(peer: SocketAddr, allow_lan_access: bool) -> bool {
    peer.ip().is_loopback() || allow_lan_access
}

async fn discover_lan_url() -> Option<String> {
    let socket = tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await.ok()?;
    socket.connect(("192.0.2.1", 80)).await.ok()?;
    let address = socket.local_addr().ok()?;
    (!address.ip().is_loopback() && !address.ip().is_unspecified())
        .then(|| format!("http://{}:{GATEWAY_PORT}/remote", address.ip()))
}

pub async fn rotate_remote_gateway_pairing_code() -> Result<String, String> {
    let code = new_secret(8);
    save_pairing_code(&code).await?;
    Ok(code)
}

async fn frontend_asset(
    AxumState(state): AxumState<GatewayState>,
    request: Request,
) -> Result<Response, GatewayError> {
    ensure_enabled(&state).await?;
    let uri = request.uri().clone();
    #[cfg(debug_assertions)]
    if is_websocket_upgrade(request.headers()) {
        return proxy_vite_websocket(request).await;
    }
    let requested = uri.path().trim_start_matches('/').trim_end_matches('/');
    if requested.is_empty() {
        return Ok(Redirect::temporary("/remote").into_response());
    }
    if requested.starts_with("api/") {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    #[cfg(debug_assertions)]
    return proxy_vite_http(request).await;

    #[cfg(not(debug_assertions))]
    {
        if requested
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
        {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        let asset_path = if requested == "remote" || !requested.contains('.') {
            "index.html"
        } else {
            requested
        };
        if asset_path != "index.html"
            && asset_path != "favicon.png"
            && !asset_path.starts_with("_app/")
        {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        let asset = state
            .runtime
            .frontend_asset(asset_path)
            .ok_or_else(|| GatewayError {
                status: StatusCode::NOT_FOUND,
                message: "Frontend asset not found".to_string(),
            })?;
        let script_hash = (asset_path == "index.html")
            .then(|| index_script_hash(&asset.bytes))
            .transpose()?;
        let mime_type = asset.mime_type.clone();
        let mut response = Response::new(Body::from(asset.bytes));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&mime_type)
                .map_err(|_| GatewayError::bad_request("Invalid frontend asset type"))?,
        );
        if let Some(script_hash) = script_hash {
            response.headers_mut().insert(
            "content-security-policy",
            HeaderValue::from_str(&format!("default-src 'self'; script-src 'self' 'sha256-{script_hash}'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-src 'self' data:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"))
                .map_err(|_| GatewayError::bad_request("Invalid frontend security policy"))?,
        );
        }
        Ok(response)
    }
}

#[cfg(debug_assertions)]
fn vite_dev_origin() -> String {
    std::env::var("OPENAGENT_VITE_DEV_URL")
        .unwrap_or_else(|_| DEFAULT_VITE_DEV_ORIGIN.to_string())
        .trim_end_matches('/')
        .to_string()
}

#[cfg(debug_assertions)]
fn vite_dev_url(uri: &Uri, websocket: bool) -> Result<String, GatewayError> {
    let origin = vite_dev_origin();
    let origin = if websocket {
        origin
            .strip_prefix("https://")
            .map(|value| format!("wss://{value}"))
            .or_else(|| {
                origin
                    .strip_prefix("http://")
                    .map(|value| format!("ws://{value}"))
            })
            .ok_or_else(|| GatewayError::unavailable("Invalid Vite development URL"))?
    } else {
        origin
    };
    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    Ok(format!("{origin}{path_and_query}"))
}

#[cfg(debug_assertions)]
async fn proxy_vite_http(request: Request) -> Result<Response, GatewayError> {
    let url = vite_dev_url(request.uri(), false)?;
    let mut headers = request.headers().clone();
    headers.remove(header::HOST);
    headers.remove(header::CONNECTION);
    headers.remove(header::UPGRADE);
    let upstream = reqwest::Client::new()
        .request(request.method().clone(), url)
        .headers(headers)
        .send()
        .await
        .map_err(|error| {
            GatewayError::unavailable(format!("Vite development server is unavailable: {error}"))
        })?;
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    headers.remove(header::CONNECTION);
    headers.remove(header::TRANSFER_ENCODING);
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss:; img-src 'self' data: blob:; frame-src 'self' data: blob:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"),
    );
    let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

#[cfg(debug_assertions)]
fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

#[cfg(debug_assertions)]
async fn proxy_vite_websocket(request: Request) -> Result<Response, GatewayError> {
    let url = vite_dev_url(request.uri(), true)?;
    let offered_protocol = request
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .cloned();
    let (mut parts, _) = request.into_parts();
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .map_err(|_| GatewayError::bad_request("Invalid WebSocket upgrade request"))?;
    Ok(upgrade
        .protocols(["vite-hmr"])
        .on_upgrade(move |browser_socket| async move {
            let mut upstream_request = match url.into_client_request() {
                Ok(request) => request,
                Err(error) => {
                    tracing::warn!(%error, "failed to prepare Vite HMR WebSocket request");
                    return;
                }
            };
            if let Some(protocol) = offered_protocol {
                upstream_request
                    .headers_mut()
                    .insert(header::SEC_WEBSOCKET_PROTOCOL, protocol);
            }
            match tokio_tungstenite::connect_async(upstream_request).await {
                Ok((vite_socket, _)) => bridge_vite_websocket(browser_socket, vite_socket).await,
                Err(error) => tracing::warn!(%error, "failed to connect to Vite HMR WebSocket"),
            }
        })
        .into_response())
}

#[cfg(debug_assertions)]
async fn bridge_vite_websocket<S>(
    browser_socket: WebSocket,
    vite_socket: tokio_tungstenite::WebSocketStream<S>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut browser_sender, mut browser_receiver) = browser_socket.split();
    let (mut vite_sender, mut vite_receiver) = vite_socket.split();
    loop {
        tokio::select! {
            browser_message = browser_receiver.next() => {
                let Some(Ok(message)) = browser_message else { break };
                let message = match message {
                    WebSocketMessage::Text(value) => TungsteniteMessage::Text(value.to_string().into()),
                    WebSocketMessage::Binary(value) => TungsteniteMessage::Binary(value.to_vec().into()),
                    WebSocketMessage::Ping(value) => TungsteniteMessage::Ping(value.to_vec().into()),
                    WebSocketMessage::Pong(value) => TungsteniteMessage::Pong(value.to_vec().into()),
                    WebSocketMessage::Close(_) => TungsteniteMessage::Close(None),
                };
                if vite_sender.send(message).await.is_err() { break; }
            }
            vite_message = vite_receiver.next() => {
                let Some(Ok(message)) = vite_message else { break };
                let message = match message {
                    TungsteniteMessage::Text(value) => WebSocketMessage::Text(value.to_string().into()),
                    TungsteniteMessage::Binary(value) => WebSocketMessage::Binary(value.to_vec().into()),
                    TungsteniteMessage::Ping(value) => WebSocketMessage::Ping(value.to_vec().into()),
                    TungsteniteMessage::Pong(value) => WebSocketMessage::Pong(value.to_vec().into()),
                    TungsteniteMessage::Close(_) => WebSocketMessage::Close(None),
                    TungsteniteMessage::Frame(_) => continue,
                };
                if browser_sender.send(message).await.is_err() { break; }
            }
        }
    }
}

#[cfg(any(not(debug_assertions), test))]
fn index_script_hash(html: &[u8]) -> Result<String, GatewayError> {
    const OPEN: &[u8] = b"<script>";
    const CLOSE: &[u8] = b"</script>";
    let start = html
        .windows(OPEN.len())
        .position(|window| window == OPEN)
        .map(|index| index + OPEN.len())
        .ok_or_else(|| GatewayError::unavailable("Frontend entry script is missing"))?;
    let end = html[start..]
        .windows(CLOSE.len())
        .position(|window| window == CLOSE)
        .map(|index| start + index)
        .ok_or_else(|| GatewayError::unavailable("Frontend entry script is malformed"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&html[start..end])))
}

async fn pair(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<PairRequest>,
) -> Result<Response, GatewayError> {
    ensure_enabled(&state).await?;
    validate_same_origin(&headers)?;
    let _pairing_guard = state.pairing_lock.lock().await;
    let now = Instant::now();
    {
        let mut failures = state.failed_pairings.lock().await;
        while failures
            .front()
            .is_some_and(|at| now.duration_since(*at) > Duration::from_secs(60))
        {
            failures.pop_front();
        }
        if failures.len() >= 5 {
            return Err(GatewayError {
                status: StatusCode::TOO_MANY_REQUESTS,
                message: "Too many pairing attempts".to_string(),
            });
        }
    }
    let expected = load_or_create_pairing_code()
        .await
        .map_err(GatewayError::unavailable)?;
    if !constant_time_eq(request.code.trim().as_bytes(), expected.as_bytes()) {
        state.failed_pairings.lock().await.push_back(now);
        return Err(GatewayError::unauthorized());
    }

    let token = new_secret(64);
    let csrf = new_secret(32);
    state.sessions.lock().await.insert(
        hash_secret(&token),
        GatewaySession {
            csrf: csrf.clone(),
            expires_at: now + SESSION_LIFETIME,
        },
    );
    save_pairing_code(&new_secret(8))
        .await
        .map_err(GatewayError::unavailable)?;
    state
        .runtime
        .state()
        .events
        .emit("remote-gateway-pairing-code-rotated", ())
        .ok();
    let secure = forwarded_https(&headers);
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_LIFETIME.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    let mut response = Json(SessionResponse {
        csrf,
        protocol_version: openagent_protocol::SDK_PROTOCOL_VERSION,
    })
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|_| GatewayError::bad_request("Invalid session cookie"))?,
    );
    Ok(response)
}

async fn session(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<SessionResponse>, GatewayError> {
    ensure_enabled(&state).await?;
    let session = authenticate(&state, &headers).await?;
    Ok(Json(SessionResponse {
        csrf: session.csrf,
        protocol_version: openagent_protocol::SDK_PROTOCOL_VERSION,
    }))
}

async fn agent_commands(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<openagent_protocol::CommandSpec>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    Ok(Json(
        super::agent_commands_for_state(state.runtime.state()).await,
    ))
}

async fn remote_preferences(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<RemotePreferences>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let app_state = state.runtime.state();
    let config = app_state.config.lock().await;
    Ok(Json(RemotePreferences {
        theme: config.theme.clone(),
        language: config.language.clone(),
        message_layout: config.message_layout.clone(),
        message_double_column_min_width: config.message_double_column_min_width,
        book_mode_font_size: config.book_mode_font_size,
    }))
}

async fn workspaces(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteWorkspace>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let paths = allowed_workspace_paths(&state).await?;
    let values = paths
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .map(|path| RemoteWorkspace {
            id: workspace_id(&path),
            name: Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_string(),
        })
        .collect();
    Ok(Json(values))
}

async fn roles(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(workspace_id_value): AxumPath<String>,
) -> Result<Json<Vec<AgentRole>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    resolve_allowed_workspace(&state, &workspace_id_value).await?;
    let app_state = state.runtime.state();
    let db_path = app_state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|memory| memory.db_path.clone())
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let roles = ConversationMemory::from_path(db_path)
        .list_agent_roles(&["global".to_string()])
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    Ok(Json(roles))
}

async fn workspace_files(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(workspace_id_value): AxumPath<String>,
    Query(params): Query<WorkspaceFilesQuery>,
) -> Result<Json<Vec<String>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let workspace = resolve_allowed_workspace(&state, &workspace_id_value).await?;
    super::skills_files_mcp::list_workspace_files_from_root(PathBuf::from(workspace), params.query)
        .await
        .map(Json)
        .map_err(GatewayError::bad_request)
}

async fn models(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteModel>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let config = state.runtime.state().config.lock().await.clone();
    let values = config
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .flat_map(|provider| {
            provider.models.iter().map(|model| RemoteModel {
                provider_id: provider.id.clone(),
                provider_name: provider.name.clone(),
                model: model.clone(),
                is_default: config.defaults.chat_model.provider_id == provider.id
                    && config.defaults.chat_model.model == *model,
            })
        })
        .collect();
    Ok(Json(values))
}

async fn conversations(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(workspace_id_value): AxumPath<String>,
) -> Result<Json<Vec<RemoteConversationMeta>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let workspace = resolve_allowed_workspace(&state, &workspace_id_value).await?;
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let values = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?
        .get_conversations(Some(workspace))
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?
        .into_iter()
        .map(RemoteConversationMeta::from)
        .collect();
    Ok(Json(values))
}

async fn upload_attachment(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<UploadAttachmentRequest>,
) -> Result<Json<RemoteAttachment>, GatewayError> {
    authorize_write(&state, &headers).await?;
    store_remote_attachment(request).await
}

async fn store_remote_attachment(
    request: UploadAttachmentRequest,
) -> Result<Json<RemoteAttachment>, GatewayError> {
    let name = request.name.trim();
    if name.is_empty() || name.len() > 255 {
        return Err(GatewayError::bad_request(
            "Attachment name must contain 1 to 255 bytes",
        ));
    }
    let path = save_pasted_attachment(name.to_string(), request.content_base64)
        .await
        .map_err(GatewayError::bad_request)?;
    let mime_type = mime_guess::from_path(name)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    let kind = if mime_type.starts_with("image/") && mime_type != "image/svg+xml" {
        "image"
    } else {
        "document"
    };
    Ok(Json(RemoteAttachment {
        path,
        name: name.to_string(),
        kind: kind.to_string(),
        mime_type,
    }))
}

async fn remote_attachment_preview(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(blob_id): AxumPath<String>,
    Query(query): Query<AttachmentPreviewQuery>,
) -> Result<Json<AttachmentPreview>, GatewayError> {
    authorize_read(&state, &headers).await?;
    if !blob_id.starts_with("sha256:") || query.name.trim().is_empty() || query.name.len() > 255 {
        return Err(GatewayError::bad_request(
            "Invalid attachment preview request",
        ));
    }
    read_attachment_preview(state.runtime.state(), blob_id, query.name)
        .await
        .map(Json)
        .map_err(GatewayError::bad_request)
}

async fn repair_remote_attachment(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(blob_id): AxumPath<String>,
    Json(request): Json<RepairAttachmentRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let name = request.name.trim();
    if !blob_id.starts_with("sha256:") || name.is_empty() || name.len() > 255 {
        return Err(GatewayError::bad_request(
            "Invalid attachment repair request",
        ));
    }
    repair_attachment_blob_content(
        state.runtime.state(),
        blob_id,
        name.to_string(),
        request.content_base64,
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn create_conversation(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<CreateConversationRequest>,
) -> Result<Json<CreateConversationResponse>, GatewayError> {
    authorize_write(&state, &headers).await?;
    create_conversation_record(&state, request, "Remote conversation", "remote_gateway").await
}

async fn create_conversation_record(
    state: &GatewayState,
    request: CreateConversationRequest,
    title: &str,
    flow_kind: &str,
) -> Result<Json<CreateConversationResponse>, GatewayError> {
    let workspace = resolve_allowed_workspace(&state, &request.workspace_id).await?;
    validate_role(&state, &workspace, request.role_id.as_deref()).await?;
    let conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    memory
        .create_conversation(ConversationMeta {
            id: conv_id.clone(),
            title: title.to_string(),
            workspace,
            created_at: now,
            updated_at: now,
            pinned: false,
            is_last_active: false,
            parent_conv_id: None,
            compacted_from_conv_id: None,
            flow_kind: Some(flow_kind.to_string()),
            flow_status: Some("running".to_string()),
            role_id: request.role_id,
        })
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    memory
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: conv_id.clone(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    Ok(Json(CreateConversationResponse { conv_id, branch_id }))
}

async fn update_conversation_remote(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<UpdateConversationRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    conversation_route(&state, &conv_id).await?;
    let title_was_supplied = request.patch.title.is_some();
    let title = request.patch.title.map(|title| title.trim().to_string());
    if title
        .as_ref()
        .is_some_and(|title| title.is_empty() || title.len() > 200)
    {
        return Err(GatewayError::bad_request(
            "Conversation title must contain 1 to 200 bytes",
        ));
    }
    if title.is_none() && request.patch.pinned.is_none() {
        return Err(GatewayError::bad_request("Conversation patch is empty"));
    }
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?
        .update_conversation(
            conv_id,
            ConvPatch {
                title,
                title_source: title_was_supplied.then(|| "manual".to_string()),
                pinned: request.patch.pinned,
                updated_at: Some(now_secs()),
            },
        )
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_conversation_remote(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    if is_remote_conversation_active(&conv_id).await {
        return Err(GatewayError::bad_request(
            "Cancel the active run before deleting this conversation",
        ));
    }
    send_remote_workspace_action(&workspace, RemoteWorkspaceAction::Delete { conv_id })
        .await
        .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(&workspace, RemoteWorkspaceAction::Cancel { conv_id })
        .await
        .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct StreamPauseRequest {
    paused: bool,
}

async fn set_run_stream_paused(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<StreamPauseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SetStreamPaused {
            conv_id,
            paused: request.paused,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

async fn skip_run_memory_retrieval(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SkipMemoryRetrieval { conv_id },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

async fn run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<RunRequest>,
) -> Result<Response, GatewayError> {
    authorize_write(&state, &headers).await?;
    submit_run(&state, conv_id, request).await
}

async fn submit_run(
    state: &GatewayState,
    conv_id: String,
    request: RunRequest,
) -> Result<Response, GatewayError> {
    validate_message_id(&request.user_message_id)?;
    validate_message_id(&request.assistant_message_id)?;
    if (request.text.trim().is_empty() && request.attachments.is_empty())
        || request.text.len() > 64 * 1024
    {
        return Err(GatewayError::bad_request(
            "Instruction must contain 1 to 65536 bytes",
        ));
    }
    if request.attachments.len() > 8 {
        return Err(GatewayError::bad_request(
            "A run can contain at most 8 attachments",
        ));
    }
    validate_remote_attachment_paths(&request.attachments).await?;
    if let Some(binding) = request.model_binding.as_ref() {
        validate_model_binding(state, binding).await?;
    }
    let await_outcome = OpenAgentFacade::submission_requires_synchronous_outcome(&request.text)
        .map_err(GatewayError::bad_request)?;
    let (workspace, branch_id, parent_checkpoint_id) = conversation_route(state, &conv_id).await?;
    let outcome = send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Submit {
            conv_id,
            text: request.text,
            parent_checkpoint_id,
            branch_id,
            user_message_id: request.user_message_id,
            assistant_message_id: request.assistant_message_id,
            attachments: request.attachments,
            contexts: request.contexts,
            model_binding: request.model_binding,
            await_outcome,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    let body = outcome.unwrap_or_else(|| serde_json::json!({ "type": "run_accepted" }));
    Ok((StatusCode::OK, Json(body)).into_response())
}

async fn fork_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<ForkRunRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    validate_message_id(&request.user_message_id)?;
    validate_message_id(&request.assistant_message_id)?;
    if (request.text.trim().is_empty() && request.attachments.is_empty())
        || request.text.len() > 64 * 1024
    {
        return Err(GatewayError::bad_request(
            "Instruction or attachments are required and text cannot exceed 65536 bytes",
        ));
    }
    if request.forked_from_message_id.is_empty() || request.forked_from_message_id.len() > 128 {
        return Err(GatewayError::bad_request("Invalid fork message ID"));
    }
    if request.attachments.len() > 8 {
        return Err(GatewayError::bad_request(
            "A run can contain at most 8 attachments",
        ));
    }
    validate_remote_attachment_inputs(&request.attachments).await?;
    if let Some(binding) = request.model_binding.as_ref() {
        validate_model_binding(&state, binding).await?;
    }

    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let parent_branch_id = validate_fork_point(
        &state,
        &conv_id,
        &request.source_checkpoint_id,
        &request.forked_from_message_id,
        request.parent_checkpoint_id.as_deref(),
    )
    .await?;
    let branch_id = uuid::Uuid::new_v4().to_string();
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::ForkSubmit {
            conv_id,
            text: request.text,
            parent_checkpoint_id: request.parent_checkpoint_id,
            parent_branch_id,
            branch_id,
            forked_from_message_id: request.forked_from_message_id,
            attachments: request.attachments,
            contexts: request.contexts,
            model_binding: request.model_binding,
            user_message_id: request.user_message_id,
            assistant_message_id: request.assistant_message_id,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

async fn conversation_state(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<RemoteConversationState>, GatewayError> {
    authorize_read(&state, &headers).await?;
    conversation_route(&state, &conv_id).await?;
    Ok(Json(
        load_conversation_state(state.runtime.state(), &conv_id).await,
    ))
}

async fn conversation_history(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<RemoteConversationHistory>, GatewayError> {
    authorize_read(&state, &headers).await?;
    conversation_route(&state, &conv_id).await?;
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let checkpoints = memory
        .get_renderable_checkpoints(conv_id.clone())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branches = memory
        .get_branches(conv_id.clone())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let active_branch_tip = memory
        .get_active_branch_tip(conv_id.clone())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let mut file_changes = memory
        .get_file_changes(conv_id)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    for change in &mut file_changes {
        change.old_content_z = None;
        change.new_content_z = None;
        change.new_hash = None;
    }
    Ok(Json(RemoteConversationHistory {
        checkpoints,
        branches,
        active_branch_tip,
        file_changes,
    }))
}

async fn switch_conversation_branch(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<SwitchBranchRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SwitchBranch {
            conv_id,
            checkpoint_id: request.checkpoint_id,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn revert_remote_file_change(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((conv_id, change_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::RevertFileChange { conv_id, change_id },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn open_remote_workspace_path(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<WorkspacePathRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    resolve_remote_workspace_path(&workspace, &request.path, "Open path", false).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::OpenPath {
            conv_id,
            path: request.path,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn read_remote_workspace_text_snippet(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<WorkspaceTextSnippetRequest>,
) -> Result<Json<RemoteWorkspaceTextSnippet>, GatewayError> {
    const MAX_PREVIEW_LINES: usize = 200;
    const MAX_TEXT_FILE_BYTES: u64 = 10 * 1024 * 1024;

    authorize_write(&state, &headers).await?;
    if request.start_line == 0
        || request.end_line < request.start_line
        || request.end_line - request.start_line >= MAX_PREVIEW_LINES
    {
        return Err(GatewayError::bad_request(format!(
            "Invalid line range: {}-{}",
            request.start_line, request.end_line
        )));
    }
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let resolved =
        resolve_remote_workspace_path(&workspace, &request.path, "File preview", true).await?;
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    if metadata.len() > MAX_TEXT_FILE_BYTES {
        return Err(GatewayError::bad_request(format!(
            "File is too large: {} bytes (max {MAX_TEXT_FILE_BYTES})",
            metadata.len()
        )));
    }
    let content = tokio::fs::read_to_string(&resolved)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let lines = content
        .lines()
        .skip(request.start_line - 1)
        .take(request.end_line - request.start_line + 1)
        .map(ToOwned::to_owned)
        .collect();
    Ok(Json(RemoteWorkspaceTextSnippet {
        start_line: request.start_line,
        lines,
    }))
}

async fn resolve_remote_workspace_media(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<WorkspaceMediaRequest>,
) -> Result<Json<RemoteWorkspaceMediaSource>, GatewayError> {
    authorize_write(&state, &headers).await?;
    if !matches!(request.kind.as_str(), "image" | "video") {
        return Err(GatewayError::bad_request(format!(
            "Unsupported media kind: {}",
            request.kind
        )));
    }
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let resolved = resolve_remote_workspace_path(&workspace, &request.path, "Media", true).await?;
    let mime_type = remote_workspace_media_mime(&resolved, &request.kind)
        .ok_or_else(|| GatewayError::bad_request("Unsupported media file extension"))?;
    let token = register_remote_asset_grant(&state, resolved).await;
    Ok(Json(RemoteWorkspaceMediaSource {
        url: format!("/api/media-assets/{token}"),
        mime_type: mime_type.to_string(),
    }))
}

async fn remote_media_asset(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
) -> Result<Response, GatewayError> {
    authorize_read(&state, &headers).await?;
    let grant = remote_asset_grant(&state, &token).await?;
    serve_remote_asset(grant.file, &headers).await
}

async fn register_remote_asset_grant(state: &GatewayState, file: PathBuf) -> String {
    const ASSET_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
    const MAX_ASSET_GRANTS: usize = 512;

    let token = new_secret(32);
    let now = Instant::now();
    let mut grants = state.asset_grants.lock().await;
    grants.retain(|_, grant| grant.expires_at > now);
    if grants.len() >= MAX_ASSET_GRANTS {
        if let Some(oldest) = grants
            .iter()
            .min_by_key(|(_, grant)| grant.expires_at)
            .map(|(token, _)| token.clone())
        {
            grants.remove(&oldest);
        }
    }
    grants.insert(
        token.clone(),
        RemoteAssetGrant {
            file,
            expires_at: now + ASSET_LIFETIME,
        },
    );
    token
}

async fn remote_asset_grant(
    state: &GatewayState,
    token: &str,
) -> Result<RemoteAssetGrant, GatewayError> {
    let now = Instant::now();
    let mut grants = state.asset_grants.lock().await;
    grants.retain(|_, grant| grant.expires_at > now);
    grants
        .get(token)
        .cloned()
        .ok_or_else(|| GatewayError::forbidden("Asset grant is invalid or expired"))
}

async fn serve_remote_asset(path: PathBuf, headers: &HeaderMap) -> Result<Response, GatewayError> {
    let metadata = tokio::fs::metadata(&path).await.map_err(|_| GatewayError {
        status: StatusCode::NOT_FOUND,
        message: "Asset not found".to_string(),
    })?;
    if !metadata.is_file() {
        return Err(GatewayError {
            status: StatusCode::NOT_FOUND,
            message: "Asset not found".to_string(),
        });
    }
    let size = metadata.len();
    let requested_range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(|value| parse_remote_byte_range(value, size))
        .transpose()?;
    let (start, end, status) = requested_range
        .map(|(start, end)| (start, end, StatusCode::PARTIAL_CONTENT))
        .unwrap_or_else(|| (0, size.saturating_sub(1), StatusCode::OK));
    let length = if size == 0 { 0 } else { end - start + 1 };
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| GatewayError::unavailable(error.to_string()))?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|error| GatewayError::unavailable(error.to_string()))?;
    }
    let stream = ReaderStream::new(file.take(length));
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    let response_headers = response.headers_mut();
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.essence_str())
            .map_err(|_| GatewayError::bad_request("Invalid asset content type"))?,
    );
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response_headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .map_err(|_| GatewayError::bad_request("Invalid asset length"))?,
    );
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{size}"))
                .map_err(|_| GatewayError::bad_request("Invalid asset range"))?,
        );
    }
    Ok(response)
}

fn parse_remote_byte_range(value: &str, size: u64) -> Result<(u64, u64), GatewayError> {
    let range = value
        .strip_prefix("bytes=")
        .and_then(|value| (!value.contains(',')).then_some(value))
        .ok_or_else(|| GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Unsupported byte range".to_string(),
        })?;
    let (start, end) = range.split_once('-').ok_or_else(|| GatewayError {
        status: StatusCode::RANGE_NOT_SATISFIABLE,
        message: "Invalid byte range".to_string(),
    })?;
    if size == 0 {
        return Err(GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Empty assets do not contain byte ranges".to_string(),
        });
    }
    let (start, end) = if start.is_empty() {
        let suffix = end
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| GatewayError {
                status: StatusCode::RANGE_NOT_SATISFIABLE,
                message: "Invalid byte range".to_string(),
            })?;
        (size.saturating_sub(suffix.min(size)), size - 1)
    } else {
        let start = start.parse::<u64>().map_err(|_| GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Invalid byte range".to_string(),
        })?;
        let end = if end.is_empty() {
            size - 1
        } else {
            end.parse::<u64>().map_err(|_| GatewayError {
                status: StatusCode::RANGE_NOT_SATISFIABLE,
                message: "Invalid byte range".to_string(),
            })?
        };
        (start, end.min(size - 1))
    };
    if start >= size || start > end {
        return Err(GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Byte range is outside the asset".to_string(),
        });
    }
    Ok((start, end))
}

async fn resolve_remote_workspace_path(
    workspace: &str,
    path: &str,
    purpose: &str,
    require_file: bool,
) -> Result<PathBuf, GatewayError> {
    let root = tokio::fs::canonicalize(workspace)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let candidate = crate::wsl::resolve_input_path(&root, path);
    let resolved = tokio::fs::canonicalize(&candidate).await.map_err(|_| {
        GatewayError::bad_request(format!("Path not found: {}", candidate.display()))
    })?;
    if !resolved.starts_with(&root) {
        return Err(GatewayError::forbidden(format!(
            "{purpose} path escapes the workspace root"
        )));
    }
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    if require_file && !metadata.is_file() {
        return Err(GatewayError::bad_request("Path is not a file"));
    }
    Ok(resolved)
}

fn remote_workspace_media_mime(path: &Path, kind: &str) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match (kind, extension.as_str()) {
        ("image", "jpg" | "jpeg") => Some("image/jpeg"),
        ("image", "png") => Some("image/png"),
        ("image", "gif") => Some("image/gif"),
        ("image", "webp") => Some("image/webp"),
        ("image", "svg") => Some("image/svg+xml"),
        ("image", "bmp") => Some("image/bmp"),
        ("image", "avif") => Some("image/avif"),
        ("video", "mp4" | "m4v") => Some("video/mp4"),
        ("video", "webm") => Some("video/webm"),
        ("video", "ogv" | "ogg") => Some("video/ogg"),
        ("video", "mov") => Some("video/quicktime"),
        _ => None,
    }
}

async fn conversation_events(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let stream = open_remote_workspace_state_stream(&workspace, &conv_id)
        .await
        .map_err(GatewayError::unavailable)?;
    let events = futures::stream::unfold(BufReader::new(stream).lines(), |mut lines| async move {
        match lines.next_line().await {
            Ok(Some(json)) => Some((Ok(Event::default().event("state").data(json)), lines)),
            Ok(None) | Err(_) => None,
        }
    });
    Ok(Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn resume_interrupt(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((conv_id, interrupt_id)): AxumPath<(String, String)>,
    Json(request): Json<InterruptResponseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    if let Some(binding) = request.model_binding.as_ref() {
        validate_model_binding(&state, binding).await?;
    }
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &conv_id).await;
    let interrupt = snapshot
        .interrupts
        .iter()
        .find(|interrupt| interrupt.id == interrupt_id)
        .ok_or_else(|| GatewayError::bad_request("Interrupt is stale or already resolved"))?;
    validate_interrupt_value(interrupt, &request.response)?;
    let response = serde_json::to_string(&request.response)
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let assistant_message_id = request
        .assistant_message_id
        .ok_or_else(|| GatewayError::bad_request("assistant_message_id is required"))?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Resume {
            conv_id,
            interrupt_id,
            response,
            branch_id: None,
            assistant_message_id,
            model_binding: request.model_binding,
            await_outcome: false,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

async fn submit_remote_interrupt_response(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((conv_id, interrupt_id)): AxumPath<(String, String)>,
    Json(request): Json<InterruptResponseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &conv_id).await;
    let durable_interrupt_kind = snapshot
        .interrupts
        .iter()
        .find(|interrupt| interrupt.id == interrupt_id)
        .map(|interrupt| interrupt.kind.as_str());
    if durable_interrupt_kind.is_some_and(|kind| kind != "render_mermaid") {
        return Err(GatewayError::bad_request(
            "Direct interrupt responses are limited to frontend-assisted tools",
        ));
    }
    let durable_interrupt = durable_interrupt_kind == Some("render_mermaid");
    let live_interrupt = state
        .runtime
        .state()
        .interrupt_channels
        .lock()
        .await
        .get(&interrupt_id)
        .is_some_and(|pending| pending.conv_id == conv_id);
    if !durable_interrupt && !live_interrupt {
        return Err(GatewayError::bad_request(
            "Interrupt is stale or already resolved",
        ));
    }
    let response = serde_json::to_string(&request.response)
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SubmitInterruptResponse {
            conv_id,
            interrupt_id,
            response,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub(crate) async fn handle_workspace_action(
    runtime: Arc<OpenAgentRuntime>,
    action: RemoteWorkspaceAction,
) -> Result<Option<serde_json::Value>, String> {
    let state = runtime.state();
    match action {
        RemoteWorkspaceAction::Submit {
            conv_id,
            text,
            parent_checkpoint_id,
            branch_id,
            user_message_id,
            assistant_message_id,
            attachments,
            contexts,
            model_binding,
            await_outcome,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            mark_remote_conversation_active(&conv_id).await?;
            if !await_outcome {
                emit_chat_run_started(
                    state,
                    &conv_id,
                    &text,
                    &user_message_id,
                    &assistant_message_id,
                    "remote",
                    parent_checkpoint_id.is_none(),
                )
                .await
                .ok();
            }
            if await_outcome {
                let outcome = OpenAgentFacade::new(runtime.clone())
                    .submit_agent_input(AgentInputRequest {
                        conv_id: conv_id.clone(),
                        text,
                        parent_checkpoint_id,
                        branch_id: Some(branch_id),
                        attachments,
                        contexts,
                        model_binding,
                        user_message_id: Some(user_message_id),
                        assistant_message_id: Some(assistant_message_id),
                    })
                    .await;
                clear_remote_conversation_active(&conv_id).await;
                return outcome.and_then(|outcome| {
                    serde_json::to_value(outcome)
                        .map(Some)
                        .map_err(|error| error.to_string())
                });
            }
            let run_runtime = runtime.clone();
            tokio::spawn(async move {
                let sdk = OpenAgentFacade::new(run_runtime);
                if let Err(error) = sdk
                    .submit_agent_input(AgentInputRequest {
                        conv_id: conv_id.clone(),
                        text,
                        parent_checkpoint_id,
                        branch_id: Some(branch_id),
                        attachments,
                        contexts,
                        model_binding,
                        user_message_id: Some(user_message_id),
                        assistant_message_id: Some(assistant_message_id),
                    })
                    .await
                {
                    tracing::error!(%conv_id, %error, "remote gateway run failed");
                }
                clear_remote_conversation_active(&conv_id).await;
            });
            Ok(None)
        }
        RemoteWorkspaceAction::Resume {
            conv_id,
            interrupt_id,
            response,
            branch_id,
            assistant_message_id,
            model_binding,
            await_outcome,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            mark_remote_conversation_active(&conv_id).await?;
            if await_outcome {
                let outcome = OpenAgentFacade::new(runtime.clone())
                    .resume_interrupt(ResumeInterruptRequest {
                        conv_id: conv_id.clone(),
                        interrupt_id,
                        response,
                        branch_id,
                        assistant_message_id,
                        model_binding,
                    })
                    .await;
                clear_remote_conversation_active(&conv_id).await;
                return outcome.map(|_| None);
            }
            let run_runtime = runtime.clone();
            tokio::spawn(async move {
                let sdk = OpenAgentFacade::new(run_runtime);
                if let Err(error) = sdk
                    .resume_interrupt(ResumeInterruptRequest {
                        conv_id: conv_id.clone(),
                        interrupt_id,
                        response,
                        branch_id,
                        assistant_message_id,
                        model_binding,
                    })
                    .await
                {
                    tracing::error!(%conv_id, %error, "remote gateway interrupt resume failed");
                }
                clear_remote_conversation_active(&conv_id).await;
            });
            Ok(None)
        }
        RemoteWorkspaceAction::Cancel { conv_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            cancel_chat_message(state, conv_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::SetStreamPaused { conv_id, paused } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            set_chat_stream_paused(state, conv_id, paused)
                .await
                .map(|_| None)
        }
        RemoteWorkspaceAction::SkipMemoryRetrieval { conv_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            skip_memory_retrieval(state, conv_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::Delete { conv_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            if is_remote_conversation_active(&conv_id).await {
                return Err("Cancel the active run before deleting this conversation".to_string());
            }
            delete_conversation(state, conv_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::SwitchBranch {
            conv_id,
            checkpoint_id,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            if is_remote_conversation_active(&conv_id).await {
                return Err("Cannot switch branches while a run is active".to_string());
            }
            switch_local_conversation_branch(&state, &conv_id, &checkpoint_id)
                .await
                .map(|_| None)
        }
        RemoteWorkspaceAction::RevertFileChange { conv_id, change_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            if is_remote_conversation_active(&conv_id).await {
                return Err("Cannot revert files while a run is active".to_string());
            }
            let change = load_file_change(&state, &change_id).await?;
            if change.conv_id != conv_id {
                return Err("File change does not belong to this conversation".to_string());
            }
            revert_file_change(state, change_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::ForkSubmit {
            conv_id,
            text,
            parent_checkpoint_id,
            parent_branch_id,
            branch_id,
            forked_from_message_id,
            attachments,
            contexts,
            model_binding,
            user_message_id,
            assistant_message_id,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            mark_remote_conversation_active(&conv_id).await?;
            let preparation = async {
                let mut paths = Vec::with_capacity(attachments.len());
                for attachment in attachments {
                    let path = if attachment.locator.starts_with("sha256:") {
                        materialize_attachment_blob(state, attachment.locator, attachment.name)
                            .await?
                    } else {
                        attachment.locator
                    };
                    paths.push(path);
                }
                let now = now_secs();
                let memory = state.conversation_memory.lock().await;
                memory
                    .as_ref()
                    .ok_or_else(|| "Conversation storage is unavailable".to_string())?
                    .create_branch(BranchMeta {
                        id: branch_id.clone(),
                        conv_id: conv_id.clone(),
                        parent_branch_id: Some(parent_branch_id),
                        forked_from_checkpoint_id: parent_checkpoint_id.clone(),
                        forked_from_message_id: Some(forked_from_message_id),
                        head_checkpoint_id: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                drop(memory);
                restore_local_conversation_branch(
                    &state,
                    &conv_id,
                    parent_checkpoint_id.as_deref(),
                    false,
                )
                .await?;
                Ok::<Vec<String>, String>(paths)
            }
            .await;
            let paths = match preparation {
                Ok(paths) => paths,
                Err(error) => {
                    clear_remote_conversation_active(&conv_id).await;
                    return Err(error);
                }
            };
            emit_chat_run_started(
                state,
                &conv_id,
                &text,
                &user_message_id,
                &assistant_message_id,
                "remote",
                false,
            )
            .await
            .ok();
            let run_runtime = runtime.clone();
            tokio::spawn(async move {
                let sdk = OpenAgentFacade::new(run_runtime);
                if let Err(error) = sdk
                    .submit_agent_input(AgentInputRequest {
                        conv_id: conv_id.clone(),
                        text,
                        parent_checkpoint_id,
                        branch_id: Some(branch_id),
                        attachments: paths,
                        contexts,
                        model_binding,
                        user_message_id: Some(user_message_id),
                        assistant_message_id: Some(assistant_message_id),
                    })
                    .await
                {
                    tracing::error!(%conv_id, %error, "remote gateway forked run failed");
                }
                clear_remote_conversation_active(&conv_id).await;
            });
            Ok(None)
        }
        RemoteWorkspaceAction::SubmitInterruptResponse {
            conv_id,
            interrupt_id,
            response,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            OpenAgentFacade::new(runtime.clone())
                .submit_interrupt_response(openagent_protocol::SubmitInterruptResponseRequest {
                    conv_id,
                    interrupt_id,
                    response,
                })
                .await
                .map(|_| None)
        }
        RemoteWorkspaceAction::OpenPath { conv_id, path } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            let workspace = state
                .current_workspace
                .lock()
                .await
                .clone()
                .ok_or_else(|| "Workspace is not active".to_string())?;
            let root = tokio::fs::canonicalize(&workspace)
                .await
                .map_err(|error| error.to_string())?;
            let candidate = crate::wsl::resolve_input_path(&root, &path);
            let resolved = tokio::fs::canonicalize(&candidate)
                .await
                .map_err(|error| format!("Path not found: {} ({error})", candidate.display()))?;
            if !resolved.starts_with(&root) {
                return Err("Open path escapes the active workspace".to_string());
            }
            runtime.open_path(&resolved).map(|_| None)
        }
    }
}

async fn switch_local_conversation_branch(
    state: &AppState,
    conv_id: &str,
    checkpoint_id: &str,
) -> Result<(), String> {
    restore_local_conversation_branch(state, conv_id, Some(checkpoint_id), true).await
}

async fn restore_local_conversation_branch(
    state: &AppState,
    conv_id: &str,
    checkpoint_id: Option<&str>,
    update_active_tip: bool,
) -> Result<(), String> {
    let (current_tip, checkpoint_metas, target_snapshot, mut file_changes) = {
        let memory = state.conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?;
        let current_tip = memory
            .get_active_branch_tip(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        let checkpoint_metas = memory
            .get_checkpoint_metas(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        let target_snapshot = match checkpoint_id {
            Some(checkpoint_id) => {
                let (target_meta, target_snapshot) = memory
                    .get_checkpoint(checkpoint_id.to_string())
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "Checkpoint not found".to_string())?;
                if target_meta.thread_id != conv_id {
                    return Err("Checkpoint does not belong to this conversation".to_string());
                }
                Some(target_snapshot)
            }
            None => None,
        };
        let file_changes = memory
            .get_file_changes(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        (current_tip, checkpoint_metas, target_snapshot, file_changes)
    };

    let parents = checkpoint_metas
        .into_iter()
        .map(|meta| (meta.checkpoint_id, meta.parent_checkpoint_id))
        .collect::<HashMap<_, _>>();
    let ancestry = |tip: Option<&str>| {
        let mut ids = HashSet::new();
        let mut current = tip.map(ToString::to_string);
        while let Some(id) = current {
            if !ids.insert(id.clone()) {
                break;
            }
            current = parents.get(&id).cloned().flatten();
        }
        ids
    };
    let source_ids = ancestry(current_tip.as_deref());
    let target_ids = ancestry(checkpoint_id);
    file_changes.sort_by_key(|change| (change.created_at, change.seq));
    for change in file_changes.iter().rev().filter(|change| {
        source_ids.contains(&change.checkpoint_id) && !target_ids.contains(&change.checkpoint_id)
    }) {
        apply_revert(change).await?;
    }
    for change in file_changes.iter().filter(|change| {
        target_ids.contains(&change.checkpoint_id) && !source_ids.contains(&change.checkpoint_id)
    }) {
        apply_forward(change).await?;
    }

    let messages = target_snapshot
        .as_ref()
        .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
        .unwrap_or_default();
    state
        .conversation_histories
        .lock()
        .await
        .insert(conv_id.to_string(), messages);
    let mut snapshots = state.conversation_snapshots.lock().await;
    if let Some(snapshot) = target_snapshot {
        snapshots.insert(conv_id.to_string(), snapshot);
    } else {
        snapshots.remove(conv_id);
    }
    drop(snapshots);
    if update_active_tip {
        let checkpoint_id = checkpoint_id
            .ok_or_else(|| "An active branch tip requires a checkpoint".to_string())?;
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?
            .set_active_branch_tip(conv_id.to_string(), checkpoint_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn mark_remote_conversation_active(conv_id: &str) -> Result<(), String> {
    let active = REMOTE_ACTIVE_CONVERSATIONS
        .get_or_init(|| Arc::new(Mutex::new(HashSet::new())))
        .clone();
    let mut active = active.lock().await;
    if active.contains(conv_id) {
        return Err("A remote run is already active for this conversation".to_string());
    }
    if active.len() >= 4 {
        return Err("This workspace already has four active remote runs".to_string());
    }
    if active.insert(conv_id.to_string()) {
        Ok(())
    } else {
        Err("A remote run is already active for this conversation".to_string())
    }
}

async fn clear_remote_conversation_active(conv_id: &str) {
    if let Some(active) = REMOTE_ACTIVE_CONVERSATIONS.get() {
        active.lock().await.remove(conv_id);
    }
}

async fn is_remote_conversation_active(conv_id: &str) -> bool {
    match REMOTE_ACTIVE_CONVERSATIONS.get() {
        Some(active) => active.lock().await.contains(conv_id),
        None => false,
    }
}

async fn validate_local_conversation_workspace(
    state: &AppState,
    conv_id: &str,
) -> Result<(), String> {
    let current = state
        .current_workspace
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Workspace is not active".to_string())?;
    let memory = state.conversation_memory.lock().await;
    let conversation = memory
        .as_ref()
        .ok_or_else(|| "Conversation storage is unavailable".to_string())?
        .get_conversation(conv_id.to_string())
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Conversation not found".to_string())?;
    if workspace_id(&canonical_workspace(&current)?)
        != workspace_id(&canonical_workspace(&conversation.workspace)?)
    {
        return Err("Conversation belongs to a different workspace".to_string());
    }
    Ok(())
}

async fn conversation_route(
    state: &GatewayState,
    conv_id: &str,
) -> Result<(String, String, Option<String>), GatewayError> {
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let conversation = memory
        .get_conversation(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?
        .ok_or_else(|| GatewayError::bad_request("Conversation not found"))?;
    let workspace =
        canonical_workspace(&conversation.workspace).map_err(GatewayError::bad_request)?;
    ensure_workspace_allowed(state, &workspace).await?;
    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let active_tip = memory
        .get_active_branch_tip(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branch = active_tip
        .as_ref()
        .and_then(|tip| {
            branches
                .iter()
                .find(|branch| branch.head_checkpoint_id.as_ref() == Some(tip))
        })
        .or_else(|| branches.last())
        .ok_or_else(|| GatewayError::bad_request("Conversation branch not found"))?;
    Ok((workspace, branch.id.clone(), active_tip))
}

pub(super) async fn stream_local_conversation_states(
    runtime: Arc<OpenAgentRuntime>,
    conv_id: String,
    mut stream: tokio::net::TcpStream,
) {
    let state = runtime.state();
    if validate_local_conversation_workspace(state, &conv_id)
        .await
        .is_err()
    {
        return;
    }
    let mut previous = String::new();
    loop {
        let snapshot = load_conversation_state(state, &conv_id).await;
        let Ok(json) = serde_json::to_string(&snapshot) else {
            return;
        };
        if json != previous {
            if stream.write_all(json.as_bytes()).await.is_err()
                || stream.write_all(b"\n").await.is_err()
                || stream.flush().await.is_err()
            {
                return;
            }
            previous = json;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn load_conversation_state(state: &AppState, conv_id: &str) -> RemoteConversationState {
    let (title, durable) = {
        let memory = state.conversation_memory.lock().await;
        match memory.as_ref() {
            Some(memory) => {
                let title = memory
                    .get_conversation(conv_id.to_string())
                    .await
                    .ok()
                    .flatten()
                    .map(|conversation| conversation.title);
                let active_tip = memory
                    .get_active_branch_tip(conv_id.to_string())
                    .await
                    .ok()
                    .flatten();
                let durable = match active_tip {
                    Some(checkpoint_id) => {
                        memory.get_checkpoint(checkpoint_id).await.ok().flatten()
                    }
                    None => memory
                        .get_latest_checkpoint(conv_id.to_string())
                        .await
                        .ok()
                        .flatten(),
                };
                (title, durable)
            }
            None => (None, None),
        }
    };
    let live_snapshot = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .cloned();
    let (checkpoint_id, snapshot) = match (durable, live_snapshot) {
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
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let interrupts = snapshot.as_ref().map(remote_interrupts).unwrap_or_default();
    RemoteConversationState {
        conv_id: conv_id.to_string(),
        title,
        phase: snapshot.as_ref().and_then(|snapshot| snapshot.phase),
        checkpoint_id,
        messages,
        interrupts,
    }
}

async fn validate_model_binding(
    state: &GatewayState,
    binding: &ChatModelBinding,
) -> Result<(), GatewayError> {
    let config = state.runtime.state().config.lock().await.clone();
    crate::config::agent_for_binding(
        &config,
        &crate::config::DefaultModelBinding {
            provider_id: binding.provider_id.clone(),
            model: binding.model.clone(),
        },
    )
    .map(|_| ())
    .map_err(GatewayError::bad_request)
}

async fn validate_remote_attachment_paths(paths: &[String]) -> Result<(), GatewayError> {
    if paths.is_empty() {
        return Ok(());
    }
    let root = config::config_dir().join("pasted-attachments");
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| GatewayError::bad_request("Remote attachment storage is unavailable"))?;
    for path in paths {
        let resolved = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| GatewayError::bad_request("Remote attachment is unavailable"))?;
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|_| GatewayError::bad_request("Remote attachment is unavailable"))?;
        if !resolved.starts_with(&root) || !metadata.is_file() || metadata.len() > 20 * 1024 * 1024
        {
            return Err(GatewayError::forbidden(
                "Remote attachment path is not allowed",
            ));
        }
    }
    Ok(())
}

async fn validate_remote_attachment_inputs(
    attachments: &[RemoteAttachmentInput],
) -> Result<(), GatewayError> {
    let mut paths = Vec::new();
    for attachment in attachments {
        if attachment.name.trim().is_empty() || attachment.name.len() > 255 {
            return Err(GatewayError::bad_request("Invalid attachment name"));
        }
        if attachment.locator.starts_with("sha256:") {
            let digest = attachment.locator.trim_start_matches("sha256:");
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(GatewayError::bad_request("Invalid attachment blob ID"));
            }
        } else {
            paths.push(attachment.locator.clone());
        }
    }
    validate_remote_attachment_paths(&paths).await
}

fn validate_message_id(value: &str) -> Result<(), GatewayError> {
    uuid::Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| GatewayError::bad_request("Message IDs must be UUIDs"))
}

async fn validate_fork_point(
    state: &GatewayState,
    conv_id: &str,
    source_checkpoint_id: &str,
    message_id: &str,
    requested_parent: Option<&str>,
) -> Result<String, GatewayError> {
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let checkpoints = memory
        .get_renderable_checkpoints(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    validate_renderable_fork_point(
        &checkpoints,
        &branches,
        source_checkpoint_id,
        message_id,
        requested_parent,
    )
}

fn validate_renderable_fork_point(
    checkpoints: &[crate::checkpoint::RenderableCheckpoint],
    branches: &[BranchMeta],
    source_checkpoint_id: &str,
    message_id: &str,
    requested_parent: Option<&str>,
) -> Result<String, GatewayError> {
    let parent_branch_id = branches
        .iter()
        .find(|branch| branch.head_checkpoint_id.as_deref() == Some(source_checkpoint_id))
        .map(|branch| branch.id.clone())
        .ok_or_else(|| GatewayError::bad_request("Fork source is not a branch head"))?;
    let parents = checkpoints
        .iter()
        .map(|checkpoint| {
            (
                checkpoint.meta.checkpoint_id.clone(),
                checkpoint.meta.parent_checkpoint_id.clone(),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut path = Vec::new();
    let mut current = Some(source_checkpoint_id.to_string());
    while let Some(checkpoint_id) = current {
        path.push(checkpoint_id.clone());
        current = parents.get(&checkpoint_id).cloned().flatten();
    }
    path.reverse();
    for checkpoint_id in path {
        let Some(checkpoint) = checkpoints
            .iter()
            .find(|checkpoint| checkpoint.meta.checkpoint_id == checkpoint_id)
        else {
            continue;
        };
        if checkpoint
            .data
            .messages
            .iter()
            .any(|message| message.role == "user" && message.id == message_id)
        {
            if checkpoint.meta.parent_checkpoint_id.as_deref() == requested_parent {
                return Ok(parent_branch_id);
            }
            return Err(GatewayError::bad_request(
                "Fork checkpoint does not match the selected message",
            ));
        }
    }
    Err(GatewayError::bad_request(
        "Fork message is not on the active branch",
    ))
}

fn remote_interrupts(snapshot: &CheckpointData) -> Vec<RemoteInterrupt> {
    let accepts_user_response = snapshot.phase == Some(CheckpointPhase::Interrupted);
    let accepts_frontend_tool_response = snapshot.phase == Some(CheckpointPhase::BeforeCompletion);
    let resolved = snapshot
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            SerializableContent::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    snapshot
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| {
            let SerializableContent::ToolUse {
                id, name, input, ..
            } = content
            else {
                return None;
            };
            if resolved.contains(id.as_str()) {
                return None;
            }
            if !accepts_user_response
                && !(accepts_frontend_tool_response && name == "render_mermaid")
            {
                return None;
            }
            let (kind, fields) = if name == "ask_user" {
                let fields = serde_json::from_value::<AskUserArgs>(input.clone())
                    .map(|args| args.fields)
                    .unwrap_or_default();
                ("ask_user", fields)
            } else if name == "render_mermaid" {
                ("render_mermaid", Vec::new())
            } else {
                ("tool_approval", Vec::new())
            };
            Some(RemoteInterrupt {
                id: id.clone(),
                kind: kind.to_string(),
                tool_name: name.clone(),
                arguments: input.clone(),
                fields,
            })
        })
        .collect()
}

fn validate_interrupt_value(
    interrupt: &RemoteInterrupt,
    value: &serde_json::Value,
) -> Result<(), GatewayError> {
    if interrupt.kind == "tool_approval" {
        if value
            .pointer("/values/approved")
            .and_then(serde_json::Value::as_bool)
            .is_none()
        {
            return Err(GatewayError::bad_request(
                "Approval requires values.approved boolean",
            ));
        }
    } else if interrupt.kind == "render_mermaid" {
        // Frontend-rendered Mermaid returns the renderer's structured payload,
        // not an ask_user answer envelope.
        return Ok(());
    } else if !value
        .get("cancelled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        && !value
            .get("values")
            .is_some_and(serde_json::Value::is_object)
    {
        return Err(GatewayError::bad_request(
            "Answer requires values object or cancelled=true",
        ));
    }
    Ok(())
}

async fn validate_role(
    state: &GatewayState,
    _workspace: &str,
    role_id: Option<&str>,
) -> Result<(), GatewayError> {
    let Some(role_id) = role_id else {
        return Ok(());
    };
    let app_state = state.runtime.state();
    let db_path = app_state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|memory| memory.db_path.clone())
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let roles = ConversationMemory::from_path(db_path)
        .list_agent_roles(&["global".to_string()])
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    if roles.iter().any(|role| role.id == role_id) {
        Ok(())
    } else {
        Err(GatewayError::forbidden(
            "Role is not available in this workspace",
        ))
    }
}

async fn ensure_enabled(state: &GatewayState) -> Result<(), GatewayError> {
    if !state.allow_browser_api {
        return Err(GatewayError {
            status: StatusCode::NOT_FOUND,
            message: "Browser gateway is unavailable".to_string(),
        });
    }
    if !state.require_remote_enabled {
        return Ok(());
    }
    if load_remote_gateway_config()
        .await
        .map_err(GatewayError::unavailable)?
        .enabled
    {
        Ok(())
    } else {
        Err(GatewayError::unavailable("Remote gateway is disabled"))
    }
}

async fn authorize_read(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<GatewaySession, GatewayError> {
    if authenticate_bearer(state, headers) {
        return Ok(GatewaySession {
            csrf: String::new(),
            expires_at: Instant::now() + SESSION_LIFETIME,
        });
    }
    ensure_enabled(state).await?;
    authenticate(state, headers).await
}

async fn desktop_bootstrap(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<StartupBootstrap>, GatewayError> {
    authorize_harness(&state, &headers)?;
    get_startup_bootstrap(state.runtime.clone())
        .await
        .map(Json)
        .map_err(GatewayError::unavailable)
}

async fn desktop_health(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<DesktopHealthResponse>, GatewayError> {
    authorize_harness(&state, &headers)?;
    Ok(Json(DesktopHealthResponse {
        status: "ok",
        pid: std::process::id(),
    }))
}

async fn desktop_drain(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<DesktopDrainRequest>,
) -> Result<Json<DesktopDrainResponse>, GatewayError> {
    authorize_harness(&state, &headers)?;
    if state.draining.swap(true, Ordering::AcqRel) {
        tracing::warn!(
            target: "openagent_runtime::component_update",
            "Runtime component-update drain was rejected because a drain is already active"
        );
        return Err(GatewayError::unavailable("Runtime is already draining"));
    }

    let started_at = Instant::now();
    let app_state = state.runtime.state();
    let active = app_state
        .conversation_run_locks
        .active_conversations()
        .await;
    tracing::info!(
        target: "openagent_runtime::component_update",
        cancel_requested = request.cancel,
        active_count = active.len(),
        "Runtime component-update drain started"
    );
    if request.cancel {
        for conv_id in active {
            if let Err(error) = cancel_chat_message(app_state, conv_id).await {
                state.draining.store(false, Ordering::Release);
                return Err(GatewayError::unavailable(error));
            }
        }
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let active_conversations = loop {
        let active = app_state
            .conversation_run_locks
            .active_conversations()
            .await;
        if active.is_empty() || Instant::now() >= deadline {
            break active;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let drained = active_conversations.is_empty();
    if !drained {
        state.draining.store(false, Ordering::Release);
    }
    tracing::info!(
        target: "openagent_runtime::component_update",
        drained,
        active_count = active_conversations.len(),
        elapsed_ms = started_at.elapsed().as_millis() as u64,
        "Runtime component-update drain finished"
    );
    Ok(Json(DesktopDrainResponse {
        drained,
        active_conversations,
    }))
}

async fn desktop_resume(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<StatusCode, GatewayError> {
    authorize_harness(&state, &headers)?;
    let was_draining = state.draining.swap(false, Ordering::AcqRel);
    tracing::info!(
        target: "openagent_runtime::component_update",
        was_draining,
        "Runtime resumed after component update"
    );
    Ok(StatusCode::NO_CONTENT)
}

async fn runtime_events(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let receiver = state.runtime.subscribe();
    let events = futures::stream::unfold(receiver, |mut receiver| async move {
        match receiver.recv().await {
            Ok(event) => {
                let data = serde_json::to_string(&event).unwrap_or_else(|_| {
                    "{\"name\":\"runtime-event-error\",\"payload\":null}".to_string()
                });
                Some((Ok(Event::default().event("runtime").data(data)), receiver))
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                Some((Ok(Event::default().event("resync").data("{}")), receiver))
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
        }
    });
    Ok(Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn authorize_write(state: &GatewayState, headers: &HeaderMap) -> Result<(), GatewayError> {
    if authenticate_bearer(state, headers) {
        return Ok(());
    }
    let session = authorize_read(state, headers).await?;
    validate_same_origin(headers)?;
    let csrf = headers
        .get("x-openagent-csrf")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(csrf.as_bytes(), session.csrf.as_bytes()) {
        return Err(GatewayError::forbidden("Invalid CSRF token"));
    }
    Ok(())
}

fn authenticate_bearer(state: &GatewayState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.headless_token_hash.as_deref() else {
        return false;
    };
    bearer_token_matches(expected, headers)
}

fn bearer_token_matches(expected: &str, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    constant_time_eq(hash_secret(token).as_bytes(), expected.as_bytes())
}

async fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<GatewaySession, GatewayError> {
    let token = cookie_value(headers, SESSION_COOKIE).ok_or_else(GatewayError::unauthorized)?;
    let key = hash_secret(&token);
    let now = Instant::now();
    let mut sessions = state.sessions.lock().await;
    sessions.retain(|_, session| session.expires_at > now);
    sessions
        .get(&key)
        .cloned()
        .ok_or_else(GatewayError::unauthorized)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then(|| value.to_string())
        })
}

fn validate_same_origin(headers: &HeaderMap) -> Result<(), GatewayError> {
    if headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == "cross-site")
    {
        return Err(GatewayError::forbidden(
            "Cross-site requests are not allowed",
        ));
    }
    Ok(())
}

fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("https"))
}

async fn resolve_allowed_workspace(state: &GatewayState, id: &str) -> Result<String, GatewayError> {
    allowed_workspace_paths(state)
        .await?
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .find(|path| workspace_id(path) == id)
        .ok_or_else(|| GatewayError::forbidden("Workspace is not allowed"))
}

async fn ensure_workspace_allowed(
    state: &GatewayState,
    workspace: &str,
) -> Result<(), GatewayError> {
    let allowed = allowed_workspace_paths(state)
        .await?
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .any(|path| workspace_id(&path) == workspace_id(workspace));
    if allowed {
        Ok(())
    } else {
        Err(GatewayError::forbidden(
            "Conversation workspace is no longer allowed",
        ))
    }
}

async fn allowed_workspace_paths(state: &GatewayState) -> Result<Vec<String>, GatewayError> {
    match &state.workspace_authorization {
        WorkspaceAuthorization::Fixed(paths) => Ok(paths.as_ref().clone()),
        WorkspaceAuthorization::RuntimeSelected => {
            let current = state
                .runtime
                .state()
                .current_workspace
                .lock()
                .await
                .clone()
                .filter(|path| Path::new(path).is_dir())
                .ok_or_else(|| GatewayError::forbidden("Runtime workspace is not available"))?;
            Ok(vec![current])
        }
        WorkspaceAuthorization::RemoteConfig => Ok(load_remote_gateway_config()
            .await
            .map_err(GatewayError::unavailable)?
            .allowed_workspaces),
    }
}

fn canonical_workspace(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    if !path.is_dir() {
        return Err("Workspace path is not a directory".to_string());
    }
    path.canonicalize()
        .map(|path| {
            let value = path.to_string_lossy().into_owned();
            #[cfg(windows)]
            if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
                return format!(r"\\{unc}");
            }
            value.strip_prefix(r"\\?\").unwrap_or(&value).to_string()
        })
        .map_err(|error| error.to_string())
}

fn workspace_id(path: &str) -> String {
    let identity = workspace_identity(Path::new(path)).unwrap_or_else(|_| path.to_string());
    format!("{:x}", Sha256::digest(identity.as_bytes()))[..24].to_string()
}

fn new_secret(length: usize) -> String {
    let mut value = String::new();
    while value.len() < length {
        value.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    value.truncate(length);
    value.to_uppercase()
}

async fn load_remote_gateway_config() -> Result<crate::config::RemoteGatewayConfig, String> {
    let path = crate::config::config_dir().join("config.toml");
    let mut config = match tokio::fs::read_to_string(path).await {
        Ok(content) => toml::from_str::<Config>(&content).map_err(|error| error.to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(error) => return Err(error.to_string()),
    };
    normalize_config(&mut config);
    Ok(config.remote_gateway)
}

fn pairing_code_path() -> PathBuf {
    crate::config::config_dir().join("remote-gateway-pairing-code")
}

async fn load_or_create_pairing_code() -> Result<String, String> {
    let path = pairing_code_path();
    if let Ok(code) = tokio::fs::read_to_string(&path).await {
        let code = code.trim();
        if code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(code.to_uppercase());
        }
    }
    let code = new_secret(8);
    save_pairing_code(&code).await?;
    Ok(code)
}

async fn save_pairing_code(code: &str) -> Result<(), String> {
    let path = pairing_code_path();
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| error.to_string())?;
    }
    tokio::fs::write(&path, code)
        .await
        .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn hash_secret(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (left, right)| {
                difference | (left ^ right)
            })
            == 0
}

fn with_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if !headers.contains_key("content-security-policy") {
        headers.insert("content-security-policy", HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-src 'self' data:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"));
    }
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response
}

async fn apply_security_headers(response: Response) -> Response {
    with_security_headers(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn lan_access_keeps_loopback_open_and_gates_remote_peers() {
        let loopback: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let lan: SocketAddr = "192.168.1.20:4000".parse().unwrap();
        assert!(remote_peer_allowed(loopback, false));
        assert!(!remote_peer_allowed(lan, false));
        assert!(remote_peer_allowed(lan, true));
    }

    #[test]
    fn secret_comparison_rejects_length_and_content_changes() {
        assert!(constant_time_eq(b"PAIR1234", b"PAIR1234"));
        assert!(!constant_time_eq(b"PAIR1234", b"PAIR1235"));
        assert!(!constant_time_eq(b"PAIR1234", b"PAIR123"));
    }

    #[test]
    fn remote_preferences_include_transcript_reading_preferences() {
        let preferences = RemotePreferences {
            theme: "dark".into(),
            language: "zh".into(),
            message_layout: "responsive_double".into(),
            message_double_column_min_width: 1440,
            book_mode_font_size: 19,
        };

        assert_eq!(
            serde_json::to_value(preferences).unwrap(),
            serde_json::json!({
                "theme": "dark",
                "language": "zh",
                "message_layout": "responsive_double",
                "message_double_column_min_width": 1440,
                "book_mode_font_size": 19,
            })
        );
    }

    #[test]
    fn headless_auth_requires_the_exact_bearer_token() {
        let token = "0123456789abcdef0123456789abcdef";
        let expected = hash_secret(token);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        assert!(bearer_token_matches(&expected, &headers));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        assert!(!bearer_token_matches(&expected, &headers));
    }

    #[test]
    fn bearer_product_requests_do_not_require_browser_csrf_headers() {
        let token = "0123456789abcdef0123456789abcdef";
        let expected = hash_secret(token);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );

        assert!(bearer_token_matches(&expected, &headers));
        assert!(headers.get("x-openagent-csrf").is_none());
        assert!(headers.get(header::COOKIE).is_none());
    }

    #[test]
    fn browser_cookie_cannot_authorize_desktop_control() {
        let expected = hash_secret("0123456789abcdef0123456789abcdef");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("openagent_remote_session=browser-session"),
        );
        headers.insert("x-openagent-csrf", HeaderValue::from_static("browser-csrf"));

        assert!(!bearer_token_matches(&expected, &headers));
    }

    #[test]
    fn desktop_drain_request_defaults_to_graceful_wait() {
        let request: DesktopDrainRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!request.cancel);
    }

    #[test]
    fn desktop_health_response_identifies_the_serving_process() {
        let response = DesktopHealthResponse {
            status: "ok",
            pid: std::process::id(),
        };
        assert_eq!(response.status, "ok");
        assert_eq!(response.pid, std::process::id());
    }

    #[test]
    fn fork_request_requires_the_selected_source_checkpoint() {
        let request = serde_json::json!({
            "text": "edited",
            "source_checkpoint_id": "selected-tip",
            "parent_checkpoint_id": "fork-parent",
            "forked_from_message_id": "edited-message",
            "user_message_id": "new-user",
            "assistant_message_id": "new-assistant"
        });

        let parsed: ForkRunRequest = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(parsed.source_checkpoint_id, "selected-tip");

        let mut missing_source = request;
        missing_source
            .as_object_mut()
            .unwrap()
            .remove("source_checkpoint_id");
        assert!(serde_json::from_value::<ForkRunRequest>(missing_source).is_err());
    }

    #[test]
    fn fork_validation_uses_the_renderable_parent_after_recovery_nodes_are_collapsed() {
        let checkpoints = vec![crate::checkpoint::RenderableCheckpoint {
            meta: crate::checkpoint::CheckpointMeta {
                thread_id: "conversation".into(),
                checkpoint_id: "visible-final".into(),
                parent_checkpoint_id: None,
                metadata: "{}".into(),
                created_at: 2,
            },
            data: CheckpointData {
                messages: vec![CheckpointMessage {
                    id: "edited-message".into(),
                    role: "user".into(),
                    content: Vec::new(),
                    items: None,
                    status: crate::checkpoint::CheckpointMessageStatus::Completed,
                    timestamp: 1,
                    first_token_at: None,
                    completed_at: Some(1),
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                }],
                file_change_ids: Vec::new(),
                phase: Some(CheckpointPhase::FinalCompleted),
                flow: None,
            },
            follow_up_suggestions: Vec::new(),
        }];
        let branches = vec![BranchMeta {
            id: "selected-branch".into(),
            conv_id: "conversation".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: Some("visible-final".into()),
            created_at: 1,
            updated_at: 2,
        }];

        assert_eq!(
            validate_renderable_fork_point(
                &checkpoints,
                &branches,
                "visible-final",
                "edited-message",
                None,
            )
            .unwrap(),
            "selected-branch"
        );
        assert!(validate_renderable_fork_point(
            &checkpoints,
            &branches,
            "visible-final",
            "edited-message",
            Some("hidden-before-completion"),
        )
        .is_err());
    }

    #[test]
    fn draining_blocks_new_writes_but_keeps_reads_and_control_available() {
        assert!(write_blocked_while_draining(
            &Method::POST,
            "/api/conversations/example/runs",
            true,
        ));
        assert!(!write_blocked_while_draining(
            &Method::GET,
            "/api/desktop/bootstrap",
            true,
        ));
        assert!(!write_blocked_while_draining(
            &Method::POST,
            "/api/desktop/drain",
            true,
        ));
        assert!(!write_blocked_while_draining(
            &Method::POST,
            "/api/desktop/resume",
            true,
        ));
        assert!(!write_blocked_while_draining(
            &Method::POST,
            "/api/conversations/example/runs",
            false,
        ));
    }

    #[test]
    fn harness_projection_omits_reasoning_and_tool_payloads() {
        let state = RemoteConversationState {
            conv_id: "session-1".into(),
            title: None,
            phase: Some(CheckpointPhase::FinalCompleted),
            checkpoint_id: Some("checkpoint-1".into()),
            messages: vec![
                CheckpointMessage {
                    id: "user-1".into(),
                    role: "user".into(),
                    content: vec![SerializableContent::Text {
                        text: "request".into(),
                    }],
                    items: None,
                    status: crate::checkpoint::CheckpointMessageStatus::Completed,
                    timestamp: 0,
                    first_token_at: None,
                    completed_at: Some(0),
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
                CheckpointMessage {
                    id: "assistant-1".into(),
                    role: "assistant".into(),
                    content: vec![
                        SerializableContent::Reasoning {
                            id: None,
                            text: "private reasoning".into(),
                            provider_content: Vec::new(),
                        },
                        SerializableContent::ToolUse {
                            id: "tool-1".into(),
                            call_id: None,
                            name: "terminal_exec".into(),
                            input: serde_json::json!({"secret": "value"}),
                            signature: None,
                            additional_params: None,
                        },
                        SerializableContent::Text {
                            text: "public answer".into(),
                        },
                    ],
                    items: None,
                    status: crate::checkpoint::CheckpointMessageStatus::Completed,
                    timestamp: 1,
                    first_token_at: None,
                    completed_at: Some(1),
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
            ],
            interrupts: Vec::new(),
        };
        let projected = project_harness_run(
            "run-1",
            &HarnessRunRecord {
                session_id: "session-1".into(),
                created_at: 1,
                user_message_id: "user-1".into(),
                assistant_message_id: "assistant-1".into(),
            },
            state,
        );
        let json = serde_json::to_string(&projected).unwrap();
        assert!(json.contains("public answer"));
        assert!(!json.contains("private reasoning"));
        assert!(!json.contains("secret"));
        assert_eq!(projected.status, "completed");
    }

    #[test]
    fn workspace_ids_do_not_expose_paths() {
        let id = workspace_id("C:/private/project");
        assert_eq!(id.len(), 24);
        assert!(!id.contains("private"));
    }

    #[tokio::test]
    async fn desktop_workspace_authorization_follows_the_runtime_selection() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .workspace(first.to_string_lossy())
            .build()
            .unwrap()
            .runtime;
        let state = gateway_state(
            runtime.clone(),
            None,
            WorkspaceAuthorization::RuntimeSelected,
            false,
            false,
            Some(false),
        );

        assert_eq!(
            allowed_workspace_paths(&state).await.unwrap(),
            vec![first.to_string_lossy().into_owned()]
        );
        *runtime.state().current_workspace.lock().await =
            Some(second.to_string_lossy().into_owned());
        assert_eq!(
            allowed_workspace_paths(&state).await.unwrap(),
            vec![second.to_string_lossy().into_owned()]
        );
    }

    #[tokio::test]
    async fn harness_workspace_authorization_stays_fixed_after_runtime_switches() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let first = canonical_workspace(&first.to_string_lossy()).unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .workspace(first.clone())
            .build()
            .unwrap()
            .runtime;
        let state = gateway_state(
            runtime.clone(),
            None,
            WorkspaceAuthorization::Fixed(Arc::new(vec![first.clone()])),
            false,
            false,
            Some(false),
        );
        *runtime.state().current_workspace.lock().await =
            Some(second.to_string_lossy().into_owned());

        assert_eq!(allowed_workspace_paths(&state).await.unwrap(), vec![first]);
    }

    #[test]
    fn approval_response_requires_the_desktop_payload_shape() {
        let interrupt = RemoteInterrupt {
            id: "call-1".into(),
            kind: "tool_approval".into(),
            tool_name: "terminal_exec".into(),
            arguments: serde_json::json!({}),
            fields: Vec::new(),
        };
        assert!(validate_interrupt_value(
            &interrupt,
            &serde_json::json!({"values":{"approved":true}})
        )
        .is_ok());
        assert!(
            validate_interrupt_value(&interrupt, &serde_json::json!({"approved":true})).is_err()
        );
    }

    #[test]
    fn frontend_entry_hash_only_covers_the_inline_bootstrap() {
        let html = b"<html><script>window.start()</script></html>";
        let expected =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(b"window.start()"));
        assert_eq!(index_script_hash(html).unwrap(), expected);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_frontend_proxy_preserves_vite_paths_and_queries() {
        let uri: Uri = "/@vite/client?token=hmr-token".parse().unwrap();
        assert_eq!(
            vite_dev_url(&uri, false).unwrap(),
            "http://127.0.0.1:14221/@vite/client?token=hmr-token"
        );
        assert_eq!(
            vite_dev_url(&uri, true).unwrap(),
            "ws://127.0.0.1:14221/@vite/client?token=hmr-token"
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_frontend_proxy_recognizes_websocket_upgrades() {
        let mut headers = HeaderMap::new();
        assert!(!is_websocket_upgrade(&headers));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        assert!(is_websocket_upgrade(&headers));
    }

    #[test]
    fn remote_conversation_metadata_does_not_expose_workspace_paths() {
        let remote = RemoteConversationMeta::from(ConversationMeta {
            id: "conv-1".into(),
            title: "Conversation".into(),
            workspace: "C:/private/project".into(),
            created_at: 1,
            updated_at: 2,
            pinned: false,
            is_last_active: false,
            parent_conv_id: None,
            compacted_from_conv_id: None,
            flow_kind: None,
            flow_status: None,
            role_id: None,
        });
        let json = serde_json::to_value(remote).unwrap();
        assert!(json.get("workspace").is_none());
        assert_eq!(json["id"], "conv-1");
    }

    #[test]
    fn run_request_accepts_transport_neutral_attachments_and_model_binding() {
        let request: RunRequest = serde_json::from_value(serde_json::json!({
            "text": "inspect",
            "user_message_id": "user-1",
            "assistant_message_id": "assistant-1",
            "attachments": ["C:/data/file.png"],
            "model_binding": {"providerId": "provider-1", "model": "model-1"}
        }))
        .unwrap();
        assert_eq!(request.attachments, ["C:/data/file.png"]);
        assert_eq!(request.model_binding.unwrap().provider_id, "provider-1");
    }

    #[test]
    fn mermaid_interrupt_is_visible_while_completion_waits_for_the_frontend() {
        let snapshot: CheckpointData = serde_json::from_value(serde_json::json!({
            "messages": [{
                "id": "assistant-1",
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "mermaid-1",
                    "name": "render_mermaid",
                    "input": {"source": "flowchart TB\nA-->B"}
                }],
                "status": "completed",
                "timestamp": 1
            }],
            "file_change_ids": [],
            "phase": "before_completion"
        }))
        .unwrap();

        let interrupts = remote_interrupts(&snapshot);
        assert_eq!(interrupts.len(), 1);
        assert_eq!(interrupts[0].id, "mermaid-1");
        assert_eq!(interrupts[0].kind, "render_mermaid");
    }

    #[test]
    fn ordinary_tools_are_not_exposed_as_interrupts_before_completion() {
        let snapshot: CheckpointData = serde_json::from_value(serde_json::json!({
            "messages": [{
                "id": "assistant-1",
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "terminal-1",
                    "name": "terminal_exec",
                    "input": {"command": "pwd"}
                }],
                "status": "completed",
                "timestamp": 1
            }],
            "file_change_ids": [],
            "phase": "before_completion"
        }))
        .unwrap();

        assert!(remote_interrupts(&snapshot).is_empty());
    }

    #[test]
    fn stale_mermaid_tools_are_not_exposed_after_a_terminal_checkpoint() {
        let snapshot: CheckpointData = serde_json::from_value(serde_json::json!({
            "messages": [{
                "id": "assistant-1",
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "mermaid-1",
                    "name": "render_mermaid",
                    "input": {"source": "flowchart TB\nA-->B"}
                }],
                "status": "completed",
                "timestamp": 1
            }],
            "file_change_ids": [],
            "phase": "final_failed"
        }))
        .unwrap();

        assert!(remote_interrupts(&snapshot).is_empty());
    }

    #[test]
    fn byte_ranges_support_open_ended_and_suffix_requests() {
        assert_eq!(parse_remote_byte_range("bytes=2-5", 10).unwrap(), (2, 5));
        assert_eq!(parse_remote_byte_range("bytes=7-", 10).unwrap(), (7, 9));
        assert_eq!(parse_remote_byte_range("bytes=-3", 10).unwrap(), (7, 9));
        assert!(parse_remote_byte_range("bytes=10-", 10).is_err());
        assert!(parse_remote_byte_range("bytes=0-1,4-5", 10).is_err());
    }

    #[test]
    fn media_mime_validation_keeps_image_and_video_kinds_separate() {
        assert_eq!(
            remote_workspace_media_mime(Path::new("preview.png"), "image"),
            Some("image/png")
        );
        assert_eq!(
            remote_workspace_media_mime(Path::new("preview.mp4"), "video"),
            Some("video/mp4")
        );
        assert_eq!(
            remote_workspace_media_mime(Path::new("preview.mp4"), "image"),
            None
        );
    }

    #[tokio::test]
    async fn remote_workspace_paths_cannot_escape_the_authorized_root() {
        let root = std::env::temp_dir().join(format!(
            "openagent-remote-workspace-path-{}",
            uuid::Uuid::new_v4()
        ));
        let nested = root.join("nested");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        tokio::fs::write(nested.join("inside.txt"), b"inside")
            .await
            .unwrap();
        let outside = root.with_extension("outside.txt");
        tokio::fs::write(&outside, b"outside").await.unwrap();

        assert!(resolve_remote_workspace_path(
            root.to_str().unwrap(),
            "nested/inside.txt",
            "test",
            true,
        )
        .await
        .is_ok());
        assert!(resolve_remote_workspace_path(
            root.to_str().unwrap(),
            outside.to_str().unwrap(),
            "test",
            true,
        )
        .await
        .is_err());

        tokio::fs::remove_file(outside).await.unwrap();
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
