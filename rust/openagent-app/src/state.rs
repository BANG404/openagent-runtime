use crate::checkpoint::{CheckpointData, SerializableMessage};
use crate::config::Config;
use crate::conversation_memory::ConversationMemory;
use crate::terminal::{TerminalApprovalGrants, TerminalSessions};
use crate::tools::{ScheduleChatHookArgs, WorkspaceArc};
pub use openagent_runtime::ChatCancellation;
use openagent_runtime::{RuntimeEventBus, RuntimeEventEmitter};
use rig::completion::Message;
use rig::tool::server::ToolServerHandle;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc, RwLock as StdRwLock};
use tokio::sync::{oneshot, Mutex, OnceCell, RwLock};

pub type EmbeddingModel = Arc<Mutex<Option<Arc<fastembed::TextEmbedding>>>>;
pub type InterruptChannels = Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>;
pub type SharedAppHandle = Arc<OnceCell<tauri::AppHandle>>;
pub type HtmlPreviewRoots = Arc<StdRwLock<HashMap<String, PathBuf>>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScheduledChatHookRecord {
    pub id: String,
    pub message: String,
    pub conv_id: Option<String>,
    #[serde(default)]
    pub role_id: Option<String>,
    pub schedule: String,
    pub recurring: bool,
    pub created_at: i64,
    pub next_run_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScheduledChatHookDefinition {
    pub record: ScheduledChatHookRecord,
    pub args: ScheduleChatHookArgs,
}

pub struct ScheduledChatHookState {
    pub record: ScheduledChatHookRecord,
    pub args: ScheduleChatHookArgs,
    pub handle: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
pub struct PendingFlashAgentRun {
    pub config: Config,
    pub history: Vec<Message>,
    pub workspace: Option<String>,
    pub skip_hook_agent: bool,
    pub conv_id: Option<String>,
    pub trigger: &'static str,
}

#[derive(Clone)]
pub struct AppState {
    /// Transport-neutral live event stream. Durable conversation snapshots
    /// remain authoritative; Tauri and remote transports only project these
    /// events to their clients.
    pub event_bus: RuntimeEventBus,
    pub events: RuntimeEventEmitter,
    pub config: Arc<Mutex<Config>>,
    /// Derived provider-compatible projection cache. The authoritative runtime
    /// state is `conversation_snapshots`; refresh this cache only from a
    /// snapshot, never from independent stream state.
    pub conversation_histories: Arc<Mutex<HashMap<String, Vec<SerializableMessage>>>>,
    /// Authoritative in-memory checkpoint payloads. This mirrors the durable
    /// schema; provider and display histories are projections of this stream.
    pub conversation_snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
    /// Serializes approval/ask-user recovery per conversation. Multiple tool
    /// approval cards may be clicked before the first IPC call returns; each
    /// resume must re-read and advance the durable tip in strict order.
    pub interrupt_resume_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pub session_ids: Arc<Mutex<HashMap<String, String>>>,
    pub current_workspace: WorkspaceArc,
    /// Canonical workspace directories exposed through the HTML preview
    /// protocol, keyed by an opaque per-process identifier.
    pub html_preview_roots: HtmlPreviewRoots,
    pub memory_lock: Arc<RwLock<()>>,
    pub is_memory_syncing: Arc<AtomicBool>,
    /// Set once the frontend has applied its startup snapshot and revealed the
    /// initially hidden main window. A watchdog uses this to avoid leaving the
    /// app permanently invisible if frontend startup fails.
    pub startup_window_revealed: Arc<AtomicBool>,
    pub pending_flash_agent_run: Arc<Mutex<Option<PendingFlashAgentRun>>>,
    /// Latest title generation version per conversation. A completed request may
    /// only write its result when its captured version is still current.
    pub title_versions: Arc<Mutex<HashMap<String, u64>>>,
    /// At most one title request is active per conversation. Scheduling a newer
    /// first-turn branch aborts the superseded request.
    pub title_tasks: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
    pub embedding_model: EmbeddingModel,
    pub tool_server: Arc<Mutex<ToolServerHandle>>,
    pub recall_tool_server: Arc<Mutex<ToolServerHandle>>,
    pub mcp_join_handles: Arc<Mutex<Vec<crate::mcp::McpConnectionHandle>>>,
    /// Per-interrupt oneshot channels for `ask_user` tool support.
    pub interrupt_channels: InterruptChannels,
    /// AppHandle made available to tools (populated in `setup()`).
    pub app_handle: SharedAppHandle,
    /// Background terminal sessions started via `terminal_start`.
    pub terminal_sessions: TerminalSessions,
    pub terminal_approval_grants: TerminalApprovalGrants,
    pub scheduled_chat_hooks: Arc<Mutex<HashMap<String, ScheduledChatHookState>>>,
}

impl AppState {
    pub fn new(
        event_bus: RuntimeEventBus,
        config: Arc<Mutex<Config>>,
        conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
        embedding_model: EmbeddingModel,
        tool_server: ToolServerHandle,
        recall_tool_server: ToolServerHandle,
        current_workspace: WorkspaceArc,
        html_preview_roots: HtmlPreviewRoots,
        interrupt_channels: InterruptChannels,
        cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
        app_handle: SharedAppHandle,
        terminal_sessions: TerminalSessions,
        terminal_approval_grants: TerminalApprovalGrants,
    ) -> Self {
        AppState {
            events: event_bus.emitter(),
            event_bus,
            config,
            conversation_histories: Arc::new(Mutex::new(HashMap::new())),
            conversation_snapshots: Arc::new(Mutex::new(HashMap::new())),
            interrupt_resume_locks: Arc::new(Mutex::new(HashMap::new())),
            session_ids: Arc::new(Mutex::new(HashMap::new())),
            current_workspace,
            html_preview_roots,
            memory_lock: Arc::new(RwLock::new(())),
            is_memory_syncing: Arc::new(AtomicBool::new(false)),
            startup_window_revealed: Arc::new(AtomicBool::new(false)),
            pending_flash_agent_run: Arc::new(Mutex::new(None)),
            title_versions: Arc::new(Mutex::new(HashMap::new())),
            title_tasks: Arc::new(Mutex::new(HashMap::new())),
            conversation_memory,
            cancel_flags,
            embedding_model,
            tool_server: Arc::new(Mutex::new(tool_server)),
            recall_tool_server: Arc::new(Mutex::new(recall_tool_server)),
            mcp_join_handles: Arc::new(Mutex::new(Vec::new())),
            interrupt_channels,
            app_handle,
            terminal_sessions,
            terminal_approval_grants,
            scheduled_chat_hooks: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}
