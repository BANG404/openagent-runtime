use crate::agent_plugins::AgentPluginRoots;
use crate::checkpoint::{CheckpointData, SerializableMessage};
use crate::config::Config;
use crate::conversation_memory::ConversationMemory;
use crate::model::SharedModelBackend;
use crate::process_sandbox::SharedProcessSandbox;
use crate::terminal::{TerminalApprovalGrants, TerminalSessions};
use crate::tools::{ScheduleChatHookArgs, WorkspaceArc};
pub use crate::ChatCancellation;
use crate::{RuntimeEventBus, RuntimeEventEmitter, RuntimeEventReceiver};
use rig::completion::Message;
use rig::tool::server::ToolServerHandle;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{atomic::AtomicBool, Arc, Weak};
use tokio::sync::{oneshot, Mutex, OnceCell, OwnedMutexGuard, RwLock};

pub type EmbeddingModel = Arc<Mutex<Option<Arc<fastembed::TextEmbedding>>>>;

/// A frontend-assisted tool waits on an in-memory response channel. The
/// request ID is ephemeral, so keep the owning conversation alongside the
/// sender for transports that only have the durable tool-call ID.
pub struct PendingInterrupt {
    pub conv_id: String,
    pub sender: oneshot::Sender<String>,
}

pub type InterruptChannels = Arc<Mutex<HashMap<String, PendingInterrupt>>>;
pub struct RuntimeAsset {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingResourceState {
    Ready,
    Missing,
    Corrupt,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EmbeddingResourceStatus {
    pub state: EmbeddingResourceState,
    pub model_id: String,
    pub version: String,
    pub total_bytes: u64,
}

impl EmbeddingResourceStatus {
    pub fn ready(&self) -> bool {
        self.state == EmbeddingResourceState::Ready
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EmbeddingResourceProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub current_file: String,
}

/// Host-only capabilities used by the transport-independent execution core.
/// Desktop integrations implement this trait outside the runtime boundary.
#[async_trait::async_trait]
pub trait RuntimeHost: Send + Sync + 'static {
    fn translate(&self, _key: &str, fallback: &str) -> String {
        fallback.to_string()
    }

    fn open_path(&self, _path: &std::path::Path) -> Result<(), String> {
        Err("The runtime host cannot open desktop paths".to_string())
    }

    fn activate_workspace_window(&self, _context: serde_json::Value) -> Result<(), String> {
        Err("The runtime host cannot activate a workspace window".to_string())
    }

    fn frontend_asset(&self, _path: &str) -> Option<RuntimeAsset> {
        None
    }

    async fn embedding_resource_status(
        &self,
        _runtime: Arc<OpenAgentRuntime>,
    ) -> Result<EmbeddingResourceStatus, String> {
        Err("The runtime host does not manage embedding resources".to_string())
    }

    async fn prepare_embedding_resource(
        &self,
        _runtime: Arc<OpenAgentRuntime>,
    ) -> Result<EmbeddingResourceStatus, String> {
        Err("The runtime host does not manage embedding resources".to_string())
    }
}

/// Shared execution engine handle. Runtime tools retain only a weak reference,
/// so embedded runtimes can shut down without a process-lifetime reference
/// cycle.
pub struct OpenAgentRuntime {
    state: AppState,
    host: OnceCell<Arc<dyn RuntimeHost>>,
}

impl OpenAgentRuntime {
    pub fn builder(config: Config) -> crate::RuntimeBuilder {
        crate::RuntimeBuilder::new(config)
    }

    pub fn new(state: AppState) -> Self {
        Self {
            state,
            host: OnceCell::new(),
        }
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Subscribe to transport-neutral runtime events. Consumers must restore
    /// durable conversation state before attaching because live events are a
    /// lossy projection rather than persistence.
    pub fn subscribe(&self) -> RuntimeEventReceiver {
        self.state.event_bus.subscribe()
    }

    /// Obtain the stable execution facade used by Rust hosts and transports.
    pub fn facade(self: &Arc<Self>) -> crate::commands::OpenAgentFacade {
        crate::commands::OpenAgentFacade::new(self.clone())
    }

    pub fn set_host(&self, host: Arc<dyn RuntimeHost>) -> bool {
        self.host.set(host).is_ok()
    }

    pub fn translate(&self, key: &str, fallback: &str) -> String {
        self.host.get().map_or_else(
            || fallback.to_string(),
            |host| host.translate(key, fallback),
        )
    }

    pub fn open_path(&self, path: &std::path::Path) -> Result<(), String> {
        self.host
            .get()
            .ok_or_else(|| "No runtime host is attached".to_string())?
            .open_path(path)
    }

    pub fn activate_workspace_window(&self, context: serde_json::Value) -> Result<(), String> {
        self.host
            .get()
            .ok_or_else(|| "No runtime host is attached".to_string())?
            .activate_workspace_window(context)
    }

    pub fn frontend_asset(&self, path: &str) -> Option<RuntimeAsset> {
        self.host.get()?.frontend_asset(path)
    }

    pub async fn embedding_resource_status(
        self: &Arc<Self>,
    ) -> Result<EmbeddingResourceStatus, String> {
        self.host
            .get()
            .ok_or_else(|| "No runtime host is attached".to_string())?
            .embedding_resource_status(self.clone())
            .await
    }

    pub async fn prepare_embedding_resource(
        self: &Arc<Self>,
    ) -> Result<EmbeddingResourceStatus, String> {
        self.host
            .get()
            .ok_or_else(|| "No runtime host is attached".to_string())?
            .prepare_embedding_resource(self.clone())
            .await
    }
}

#[derive(Clone, Default)]
pub struct SharedRuntimeHandle {
    inner: Arc<OnceCell<Weak<OpenAgentRuntime>>>,
}

impl SharedRuntimeHandle {
    pub fn set(&self, runtime: &Arc<OpenAgentRuntime>) -> bool {
        self.inner.set(Arc::downgrade(runtime)).is_ok()
    }

    pub fn get(&self) -> Option<Arc<OpenAgentRuntime>> {
        self.inner.get().and_then(Weak::upgrade)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TriggeredChatConversation {
    pub conv_id: String,
    pub title: String,
    pub triggered_at: i64,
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
    #[serde(default)]
    pub triggered_conversations: Vec<TriggeredChatConversation>,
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

#[cfg(test)]
mod scheduled_chat_hook_tests {
    use super::ScheduledChatHookRecord;

    #[test]
    fn legacy_record_defaults_triggered_conversations() {
        let record: ScheduledChatHookRecord = serde_json::from_value(serde_json::json!({
            "id": "hook-1",
            "message": "check status",
            "conv_id": null,
            "role_id": null,
            "schedule": "daily at 09:00",
            "recurring": true,
            "created_at": 1,
            "next_run_at": 2
        }))
        .expect("legacy scheduled hook should deserialize");

        assert!(record.triggered_conversations.is_empty());
    }
}

#[derive(Clone)]
pub struct PendingFlashAgentRun {
    pub config: Config,
    pub history: Vec<Message>,
    pub workspace: Option<String>,
    pub skip_hook_agent: bool,
    pub conv_id: Option<String>,
    pub trigger: &'static str,
    pub queued_at: std::time::Instant,
}

#[derive(Clone, Default)]
pub struct ConversationRunLocks {
    inner: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl ConversationRunLocks {
    async fn lock_for(&self, conv_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.inner.lock().await;
        locks
            .entry(conv_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn try_acquire(&self, conv_id: &str) -> Result<OwnedMutexGuard<()>, ()> {
        self.lock_for(conv_id)
            .await
            .try_lock_owned()
            .map_err(|_| ())
    }

    pub async fn acquire(&self, conv_id: &str) -> OwnedMutexGuard<()> {
        self.lock_for(conv_id).await.lock_owned().await
    }

    /// Observe only contention on the conversation lock, after registry lookup.
    /// Poll the same owned-lock future to retain Tokio's FIFO queue position.
    pub(crate) async fn acquire_observed(
        &self,
        conv_id: &str,
        mut observe: impl FnMut(bool),
    ) -> OwnedMutexGuard<()> {
        let lock = self.lock_for(conv_id).await;
        let mut future = std::pin::pin!(lock.lock_owned());
        let mut waiting = false;
        let guard = std::future::poll_fn(|context| {
            let result = std::future::Future::poll(future.as_mut(), context);
            if result.is_pending() && !waiting {
                waiting = true;
                observe(false);
            }
            result
        })
        .await;
        observe(true);
        guard
    }

    pub async fn active_conversations(&self) -> Vec<String> {
        let locks = self
            .inner
            .lock()
            .await
            .iter()
            .map(|(conv_id, lock)| (conv_id.clone(), lock.clone()))
            .collect::<Vec<_>>();
        let mut active = locks
            .into_iter()
            .filter_map(|(conv_id, lock)| lock.try_lock_owned().is_err().then_some(conv_id))
            .collect::<Vec<_>>();
        active.sort();
        active
    }

    pub async fn is_active(&self, conv_id: &str) -> bool {
        self.lock_for(conv_id).await.try_lock().is_err()
    }
}

#[derive(Clone)]
pub struct AppState {
    /// Transport-neutral live event stream. Durable conversation snapshots
    /// remain authoritative; Tauri and remote transports only project these
    /// events to their clients.
    pub event_bus: RuntimeEventBus,
    pub events: RuntimeEventEmitter,
    pub(crate) fault_captures: crate::replay::capture::CaptureRegistry,
    pub config: Arc<Mutex<Config>>,
    /// Completion backends supplied by an embedding host, keyed by configured
    /// provider ID. Registered backends take precedence over built-in provider
    /// construction while preserving the standard Rig agent loop.
    pub model_backends: Arc<HashMap<String, SharedModelBackend>>,
    /// Serializes every read-modify-write transition of the canonical config
    /// file so independent commands cannot persist stale snapshots out of order.
    pub config_persistence_lock: Arc<Mutex<()>>,
    /// Derived provider-compatible projection cache. The authoritative runtime
    /// state is `conversation_snapshots`; refresh this cache only from a
    /// snapshot, never from independent stream state.
    pub conversation_histories: Arc<Mutex<HashMap<String, Vec<SerializableMessage>>>>,
    /// Authoritative in-memory checkpoint payloads. This mirrors the durable
    /// schema; provider and display histories are projections of this stream.
    pub conversation_snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
    /// Branch identity for the currently running turn. Package projection
    /// updates use this to merge into the active run's snapshot without
    /// allowing a sibling branch to overwrite its in-memory state.
    pub active_run_branches: Arc<Mutex<HashMap<String, Option<String>>>>,
    pub(crate) active_ui_writers: crate::conversation_ui::ActiveUiWriters,
    /// Serializes every canonical conversation transition. Ordinary runs must
    /// not overlap because their checkpoint writers share one in-memory
    /// snapshot, while multiple approval cards still need to resume in order.
    pub conversation_run_locks: ConversationRunLocks,
    pub session_ids: Arc<Mutex<HashMap<String, String>>>,
    pub current_workspace: WorkspaceArc,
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
    /// Live Codex V2 child-agent handles. Durable child transcripts remain in
    /// ConversationMemory; this registry only coordinates active tool calls.
    pub subagent_registry: Arc<crate::multi_agent_v2::SubAgentRegistry>,
    pub embedding_model: EmbeddingModel,
    pub tool_server: Arc<Mutex<ToolServerHandle>>,
    pub recall_tool_server: Arc<Mutex<ToolServerHandle>>,
    pub mcp_join_handles: Arc<Mutex<Vec<crate::mcp::McpConnectionHandle>>>,
    /// Widget state keyed by conversation, server, and resource. This is
    /// intentionally host-owned so an iframe can be recreated without losing
    /// its last state during the current application session.
    pub mcp_app_states: Arc<Mutex<HashMap<String, crate::mcp::McpAppState>>>,
    /// The latest model-visible context update for each conversation. A chat
    /// lifecycle hook consumes the value at the next provider request.
    pub mcp_app_model_context: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    /// Product-selected roots for installed portable Agent Plugins and their
    /// persistent writable data. Embedders opt in explicitly through the builder.
    pub agent_plugin_roots: Option<AgentPluginRoots>,
    /// Lazily started loopback bridge for enabled installed Agent Plugins.
    pub plugin_bridge: Arc<crate::plugin_bridge::PluginBridge>,
    pub(crate) plugin_mcp_mounts: crate::plugin_mcp_lifecycle::PluginMcpMounts,
    /// Per-request oneshot channels for frontend-assisted tools.
    pub interrupt_channels: InterruptChannels,
    /// Results submitted by the frontend before a Mermaid tool invocation has
    /// established its ephemeral response channel.
    pub frontend_tool_results: Arc<Mutex<HashMap<String, VecDeque<String>>>>,
    /// Weak runtime handle made available to tools after construction.
    pub runtime_handle: SharedRuntimeHandle,
    /// Background terminal sessions started via `terminal_start`.
    pub terminal_sessions: TerminalSessions,
    pub terminal_approval_grants: TerminalApprovalGrants,
    pub process_sandbox: Option<SharedProcessSandbox>,
    pub scheduled_chat_hooks: Arc<Mutex<HashMap<String, ScheduledChatHookState>>>,
    pub conversation_hooks: Arc<crate::conversation_hooks::ConversationHookRegistry>,
    /// Runtime-owned channel lifecycle and local-only connection status.
    pub channels: crate::channels::ChannelRegistry,
}

impl AppState {
    pub fn new(
        event_bus: RuntimeEventBus,
        config: Arc<Mutex<Config>>,
        model_backends: Arc<HashMap<String, SharedModelBackend>>,
        conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
        embedding_model: EmbeddingModel,
        tool_server: ToolServerHandle,
        recall_tool_server: ToolServerHandle,
        current_workspace: WorkspaceArc,
        interrupt_channels: InterruptChannels,
        cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
        runtime_handle: SharedRuntimeHandle,
        terminal_sessions: TerminalSessions,
        terminal_approval_grants: TerminalApprovalGrants,
        process_sandbox: Option<SharedProcessSandbox>,
        agent_plugin_roots: Option<AgentPluginRoots>,
    ) -> Self {
        let fault_captures = crate::replay::capture::CaptureRegistry::default();
        let events = RuntimeEventEmitter::new(Arc::new(crate::replay::capture::CaptureEventSink {
            bus: event_bus.clone(),
            registry: fault_captures.clone(),
        }));
        AppState {
            events,
            fault_captures,
            event_bus,
            config,
            model_backends,
            config_persistence_lock: Arc::new(Mutex::new(())),
            conversation_histories: Arc::new(Mutex::new(HashMap::new())),
            conversation_snapshots: Arc::new(Mutex::new(HashMap::new())),
            active_run_branches: Arc::new(Mutex::new(HashMap::new())),
            active_ui_writers: Default::default(),
            conversation_run_locks: ConversationRunLocks::default(),
            session_ids: Arc::new(Mutex::new(HashMap::new())),
            current_workspace,
            memory_lock: Arc::new(RwLock::new(())),
            is_memory_syncing: Arc::new(AtomicBool::new(false)),
            startup_window_revealed: Arc::new(AtomicBool::new(false)),
            pending_flash_agent_run: Arc::new(Mutex::new(None)),
            title_versions: Arc::new(Mutex::new(HashMap::new())),
            title_tasks: Arc::new(Mutex::new(HashMap::new())),
            conversation_memory,
            cancel_flags,
            subagent_registry: Arc::new(crate::multi_agent_v2::SubAgentRegistry::default()),
            embedding_model,
            tool_server: Arc::new(Mutex::new(tool_server)),
            recall_tool_server: Arc::new(Mutex::new(recall_tool_server)),
            mcp_join_handles: Arc::new(Mutex::new(Vec::new())),
            mcp_app_states: Arc::new(Mutex::new(HashMap::new())),
            mcp_app_model_context: Arc::new(Mutex::new(HashMap::new())),
            agent_plugin_roots,
            plugin_bridge: Arc::new(crate::plugin_bridge::PluginBridge::default()),
            plugin_mcp_mounts: crate::plugin_mcp_lifecycle::PluginMcpMounts::default(),
            interrupt_channels,
            frontend_tool_results: Arc::new(Mutex::new(HashMap::new())),
            runtime_handle,
            terminal_sessions,
            terminal_approval_grants,
            process_sandbox,
            scheduled_chat_hooks: Arc::new(Mutex::new(HashMap::new())),
            conversation_hooks: Arc::new(Default::default()),
            channels: crate::channels::ChannelRegistry::default(),
        }
    }

    /// Launch-time facts a plugin process policy must be resolved against.
    ///
    /// Read at the launch rather than cached: the session profile and the active
    /// workspace are the user's current posture, and a policy resolved earlier
    /// would keep granting access the user has since withdrawn.
    pub async fn plugin_process_launch(&self) -> crate::plugin_process_policy::PluginProcessLaunch {
        let config = self.config.lock().await.clone();
        let session = config.permission_profile.clone();
        let workspace = self.current_workspace.lock().await.clone();
        let bridge = self.plugin_bridge.ensure_started(self.runtime_handle.get());
        if let (Some(roots), Some(_bridge)) = (self.agent_plugin_roots.as_ref(), bridge.as_ref()) {
            let installed =
                crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await;
            for plugin in installed {
                if plugin.summary.error.is_none()
                    && crate::config::agent_plugin_enabled(&config, &plugin.summary.id)
                {
                    self.plugin_bridge.register_plugin(&plugin.summary.id);
                }
            }
        }
        crate::plugin_process_policy::PluginProcessLaunch::new(
            session,
            workspace.map(std::path::PathBuf::from),
            self.process_sandbox.clone(),
        )
        .with_host_access_plugins(
            config
                .agent_plugins_host_access
                .into_iter()
                .filter_map(|(plugin, granted)| granted.then_some(plugin)),
        )
        .plugin_bridge(bridge)
    }
}

#[cfg(test)]
mod conversation_run_lock_tests {
    use super::ConversationRunLocks;

    #[tokio::test]
    async fn observed_acquisition_excludes_registry_contention_and_preserves_fifo() {
        let locks = ConversationRunLocks::default();
        let observations = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let registry = locks.inner.lock().await;
        let observed = observations.clone();
        let mut lookup = std::pin::pin!(
            locks.acquire_observed("lookup", move |value| observed.lock().unwrap().push(value))
        );
        assert!(futures::poll!(lookup.as_mut()).is_pending());
        assert!(observations.lock().unwrap().is_empty());
        drop(registry);
        drop(lookup.await);
        assert_eq!(*observations.lock().unwrap(), vec![true]);

        let held = locks.acquire("queue").await;
        let first_events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let second_events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let first_observed = first_events.clone();
        let second_observed = second_events.clone();
        let mut first =
            std::pin::pin!(locks.acquire_observed("queue", move |value| first_observed
                .lock()
                .unwrap()
                .push(value)));
        let mut second =
            std::pin::pin!(locks.acquire_observed("queue", move |value| second_observed
                .lock()
                .unwrap()
                .push(value)));
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert!(futures::poll!(second.as_mut()).is_pending());
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert_eq!(*first_events.lock().unwrap(), vec![false]);
        assert_eq!(*second_events.lock().unwrap(), vec![false]);
        drop(held);
        assert!(futures::poll!(second.as_mut()).is_pending());
        let first_guard = first.await;
        assert_eq!(*first_events.lock().unwrap(), vec![false, true]);
        assert!(futures::poll!(second.as_mut()).is_pending());
        drop(first_guard);
        drop(second.await);
        assert_eq!(*second_events.lock().unwrap(), vec![false, true]);
    }

    #[tokio::test]
    async fn rejects_overlapping_runs_for_one_conversation_only() {
        let locks = ConversationRunLocks::default();
        let first = locks.try_acquire("conversation").await.expect("first run");

        assert!(locks.try_acquire("conversation").await.is_err());
        let other = locks
            .try_acquire("other-conversation")
            .await
            .expect("independent conversation");

        drop(first);
        drop(other);
        assert!(locks.try_acquire("conversation").await.is_ok());
    }

    #[tokio::test]
    async fn reports_only_held_conversation_runs() {
        let locks = ConversationRunLocks::default();
        let held = locks.acquire("held").await;
        let released = locks.acquire("released").await;
        drop(released);

        assert_eq!(locks.active_conversations().await, vec!["held"]);

        drop(held);
        assert!(locks.active_conversations().await.is_empty());
    }
}
