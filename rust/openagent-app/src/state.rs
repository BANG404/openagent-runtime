use crate::checkpoint::{CheckpointData, SerializableMessage};
use crate::config::Config;
use crate::conversation_memory::ConversationMemory;
use crate::terminal::{TerminalApprovalGrants, TerminalSessions};
use crate::tools::{ScheduleChatHookArgs, WorkspaceArc};
use openagent_runtime::{RuntimeEventBus, RuntimeEventEmitter};
use rig::completion::Message;
use rig::tool::server::ToolServerHandle;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, RwLock as StdRwLock,
};
use tokio::sync::{oneshot, watch, Mutex, OnceCell, RwLock};

pub type EmbeddingModel = Arc<Mutex<Option<Arc<fastembed::TextEmbedding>>>>;
pub type InterruptChannels = Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>;
pub type SharedAppHandle = Arc<OnceCell<tauri::AppHandle>>;
pub type HtmlPreviewRoots = Arc<StdRwLock<HashMap<String, PathBuf>>>;

/// Cancellation state for one active chat turn. The watch receiver lets a
/// pending stream read wake immediately instead of waiting for the provider to
/// yield another item.
pub struct ChatCancellation {
    cancelled: AtomicBool,
    sender: watch::Sender<bool>,
    queued_message_pending: AtomicBool,
    disconnect_generation: AtomicU64,
    disconnect_sender: watch::Sender<u64>,
    active_model_requests: AtomicUsize,
}

pub struct ActiveModelRequestGuard {
    cancellation: Arc<ChatCancellation>,
}

impl Drop for ActiveModelRequestGuard {
    fn drop(&mut self) {
        self.cancellation
            .active_model_requests
            .fetch_sub(1, Ordering::SeqCst);
    }
}

impl ChatCancellation {
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        let (disconnect_sender, _) = watch::channel(0);
        Self {
            cancelled: AtomicBool::new(false),
            sender,
            queued_message_pending: AtomicBool::new(false),
            disconnect_generation: AtomicU64::new(0),
            disconnect_sender,
            active_model_requests: AtomicUsize::new(0),
        }
    }

    pub fn reset(&self) {
        self.cancelled
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.sender.send_replace(false);
    }

    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.sender.subscribe()
    }

    pub fn set_queued_message_pending(&self, pending: bool) {
        self.queued_message_pending.store(pending, Ordering::SeqCst);
    }

    pub fn has_queued_message_pending(&self) -> bool {
        self.queued_message_pending.load(Ordering::SeqCst)
    }

    pub fn begin_model_request(self: &Arc<Self>) -> ActiveModelRequestGuard {
        self.active_model_requests.fetch_add(1, Ordering::SeqCst);
        ActiveModelRequestGuard {
            cancellation: self.clone(),
        }
    }

    pub fn is_model_request_active(&self) -> bool {
        self.active_model_requests.load(Ordering::SeqCst) > 0
    }

    pub fn disconnect_model_request(&self) {
        let generation = self
            .disconnect_generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        self.disconnect_sender.send_replace(generation);
    }

    pub fn subscribe_disconnect(&self) -> watch::Receiver<u64> {
        self.disconnect_sender.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::ChatCancellation;
    use std::sync::Arc;

    #[tokio::test]
    async fn debug_disconnect_wakes_model_request_without_cancelling_chat() {
        let cancellation = Arc::new(ChatCancellation::new());
        let mut disconnect_rx = cancellation.subscribe_disconnect();

        assert!(!cancellation.is_model_request_active());
        let guard = cancellation.begin_model_request();
        assert!(cancellation.is_model_request_active());

        cancellation.disconnect_model_request();
        disconnect_rx.changed().await.unwrap();
        assert_eq!(*disconnect_rx.borrow(), 1);
        assert!(!cancellation.is_cancelled());

        drop(guard);
        assert!(!cancellation.is_model_request_active());
    }

    #[test]
    fn reset_preserves_frontend_queue_state_for_the_next_turn() {
        let cancellation = ChatCancellation::new();
        cancellation.set_queued_message_pending(true);
        cancellation.cancel();

        cancellation.reset();

        assert!(!cancellation.is_cancelled());
        assert!(cancellation.has_queued_message_pending());
    }
}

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
