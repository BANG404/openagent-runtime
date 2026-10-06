use crate::checkpoint::{
    append_serializable_message, checkpoint_agent_messages, checkpoint_turn_metadata,
    finalize_cancelled_checkpoint, messages_from_serializable, to_serializable,
    unify_checkpoint_messages, CheckpointData, CheckpointMessage, CheckpointMessageStatus,
    CheckpointMetadataFields, CheckpointPhase, ProviderRoleReference, SerializableContent,
    SerializableMessage,
};
use crate::config::{ApprovalMode, AutomationHookEvent, Config};
use crate::conversation_memory::ConversationMemory;
use crate::process_sandbox::SharedProcessSandbox;
use crate::state::{ChatCancellation, SharedRuntimeHandle};
use crate::tools::{AskUserInterruptEnvelope, WorkspaceArc};
use crate::RuntimeEventEmitter;
use rig::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, ModelTurnAction, ModelTurnFinished,
    ObservationAction, RequestPatch, StepEventKind, TextDelta, ToolCall, ToolCallAction,
    ToolCallDelta, ToolResultAction, ToolResultEvent,
};
use rig::message::ToolChoice;
use rig::tool::ToolOutput;
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const TERMINAL_POLL_TOOL_CHOICE: ToolChoice = ToolChoice::Auto;

/// Consecutive turns one run may recover after the model emitted a tool call
/// that cannot be dispatched. Rig abandons the turn and continues with the
/// synthetic result, so an unbounded recovery would let a model that keeps
/// naming unavailable tools consume the run without ever answering.
const MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS: usize = 3;

/// A private control-flow reason used by the chat runner to restart Rig after
/// replacing older in-flight messages with a compact summary.
pub(crate) const CONTEXT_COMPACTION_INTERRUPT_REASON: &str = "openagent:context-compaction";
/// A private control-flow reason used to stop a provider completion at its
/// first text delta when the frontend has queued another user message.
pub(crate) const QUEUED_MESSAGE_HANDOFF_REASON: &str = "openagent:queued-message-handoff";

/// Whether the run may answer one more rejected tool call instead of failing.
///
/// A turn with no allowed tool cannot be repaired into a valid call, and a
/// model that repeats unavailable names must not keep the run alive, so both
/// cases keep the fail-fast error.
fn may_recover_unavailable_tool_call(allowed_tools: &[String], recoveries: usize) -> bool {
    !allowed_tools.is_empty() && recoveries < MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS
}

/// The model-facing text for a tool call this turn cannot dispatch.
///
/// The model reads this as the tool result, so it names the rejected tool and
/// the tools the turn does accept, which is what lets it repair the call
/// instead of repeating it.
pub(crate) fn unavailable_tool_call_reason(
    tool_name: &str,
    available_tools: &[String],
    allowed_tools: &[String],
) -> String {
    let mut reason = if available_tools.iter().any(|tool| tool == tool_name) {
        format!("The tool `{tool_name}` is not allowed in this turn, so it was not executed.")
    } else {
        format!("The tool `{tool_name}` does not exist, so it was not executed.")
    };
    if allowed_tools.is_empty() {
        reason.push_str("\nNo tools are available in this turn; answer without a tool call.");
        return reason;
    }
    let mut names = allowed_tools.to_vec();
    names.sort();
    reason.push_str(&format!(
        "\nTools available in this turn: {}",
        names
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    reason.push_str("\nCall one of those tools, or answer without a tool call.");
    reason
}

/// A model tool call that Rig rejected before dispatch.
///
/// Rig emits no assistant `ToolCall` item for a rejected call, so the stream
/// reducer records the durable `ToolUse` from this record when the synthetic
/// result arrives. Without it the result would be an orphan and the next
/// provider request could not be projected from the checkpoint.
#[derive(Clone)]
pub(crate) struct UnavailableToolCall {
    pub(crate) tool_use_id: String,
    pub(crate) call_id: Option<String>,
    pub(crate) name: String,
    pub(crate) input: serde_json::Value,
    pub(crate) signature: Option<String>,
    pub(crate) additional_params: Option<serde_json::Value>,
}

/// Recover the rejected call as the provider emitted it, so the durable
/// `ToolUse` keeps the call id, signature, and additional parameters that a
/// provider expects to see replayed beside the paired result.
///
/// Rig records the call in the diagnostic history. Name-delta providers may
/// instead leave only unparseable argument fragments, and a provider that
/// streamed no call at all leaves nothing, so fall back to the reported
/// arguments and to an empty input.
fn rejected_tool_call(
    chat_history: &[rig::completion::Message],
    tool_name: &str,
    tool_call_id: Option<&str>,
    args: Option<&str>,
) -> rig::message::ToolCall {
    let recovered = chat_history.iter().rev().find_map(|message| {
        let rig::completion::Message::Assistant { content, .. } = message else {
            return None;
        };
        // The partial assistant turn carries the rejected call after every
        // validated peer, and `OneOrMany` only iterates forward.
        content
            .iter()
            .filter_map(|item| {
                let rig::message::AssistantContent::ToolCall(call) = item else {
                    return None;
                };
                let matches = match tool_call_id {
                    Some(tool_call_id) => call.id == tool_call_id,
                    None => call.function.name == tool_name,
                };
                matches.then(|| call.clone())
            })
            .last()
    });
    recovered.unwrap_or_else(|| {
        rig::message::ToolCall::new(
            tool_call_id.unwrap_or_default().to_string(),
            rig::message::ToolFunction::new(
                tool_name.to_string(),
                args.and_then(|args| serde_json::from_str(args).ok())
                    .unwrap_or(serde_json::Value::Null),
            ),
        )
    })
}

#[derive(Clone)]
/// Coordinates the lifecycle of one streamed chat run.
///
/// It persists recovery and terminal checkpoints, stages context compaction,
/// and materializes user-interrupt state. Tool policy lives in
/// `crate::tool_approval`.
pub(crate) struct ChatLifecycleHook {
    execution_id: String,
    config: Arc<Mutex<Config>>,
    runtime_handle: SharedRuntimeHandle,
    events: RuntimeEventEmitter,
    conv_id: String,
    parent_conv_id: Option<String>,
    role_id: Option<String>,
    checkpoint_writer: Option<PromptCheckpointWriter>,
    turn_control: Arc<ChatCancellation>,
    workspace: WorkspaceArc,
    process_sandbox: Option<SharedProcessSandbox>,
    plugin_roots: Option<crate::agent_plugins::AgentPluginRoots>,
    context_compaction_threshold: Arc<AtomicUsize>,
    active_tools: Option<Arc<Vec<String>>>,
    tool_server_handle: Option<rig::tool::server::ToolServerHandle>,
    /// Development-only diagnostic: compact exactly once when the agent is
    /// about to continue after a completed tool result.
    force_compaction_after_tool_result: Arc<AtomicBool>,
    streamed_tool_call_ids: Arc<Mutex<HashMap<String, String>>>,
    /// Turns this run has continued after Rig rejected a model tool call.
    /// Reset whenever a tool call dispatches, so a model that repairs itself
    /// keeps its full recovery budget.
    unavailable_tool_call_recoveries: Arc<AtomicUsize>,
    /// Rejected calls keyed by Rig's internal call id. The stream reducer
    /// consumes an entry when the synthetic result for that call arrives.
    unavailable_tool_calls: Arc<Mutex<HashMap<String, UnavailableToolCall>>>,
    approval_tool_call_ids_claimed: Arc<Mutex<HashSet<String>>>,
    batch_approval_decisions: Arc<Mutex<HashMap<String, crate::tool_approval::ApprovalDecision>>>,
    pending_pre_tool_context: Arc<Mutex<HashMap<String, Vec<String>>>>,
    pending_model_context: Arc<Mutex<Vec<String>>>,
    /// Host-owned MCP App context updates waiting for the next model request.
    /// The map is shared with the desktop operation bridge so an iframe update
    /// can arrive while a turn is between tool rounds.
    mcp_app_model_context: Option<Arc<Mutex<HashMap<String, serde_json::Value>>>>,
    after_model_hook_continued: Arc<AtomicBool>,
    session_started_hook_fired: Arc<AtomicBool>,
    prompt_submit_hook_fired: Arc<AtomicBool>,
}

/// Model context produced by one lifecycle event.
///
/// `inline` belongs to the hook site, so it becomes a tool-result suffix or a
/// completion-request patch. `deferred` carries model-visible plugin messages
/// that are already persisted with the audience the plugin declared, so they
/// are re-delivered as request context instead of rewriting a durable tool
/// result.
#[derive(Default)]
pub(crate) struct AutomationHookContext {
    inline: Vec<String>,
    deferred: Vec<String>,
}

impl AutomationHookContext {
    fn is_empty(&self) -> bool {
        self.inline.is_empty() && self.deferred.is_empty()
    }

    fn into_all(self) -> Vec<String> {
        self.inline.into_iter().chain(self.deferred).collect()
    }
}

/// Persists an application-owned recovery snapshot before every distinct Rig
/// completion request. The state is shared by hook clones used in one turn.
#[derive(Clone)]
pub(crate) struct PromptCheckpointWriter {
    conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    conversation_histories: Arc<Mutex<HashMap<String, Vec<SerializableMessage>>>>,
    conversation_snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
    conv_id: String,
    branch_id: Option<String>,
    /// Only the branch that was active when the run started may move the
    /// conversation's selected tip. Package-owned child branches still get a
    /// durable head, but their background wake must not steal the parent's
    /// visible branch.
    select_active_tip: bool,
    assistant_message_id: Option<String>,
    turn_response_message_id: Option<String>,
    provider_roles: Arc<Vec<ProviderRoleReference>>,
    state: Arc<Mutex<PromptCheckpointState>>,
    /// Stream items and compaction run on separate async paths. Serialize
    /// snapshot read-modify-write operations so a stale ToolResult cannot
    /// overwrite a newly appended summary and replay boundary.
    snapshot_update_lock: Arc<Mutex<()>>,
}

#[derive(Default)]
struct PromptCheckpointState {
    parent_checkpoint_id: Option<String>,
    /// User-authored display records supplied by the command boundary. Rig
    /// does not retain their application UUIDs, so every recovery snapshot in
    /// this turn must reapply this metadata before it is persisted.
    initial_display_messages: Vec<CheckpointMessage>,
    last_fingerprint: Option<String>,
    retry_request_fingerprint: Option<String>,
    retry_request_sequence: i64,
    /// The first provider request for this writer has been seeded into the
    /// application-owned snapshot. Later tool rounds must extend that same
    /// snapshot rather than reconstructing a second copy of the prompt.
    request_initialized: bool,
    pending_compaction: Option<(Vec<rig::completion::Message>, rig::completion::Message)>,
}

impl PromptCheckpointWriter {
    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }

    pub(crate) fn new(
        conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
        conversation_histories: Arc<Mutex<HashMap<String, Vec<SerializableMessage>>>>,
        conversation_snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
        conv_id: String,
        parent_checkpoint_id: Option<String>,
        initial_display_messages: Vec<CheckpointMessage>,
    ) -> Self {
        Self {
            conversation_memory,
            conversation_histories,
            conversation_snapshots,
            conv_id,
            branch_id: None,
            select_active_tip: true,
            assistant_message_id: None,
            turn_response_message_id: None,
            provider_roles: Arc::new(Vec::new()),
            state: Arc::new(Mutex::new(PromptCheckpointState {
                parent_checkpoint_id,
                initial_display_messages,
                ..Default::default()
            })),
            snapshot_update_lock: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) fn with_branch_id(mut self, branch_id: Option<String>) -> Self {
        self.branch_id = branch_id;
        self
    }

    pub(crate) fn with_select_active_tip(mut self, select_active_tip: bool) -> Self {
        self.select_active_tip = select_active_tip;
        self
    }

    pub(crate) fn with_assistant_message_id(
        mut self,
        assistant_message_id: Option<String>,
    ) -> Self {
        self.assistant_message_id = assistant_message_id;
        self
    }

    pub(crate) fn with_turn_response_message_id(
        mut self,
        turn_response_message_id: Option<String>,
    ) -> Self {
        self.turn_response_message_id = turn_response_message_id;
        self
    }

    pub(crate) fn with_provider_roles(mut self, roles: Vec<ProviderRoleReference>) -> Self {
        self.provider_roles = Arc::new(roles);
        self
    }

    pub(crate) async fn latest_checkpoint_id(&self) -> Option<String> {
        self.state.lock().await.parent_checkpoint_id.clone()
    }

    /// Identify the distinct provider request most recently persisted by the
    /// completion hook. Automatic retries reuse the same sequence, while a
    /// completed tool round advances it before the next provider request.
    pub(crate) async fn retry_request_sequence(&self) -> i64 {
        self.state.lock().await.retry_request_sequence
    }

    /// Resume from a snapshot that the command boundary has already
    /// materialized and persisted. The first provider request must extend that
    /// application stream instead of reseeding it from the narrowed Rig
    /// `(history, prompt)` projection.
    pub(crate) async fn adopt_existing_snapshot(&self) {
        self.state.lock().await.request_initialized = true;
    }

    /// Return the complete application-owned stream cache. This is the
    /// recovery base for cancellation and transport-failure terminal
    /// checkpoints; `latest_request` is intentionally only a provider
    /// projection beginning at the newest compaction boundary.
    pub(crate) async fn live_history(&self) -> Vec<rig::completion::Message> {
        let snapshot = self
            .conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .cloned();
        snapshot
            .map(|snapshot| {
                messages_from_serializable(&checkpoint_agent_messages(&snapshot.messages))
            })
            .unwrap_or_default()
    }

    /// Seed the canonical in-memory checkpoint stream before Rig starts the
    /// first completion request. Stream items subsequently reduce directly
    /// into this snapshot; there is no private message stream to reconcile.
    pub(crate) async fn begin_request(
        &self,
        history: &[rig::completion::Message],
        prompt: &rig::completion::Message,
    ) {
        let should_initialize = {
            let mut state = self.state.lock().await;
            if state.request_initialized {
                false
            } else {
                state.request_initialized = true;
                true
            }
        };
        if !should_initialize {
            return;
        }

        let mut messages = history.to_vec();
        messages.push(prompt.clone());
        self.replace_snapshot_agent_messages(
            messages
                .into_iter()
                .map(|message| to_serializable(&message))
                .collect(),
            None,
        )
        .await;
    }

    /// Seed the application-owned prompt before its provider-only projection is
    /// created. This keeps slash-command source text and attachments durable
    /// even when the model receives a host-expanded instruction instead.
    pub(crate) async fn seed_initial_prompt(&self, prompt: SerializableMessage) {
        let should_initialize = {
            let mut state = self.state.lock().await;
            if state.request_initialized {
                false
            } else {
                state.request_initialized = true;
                true
            }
        };
        if !should_initialize {
            return;
        }
        let initial_display_messages = self.state.lock().await.initial_display_messages.clone();
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot =
                snapshots
                    .entry(self.conv_id.clone())
                    .or_insert_with(|| CheckpointData {
                        messages: Vec::new(),
                        file_change_ids: Vec::new(),
                        phase: None,
                        flow: None,
                    });
            let mut prompt_record = Some(CheckpointMessage::from_provider(prompt));
            for display in initial_display_messages {
                if let Some(existing) = snapshot
                    .messages
                    .iter_mut()
                    .find(|message| message.id == display.id)
                {
                    if let Some(prompt) = prompt_record.take() {
                        existing.content = prompt.content;
                    }
                    continue;
                }
                let display_text = display.content.iter().find_map(|content| match content {
                    crate::checkpoint::SerializableContent::Text { text } => Some(text.as_str()),
                    _ => None,
                });
                if let Some(prompt) = prompt_record.as_mut().filter(|prompt| {
                    prompt.role == display.role
                        && prompt.content.iter().find_map(|content| match content {
                            crate::checkpoint::SerializableContent::Text { text } => {
                                Some(text.as_str())
                            }
                            _ => None,
                        }) == display_text
                }) {
                    prompt.apply_display(display);
                } else {
                    snapshot.messages.push(display);
                }
            }
            if let Some(prompt) = prompt_record {
                snapshot.messages.push(prompt);
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    pub(crate) async fn tag_latest_text_user(&self, tag: crate::checkpoint::AgentMessageTag) {
        let _update = self.snapshot_update_lock.lock().await;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            if let Some(message) = snapshot.messages.iter_mut().rev().find(|message| {
                message.role == "user"
                    && message.content.iter().any(|content| {
                        matches!(content, crate::checkpoint::SerializableContent::Text { .. })
                    })
            }) {
                if !message.tags.contains(&tag) {
                    message.tags.push(tag);
                }
                message.apply_builtin_plugin_policy();
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// Attach a package-owned control tag to the prompt that was just seeded.
    /// The tag has already been authenticated and namespaced by the host
    /// bridge. Keeping this operation generic lets every plugin hide its own
    /// continuation messages without adding a package-specific branch here.
    pub(crate) async fn tag_latest_text_user_with_plugin(
        &self,
        tag: String,
        user_visible: bool,
        model_visible: bool,
    ) {
        if tag.trim().is_empty() || (!user_visible && !model_visible) {
            return;
        }
        let _update = self.snapshot_update_lock.lock().await;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            if let Some(message) = snapshot.messages.iter_mut().rev().find(|message| {
                message.role == "user"
                    && message.content.iter().any(|content| {
                        matches!(content, crate::checkpoint::SerializableContent::Text { .. })
                    })
            }) {
                if !message.plugin_tags.contains(&tag) {
                    message.plugin_tags.push(tag);
                }
                message.plugin_user_visible &= user_visible;
                message.plugin_model_visible &= model_visible;
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// An `ask_user` or approval interrupt is delivered to the stream as a
    /// synthetic tool result. It exists only to stop the current request: the
    /// resume command supplies the real tool result after the user responds.
    /// Keep that implementation detail out of the durable checkpoint while
    /// retaining the assistant tool call that precedes it.
    pub(crate) async fn discard_interrupt_tool_result(&self) {
        let _update = self.snapshot_update_lock.lock().await;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            snapshot.messages.retain(|message| {
                !(message.role == "user" && message.content.iter().any(is_interrupt_tool_result))
            });
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// Materialize the reducer state as the canonical checkpoint payload
    /// before an outer chat path consumes it. This keeps interrupted turns on
    /// the same `CheckpointData` cache path as persisted recovery and terminal
    /// snapshots; provider messages are always derived from this payload.
    pub(crate) async fn snapshot_live_messages(&self, phase: CheckpointPhase) -> CheckpointData {
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot =
                snapshots
                    .entry(self.conv_id.clone())
                    .or_insert_with(|| CheckpointData {
                        messages: Vec::new(),
                        file_change_ids: Vec::new(),
                        phase: None,
                        flow: None,
                    });
            snapshot.phase = Some(phase);
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        snapshot
    }

    /// Restore the exact request most recently persisted by the prompt hook.
    /// Automatic retries use this instead of rebuilding the turn from the
    /// original user message, which would discard completed in-flight tool
    /// rounds.
    pub(crate) async fn latest_request(
        &self,
    ) -> Result<Option<(Vec<rig::completion::Message>, rig::completion::Message)>, String> {
        let Some(checkpoint_id) = self.latest_checkpoint_id().await else {
            return Ok(None);
        };
        let memory = self.conversation_memory.lock().await;
        let Some(cm) = memory.as_ref() else {
            return Ok(None);
        };
        let Some((_, checkpoint)) = cm
            .get_checkpoint(checkpoint_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        Ok(
            crate::checkpoint::request_for_provider_from_checkpoint_with_roles(
                &checkpoint.messages,
                &self.provider_roles,
            ),
        )
    }

    /// Discard an unsuccessful attempt's in-memory StreamItems before an
    /// automatic retry. The latest before-completion checkpoint is the exact
    /// event boundary from which the retry starts; no payload alignment is
    /// involved.
    pub(crate) async fn restore_latest_checkpoint_snapshot(&self) -> Result<(), String> {
        let Some(checkpoint_id) = self.latest_checkpoint_id().await else {
            return Err("Cannot restore a retry without a recovery checkpoint".to_string());
        };
        let memory = self.conversation_memory.lock().await;
        let Some(cm) = memory.as_ref() else {
            return Err("Conversation memory is not initialised".to_string());
        };
        let Some((_, checkpoint)) = cm
            .get_checkpoint(checkpoint_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Err("Retry recovery checkpoint no longer exists".to_string());
        };
        drop(memory);
        self.conversation_snapshots
            .lock()
            .await
            .insert(self.conv_id.clone(), checkpoint.clone());
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&checkpoint.messages),
        );
        Ok(())
    }

    /// Retain one failed provider attempt as durable, UI-only transcript data.
    /// Call this after restoring the request checkpoint so the failed attempt's
    /// provider-facing messages do not leak into the next request.
    ///
    /// The record repeats only the attempt output the restored snapshot does
    /// not already render: an attempt can fail after an earlier round of the
    /// same turn became durable, and repeating that output here would display
    /// it twice in the transcript and duplicate its payload.
    pub(crate) async fn append_retry_attempt(
        &self,
        items: Vec<serde_json::Value>,
        attempt: usize,
        max_attempts: usize,
        model: &str,
        error: &str,
    ) -> Result<(), String> {
        let timestamp = Self::now_ms();
        {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots.get_mut(&self.conv_id).ok_or_else(|| {
                "Cannot append a retry to an empty conversation snapshot".to_string()
            })?;
            let items = DurableTurnOutput::from_messages(&snapshot.messages).retain_absent(items);
            let persisted_items = serde_json::to_string(&vec![serde_json::json!({
                "type": "retry",
                "items": items,
                "attempt": attempt,
                "maxAttempts": max_attempts,
                "model": model,
                "error": error,
            })])
            .map_err(|error| error.to_string())?;
            snapshot.messages.push(CheckpointMessage {
                id: uuid::Uuid::new_v4().to_string(),
                role: "assistant".to_string(),
                content: Vec::new(),
                items: Some(persisted_items),
                status: CheckpointMessageStatus::Completed,
                timestamp,
                first_token_at: None,
                completed_at: Some(timestamp),
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            });
        }
        self.persist_current_snapshot().await
    }
}

/// The assistant output one turn's durable checkpoint messages already render.
///
/// A failed attempt is restored to its last durable request boundary, so
/// everything it streamed before that boundary is already transcript content
/// ([`PromptCheckpointWriter::append_retry_attempt`] must not repeat it). The
/// comparison stays inside the turn the attempt belongs to: an earlier turn
/// with identical text or a repeated tool call must not hide output that is
/// not durable yet.
#[derive(Default)]
struct DurableTurnOutput {
    texts: Vec<String>,
    reasonings: Vec<String>,
    tool_calls: Vec<(String, serde_json::Value)>,
}

impl DurableTurnOutput {
    fn from_messages(messages: &[CheckpointMessage]) -> Self {
        let turn_start = messages
            .iter()
            .rposition(|message| {
                message.role == "user"
                    && message
                        .content
                        .iter()
                        .any(|content| matches!(content, SerializableContent::Text { .. }))
            })
            .map_or(0, |index| index + 1);
        let mut durable = Self::default();
        for message in messages[turn_start..]
            .iter()
            .filter(|message| message.role == "assistant")
        {
            for content in &message.content {
                match content {
                    // The durable part keeps every chunk verbatim while a
                    // stream item trims the leading whitespace of the chunk
                    // that opens it.
                    SerializableContent::Text { text } => {
                        durable.texts.push(text.trim_start().to_string())
                    }
                    SerializableContent::Reasoning { text, .. } => {
                        durable.reasonings.push(text.trim_start().to_string())
                    }
                    SerializableContent::ToolUse { name, input, .. } => {
                        durable.tool_calls.push((name.clone(), input.clone()))
                    }
                    _ => {}
                }
            }
        }
        durable
    }

    /// Reduce one failed attempt's stream items to the output the turn has not
    /// persisted yet.
    fn retain_absent(mut self, items: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        items
            .into_iter()
            .filter(|item| !self.take_covering(item))
            .collect()
    }

    /// Consume the durable entry that renders `item`, if the turn has one. One
    /// durable part covers one stream item, so the second of two identical
    /// calls still survives when the turn persisted only the first.
    fn take_covering(&mut self, item: &serde_json::Value) -> bool {
        match item.get("type").and_then(serde_json::Value::as_str) {
            Some("text") => take_durable_text(&mut self.texts, item),
            Some("thinking") => take_durable_text(&mut self.reasonings, item),
            Some("tool_call") => self.take_tool_call(item),
            _ => false,
        }
    }

    fn take_tool_call(&mut self, item: &serde_json::Value) -> bool {
        let (Some(name), Some(args)) = (
            item.get("name").and_then(serde_json::Value::as_str),
            item.get("args").and_then(serde_json::Value::as_str),
        ) else {
            return false;
        };
        // An item renders the payload the transport delivered: an object was
        // pretty-printed for display, an already-encoded string was kept as
        // it arrived. Both forms describe the provider payload the durable
        // call stored.
        let arguments = serde_json::from_str::<serde_json::Value>(args)
            .unwrap_or_else(|_| serde_json::Value::String(args.to_string()));
        let Some(index) = self.tool_calls.iter().position(|(durable_name, input)| {
            durable_name == name
                && (*input == arguments
                    || matches!(input, serde_json::Value::String(encoded) if encoded == args))
        }) else {
            return false;
        };
        self.tool_calls.remove(index);
        true
    }
}

fn take_durable_text(durable: &mut Vec<String>, item: &serde_json::Value) -> bool {
    let Some(content) = item.get("content").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(index) = durable.iter().position(|text| text == content) else {
        return false;
    };
    durable.remove(index);
    true
}

impl PromptCheckpointWriter {
    pub(crate) async fn stage_compaction(
        &self,
        prompt: &rig::completion::Message,
        history: &[rig::completion::Message],
    ) {
        self.state.lock().await.pending_compaction = Some((history.to_vec(), prompt.clone()));
    }

    pub(crate) async fn take_staged_compaction(
        &self,
    ) -> Option<(Vec<rig::completion::Message>, rig::completion::Message)> {
        self.state.lock().await.pending_compaction.take()
    }

    pub(crate) async fn persist(
        &self,
        _prompt: &rig::completion::Message,
        _history: &[rig::completion::Message],
    ) -> Result<(), String> {
        self.persist_current_snapshot().await
    }

    /// Persist the current canonical snapshot without reconstructing provider
    /// messages. Long-running checkpoint-owned tools use this after updating
    /// Flow state so recovery does not depend on the tool eventually returning.
    pub(crate) async fn persist_current_snapshot(&self) -> Result<(), String> {
        let snapshot = self
            .conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .cloned()
            .ok_or_else(|| "Cannot persist an empty conversation snapshot".to_string())?;
        let request_fingerprint = serde_json::to_string(&(
            checkpoint_agent_messages(&snapshot.messages),
            &snapshot.file_change_ids,
            &snapshot.flow,
        ))
        .map_err(|error| error.to_string())?;
        let checkpoint_fingerprint = serde_json::to_string(&(
            &snapshot.messages,
            &snapshot.file_change_ids,
            &snapshot.flow,
        ))
        .map_err(|error| error.to_string())?;

        {
            let mut state = self.state.lock().await;
            if state.retry_request_fingerprint.as_deref() != Some(request_fingerprint.as_str()) {
                state.retry_request_sequence += 1;
                state.retry_request_fingerprint = Some(request_fingerprint);
            }
        }

        let (checkpoint_id, parent_checkpoint_id) = {
            let state = self.state.lock().await;
            // Retries can re-enter with the same request state. It is already
            // durable, so do not add duplicate internal checkpoints.
            if state.last_fingerprint.as_deref() == Some(checkpoint_fingerprint.as_str()) {
                return Ok(());
            }
            (
                uuid::Uuid::new_v4().to_string(),
                state.parent_checkpoint_id.clone(),
            )
        };

        let step = snapshot
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count() as i64;
        let metadata_json = serde_json::to_string(&CheckpointMetadataFields {
            step,
            tools_used: Vec::new(),
            turn: checkpoint_turn_metadata(
                &snapshot.messages,
                self.turn_response_message_id
                    .as_deref()
                    .or(self.assistant_message_id.as_deref()),
                CheckpointPhase::BeforeCompletion,
                Self::now_ms(),
            ),
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
        let data = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot persist an empty conversation snapshot".to_string())?;
            snapshot.phase = Some(CheckpointPhase::BeforeCompletion);
            snapshot.clone()
        };

        let memory = self.conversation_memory.lock().await;
        // Conversation persistence is optional during application setup. Keep
        // the existing no-memory behaviour rather than blocking chat startup.
        let Some(cm) = memory.as_ref() else {
            return Ok(());
        };
        cm.create_checkpoint(
            self.conv_id.clone(),
            checkpoint_id.clone(),
            parent_checkpoint_id,
            metadata_json,
            &data,
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut state = self.state.lock().await;
        state.parent_checkpoint_id = Some(checkpoint_id);
        state.last_fingerprint = Some(checkpoint_fingerprint);
        Ok(())
    }

    /// Persist long-running tool progress and make that recovery point the
    /// selected branch tip immediately. This is intentionally separate from
    /// ordinary before-completion checkpoints, which are selected by the
    /// terminal chat path.
    pub(crate) async fn persist_current_snapshot_and_select(&self) -> Result<(), String> {
        self.persist_current_snapshot().await?;
        let Some(checkpoint_id) = self.latest_checkpoint_id().await else {
            return Ok(());
        };
        let memory = self.conversation_memory.lock().await;
        let Some(memory) = memory.as_ref() else {
            return Ok(());
        };
        if let Some(branch_id) = self.branch_id.as_ref() {
            memory
                .set_branch_head(branch_id.clone(), checkpoint_id.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        if self.select_active_tip {
            memory
                .set_active_branch_tip(self.conv_id.clone(), checkpoint_id)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    async fn snapshot_agent_messages(&self) -> Vec<SerializableMessage> {
        self.conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
            .unwrap_or_default()
    }

    /// Return the user-authored prompt to replay after an in-flight context
    /// compaction. Rig represents tool results with the user role, so the
    /// current provider prompt cannot be used for this purpose when a tool
    /// loop is being resumed.
    pub(crate) async fn latest_text_user_prompt(&self) -> Option<rig::completion::Message> {
        latest_text_user_prompt(&self.snapshot_agent_messages().await, &self.provider_roles)
    }

    async fn replace_snapshot_agent_messages(
        &self,
        messages: Vec<SerializableMessage>,
        phase: Option<CheckpointPhase>,
    ) -> CheckpointData {
        let initial_display_messages = self.state.lock().await.initial_display_messages.clone();
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let previous = snapshots.get(&self.conv_id).cloned();
            let mut display_messages: Vec<CheckpointMessage> = previous
                .as_ref()
                .map(|snapshot| {
                    snapshot
                        .messages
                        .iter()
                        .filter(|message| message.timestamp > 0)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for display in initial_display_messages {
                if !display_messages
                    .iter()
                    .any(|existing| existing.id == display.id)
                {
                    display_messages.push(display);
                }
            }
            let snapshot = CheckpointData {
                messages: unify_checkpoint_messages(
                    messages.clone(),
                    display_messages,
                    previous
                        .as_ref()
                        .map(|snapshot| snapshot.messages.as_slice())
                        .unwrap_or(&[]),
                ),
                file_change_ids: previous
                    .as_ref()
                    .map(|snapshot| snapshot.file_change_ids.clone())
                    .unwrap_or_default(),
                phase: phase.or_else(|| previous.as_ref().and_then(|snapshot| snapshot.phase)),
                flow: previous.and_then(|snapshot| snapshot.flow),
            };
            snapshots.insert(self.conv_id.clone(), snapshot.clone());
            snapshot
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        snapshot
    }

    /// Record the assistant `ToolUse` for a call the turn could not dispatch.
    ///
    /// Rig rejects the call before its tool-call stream item exists, so the
    /// reducer replays it here when the synthetic result arrives. A result
    /// without its call is unprojectable, so the pair is written together
    /// through [`Self::append_unavailable_tool_call`] and the ordinary result
    /// append that follows it.
    pub(crate) async fn append_unavailable_tool_call(&self, call: &UnavailableToolCall) {
        self.append_stream_message(SerializableMessage::Assistant {
            id: None,
            content: vec![SerializableContent::ToolUse {
                id: call.tool_use_id.clone(),
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                signature: call.signature.clone(),
                additional_params: call.additional_params.clone(),
            }],
            tag: None,
        })
        .await;
    }

    /// Reduce a streaming item into the active assistant/user message instead
    /// of turning each transport chunk into an application message.
    pub(crate) async fn append_stream_message(&self, message: SerializableMessage) {
        let _update = self.snapshot_update_lock.lock().await;
        let assistant_has_response = matches!(
            &message,
            SerializableMessage::Assistant { content, .. }
                if content.iter().any(is_observable_model_response)
        );
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot =
                snapshots
                    .entry(self.conv_id.clone())
                    .or_insert_with(|| CheckpointData {
                        messages: Vec::new(),
                        file_change_ids: Vec::new(),
                        phase: None,
                        flow: None,
                    });
            let is_assistant = matches!(&message, SerializableMessage::Assistant { .. });
            let previous_len = snapshot.messages.len();
            append_serializable_message(&mut snapshot.messages, message);
            if is_assistant && snapshot.messages.len() > previous_len {
                if let Some(assistant_message_id) = self.assistant_message_id.as_ref() {
                    if !snapshot
                        .messages
                        .iter()
                        .take(previous_len)
                        .any(|message| message.id == *assistant_message_id)
                    {
                        snapshot
                            .messages
                            .last_mut()
                            .expect("a newly appended assistant message")
                            .id = assistant_message_id.clone();
                    }
                }
            }
            if is_assistant {
                if let Some(assistant) = snapshot
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == "assistant")
                {
                    let now = Self::now_ms();
                    if assistant.timestamp == 0 {
                        assistant.timestamp = now;
                    }
                    if assistant_has_response && assistant.first_token_at.is_none() {
                        assistant.first_token_at = Some(now);
                    }
                }
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// Persist a policy-validated plugin lifecycle message in the canonical
    /// checkpoint stream. Display-only notices use the UI record contract;
    /// model-facing messages retain provider-compatible roles.
    pub(crate) async fn append_plugin_message(
        &self,
        text: String,
        tag: String,
        user_visible: bool,
        model_visible: bool,
    ) {
        if !user_visible && !model_visible {
            return;
        }
        let _update = self.snapshot_update_lock.lock().await;
        let timestamp = Self::now_ms();
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot =
                snapshots
                    .entry(self.conv_id.clone())
                    .or_insert_with(|| CheckpointData {
                        messages: Vec::new(),
                        file_change_ids: Vec::new(),
                        phase: None,
                        flow: None,
                    });
            if user_visible && !model_visible {
                let plugin_id = tag.split(':').nth(1).unwrap_or_default().to_string();
                snapshot.messages.push(crate::conversation_ui::ui_message(
                    uuid::Uuid::new_v4().to_string(),
                    crate::conversation_ui::ConversationUi::notice(plugin_id, text),
                    timestamp,
                ));
            } else {
                snapshot.messages.push(CheckpointMessage {
                    id: uuid::Uuid::new_v4().to_string(),
                    role: "user".to_string(),
                    content: vec![SerializableContent::Text { text }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp,
                    first_token_at: None,
                    completed_at: Some(timestamp),
                    tags: Vec::new(),
                    plugin_tags: vec![tag],
                    plugin_user_visible: user_visible,
                    plugin_model_visible: model_visible,
                    metadata: None,
                });
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    pub(crate) async fn set_conversation_ui(
        &self,
        branch_id: &str,
        id: String,
        ui: crate::conversation_ui::ConversationUi,
    ) -> Result<String, String> {
        if self.branch_id.as_deref() != Some(branch_id) {
            return Err("Conversation UI targets a different active branch".into());
        }
        let _update = self.snapshot_update_lock.lock().await;
        {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Conversation snapshot is not ready".to_string())?;
            if snapshot.phase.is_some_and(|phase| {
                matches!(
                    phase,
                    CheckpointPhase::FinalCompleted
                        | CheckpointPhase::FinalCancelled
                        | CheckpointPhase::FinalFailed
                        | CheckpointPhase::Interrupted
                )
            }) {
                return Err("Conversation turn is finishing; retry the UI update".into());
            }
            crate::conversation_ui::set_ui_message(&mut snapshot.messages, id, ui, Self::now_ms())?;
        }
        self.persist_current_snapshot_and_select().await?;
        self.latest_checkpoint_id()
            .await
            .ok_or_else(|| "Conversation storage is unavailable".into())
    }

    /// Persist the canonical application snapshot for every terminal phase.
    /// Stream completion, cancellation, failure, and interruption all use this
    /// path; provider-returned histories are never merged into the snapshot.
    pub(crate) async fn persist_terminal_snapshot(
        &self,
        phase: CheckpointPhase,
        failure_reason: Option<String>,
        file_change_ids: Vec<String>,
        tools_used: Vec<String>,
    ) -> Result<(String, CheckpointData, i64), String> {
        let _update = self.snapshot_update_lock.lock().await;
        let completed_at = Self::now_ms();
        let data = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot persist an empty conversation snapshot".to_string())?;
            snapshot.file_change_ids.extend(file_change_ids);
            if phase == CheckpointPhase::FinalCancelled {
                finalize_cancelled_checkpoint(snapshot, completed_at);
            } else {
                snapshot.phase = Some(phase);
            }
            let runtime_content = match phase {
                CheckpointPhase::FinalFailed => {
                    Some(crate::checkpoint::SerializableContent::RuntimeError {
                        reason: failure_reason
                            .unwrap_or_else(|| "The agent run failed.".to_string()),
                    })
                }
                CheckpointPhase::FinalCancelled => None,
                _ => None,
            };
            if let Some(content) = runtime_content {
                snapshot.messages.push(CheckpointMessage {
                    id: uuid::Uuid::new_v4().to_string(),
                    role: "assistant".to_string(),
                    content: vec![content],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: completed_at,
                    first_token_at: None,
                    completed_at: None,
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                });
            }
            if phase != CheckpointPhase::Interrupted {
                if let Some(assistant) = snapshot
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == "assistant")
                {
                    assistant.completed_at = Some(completed_at);
                }
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&data.messages),
        );
        let step = data
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count() as i64;
        let parent_checkpoint_id = self.state.lock().await.parent_checkpoint_id.clone();
        let metadata_json = serde_json::to_string(&CheckpointMetadataFields {
            step,
            tools_used,
            turn: checkpoint_turn_metadata(
                &data.messages,
                self.turn_response_message_id
                    .as_deref()
                    .or(self.assistant_message_id.as_deref()),
                phase,
                completed_at,
            ),
            ..Default::default()
        })
        .map_err(|error| error.to_string())?;
        let checkpoint_id = uuid::Uuid::new_v4().to_string();
        let memory = self.conversation_memory.lock().await;
        if let Some(cm) = memory.as_ref() {
            cm.create_checkpoint(
                self.conv_id.clone(),
                checkpoint_id.clone(),
                parent_checkpoint_id,
                metadata_json,
                &data,
            )
            .await
            .map_err(|error| error.to_string())?;
        }
        let mut state = self.state.lock().await;
        state.parent_checkpoint_id = Some(checkpoint_id.clone());
        Ok((checkpoint_id, data, step))
    }

    pub(crate) async fn persist_compacted(
        &self,
        replayed_prompt: &rig::completion::Message,
        full_history_and_summary: &[rig::completion::Message],
    ) -> Result<(), String> {
        let _update = self.snapshot_update_lock.lock().await;
        let summary = full_history_and_summary
            .iter()
            .rev()
            .map(to_serializable)
            .find(crate::checkpoint::is_context_compaction_boundary)
            .ok_or_else(|| "Compacted history did not contain a user boundary".to_string())?;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot compact an empty application snapshot".to_string())?;
            let replay_content = snapshot
                .messages
                .iter()
                .rev()
                .find(|message| {
                    message.role == "user"
                        && message.content.iter().any(|content| {
                            matches!(content, crate::checkpoint::SerializableContent::Text { .. })
                        })
                })
                .map(|message| message.content.clone())
                .ok_or_else(|| {
                    "Compaction snapshot did not contain a textual user prompt".to_string()
                })?;
            let boundary = crate::checkpoint::merge_context_compaction_with_prompt(
                summary,
                SerializableMessage::User {
                    content: replay_content,
                    tag: None,
                },
            )
            .ok_or_else(|| "Compaction boundary was not a user message".to_string())?;
            append_serializable_message(&mut snapshot.messages, boundary);
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        self.persist(replayed_prompt, full_history_and_summary)
            .await?;
        Ok(())
    }
}

/// Select the newest user message that contains actual text, excluding
/// protocol `ToolResult`s which Rig also exposes with the user role.
fn latest_text_user_prompt(
    messages: &[SerializableMessage],
    roles: &[ProviderRoleReference],
) -> Option<rig::completion::Message> {
    let message = messages
        .iter()
        .rev()
        .find(|message| crate::checkpoint::is_text_user_message(message))?
        .clone();
    let message =
        crate::checkpoint::replay_from_inline_compaction_boundary(&message).unwrap_or(message);
    crate::checkpoint::request_for_provider_from_serializable_with_roles(&[message], roles)
        .map(|(_, prompt)| prompt)
}

/// Rig messages do not carry application-owned checkpoint tags. Recognize the
/// durable summary marker as well so an in-flight request that resumes from a
/// compaction boundary does not compact that boundary again before new tool
/// context has accumulated.
fn latest_context_compaction_boundary(messages: &[SerializableMessage]) -> Option<usize> {
    messages
        .iter()
        .rposition(crate::checkpoint::is_context_compaction_boundary)
}

fn is_interrupt_tool_result(item: &crate::checkpoint::SerializableContent) -> bool {
    let crate::checkpoint::SerializableContent::ToolResult { content, .. } = item else {
        return false;
    };
    serde_json::from_str::<AskUserInterruptEnvelope>(&crate::checkpoint::tool_result_text(content))
        .map(|envelope| {
            envelope.marker && matches!(envelope.kind.as_str(), "ask_user" | "tool_approval")
        })
        .unwrap_or(false)
}

#[cfg(test)]
fn request_from_checkpoint(
    checkpoint: CheckpointData,
) -> Option<(Vec<rig::completion::Message>, rig::completion::Message)> {
    crate::checkpoint::request_for_provider_from_checkpoint(&checkpoint.messages)
}

impl ChatLifecycleHook {
    fn branch_id(&self) -> Option<&str> {
        self.checkpoint_writer
            .as_ref()
            .and_then(|writer| writer.branch_id.as_deref())
    }

    pub(crate) fn new(
        config: Arc<Mutex<Config>>,
        runtime_handle: SharedRuntimeHandle,
        events: RuntimeEventEmitter,
        conv_id: String,
        checkpoint_writer: Option<PromptCheckpointWriter>,
        force_compaction_after_tool_result: bool,
        context_compaction_threshold: usize,
        turn_control: Arc<ChatCancellation>,
        workspace: WorkspaceArc,
        process_sandbox: Option<SharedProcessSandbox>,
    ) -> Self {
        Self {
            execution_id: uuid::Uuid::new_v4().to_string(),
            config,
            runtime_handle,
            events,
            conv_id,
            parent_conv_id: None,
            role_id: None,
            checkpoint_writer,
            turn_control,
            workspace,
            process_sandbox,
            plugin_roots: None,
            context_compaction_threshold: Arc::new(AtomicUsize::new(context_compaction_threshold)),
            active_tools: None,
            tool_server_handle: None,
            force_compaction_after_tool_result: Arc::new(AtomicBool::new(
                force_compaction_after_tool_result,
            )),
            streamed_tool_call_ids: Arc::new(Mutex::new(HashMap::new())),
            unavailable_tool_call_recoveries: Arc::new(AtomicUsize::new(0)),
            unavailable_tool_calls: Arc::new(Mutex::new(HashMap::new())),
            approval_tool_call_ids_claimed: Arc::new(Mutex::new(HashSet::new())),
            batch_approval_decisions: Arc::new(Mutex::new(HashMap::new())),
            pending_pre_tool_context: Arc::new(Mutex::new(HashMap::new())),
            pending_model_context: Arc::new(Mutex::new(Vec::new())),
            mcp_app_model_context: None,
            after_model_hook_continued: Arc::new(AtomicBool::new(false)),
            session_started_hook_fired: Arc::new(AtomicBool::new(false)),
            prompt_submit_hook_fired: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn with_plugin_roots(
        mut self,
        plugin_roots: Option<crate::agent_plugins::AgentPluginRoots>,
    ) -> Self {
        self.plugin_roots = plugin_roots;
        self
    }

    pub(crate) fn with_conversation_context(
        mut self,
        parent_conv_id: Option<String>,
        role_id: Option<String>,
    ) -> Self {
        self.parent_conv_id = parent_conv_id;
        self.role_id = role_id;
        self
    }

    pub(crate) fn with_mcp_app_context_store(
        mut self,
        context_store: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    ) -> Self {
        self.mcp_app_model_context = Some(context_store);
        self
    }

    pub(crate) fn with_active_tools(mut self, active_tools: Vec<String>) -> Self {
        self.active_tools = Some(Arc::new(active_tools));
        self
    }

    pub(crate) fn with_tool_server_handle(
        mut self,
        tool_server_handle: rig::tool::server::ToolServerHandle,
    ) -> Self {
        self.tool_server_handle = Some(tool_server_handle);
        self
    }

    /// Remove the rejected-call record the stream reducer needs for a
    /// synthetic result. Returns `None` for every ordinary tool result.
    pub(crate) async fn take_unavailable_tool_call(
        &self,
        internal_call_id: &str,
    ) -> Option<UnavailableToolCall> {
        self.unavailable_tool_calls
            .lock()
            .await
            .remove(internal_call_id)
    }

    /// The model named a tool this turn can dispatch, so it repaired itself
    /// and regains its full rejected-call budget.
    fn note_dispatched_tool_call(&self) {
        self.unavailable_tool_call_recoveries
            .store(0, Ordering::SeqCst);
    }

    /// Decide how the run answers a model tool call it cannot dispatch.
    ///
    /// This is the body of [`AgentHook::on_invalid_tool_call`], kept off the
    /// hook event so the policy is testable without a Rig-owned context.
    #[allow(clippy::too_many_arguments)]
    async fn recover_unavailable_tool_call(
        &self,
        tool_name: &str,
        tool_call_id: Option<&str>,
        internal_call_id: Option<&str>,
        args: Option<&str>,
        available_tools: &[String],
        allowed_tools: &[String],
        chat_history: &[rig::completion::Message],
    ) -> Option<rig::agent::InvalidToolCallAction> {
        let recoveries = self.unavailable_tool_call_recoveries.load(Ordering::SeqCst);
        if !may_recover_unavailable_tool_call(allowed_tools, recoveries) {
            return Some(rig::agent::InvalidToolCallAction::fail());
        }
        self.unavailable_tool_call_recoveries
            .fetch_add(1, Ordering::SeqCst);

        let call = rejected_tool_call(chat_history, tool_name, tool_call_id, args);
        if let Some(internal_call_id) = internal_call_id {
            self.unavailable_tool_calls.lock().await.insert(
                internal_call_id.to_string(),
                UnavailableToolCall {
                    tool_use_id: call.id,
                    call_id: call.call_id,
                    name: tool_name.to_string(),
                    input: call.function.arguments,
                    signature: call.signature,
                    additional_params: call.additional_params,
                },
            );
        }
        Some(rig::agent::InvalidToolCallAction::skip(
            unavailable_tool_call_reason(tool_name, available_tools, allowed_tools),
        ))
    }

    fn should_handoff_text_delta(&self) -> bool {
        self.turn_control.has_queued_message_pending()
    }

    async fn wait_for_tool_approval<T>(
        &self,
        approval: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        if self.turn_control.is_cancelled() {
            return None;
        }

        let mut cancellation_rx = self.turn_control.subscribe();
        tokio::select! {
            biased;
            _ = cancellation_rx.wait_for(|cancelled| *cancelled) => None,
            decision = approval => Some(decision),
        }
    }

    pub(crate) fn set_context_compaction_threshold(&self, threshold: usize) {
        self.context_compaction_threshold
            .store(threshold, Ordering::SeqCst);
    }

    pub(crate) async fn record_streamed_tool_call(
        &self,
        internal_call_id: &str,
        provider_tool_call_id: &str,
    ) {
        self.streamed_tool_call_ids.lock().await.insert(
            internal_call_id.to_string(),
            provider_tool_call_id.to_string(),
        );
    }

    pub(crate) async fn run_automation_event(
        &self,
        event: AutomationHookEvent,
        run_id: &str,
        turn: usize,
    ) -> Vec<String> {
        self.run_terminal_automation_event(event, run_id, turn, None)
            .await
    }

    pub(crate) async fn run_terminal_automation_event(
        &self,
        event: AutomationHookEvent,
        run_id: &str,
        turn: usize,
        phase: Option<CheckpointPhase>,
    ) -> Vec<String> {
        self.run_automation_invocation(
            event,
            crate::automation_hooks::AutomationHookInvocation {
                conversation_id: &self.conv_id,
                execution_id: &self.execution_id,
                branch_id: self.branch_id(),
                parent_conv_id: self.parent_conv_id.as_deref(),
                role_id: self.role_id.as_deref(),
                run_id,
                turn,
                phase,
                tool_name: None,
                tool_use_id: None,
                tool_input: None,
                tool_response: None,
            },
        )
        .await
        .into_all()
    }

    async fn run_automation_invocation<'a>(
        &self,
        event: AutomationHookEvent,
        invocation: crate::automation_hooks::AutomationHookInvocation<'a>,
    ) -> AutomationHookContext {
        let messages = crate::automation_hooks::run_automation_hook_messages(
            self.config.clone(),
            self.workspace.clone(),
            self.process_sandbox.clone(),
            event,
            invocation,
            self.plugin_roots.as_ref(),
            Some(&self.runtime_handle),
        )
        .await;
        let mut context = AutomationHookContext::default();
        for message in messages {
            if let Some(tag) = message.tag.clone() {
                if let Some(writer) = self.checkpoint_writer.as_ref() {
                    writer
                        .append_plugin_message(
                            message.text.clone(),
                            tag,
                            message.user_visible,
                            message.model_visible,
                        )
                        .await;
                }
                // A tagged message is already durable with the audience the
                // plugin declared. Re-delivering it as request context keeps
                // the persisted tool result exactly what the tool returned.
                if message.model_visible {
                    context.deferred.push(message.text);
                }
            } else if message.model_visible {
                context.inline.push(message.text);
            }
        }
        context
    }

    /// Deliver durable plugin messages as request-patch context and return the
    /// inline context that belongs to the current hook site.
    async fn split_automation_context(&self, context: AutomationHookContext) -> Vec<String> {
        if !context.deferred.is_empty() {
            self.pending_model_context
                .lock()
                .await
                .extend(context.deferred);
        }
        context.inline
    }
}

impl AgentHook for ChatLifecycleHook {
    async fn on_tool_call_delta(
        &self,
        _ctx: &rig::agent::HookContext,
        event: ToolCallDelta<'_>,
    ) -> ObservationAction {
        self.streamed_tool_call_ids.lock().await.insert(
            event.internal_call_id.to_string(),
            event.tool_call_id.to_string(),
        );
        ObservationAction::continue_run()
    }

    async fn on_text_delta(
        &self,
        _ctx: &rig::agent::HookContext,
        _event: TextDelta<'_>,
    ) -> ObservationAction {
        if self.should_handoff_text_delta() {
            ObservationAction::stop(QUEUED_MESSAGE_HANDOFF_REASON)
        } else {
            ObservationAction::continue_run()
        }
    }

    async fn on_model_turn_finished(
        &self,
        ctx: &rig::agent::HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        // Publish the provider's per-request usage before tool execution or a
        // follow-up model round. The desktop composer uses this event for its
        // live context indicator; the full trace remains Inspector-only.
        if event.usage.has_values() {
            self.events
                .emit(
                    "chat-model-usage",
                    serde_json::json!({
                        "conv_id": self.conv_id,
                        "turn": event.turn,
                        "usage": crate::checkpoint::TaskTokenUsage::from(event.usage),
                    }),
                )
                .ok();
        }
        let config = self.config.lock().await.clone();
        let calls = event
            .content
            .iter()
            .filter_map(|item| {
                let rig::message::AssistantContent::ToolCall(call) = item else {
                    return None;
                };
                Some(crate::tool_approval::ApprovalCall {
                    id: call.id.clone(),
                    tool_name: call.function.name.clone(),
                    args: serde_json::to_string(&call.function.arguments)
                        .unwrap_or_else(|_| "{}".to_string()),
                })
            })
            .collect::<Vec<_>>();
        if config.approval_mode == ApprovalMode::Auto && calls.len() >= 2 {
            let Some(decisions) = self
                .wait_for_tool_approval(crate::tool_approval::classify_batch_with_flash(
                    &config, &calls,
                ))
                .await
            else {
                return ModelTurnAction::stop(
                    "Tool calls did not run because the chat was cancelled during approval",
                );
            };
            self.batch_approval_decisions.lock().await.extend(decisions);
        }

        let run_id = ctx.run_id().to_string();
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::AfterModel,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: event.turn,
                    phase: None,
                    tool_name: None,
                    tool_use_id: None,
                    tool_input: None,
                    tool_response: None,
                },
            )
            .await;
        if context.is_empty() {
            return ModelTurnAction::continue_run();
        }
        let messages = context.into_all();
        if calls.is_empty() {
            if !self.after_model_hook_continued.swap(true, Ordering::SeqCst) {
                return ModelTurnAction::retry_with_feedback(messages.join("\n\n"));
            }
        } else {
            self.pending_model_context.lock().await.extend(messages);
        }
        ModelTurnAction::continue_run()
    }

    /// Answer a tool call this turn cannot dispatch with an ordinary tool
    /// result instead of failing the run.
    ///
    /// Rig abandons the rejected turn, commits the synthetic result to its own
    /// history, and continues with the next model call, so the model sees what
    /// it got wrong and can repair the call.
    async fn on_invalid_tool_call(
        &self,
        _ctx: &rig::agent::HookContext,
        event: &rig::agent::InvalidToolCallContext,
    ) -> Option<rig::agent::InvalidToolCallAction> {
        self.recover_unavailable_tool_call(
            &event.tool_name,
            event.tool_call_id.as_deref(),
            event.internal_call_id.as_deref(),
            event.args.as_deref(),
            &event.available_tools,
            &event.allowed_tools,
            &event.chat_history,
        )
        .await
    }

    async fn on_tool_call(
        &self,
        ctx: &rig::agent::HookContext,
        event: ToolCall<'_>,
    ) -> ToolCallAction {
        self.note_dispatched_tool_call();
        let run_id = ctx.run_id().to_string();
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::BeforeTool,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: ctx.turn(),
                    phase: None,
                    tool_name: Some(event.tool_name),
                    tool_use_id: event.tool_call_id.or(Some(event.internal_call_id)),
                    tool_input: serde_json::from_str(event.args).ok(),
                    tool_response: None,
                },
            )
            .await;
        let messages = self.split_automation_context(context).await;
        if !messages.is_empty() {
            self.pending_pre_tool_context
                .lock()
                .await
                .insert(event.internal_call_id.to_string(), messages);
        }
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::PermissionRequest,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: ctx.turn(),
                    phase: None,
                    tool_name: Some(event.tool_name),
                    tool_use_id: event.tool_call_id.or(Some(event.internal_call_id)),
                    tool_input: serde_json::from_str(event.args).ok(),
                    tool_response: None,
                },
            )
            .await;
        let permission_context = self.split_automation_context(context).await;
        if !permission_context.is_empty() {
            self.pending_pre_tool_context
                .lock()
                .await
                .entry(event.internal_call_id.to_string())
                .or_default()
                .extend(permission_context);
        }
        let streamed_tool_call_id = self
            .streamed_tool_call_ids
            .lock()
            .await
            .get(event.internal_call_id)
            .cloned();
        let cached_id = event.tool_call_id.or(streamed_tool_call_id.as_deref());
        let cached_decision = if let Some(id) = cached_id {
            self.batch_approval_decisions.lock().await.remove(id)
        } else {
            None
        };
        let decision = if let Some(decision) = cached_decision {
            Some(decision)
        } else {
            let config = self.config.lock().await.clone();
            self.wait_for_tool_approval(crate::tool_approval::classify(
                &config,
                event.tool_name,
                event.args,
            ))
            .await
        };
        match decision {
            None => ToolCallAction::skip(
                "Tool call did not run because the chat was cancelled during approval",
            ),
            Some(crate::tool_approval::ApprovalDecision::Allow) => ToolCallAction::run(),
            Some(crate::tool_approval::ApprovalDecision::Deny(reason)) => ToolCallAction::skip(
                format!("Tool call denied because the tool approval task is disabled: {reason}"),
            ),
            Some(crate::tool_approval::ApprovalDecision::Require(reason)) => {
                let claimed = self.approval_tool_call_ids_claimed.lock().await.clone();
                let snapshot_tool_call_id = if streamed_tool_call_id.is_none() {
                    if let Some(writer) = self.checkpoint_writer.as_ref() {
                        let expected_args =
                            serde_json::from_str::<serde_json::Value>(event.args).ok();
                        writer
                            .live_history()
                            .await
                            .iter()
                            .rev()
                            .find_map(|message| {
                                let rig::completion::Message::Assistant { content, .. } = message
                                else {
                                    return None;
                                };
                                content.iter().find_map(|item| {
                                    let rig::message::AssistantContent::ToolCall(call) = item
                                    else {
                                        return None;
                                    };
                                    (call.function.name == event.tool_name
                                        && expected_args.as_ref() == Some(&call.function.arguments))
                                    .then_some(call.id.clone())
                                    .filter(|id| !claimed.contains(id))
                                })
                            })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let durable_tool_call_id = streamed_tool_call_id
                    .as_deref()
                    .or(snapshot_tool_call_id.as_deref())
                    .or(event.tool_call_id);
                if let Some(id) = durable_tool_call_id {
                    self.approval_tool_call_ids_claimed
                        .lock()
                        .await
                        .insert(id.to_string());
                }
                crate::tool_approval::approval_interrupt(
                    &self.runtime_handle,
                    event.tool_name,
                    durable_tool_call_id,
                    event.args,
                    &reason,
                )
                .map(ToolCallAction::skip)
                .unwrap_or_else(|| {
                    ToolCallAction::skip(format!(
                        "Tool call requires approval but no interactive chat is available: {reason}"
                    ))
                })
            }
        }
    }

    async fn on_tool_result(
        &self,
        ctx: &rig::agent::HookContext,
        event: ToolResultEvent<'_>,
    ) -> ToolResultAction {
        let mut messages = self
            .pending_pre_tool_context
            .lock()
            .await
            .remove(event.internal_call_id)
            .unwrap_or_default();
        let run_id = ctx.run_id().to_string();
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::AfterTool,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: ctx.turn(),
                    phase: None,
                    tool_name: Some(event.tool_name),
                    tool_use_id: event.tool_call_id.or(Some(event.internal_call_id)),
                    tool_input: serde_json::from_str(event.args).ok(),
                    tool_response: Some(event.presentation.render()),
                },
            )
            .await;
        messages.extend(self.split_automation_context(context).await);
        if messages.is_empty() {
            return ToolResultAction::keep();
        }
        let mut content = event.presentation.as_content().clone();
        content.push(rig::message::ToolResultContent::text(messages.join("\n\n")));
        ToolResultAction::rewrite_output(ToolOutput::content(content))
    }

    async fn on_completion_call(
        &self,
        ctx: &rig::agent::HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // Rig emits this event for every model request, including the
        // follow-up request after a tool result. Notify the webview here so
        // its thinking status accurately spans every request round.
        self.events
            .emit(
                "chat-response-started",
                serde_json::json!({ "conv_id": self.conv_id }),
            )
            .ok();
        let prompt = event.prompt;
        let history = event.history;
        let run_id = ctx.run_id().to_string();
        let mut lifecycle_context = Vec::new();
        if !self.session_started_hook_fired.swap(true, Ordering::SeqCst) {
            lifecycle_context.extend(
                self.run_automation_event(AutomationHookEvent::SessionStart, &run_id, event.turn)
                    .await,
            );
        }
        if !self.prompt_submit_hook_fired.swap(true, Ordering::SeqCst) {
            lifecycle_context.extend(
                self.run_automation_event(
                    AutomationHookEvent::UserPromptSubmit,
                    &run_id,
                    event.turn,
                )
                .await,
            );
        }
        let terminal_poll_history =
            crate::terminal::cache_stable_terminal_poll_history(history, prompt);
        let provider_history = terminal_poll_history.as_deref().unwrap_or(history);
        let config = self.config.lock().await.clone();
        let mut messages = provider_history.to_vec();
        if !messages.last().is_some_and(|message| {
            crate::checkpoint::to_serializable(message)
                .has_same_payload(&crate::checkpoint::to_serializable(prompt))
        }) {
            messages.push(prompt.clone());
        }
        let runtime_messages = messages
            .iter()
            .map(crate::checkpoint::to_serializable)
            .collect::<Vec<_>>();
        let latest_compaction_boundary = latest_context_compaction_boundary(&runtime_messages);
        let has_tool_result_after_boundary = latest_compaction_boundary.is_some_and(|index| {
            runtime_messages.iter().skip(index + 1).any(|message| {
                matches!(
                    message,
                    crate::checkpoint::SerializableMessage::User { content, .. }
                        if content.iter().any(|item| matches!(
                            item,
                            crate::checkpoint::SerializableContent::ToolResult { .. }
                        ))
                )
            })
        });
        let force_after_tool_result = self
            .force_compaction_after_tool_result
            .load(Ordering::SeqCst)
            && runtime_messages.iter().any(|message| match message {
                crate::checkpoint::SerializableMessage::System { .. } => false,
                crate::checkpoint::SerializableMessage::User { content, .. } => {
                    content.iter().any(|item| {
                        matches!(
                            item,
                            crate::checkpoint::SerializableContent::ToolResult { .. }
                        )
                    })
                }
                crate::checkpoint::SerializableMessage::Assistant { .. } => false,
            });
        let should_compact = if terminal_poll_history.is_some() {
            false
        } else if force_after_tool_result {
            self.force_compaction_after_tool_result
                .store(false, Ordering::SeqCst);
            true
        } else if config.context_compaction_enabled
            && (latest_compaction_boundary.is_none() || has_tool_result_after_boundary)
            && runtime_messages.len() >= 3
            && crate::context_compaction::estimate_tokens(&runtime_messages, "")
                >= self.context_compaction_threshold.load(Ordering::SeqCst)
        {
            true
        } else {
            false
        };
        // The stream reducer owns every tool result before Rig starts this
        // completion. Persist the canonical snapshot as-is; `prompt` is only
        // a provider projection and must not be materialized a second time.
        if should_compact {
            let _ = self
                .run_automation_event(AutomationHookEvent::PreCompact, &run_id, event.turn)
                .await;
            if let Some(writer) = &self.checkpoint_writer {
                if let Err(error) = writer.persist(prompt, history).await {
                    return CompletionCallAction::stop(format!(
                        "openagent:checkpoint-persistence-failed: {error}"
                    ));
                }
                writer.stage_compaction(prompt, history).await;
            }
            let _ = self
                .run_automation_event(AutomationHookEvent::PostCompact, &run_id, event.turn)
                .await;
            return CompletionCallAction::stop(CONTEXT_COMPACTION_INTERRUPT_REASON);
        }
        if let Some(writer) = &self.checkpoint_writer {
            if let Err(error) = writer.persist(prompt, history).await {
                return CompletionCallAction::stop(format!(
                    "openagent:checkpoint-persistence-failed: {error}"
                ));
            }
        }
        let mut request_patch = RequestPatch::new();
        let mut has_request_patch = false;
        if let Some(message) = self.turn_control.take_user_message().await {
            let queued = crate::checkpoint::SerializableMessage::User {
                content: vec![crate::checkpoint::SerializableContent::Text {
                    text: message.clone(),
                }],
                tag: Some(crate::checkpoint::AgentMessageTag::QueuedUserMessage),
            };
            if let Some(writer) = &self.checkpoint_writer {
                writer.append_stream_message(queued.clone()).await;
            }
            request_patch = RequestPatch::new().context(rig::completion::Document {
                id: format!("queued-user-message-{}", event.turn),
                text: message,
                additional_props: HashMap::new(),
            });
            has_request_patch = true;
        }
        let mut automation_context = std::mem::take(&mut *self.pending_model_context.lock().await);
        let mut consumed_mcp_app_context = false;
        if let Some(store) = &self.mcp_app_model_context {
            if let Some(value) = store.lock().await.remove(&self.conv_id) {
                consumed_mcp_app_context = true;
                automation_context.push(format!(
                    "MCP App model context update:\n{}",
                    serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
                ));
            }
        }
        if let Some(writer) = &self.checkpoint_writer {
            let memory = writer.conversation_memory.lock().await.clone();
            if let Some(memory) = memory {
                if let Some(value) = memory
                    .take_mcp_app_model_context(self.conv_id.clone())
                    .await
                    .unwrap_or(None)
                {
                    if !consumed_mcp_app_context {
                        automation_context.push(format!(
                            "MCP App model context update:\n{}",
                            serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
                        ));
                    }
                }
            }
        }
        automation_context.extend(lifecycle_context);
        automation_context.extend(
            self.run_automation_invocation(
                AutomationHookEvent::BeforeModel,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: event.turn,
                    phase: None,
                    tool_name: None,
                    tool_use_id: None,
                    tool_input: None,
                    tool_response: None,
                },
            )
            .await
            .into_all(),
        );
        for (index, text) in automation_context.into_iter().enumerate() {
            request_patch = request_patch.context(rig::completion::Document {
                id: format!("automation-hook-{}-{index}", event.turn),
                text,
                additional_props: HashMap::new(),
            });
            has_request_patch = true;
        }
        if let Some(history) = terminal_poll_history {
            request_patch = request_patch.history(history);
            request_patch = request_patch.tool_choice(TERMINAL_POLL_TOOL_CHOICE);
            has_request_patch = true;
        }
        // A poll continuation round advertises the ordinary active surface: the
        // continuation requirement lives in the polling tool's instruction, not
        // in narrowing what the model may call.
        let active_tools = if let Some(tool_server) = &self.tool_server_handle {
            let mut names = self
                .active_tools
                .as_deref()
                .map(|tools| tools.to_vec())
                .unwrap_or_default();
            let allow_view_image = names.iter().any(|name| name == "view_image");
            if let Ok(definitions) = tool_server.get_tool_defs(None).await {
                crate::agent_plugins::extend_advertised_tool_names(
                    &config,
                    &mut names,
                    definitions.into_iter().map(|definition| definition.name),
                    |name| !(name == "view_image" && !allow_view_image),
                );
            }
            Some(names)
        } else {
            self.active_tools.as_deref().map(|tools| tools.to_vec())
        };
        if let Some(active_tools) = active_tools {
            request_patch = request_patch.active_tools(active_tools);
            has_request_patch = true;
        }
        if has_request_patch {
            return CompletionCallAction::patch(request_patch);
        }
        CompletionCallAction::continue_run()
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::CompletionCall
                | StepEventKind::ModelTurnFinished
                | StepEventKind::ToolCall
                | StepEventKind::ToolResult
                | StepEventKind::ToolCallDelta
                | StepEventKind::TextDelta
        )
    }
}

fn is_observable_model_response(content: &SerializableContent) -> bool {
    match content {
        SerializableContent::Text { text } => !text.is_empty(),
        SerializableContent::Reasoning {
            text,
            provider_content,
            ..
        } => !text.is_empty() || !provider_content.is_empty(),
        SerializableContent::ToolUse { .. } => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_interrupt_tool_result, is_observable_model_response, latest_context_compaction_boundary,
        latest_text_user_prompt, may_recover_unavailable_tool_call, rejected_tool_call,
        request_from_checkpoint, unavailable_tool_call_reason, ChatLifecycleHook,
        PromptCheckpointWriter, UnavailableToolCall, MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS,
        TERMINAL_POLL_TOOL_CHOICE,
    };
    use crate::checkpoint::{
        checkpoint_agent_messages, checkpoint_message_display_text, messages_from_serializable,
        AgentMessageTag, AttachmentKind, BranchMeta, ChatMessageRecord, CheckpointData,
        CheckpointMessage, CheckpointMessageStatus, CheckpointPhase, ConversationMeta,
        SerializableContent, SerializableMessage,
    };
    use crate::conversation_memory::ConversationMemory;
    use crate::state::ChatCancellation;
    use serde_json::json;
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::Mutex;

    #[test]
    fn unavailable_tool_call_reason_names_the_tool_and_the_allowed_set() {
        let allowed = vec!["apply_patch".to_string(), "exec_command".to_string()];

        let unknown = unavailable_tool_call_reason("web_search", &allowed, &allowed);
        assert!(unknown.starts_with("The tool `web_search` does not exist"));
        assert!(unknown.contains("`apply_patch`, `exec_command`"));

        let registered = vec![
            "apply_patch".to_string(),
            "exec_command".to_string(),
            "write_stdin".to_string(),
        ];
        let restricted = unavailable_tool_call_reason("exec_command", &registered, &allowed);
        assert!(restricted.starts_with("The tool `exec_command` is not allowed in this turn"));
        assert!(restricted.contains("`apply_patch`, `exec_command`"));

        let none = unavailable_tool_call_reason("web_search", &[], &[]);
        assert!(none.contains("No tools are available in this turn"));
    }

    #[test]
    fn unavailable_tool_call_recovery_is_bounded_and_fails_fast() {
        let allowed = vec!["exec_command".to_string()];
        assert!(may_recover_unavailable_tool_call(&allowed, 0));
        assert!(may_recover_unavailable_tool_call(
            &allowed,
            MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS - 1
        ));
        assert!(!may_recover_unavailable_tool_call(
            &allowed,
            MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS
        ));
        assert!(!may_recover_unavailable_tool_call(&[], 0));
    }

    #[test]
    fn rejected_tool_call_prefers_the_provider_call_from_history() {
        let history = vec![
            rig::completion::Message::user("inspect the workspace"),
            assistant_tool_calls(&[
                ("call-1", "exec_command", json!({"cmd": "ls"})),
                ("call-hallucinated", "web_search", json!({"query": "rig"})),
            ]),
        ];

        let recovered = rejected_tool_call(
            &history,
            "web_search",
            Some("call-hallucinated"),
            Some(r#"{"query":"reported"}"#),
        );
        assert_eq!(recovered.id, "call-hallucinated");
        assert_eq!(recovered.function.name, "web_search");
        assert_eq!(recovered.function.arguments, json!({"query": "rig"}));

        // A provider that streamed no correlation id still recovers the
        // recorded call rather than the reported arguments.
        let uncorrelated = rejected_tool_call(&history, "web_search", None, Some(r#"{"q":1}"#));
        assert_eq!(uncorrelated.id, "call-hallucinated");
        assert_eq!(uncorrelated.function.arguments, json!({"query": "rig"}));

        // Name-delta providers may leave only argument fragments. Rig records
        // no call for them, so the reported payload is the only identity.
        let unrecorded = rejected_tool_call(&history, "gone", None, Some(r#"{"q":1}"#));
        assert_eq!(unrecorded.function.name, "gone");
        assert_eq!(unrecorded.function.arguments, json!({"q": 1}));

        let absent = rejected_tool_call(&history, "gone", Some("call-2"), Some("{"));
        assert_eq!(absent.id, "call-2");
        assert_eq!(absent.function.arguments, serde_json::Value::Null);
    }

    #[tokio::test]
    async fn unavailable_tool_call_answers_with_skip_and_stashes_the_call() {
        let hook = test_hook();
        let allowed = vec!["exec_command".to_string()];
        let history = vec![assistant_tool_calls(&[(
            "call-1",
            "web_search",
            json!({"query": "rig"}),
        )])];

        let action = hook
            .recover_unavailable_tool_call(
                "web_search",
                Some("call-1"),
                Some("internal-1"),
                Some("{}"),
                &allowed,
                &allowed,
                &history,
            )
            .await;

        let Some(rig::agent::InvalidToolCallAction::Skip { reason }) = action else {
            panic!("an unavailable tool call must be answered, not failed: {action:?}");
        };
        assert!(reason.contains("`web_search` does not exist"));

        let stored = hook
            .take_unavailable_tool_call("internal-1")
            .await
            .expect("the synthetic result needs its assistant call");
        assert_eq!(stored.tool_use_id, "call-1");
        assert_eq!(stored.name, "web_search");
        // A dispatched call consumes it, so the reducer cannot pair it twice.
        assert!(hook
            .take_unavailable_tool_call("internal-1")
            .await
            .is_none());
    }

    #[tokio::test]
    async fn unavailable_tool_call_recovery_stops_without_repair() {
        let hook = test_hook();
        let allowed = vec!["exec_command".to_string()];
        let history = vec![assistant_tool_calls(&[(
            "call-1",
            "web_search",
            json!({"query": "rig"}),
        )])];
        // `id` also keys the stashed call, so a distinct one per attempt keeps
        // the assertion about the failed attempt unambiguous.
        let recover = |id: &'static str| {
            hook.recover_unavailable_tool_call(
                "web_search",
                Some("call-1"),
                Some(id),
                Some("{}"),
                &allowed,
                &allowed,
                &history,
            )
        };

        for id in ["internal-1", "internal-2", "internal-3"] {
            let action = recover(id).await;
            assert!(
                matches!(action, Some(rig::agent::InvalidToolCallAction::Skip { .. })),
                "{id} should still be answered: {action:?}"
            );
        }
        let exhausted = recover("internal-exhausted").await;
        assert_eq!(exhausted, Some(rig::agent::InvalidToolCallAction::fail()));
        assert!(
            hook.take_unavailable_tool_call("internal-exhausted")
                .await
                .is_none(),
            "a failed recovery must not leave a synthetic result to pair"
        );

        // Repairing the call restores the budget for the rest of the run.
        hook.note_dispatched_tool_call();
        let repaired = recover("internal-repaired").await;
        assert!(matches!(
            repaired,
            Some(rig::agent::InvalidToolCallAction::Skip { .. })
        ));
    }

    #[tokio::test]
    async fn unavailable_tool_call_result_stays_paired_in_the_checkpoint() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            Vec::new(),
        );
        writer
            .begin_request(
                &[],
                &rig::completion::Message::user("inspect the workspace"),
            )
            .await;
        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::Text {
                    text: "checking".into(),
                }],
                tag: None,
            })
            .await;
        writer
            .append_unavailable_tool_call(&UnavailableToolCall {
                tool_use_id: "call-1".into(),
                call_id: None,
                name: "web_search".into(),
                input: json!({"query": "rig"}),
                signature: None,
                additional_params: None,
            })
            .await;
        writer
            .append_stream_message(rejected_tool_result("call-1"))
            .await;

        let snapshot = snapshots
            .lock()
            .await
            .get("conversation")
            .cloned()
            .expect("live snapshot");
        let assistant = snapshot
            .messages
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .expect("the refused turn is recorded");
        assert!(assistant.content.iter().any(|content| matches!(
            content,
            SerializableContent::ToolUse { id, name, .. }
                if id == "call-1" && name == "web_search"
        )));

        let (history, prompt) =
            request_from_checkpoint(snapshot).expect("the paired result is projectable");
        assert!(matches!(
            history.last(),
            Some(rig::completion::Message::Assistant { .. })
        ));
        assert!(matches!(prompt, rig::completion::Message::User { .. }));

        // The same result without its call is not projectable, which is why
        // the reducer records the rejected call beside the synthetic result.
        let orphan_snapshots = Arc::new(Mutex::new(HashMap::new()));
        let orphan_writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            orphan_snapshots.clone(),
            "conversation".into(),
            None,
            Vec::new(),
        );
        orphan_writer
            .begin_request(
                &[],
                &rig::completion::Message::user("inspect the workspace"),
            )
            .await;
        orphan_writer
            .append_stream_message(rejected_tool_result("call-1"))
            .await;
        assert!(request_from_checkpoint(
            orphan_snapshots
                .lock()
                .await
                .get("conversation")
                .cloned()
                .expect("live snapshot")
        )
        .is_none());
    }

    fn test_hook() -> ChatLifecycleHook {
        ChatLifecycleHook::new(
            Arc::new(Mutex::new(crate::config::Config::default())),
            crate::state::SharedRuntimeHandle::default(),
            crate::RuntimeEventBus::default().emitter(),
            "conversation".into(),
            None,
            false,
            24_000,
            Arc::new(ChatCancellation::new()),
            Arc::new(Mutex::new(None)),
            None,
        )
    }

    #[test]
    fn hook_execution_identity_is_shared_by_clones_and_distinct_between_runs() {
        let first = test_hook();
        assert_eq!(first.execution_id, first.clone().execution_id);
        let next = test_hook();
        assert_eq!(first.conv_id, next.conv_id);
        assert_ne!(first.execution_id, next.execution_id);
    }

    fn assistant_tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> rig::completion::Message {
        let content = calls
            .iter()
            .map(|(id, name, arguments)| {
                rig::message::AssistantContent::ToolCall(rig::message::ToolCall::new(
                    (*id).to_string(),
                    rig::message::ToolFunction::new((*name).to_string(), arguments.clone()),
                ))
            })
            .collect::<Vec<_>>();
        rig::completion::Message::Assistant {
            id: None,
            content: rig::OneOrMany::many(content).expect("tool calls"),
        }
    }

    fn rejected_tool_result(tool_use_id: &str) -> SerializableMessage {
        SerializableMessage::User {
            content: vec![SerializableContent::ToolResult {
                tool_use_id: tool_use_id.into(),
                call_id: None,
                content: vec![rig::message::ToolResultContent::text(
                    "The tool `web_search` does not exist, so it was not executed.",
                )],
                meta: None,
            }],
            tag: None,
        }
    }

    #[test]
    fn terminal_poll_allows_provider_compatible_automatic_tool_choice() {
        assert_eq!(TERMINAL_POLL_TOOL_CHOICE, rig::message::ToolChoice::Auto);
    }

    #[test]
    fn first_response_accepts_text_reasoning_and_tool_use() {
        assert!(is_observable_model_response(&SerializableContent::Text {
            text: "answer".into(),
        }));
        assert!(is_observable_model_response(
            &SerializableContent::Reasoning {
                id: None,
                text: "thinking".into(),
                provider_content: Vec::new(),
            }
        ));
        assert!(is_observable_model_response(
            &SerializableContent::Reasoning {
                id: None,
                text: String::new(),
                provider_content: vec![rig::message::ReasoningContent::Encrypted("opaque".into(),)],
            }
        ));
        assert!(is_observable_model_response(
            &SerializableContent::ToolUse {
                id: "tool-1".into(),
                call_id: None,
                name: "terminal_exec".into(),
                input: json!({}),
                signature: None,
                additional_params: None,
            }
        ));
        assert!(!is_observable_model_response(&SerializableContent::Text {
            text: String::new(),
        }));
    }

    #[test]
    fn text_delta_handoff_follows_frontend_queue_state() {
        let turn_control = Arc::new(ChatCancellation::new());
        let hook = ChatLifecycleHook::new(
            Arc::new(Mutex::new(crate::config::Config::default())),
            crate::state::SharedRuntimeHandle::default(),
            crate::RuntimeEventBus::default().emitter(),
            "conversation".into(),
            None,
            false,
            24_000,
            turn_control.clone(),
            Arc::new(Mutex::new(None)),
            None,
        );

        assert!(!hook.should_handoff_text_delta());
        turn_control.set_queued_message_pending(true);
        assert!(hook.should_handoff_text_delta());
        turn_control.set_queued_message_pending(false);
        assert!(!hook.should_handoff_text_delta());
    }

    #[test]
    fn lifecycle_hook_observes_batch_approval_boundaries() {
        let hook = ChatLifecycleHook::new(
            Arc::new(Mutex::new(crate::config::Config::default())),
            crate::state::SharedRuntimeHandle::default(),
            crate::RuntimeEventBus::default().emitter(),
            "conversation".into(),
            None,
            false,
            24_000,
            Arc::new(ChatCancellation::new()),
            Arc::new(Mutex::new(None)),
            None,
        );

        assert!(rig::agent::AgentHook::observes(
            &hook,
            rig::agent::StepEventKind::ModelTurnFinished
        ));
        assert!(rig::agent::AgentHook::observes(
            &hook,
            rig::agent::StepEventKind::ToolCallDelta
        ));
    }

    #[tokio::test]
    async fn tool_approval_wait_stops_when_the_turn_is_cancelled() {
        let turn_control = Arc::new(ChatCancellation::new());
        let hook = ChatLifecycleHook::new(
            Arc::new(Mutex::new(crate::config::Config::default())),
            crate::state::SharedRuntimeHandle::default(),
            crate::RuntimeEventBus::default().emitter(),
            "conversation".into(),
            None,
            false,
            24_000,
            turn_control.clone(),
            Arc::new(Mutex::new(None)),
            None,
        );

        let (approval_started_tx, approval_started_rx) = tokio::sync::oneshot::channel();
        let cancellation = turn_control.clone();
        tokio::spawn(async move {
            approval_started_rx.await.expect("approval started");
            cancellation.cancel();
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            hook.wait_for_tool_approval(async move {
                approval_started_tx.send(()).expect("signal approval start");
                std::future::pending::<()>().await;
            }),
        )
        .await;

        assert_eq!(result, Ok(None));
    }

    #[tokio::test]
    async fn retry_request_sequence_tracks_requests_without_persistence() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            "conversation".into(),
            None,
            Vec::new(),
        );
        writer
            .begin_request(&[], &rig::completion::Message::user("hello"))
            .await;

        writer
            .persist_current_snapshot()
            .await
            .expect("first request");
        assert_eq!(writer.retry_request_sequence().await, 1);
        writer
            .persist_current_snapshot()
            .await
            .expect("same request retry");
        assert_eq!(writer.retry_request_sequence().await, 1);

        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::Text {
                    text: "next request".into(),
                }],
                tag: None,
            })
            .await;
        writer
            .persist_current_snapshot()
            .await
            .expect("next request");
        assert_eq!(writer.retry_request_sequence().await, 2);
    }

    #[tokio::test]
    async fn selected_tool_progress_advances_branch_and_active_tips() {
        let data_dir = std::env::temp_dir().join(format!(
            "openagent-selected-tool-progress-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(data_dir.clone()).expect("test database");
        memory
            .create_conversation(ConversationMeta {
                id: "conversation".into(),
                title: "plugin workflow".into(),
                workspace: String::new(),
                created_at: 1,
                updated_at: 1,
                pinned: false,
                is_last_active: false,
                parent_conv_id: None,
                compacted_from_conv_id: None,
                flow_kind: None,
                flow_status: None,
                role_id: None,
            })
            .await
            .expect("conversation");
        memory
            .create_branch(BranchMeta {
                id: "branch".into(),
                conv_id: "conversation".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .expect("branch");
        let memory = Arc::new(Mutex::new(Some(memory)));
        let snapshots = Arc::new(Mutex::new(HashMap::from([(
            "conversation".to_string(),
            CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: None,
                flow: Some(
                    crate::plugin_flow::plugin_projection(
                        "demo-workflow",
                        serde_json::json!({
                            "plugin_id": "demo-workflow",
                            "flow_id": "plugin:demo-workflow:run",
                            "title": "run package workflow",
                            "package_status": "running",
                        }),
                    )
                    .unwrap(),
                ),
            },
        )])));
        let writer = PromptCheckpointWriter::new(
            memory.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            "conversation".into(),
            None,
            Vec::new(),
        )
        .with_branch_id(Some("branch".into()));

        writer
            .persist_current_snapshot_and_select()
            .await
            .expect("persist selected progress");
        let checkpoint_id = writer.latest_checkpoint_id().await.expect("checkpoint id");
        let guard = memory.lock().await;
        let stored_memory = guard.as_ref().expect("memory");
        assert_eq!(
            stored_memory
                .get_active_branch_tip("conversation".into())
                .await
                .expect("active tip")
                .as_deref(),
            Some(checkpoint_id.as_str())
        );
        assert_eq!(
            stored_memory
                .get_branches("conversation".into())
                .await
                .expect("branches")[0]
                .head_checkpoint_id
                .as_deref(),
            Some(checkpoint_id.as_str())
        );
        drop(guard);
        drop(writer);
        drop(memory);
        std::fs::remove_dir_all(data_dir).expect("remove test database");
    }

    #[tokio::test]
    async fn recovery_snapshots_preserve_the_command_user_message_id() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            vec![CheckpointMessage {
                id: "stable-user-id".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "hello".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 10,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
        );

        writer
            .begin_request(&[], &rig::completion::Message::user("hello"))
            .await;
        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::ToolUse {
                    id: "ask-1".into(),
                    call_id: None,
                    name: "ask_user".into(),
                    input: json!({}),
                    signature: None,
                    additional_params: None,
                }],
                tag: None,
            })
            .await;

        let snapshots = snapshots.lock().await;
        let snapshot = snapshots.get("conversation").expect("active snapshot");
        let user = snapshot
            .messages
            .iter()
            .find(|message| message.role == "user")
            .expect("user message");
        assert_eq!(user.id, "stable-user-id");
        assert_eq!(user.timestamp, 10);
        let assistant = snapshot
            .messages
            .iter()
            .find(|message| message.role == "assistant")
            .expect("assistant message");
        assert!(assistant.first_token_at.is_some());
    }

    #[tokio::test]
    async fn stream_snapshot_uses_the_preallocated_assistant_message_id() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            Vec::new(),
        )
        .with_assistant_message_id(Some("stable-assistant-id".into()));

        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "hello".into(),
                }],
                tag: None,
            })
            .await;
        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::Text {
                    text: "first".into(),
                }],
                tag: None,
            })
            .await;
        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::Text {
                    text: " second".into(),
                }],
                tag: None,
            })
            .await;

        let snapshots = snapshots.lock().await;
        let assistant = snapshots["conversation"]
            .messages
            .iter()
            .find(|message| message.role == "assistant")
            .expect("assistant message");
        assert_eq!(assistant.id, "stable-assistant-id");
        assert_eq!(
            assistant.content,
            vec![SerializableContent::Text {
                text: "first second".into(),
            }]
        );
    }

    fn retry_test_writer(
        snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
    ) -> PromptCheckpointWriter {
        PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            "conversation".into(),
            None,
            Vec::new(),
        )
    }

    fn retry_record(snapshot: &CheckpointData) -> serde_json::Value {
        let message = snapshot.messages.last().expect("retry record");
        assert_eq!(message.role, "assistant");
        assert!(message.content.is_empty());
        let record = serde_json::from_str::<serde_json::Value>(
            message.items.as_deref().expect("retry items"),
        )
        .expect("retry payload");
        record[0].clone()
    }

    async fn append_durable_turn(
        writer: &PromptCheckpointWriter,
        prompt: &str,
        content: Vec<SerializableContent>,
    ) {
        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: prompt.into(),
                }],
                tag: None,
            })
            .await;
        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content,
                tag: None,
            })
            .await;
    }

    #[tokio::test]
    async fn retry_record_repeats_only_attempt_output_the_turn_has_not_persisted() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = retry_test_writer(snapshots.clone());
        append_durable_turn(
            &writer,
            "今日的科技新闻",
            vec![
                SerializableContent::Text {
                    text: "我为您搜索今天的科技新闻。".into(),
                },
                SerializableContent::ToolUse {
                    id: "call-1".into(),
                    call_id: None,
                    name: "web_search_exa".into(),
                    input: json!({"query": "今日科技新闻"}),
                    signature: None,
                    additional_params: None,
                },
            ],
        )
        .await;

        writer
            .append_retry_attempt(
                vec![
                    json!({"type": "text", "content": "我为您搜索今天的科技新闻。"}),
                    json!({
                        "type": "tool_call",
                        "name": "web_search_exa",
                        "args": "{\n  \"query\": \"今日科技新闻\"\n}",
                        "result": "Title: RAMageddon",
                    }),
                    json!({"type": "text", "content": "搜索失败前的临时输出"}),
                ],
                1,
                4,
                "MiniMax-M3",
                "invalid status code 400",
            )
            .await
            .expect("retry record");

        let snapshots = snapshots.lock().await;
        let record = retry_record(&snapshots["conversation"]);
        assert_eq!(record["attempt"], 1);
        assert_eq!(record["maxAttempts"], 4);
        assert_eq!(record["model"], "MiniMax-M3");
        assert_eq!(record["error"], "invalid status code 400");
        assert_eq!(
            record["items"],
            json!([{"type": "text", "content": "搜索失败前的临时输出"}]),
            "output the restored snapshot already renders must not repeat in the retry record"
        );
        assert_eq!(
            checkpoint_agent_messages(&snapshots["conversation"].messages).len(),
            2,
            "the retry record stays UI-only"
        );
    }

    #[tokio::test]
    async fn retry_record_keeps_attempt_output_only_an_earlier_turn_renders() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = retry_test_writer(snapshots.clone());
        append_durable_turn(
            &writer,
            "first request",
            vec![SerializableContent::Text {
                text: "same words".into(),
            }],
        )
        .await;
        writer
            .append_stream_message(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "second request".into(),
                }],
                tag: None,
            })
            .await;

        writer
            .append_retry_attempt(
                vec![json!({"type": "text", "content": "same words"})],
                2,
                4,
                "MiniMax-M3",
                "boom",
            )
            .await
            .expect("retry record");

        let snapshots = snapshots.lock().await;
        assert_eq!(
            retry_record(&snapshots["conversation"])["items"],
            json!([{"type": "text", "content": "same words"}]),
            "an earlier turn's identical text must not hide this attempt's output"
        );
    }

    #[tokio::test]
    async fn retry_record_matches_calls_by_payload_and_keeps_the_repeats_the_turn_missed() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = retry_test_writer(snapshots.clone());
        append_durable_turn(
            &writer,
            "inspect the workspace",
            vec![
                SerializableContent::ToolUse {
                    id: "call-1".into(),
                    call_id: None,
                    name: "exec_command".into(),
                    input: json!({"cmd": "ls"}),
                    signature: None,
                    additional_params: None,
                },
                // A provider may deliver the arguments as an encoded string,
                // and the item then carries them verbatim.
                SerializableContent::ToolUse {
                    id: "call-2".into(),
                    call_id: None,
                    name: "exec_command".into(),
                    input: json!("{\"cmd\":\"pwd\"}"),
                    signature: None,
                    additional_params: None,
                },
            ],
        )
        .await;

        writer
            .append_retry_attempt(
                vec![
                    json!({"type": "tool_call", "name": "exec_command", "args": "{\n  \"cmd\": \"ls\"\n}"}),
                    json!({"type": "tool_call", "name": "exec_command", "args": "{\"cmd\":\"pwd\"}"}),
                    json!({"type": "tool_call", "name": "exec_command", "args": "{\n  \"cmd\": \"ls\"\n}"}),
                ],
                1,
                4,
                "MiniMax-M3",
                "boom",
            )
            .await
            .expect("retry record");

        let snapshots = snapshots.lock().await;
        assert_eq!(
            retry_record(&snapshots["conversation"])["items"],
            json!([{"type": "tool_call", "name": "exec_command", "args": "{\n  \"cmd\": \"ls\"\n}"}]),
            "a durable call covers one item, so the unpersisted repeat survives"
        );
    }

    #[tokio::test]
    async fn initial_user_prompt_preserves_attachments_and_display_metadata() {
        use rig::message::UserContent;

        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let attachment_items = serde_json::json!([
            {
                "type": "attachment",
                "attachment": {
                    "path": "C:\\workspace\\screenshot.png",
                    "name": "screenshot.png",
                    "kind": "image"
                }
            },
            {
                "type": "attachment",
                "attachment": {
                    "path": "C:\\workspace\\notes.pdf",
                    "name": "notes.pdf",
                    "kind": "document"
                }
            }
        ])
        .to_string();
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            vec![CheckpointMessage {
                id: "stable-user-id".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "inspect these".into(),
                }],
                items: Some(attachment_items.clone()),
                status: CheckpointMessageStatus::Completed,
                timestamp: 10,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
        );
        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![
                    SerializableContent::Text {
                        text: "inspect these".into(),
                    },
                    SerializableContent::Attachment {
                        blob_id: "sha256:image".into(),
                        name: "screenshot.png".into(),
                        mime_type: "image/png".into(),
                        kind: AttachmentKind::Image,
                        data: b"image".to_vec(),
                    },
                    SerializableContent::Attachment {
                        blob_id: "sha256:document".into(),
                        name: "notes.pdf".into(),
                        mime_type: "application/pdf".into(),
                        kind: AttachmentKind::Document,
                        data: b"document".to_vec(),
                    },
                ],
                tag: None,
            })
            .await;

        let snapshot = snapshots
            .lock()
            .await
            .get("conversation")
            .cloned()
            .expect("seeded snapshot");
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].id, "stable-user-id");
        assert_eq!(
            snapshot.messages[0].items.as_deref(),
            Some(attachment_items.as_str())
        );
        assert_eq!(
            checkpoint_agent_messages(&snapshot.messages).len(),
            1,
            "one Rig user message must retain all attachment content"
        );

        let (_, prompt) = request_from_checkpoint(snapshot.clone()).expect("provider request");
        let rig::completion::Message::User { content } = prompt else {
            panic!("expected user prompt");
        };
        assert_eq!(content.len(), 3);
        assert!(matches!(content.iter().nth(1), Some(UserContent::Image(_))));
        assert!(matches!(
            content.iter().nth(2),
            Some(UserContent::Document(_))
        ));

        let persisted = serde_json::to_value(snapshot).expect("checkpoint json");
        assert_eq!(persisted["messages"][0]["items"], attachment_items);
        assert_eq!(persisted["messages"][0]["content"][1]["type"], "attachment");
        assert_eq!(persisted["messages"][0]["content"][2]["name"], "notes.pdf");
        assert!(persisted["messages"][0]["content"][1].get("data").is_none());
    }

    #[tokio::test]
    async fn plugin_command_keeps_raw_input_visible_without_replaying_it_to_provider() {
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let display = CheckpointMessage::from_chat_record(&ChatMessageRecord {
            id: "plugin-input".into(),
            conv_id: "conversation".into(),
            checkpoint_id: None,
            role: "user".into(),
            content: "/demo-workflow ship the release".into(),
            items: None,
            aborted: false,
            timestamp: 10,
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: vec![AgentMessageTag::PluginCommandInput],
            plugin_tags: Vec::new(),
        });
        assert!(display.plugin_user_visible);
        assert!(!display.plugin_model_visible);

        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            vec![display],
        );
        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "Execute the package workflow for: ship the release".into(),
                }],
                tag: None,
            })
            .await;
        writer
            .tag_latest_text_user_with_plugin("plugin:demo-workflow:control".into(), false, true)
            .await;

        let snapshot = snapshots
            .lock()
            .await
            .get("conversation")
            .cloned()
            .expect("seeded plugin snapshot");
        assert_eq!(snapshot.messages.len(), 2);
        assert_eq!(
            checkpoint_message_display_text(&snapshot.messages[0]),
            "/demo-workflow ship the release"
        );
        assert_eq!(
            checkpoint_message_display_text(&snapshot.messages[1]),
            "Execute the package workflow for: ship the release"
        );
        assert!(snapshot.messages[0]
            .tags
            .contains(&AgentMessageTag::PluginCommandInput));
        assert!(!snapshot.messages[0].plugin_model_visible);
        assert!(snapshot.messages[1]
            .plugin_tags
            .iter()
            .any(|tag| tag == "plugin:demo-workflow:control"));
        assert!(!snapshot.messages[1].plugin_user_visible);

        let provider = checkpoint_agent_messages(&snapshot.messages);
        assert_eq!(provider.len(), 1);
        assert_eq!(
            checkpoint_message_display_text(&CheckpointMessage::from_provider(
                provider.into_iter().next().expect("provider prompt"),
            )),
            "Execute the package workflow for: ship the release"
        );
    }

    #[tokio::test]
    async fn cancellation_persists_the_same_stream_snapshot_without_history_merge() {
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            "conversation".into(),
            None,
            vec![CheckpointMessage {
                id: "stable-user-id".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "hello".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 10,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
        );
        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "hello".into(),
                }],
                tag: None,
            })
            .await;
        writer
            .append_stream_message(SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::Text {
                    text: "partial".into(),
                }],
                tag: None,
            })
            .await;

        let (_, checkpoint, _) = writer
            .persist_terminal_snapshot(
                CheckpointPhase::FinalCancelled,
                None,
                vec!["change-1".into()],
                Vec::new(),
            )
            .await
            .expect("cancelled snapshot");

        assert_eq!(checkpoint.phase, Some(CheckpointPhase::FinalCancelled));
        assert_eq!(checkpoint.file_change_ids, vec!["change-1"]);
        assert_eq!(checkpoint.messages.len(), 3);
        assert_eq!(checkpoint.messages[0].id, "stable-user-id");
        assert_eq!(
            checkpoint.messages[1].status,
            CheckpointMessageStatus::Aborted
        );
        assert!(matches!(
            &checkpoint.messages[1].content[0],
            SerializableContent::Text { text } if text == "partial"
        ));
        assert!(matches!(
            &checkpoint.messages[2].content[0],
            SerializableContent::RuntimeInterrupted { reason }
                if reason == "The agent run was interrupted."
        ));
        assert_eq!(
            checkpoint_agent_messages(&checkpoint.messages).len(),
            2,
            "the UI-only interruption must not enter provider history"
        );
    }

    #[tokio::test]
    async fn failure_persists_a_ui_only_runtime_error_reason() {
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            "conversation".into(),
            None,
            vec![CheckpointMessage {
                id: "stable-user-id".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "hello".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 10,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
        );
        let reason = "[1/2] primary\nupstream unavailable\n\n[2/2] fallback\ninvalid payload";
        writer
            .seed_initial_prompt(SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "hello".into(),
                }],
                tag: None,
            })
            .await;

        let (_, checkpoint, _) = writer
            .persist_terminal_snapshot(
                CheckpointPhase::FinalFailed,
                Some(reason.into()),
                Vec::new(),
                Vec::new(),
            )
            .await
            .expect("failed snapshot");

        assert_eq!(checkpoint.phase, Some(CheckpointPhase::FinalFailed));
        assert_eq!(checkpoint.messages.len(), 2);
        assert!(matches!(
            &checkpoint.messages[1].content[0],
            SerializableContent::RuntimeError {
                reason: persisted_reason
            } if persisted_reason == reason
        ));
        assert_eq!(
            checkpoint_agent_messages(&checkpoint.messages).len(),
            1,
            "the UI-only error must not enter provider history"
        );
    }

    #[tokio::test]
    async fn preflight_compaction_keeps_original_user_before_replay_boundary() {
        let data_dir = std::env::temp_dir().join(format!(
            "openagent-preflight-compaction-test-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(data_dir.clone()).expect("test database");
        let snapshots = Arc::new(Mutex::new(HashMap::new()));
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(Some(memory))),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            vec![CheckpointMessage {
                id: "stable-user-id".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "continue".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 10,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
        );
        let prompt = rig::completion::Message::user("continue");
        writer.begin_request(&[], &prompt).await;
        writer.persist(&prompt, &[]).await.expect("persist prompt");

        let summary = messages_from_serializable(&[SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "## Compacted Conversation Context\n\nsummary".into(),
            }],
            tag: Some(AgentMessageTag::ContextCompaction),
        }])
        .pop()
        .expect("summary message");
        writer
            .persist_compacted(&prompt, std::slice::from_ref(&summary))
            .await
            .expect("persist compacted request");
        let compacted_checkpoint_id = writer
            .latest_checkpoint_id()
            .await
            .expect("compacted checkpoint");
        writer
            .persist(&prompt, std::slice::from_ref(&summary))
            .await
            .expect("repeat compacted request");
        assert_eq!(
            writer.latest_checkpoint_id().await.as_deref(),
            Some(compacted_checkpoint_id.as_str()),
            "the provider hook must not persist the same compacted snapshot twice"
        );

        let snapshots = snapshots.lock().await;
        let messages = &snapshots
            .get("conversation")
            .expect("active snapshot")
            .messages;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].id, "stable-user-id");
        assert!(messages[0].tags.is_empty());
        assert_eq!(messages[1].role, "ui");
        assert_eq!(messages[2].role, "user");
        assert_eq!(messages[2].tags, vec![AgentMessageTag::ContextCompaction]);
        assert_ne!(messages[2].id, messages[0].id);
        assert!(matches!(
            messages[2].content.as_slice(),
            [SerializableContent::Text { text: summary }, SerializableContent::Text { text: prompt }]
                if summary.contains("Compacted Conversation Context") && prompt == "continue"
        ));
        drop(snapshots);
        drop(writer);
        std::fs::remove_dir_all(data_dir).expect("remove test database");
    }

    #[test]
    fn identifies_untagged_compaction_summary_after_rig_round_trip() {
        let messages = vec![
            SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "older request".into(),
                }],
                tag: None,
            },
            // Tags are intentionally absent after conversion through Rig.
            SerializableMessage::System {
                content: "## Compacted Conversation Context\n\nsummary".into(),
                tag: None,
            },
            SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "replayed request".into(),
                }],
                tag: None,
            },
        ];

        assert_eq!(latest_context_compaction_boundary(&messages), Some(1));
    }

    #[test]
    fn identifies_synthetic_interrupt_tool_results() {
        let item = SerializableContent::ToolResult {
            tool_use_id: "tool-1".into(),
            call_id: None,
            content: vec![rig::message::ToolResultContent::text(
                serde_json::json!({
                    "__openagent_interrupt": true,
                    "kind": "ask_user",
                    "request": {
                        "request_id": "request-1",
                        "conv_id": null,
                        "kind": "ask_user",
                        "title": null,
                        "description": null,
                        "fields": [],
                        "submit_label": null,
                        "cancel_label": null
                    }
                })
                .to_string(),
            )],
            meta: None,
        };

        assert!(is_interrupt_tool_result(&item));
    }

    #[test]
    fn compaction_replay_prompt_skips_trailing_tool_result() {
        let messages = vec![
            SerializableMessage::User {
                content: vec![SerializableContent::Text {
                    text: "user-authored request".into(),
                }],
                tag: None,
            },
            SerializableMessage::Assistant {
                id: None,
                content: vec![SerializableContent::ToolUse {
                    id: "call-1".into(),
                    call_id: None,
                    name: "read_file".into(),
                    input: json!({"path": "src/lib.rs"}),
                    signature: None,
                    additional_params: None,
                }],
                tag: None,
            },
            SerializableMessage::User {
                content: vec![SerializableContent::ToolResult {
                    tool_use_id: "call-1".into(),
                    call_id: None,
                    content: vec![rig::message::ToolResultContent::text("file contents")],
                    meta: None,
                }],
                tag: None,
            },
        ];

        let prompt = latest_text_user_prompt(&messages, &[]).expect("textual user prompt");
        let serialized = serde_json::to_value(crate::checkpoint::to_serializable(&prompt))
            .expect("serializable prompt");
        assert_eq!(serialized["content"][0]["text"], "user-authored request");
    }

    #[test]
    fn compaction_replay_prompt_strips_inline_summary_context() {
        let messages = vec![SerializableMessage::User {
            content: vec![
                SerializableContent::Text {
                    text: "## Compacted Conversation Context\n\nsummary".into(),
                },
                SerializableContent::Text {
                    text: "user-authored request".into(),
                },
            ],
            tag: Some(AgentMessageTag::ContextCompaction),
        }];

        let prompt = latest_text_user_prompt(&messages, &[]).expect("replayed user prompt");
        let serialized = serde_json::to_value(crate::checkpoint::to_serializable(&prompt))
            .expect("serializable prompt");
        assert_eq!(serialized["content"].as_array().map(Vec::len), Some(1));
        assert_eq!(serialized["content"][0]["text"], "user-authored request");
    }

    #[test]
    fn restores_history_and_prompt_from_before_completion_checkpoint() {
        let checkpoint = CheckpointData {
            messages: crate::checkpoint::unify_checkpoint_messages(
                vec![
                    SerializableMessage::User {
                        content: vec![SerializableContent::Text {
                            text: "original request".into(),
                        }],
                        tag: None,
                    },
                    SerializableMessage::Assistant {
                        id: None,
                        content: vec![SerializableContent::Text {
                            text: "completed tool round".into(),
                        }],
                        tag: None,
                    },
                    SerializableMessage::User {
                        content: vec![SerializableContent::Text {
                            text: "latest provider prompt".into(),
                        }],
                        tag: None,
                    },
                ],
                Vec::new(),
                &[],
            ),
            file_change_ids: Vec::new(),
            phase: None,
            flow: None,
        };

        let (history, prompt) = request_from_checkpoint(checkpoint).expect("request snapshot");

        assert_eq!(history.len(), 2);
        let serialized = serde_json::to_value(crate::checkpoint::to_serializable(&prompt))
            .expect("serializable prompt");
        assert_eq!(serialized["role"], "user");
        assert_eq!(serialized["content"][0]["text"], "latest provider prompt");
    }

    #[test]
    fn retry_restores_the_complete_system_compaction_boundary() {
        let summary = "This summary replaces older checkpoint messages.\n\nKeep exact state.";
        let checkpoint = CheckpointData {
            messages: crate::checkpoint::unify_checkpoint_messages(
                vec![
                    SerializableMessage::User {
                        content: vec![SerializableContent::Text {
                            text: "old request".into(),
                        }],
                        tag: None,
                    },
                    SerializableMessage::System {
                        content: summary.into(),
                        tag: Some(AgentMessageTag::ContextCompaction),
                    },
                    SerializableMessage::User {
                        content: vec![SerializableContent::Text {
                            text: "latest provider prompt".into(),
                        }],
                        tag: None,
                    },
                ],
                Vec::new(),
                &[],
            ),
            file_change_ids: Vec::new(),
            phase: None,
            flow: None,
        };

        let (history, prompt) = request_from_checkpoint(checkpoint).expect("request snapshot");

        assert_eq!(
            history,
            vec![rig::completion::Message::System {
                content: summary.into(),
            }]
        );
        assert!(matches!(prompt, rig::completion::Message::User { .. }));
    }
}
