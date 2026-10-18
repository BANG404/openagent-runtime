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
    bearer_token_hash: Option<String>,
    workspace_authorization: WorkspaceAuthorization,
    allow_browser_api: bool,
    require_remote_enabled: bool,
    allow_lan_access: Option<bool>,
    pairing_lock: Arc<Mutex<()>>,
    sessions: Arc<Mutex<HashMap<String, GatewaySession>>>,
    failed_pairings: Arc<Mutex<VecDeque<Instant>>>,
    asset_grants: Arc<Mutex<HashMap<String, RemoteAssetGrant>>>,
    draining: Arc<AtomicBool>,
}

#[derive(Clone)]
enum WorkspaceAuthorization {
    RemoteConfig,
    RuntimeSelected,
}

/// Runtime options for the authenticated loopback gateway used by the
/// supervised desktop Runtime. Desktop callers use [`start_remote_gateway`]
/// for the paired browser gateway and these options for the product API.
#[derive(Clone, Debug)]
pub struct DesktopGatewayOptions {
    pub listen: SocketAddr,
    pub bearer_token: String,
}

/// A running desktop gateway. Dropping the handle does not stop the server;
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
    input_queue: Option<openagent_protocol::InputQueueSnapshot>,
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
    fn input_queue(message: String) -> Self {
        let status = if matches!(
            message.as_str(),
            "queue_revision_conflict"
                | "input_id_conflict"
                | "active_run_conflict"
                | "active_run_not_steerable"
                | "queued_input_not_editable"
                | "queued_input_not_retryable"
        ) {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        };
        Self { status, message }
    }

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

#[derive(Deserialize)]
struct StreamPauseRequest {
    paused: bool,
}

#[derive(Deserialize)]
struct DesktopPluginDaemonRequest {
    id: String,
}

mod listener;
pub(crate) use listener::refresh_remote_gateway_listener;
mod service;
pub use service::get_remote_gateway_status;
pub use service::start_desktop_gateway;
pub use service::start_remote_gateway;
#[cfg(test)]
use service::*;
mod authorization;
use authorization::*;
mod desktop_operations;
use desktop_operations::*;
mod network;
use network::*;
mod pairing;
pub use pairing::rotate_remote_gateway_pairing_code;
use pairing::*;
mod frontend;
use frontend::*;
mod catalog;
use catalog::*;
mod conversations;
use conversations::create_conversation;
use conversations::*;
mod attachments;
use attachments::*;
mod runs;
use runs::*;
mod projection;
pub(super) use projection::stream_local_conversation_states;
use projection::*;
mod workspace_assets;
use workspace_assets::*;
mod interrupts;
use interrupts::*;
mod workspace_actions;
pub(crate) use workspace_actions::handle_workspace_action;
mod branches;
use branches::*;
mod routing;
use routing::*;
mod validation;
use validation::*;
mod desktop_lifecycle;
use desktop_lifecycle::*;

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
struct ConversationUiAssetRequest {
    plugin_id: String,
    entry: String,
}

#[derive(Deserialize)]
struct ConversationUiStateRequest {
    branch_id: String,
    message_id: String,
    props: Value,
}

mod conversation_ui;
use conversation_ui::*;
