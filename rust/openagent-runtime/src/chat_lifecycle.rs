//! Shared lifecycle state and composition of checkpoint and hook domains.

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
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    ModelTurnAction, ModelTurnFinished, ObservationAction, OutcomeAction, OutcomeEvent,
    RequestPatch, StepEventKind, TextDelta, ToolCallDelta,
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

mod model_observations;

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
/// first text delta when a package continuation is waiting.
pub(crate) const PACKAGE_MESSAGE_HANDOFF_REASON: &str = "openagent:queued-message-handoff";
pub(crate) const STEERING_BOUNDARY_REASON: &str = "openagent:steering-boundary";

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

#[derive(Clone)]
/// Coordinates the lifecycle of one streamed chat run.
///
/// It persists recovery and terminal checkpoints, stages context compaction,
/// and materializes user-interrupt state. Tool policy lives in
/// `crate::tool_approval`.
pub(crate) struct ChatLifecycleHook {
    execution_id: String,
    model_identity: Option<(String, String)>,
    model_request_id: Arc<Mutex<Option<String>>>,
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
    context_usage: Arc<Mutex<crate::context_compaction::usage::ContextUsageTracker>>,
    /// The completed provider response that requested compaction, consumed at
    /// the next safe boundary after its tools/results or final text are saved.
    response_compaction_turn: Arc<AtomicUsize>,
    context_request_compactable: Arc<AtomicBool>,
    context_system_prompt: String,
    context_model_key: String,
    active_tools: Option<Arc<Vec<String>>>,
    tool_server_handle: Option<rig::tool::server::ToolServerHandle>,
    requires_provider_call_id: bool,
    /// Missing required provider call IDs ask the runner to restore the request
    /// checkpoint even when the configured retry budget is exhausted.
    tool_validation_failure: Arc<Mutex<Option<String>>>,
    /// Development-only diagnostic: compact exactly once when the agent is
    /// about to continue after a completed tool result.
    force_compaction_after_tool_result: Arc<AtomicBool>,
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
    /// Application-stream boundary captured before each model attempt.
    model_response_start: usize,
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
    /// A staged summary is not a new context session until its checkpoint write succeeds.
    unpersisted_compaction_message_id: Option<String>,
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

mod compaction;
pub(crate) mod context_session;
mod hook;
mod observations;
mod persistence;
mod requests;
mod retry;
mod snapshot;
mod tool_validation;
mod unavailable_tools;
mod writer;
#[cfg(test)]
pub(crate) use unavailable_tools::unavailable_tool_call_reason;
#[cfg(test)]
use unavailable_tools::*;
mod automation;
mod projection;
use projection::*;
mod events;
use events::*;

#[cfg(test)]
mod tests;
