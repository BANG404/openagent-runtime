//! Runtime-local one-shot conditions for the generic schedule_chat_hook tool.
//! Durable time schedules remain in tools; process and child handles do not
//! survive a Runtime restart. Event payloads are untrusted provider context.
use crate::checkpoint::CheckpointPhase;
use crate::multi_agent_v2::MultiAgentV2ToolContext;
use crate::state::{ChatCancellation, OpenAgentRuntime};
use crate::terminal::{TerminalSession, TerminalStatus};
use crate::tools::{ScheduleChatHookArgs, ToolCallError, ACTIVE_BRANCH_ID, ACTIVE_CONV_ID};
use crate::{RuntimeEvent, RuntimeEventReceiver};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{atomic::Ordering, Arc, Weak};
use tokio::sync::{watch, Mutex};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatHookCondition {
    Terminal {
        session_id: String,
        #[serde(default)]
        event: TerminalEvent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
    },
    Subagent {
        target: String,
        #[serde(default)]
        event: SubagentEvent,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalEvent {
    #[default]
    Exit,
    Output,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubagentEvent {
    Started,
    #[default]
    Completed,
    Interrupted,
    Cancelled,
    Errored,
    Stopped,
}

impl SubagentEvent {
    fn matches(self, actual: Self) -> bool {
        self == actual || (self == Self::Stopped && actual != Self::Started)
    }
}

#[derive(Default)]
pub struct ConversationHookRegistry {
    handles: Mutex<HashMap<String, watch::Sender<bool>>>,
}

impl ConversationHookRegistry {
    pub(crate) async fn cancel(&self, id: &str) -> bool {
        if let Some(cancellation) = self.handles.lock().await.remove(id) {
            cancellation.send_replace(true);
            true
        } else {
            false
        }
    }
}

impl Drop for ConversationHookRegistry {
    fn drop(&mut self) {
        for cancellation in self.handles.get_mut().values() {
            cancellation.send_replace(true);
        }
    }
}

pub(crate) fn parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object", "additionalProperties": false,
        "description": "One-shot condition that resumes this conversation on its registering branch. Omit all time and role fields. Register after the source tool returns; an already satisfied condition fires once. Runtime-local: Stop, source kill, or Runtime shutdown cancels it.",
        "properties": {
            "kind": { "type": "string", "enum": ["terminal", "subagent"] },
            "session_id": { "type": "string", "description": "Required for terminal: session id from exec_command, terminal_exec or terminal_start in this conversation and branch." },
            "target": { "type": "string", "description": "Required for subagent: child conversation id from dispatch_role, or task name, agent id or path from spawn_agent. Only this conversation's descendants are allowed." },
            "event": { "type": "string", "enum": ["exit", "output", "started", "completed", "interrupted", "cancelled", "errored", "stopped"], "description": "Terminal: exit (default) or output. Subagent: completed (default), started, interrupted (waiting for input), cancelled, errored or stopped (any terminal lifecycle event)." },
            "pattern": { "type": "string", "description": "Terminal-only Rust regex over retained combined stdout/stderr (256KiB). Required for output; optional exit filter. 1 to 4096 bytes." }
        }, "required": ["kind"]
    })
}

fn validate_args(args: &ScheduleChatHookArgs, conv_id: &str) -> Result<(), ToolCallError> {
    if args.message.trim().is_empty() || args.message.len() > 8192 {
        return Err(ToolCallError(
            "Condition hook message must contain 1 to 8192 bytes".into(),
        ));
    }
    if args.delay_minutes.is_some()
        || args.run_at.is_some()
        || args.recurrence.is_some()
        || args.interval_minutes.is_some()
        || args.time_of_day.is_some()
        || args.weekdays.is_some()
        || args.role_id.is_some()
    {
        return Err(ToolCallError(
            "A condition cannot be combined with time schedules or role_id".into(),
        ));
    }
    if args
        .conv_id
        .as_deref()
        .is_some_and(|id| id != "current" && id != conv_id)
    {
        return Err(ToolCallError(
            "A condition hook can only wake its current conversation".into(),
        ));
    }
    Ok(())
}

fn compile_pattern(
    event: TerminalEvent,
    pattern: Option<&str>,
) -> Result<Option<Regex>, ToolCallError> {
    if event == TerminalEvent::Output && pattern.is_none() {
        return Err(ToolCallError(
            "A terminal output condition requires a regex pattern".into(),
        ));
    }
    pattern
        .map(|pattern| {
            if pattern.is_empty() || pattern.len() > 4096 {
                return Err(ToolCallError(
                    "Condition pattern must contain 1 to 4096 bytes".into(),
                ));
            }
            regex::RegexBuilder::new(pattern)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|error| ToolCallError(format!("Invalid condition regex: {error}")))
        })
        .transpose()
}

/// RAII keeps temporary terminal metadata accurate for overlapping rules,
/// explicit cancellation, a fired output rule, and a failed/queued wake.
struct TerminalWatch {
    session: Arc<TerminalSession>,
    event: TerminalEvent,
    pattern: Option<Regex>,
}

impl Drop for TerminalWatch {
    fn drop(&mut self) {
        self.session.wake_hooks.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Source {
    Terminal(TerminalWatch),
    Subagent {
        target: String,
        event: SubagentEvent,
        events: RuntimeEventReceiver,
    },
}

pub(crate) fn register(
    runtime: Arc<OpenAgentRuntime>,
    args: ScheduleChatHookArgs,
) -> futures::future::BoxFuture<'static, Result<String, ToolCallError>> {
    Box::pin(async move {
        let conv_id = ACTIVE_CONV_ID.try_with(Clone::clone).map_err(|_| {
            ToolCallError("Condition hooks require an active Agent conversation".into())
        })?;
        validate_args(&args, &conv_id)?;
        crate::commands::scheduled_chat_hook_target(runtime.state(), &conv_id)
            .await
            .map_err(ToolCallError)?;
        let branch_id = ACTIVE_BRANCH_ID.try_with(Clone::clone).unwrap_or_default();
        let condition = args
            .condition
            .ok_or_else(|| ToolCallError("condition is missing".into()))?;
        let (source, description) = match condition {
            ChatHookCondition::Terminal {
                session_id,
                event,
                pattern,
            } => {
                let pattern = compile_pattern(event, pattern.as_deref())?;
                let session = runtime
                    .state()
                    .terminal_sessions
                    .lock()
                    .await
                    .get(&session_id)
                    .cloned()
                    .ok_or_else(|| ToolCallError(format!("Unknown session_id: {session_id}")))?;
                if session.conv_id.as_deref() != Some(conv_id.as_str())
                    || session.branch_id != branch_id
                {
                    return Err(ToolCallError(
                        "Terminal condition must belong to the current conversation and branch"
                            .into(),
                    ));
                }
                session.wake_hooks.fetch_add(1, Ordering::SeqCst);
                (
                    Source::Terminal(TerminalWatch {
                        session,
                        event,
                        pattern,
                    }),
                    format!("terminal {session_id} {event:?}"),
                )
            }
            ChatHookCondition::Subagent { target, event } => {
                // Subscribe before resolution/snapshot inspection: a fast child
                // cannot finish in the gap between registration and waiting.
                let events = runtime.subscribe();
                let target = resolve_child(&runtime, &conv_id, &target).await?;
                let description = format!("subagent {target} {event:?}");
                (
                    Source::Subagent {
                        target,
                        event,
                        events,
                    },
                    description,
                )
            }
        };
        let cancellation = {
            let mut flags = runtime.state().cancel_flags.lock().await;
            flags
                .entry(conv_id.clone())
                .or_insert_with(|| Arc::new(ChatCancellation::new()))
                .clone()
        };
        let owner_generation = cancellation.cancellation_generation();
        if cancellation.is_cancelled() {
            return Err(ToolCallError(
                "Cannot register a hook in a cancelled conversation".into(),
            ));
        }
        let hook_id = uuid::Uuid::new_v4().to_string();
        let weak_runtime = Arc::downgrade(&runtime);
        let task_id = hook_id.clone();
        // Hold insertion until the task is registered. An immediate condition
        // cannot complete first and leave a stale cancellation handle behind.
        let mut handles = runtime.state().conversation_hooks.handles.lock().await;
        if handles.len() >= 128 {
            return Err(ToolCallError(
                "At most 128 active condition hooks are allowed".into(),
            ));
        }
        let (hook_cancellation, hook_cancelled) = watch::channel(false);
        let wake_id = task_id.clone();
        tokio::spawn(async move {
            let result = watch_and_wake(
                weak_runtime.clone(),
                source,
                conv_id,
                branch_id,
                args.message,
                cancellation,
                wake_id,
                hook_cancelled,
                owner_generation,
            )
            .await;
            if let Some(runtime) = weak_runtime.upgrade() {
                runtime
                    .state()
                    .conversation_hooks
                    .handles
                    .lock()
                    .await
                    .remove(&task_id);
                if let Err(error) = result {
                    tracing::warn!(%task_id, %error, "condition hook wake failed");
                    let _ = runtime.state().events.emit(
                        "scheduled-chat-hook-error",
                        serde_json::json!({"hook_id": task_id, "error": error}),
                    );
                }
            }
        });
        handles.insert(hook_id.clone(), hook_cancellation);
        Ok(format!("Scheduled chat hook {hook_id}: once on {description} in the current conversation. No polling is required."))
    })
}

async fn resolve_child(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: &str,
    target: &str,
) -> Result<String, ToolCallError> {
    let state = runtime.state();
    let context = MultiAgentV2ToolContext {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        runtime_handle: state.runtime_handle.clone(),
        conversation_memory: state.conversation_memory.clone(),
        cancel_flags: state.cancel_flags.clone(),
    };
    let id = crate::multi_agent_v2::resolve_hook_target(&context, runtime, conv_id, target)
        .await
        .unwrap_or_else(|_| target.trim().to_string());
    let memory = state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .cloned()
        .ok_or_else(|| ToolCallError("Conversation storage is unavailable".into()))?;
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let mut current = id.clone();
    let mut seen = HashSet::new();
    while current != conv_id && seen.insert(current.clone()) {
        let child = memory
            .get_conversation(current)
            .await
            .map_err(|error| ToolCallError(error.to_string()))?
            .ok_or_else(|| ToolCallError(format!("Unknown dispatched subagent: {target}")))?;
        if child.workspace != workspace {
            break;
        }
        let Some(parent) = child.parent_conv_id else {
            break;
        };
        if parent == conv_id {
            return Ok(id);
        }
        current = parent;
    }
    Err(ToolCallError(
        "Subagent condition must target a descendant of the current conversation".into(),
    ))
}

async fn watch_and_wake(
    runtime: Weak<OpenAgentRuntime>,
    mut source: Source,
    conv_id: String,
    branch_id: Option<String>,
    instruction: String,
    cancellation: Arc<ChatCancellation>,
    hook_id: String,
    mut hook_cancelled: watch::Receiver<bool>,
    owner_generation: u64,
) -> Result<(), String> {
    let mut cancelled = cancellation.subscribe();
    let payload = tokio::select! {
        _ = wait_owner_cancelled(&cancellation, &mut cancelled, owner_generation) => return Ok(()),
        _ = wait_cancelled(&mut hook_cancelled) => return Ok(()),
        result = wait_condition(&runtime, &mut source) => result?
    };
    let Some(mut payload) = payload else {
        return Ok(());
    };
    let Some(runtime) = runtime.upgrade() else {
        return Ok(());
    };
    let guard = tokio::select! {
        _ = wait_owner_cancelled(&cancellation, &mut cancelled, owner_generation) => return Ok(()),
        _ = wait_cancelled(&mut hook_cancelled) => return Ok(()),
        guard = runtime.state().conversation_run_locks.acquire(&conv_id) => guard
    };
    if cancellation.is_cancelled()
        || cancellation.cancellation_generation() != owner_generation
        || *hook_cancelled.borrow()
        || matches!(&source, Source::Terminal(rule) if matches!(*rule.session.status.lock().await, TerminalStatus::Killed))
    {
        return Ok(());
    }
    crate::commands::scheduled_chat_hook_target(runtime.state(), &conv_id).await?;
    let parent = {
        let memory = runtime.state().conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or("Conversation storage is unavailable")?;
        match branch_id.as_deref() {
            Some(id) => {
                memory
                    .get_branches(conv_id.clone())
                    .await
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .find(|branch| branch.id == id)
                    .ok_or("Hook branch no longer exists")?
                    .head_checkpoint_id
            }
            None => memory
                .get_active_branch_tip(conv_id.clone())
                .await
                .map_err(|error| error.to_string())?,
        }
    };
    payload["kind"] = serde_json::json!("hook_wake");
    payload["instruction"] = serde_json::json!(instruction);
    // Once ordinary execution owns the wake, cancelling a hook must not drop
    // the run future. Stop remains the ordinary cancellation boundary.
    runtime
        .state()
        .conversation_hooks
        .handles
        .lock()
        .await
        .remove(&hook_id);
    crate::model::scope_model_backends(
        runtime.state().model_backends.clone(),
        crate::commands::run_chat_hook_wake(
            runtime.clone(),
            conv_id,
            branch_id,
            parent,
            payload.to_string(),
            guard,
            cancellation,
        ),
    )
    .await
}

async fn wait_condition(
    runtime: &Weak<OpenAgentRuntime>,
    source: &mut Source,
) -> Result<Option<serde_json::Value>, String> {
    match source {
        Source::Terminal(rule) => loop {
            let status = rule.session.status.lock().await.clone();
            let (output, _, truncated) = rule.session.output.lock().await.read_from(0);
            if terminal_matches(rule.event, rule.pattern.as_ref(), &status, &output) {
                return Ok(Some(
                    serde_json::json!({"source": "terminal", "session_id": rule.session.id, "event": rule.event,
                    "status": status.short(), "output": output, "truncated": truncated}),
                ));
            }
            if !matches!(status, TerminalStatus::Running) || runtime.strong_count() == 0 {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        },
        Source::Subagent {
            target,
            event,
            events,
        } => 'refresh: loop {
            let Some(app) = runtime.upgrade() else {
                return Ok(None);
            };
            let current = child_state(&app, target).await?;
            drop(app);
            if current.is_some_and(|actual| event.matches(actual)) {
                return Ok(Some(
                    serde_json::json!({"source": "subagent", "agent_id": target, "event": current}),
                ));
            }
            // Streaming chunks do not require another SQLite read. Refresh
            // the durable phase only on receiver lag or ambiguous stop status.
            loop {
                match events.recv().await {
                    Ok(update) => {
                        if let Some(actual) = child_event(&update, target) {
                            if event.matches(actual) {
                                return Ok(Some(
                                    serde_json::json!({"source": "subagent", "agent_id": target, "event": actual}),
                                ));
                            }
                        }
                        if update.name == "subagent-stopped"
                            && update.payload["agent_id"].as_str() == Some(target)
                        {
                            continue 'refresh;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue 'refresh,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(None),
                }
            }
        },
    }
}

fn terminal_matches(
    event: TerminalEvent,
    pattern: Option<&Regex>,
    status: &TerminalStatus,
    output: &str,
) -> bool {
    let matches = match event {
        TerminalEvent::Exit => matches!(
            status,
            TerminalStatus::Exited { .. } | TerminalStatus::Failed { .. }
        ),
        TerminalEvent::Output => !matches!(status, TerminalStatus::Killed),
    };
    matches && pattern.is_none_or(|pattern| pattern.is_match(output))
}

async fn child_state(
    runtime: &OpenAgentRuntime,
    target: &str,
) -> Result<Option<SubagentEvent>, String> {
    let state = runtime.state();
    // Inspect under the child's ordinary guard so a follow-up cannot race an
    // old completed checkpoint. A busy guard means its new execution started.
    let Ok(_guard) = state.conversation_run_locks.try_acquire(target).await else {
        return Ok(Some(SubagentEvent::Started));
    };
    let memory = state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .cloned()
        .ok_or("Conversation storage is unavailable")?;
    let child = memory
        .get_conversation(target.to_string())
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Hook subagent no longer exists")?;
    if child.flow_status.as_deref() == Some("running") {
        return Ok(Some(SubagentEvent::Started));
    }
    let tip = memory
        .get_active_branch_tip(target.to_string())
        .await
        .map_err(|error| error.to_string())?;
    let has_tip = tip.is_some();
    if let Some(tip) = tip {
        if let Some((_, snapshot)) = memory
            .get_checkpoint(tip)
            .await
            .map_err(|error| error.to_string())?
        {
            return Ok(match snapshot.phase {
                Some(CheckpointPhase::FinalCompleted) => Some(SubagentEvent::Completed),
                Some(CheckpointPhase::FinalCancelled) => Some(SubagentEvent::Cancelled),
                Some(CheckpointPhase::FinalFailed) => Some(SubagentEvent::Errored),
                Some(CheckpointPhase::Interrupted) => Some(SubagentEvent::Interrupted),
                _ => None,
            });
        }
    }
    // Dispatch exposes a newly created child before its background turn can
    // acquire the guard. Its initial lifecycle has already started.
    Ok(match child.flow_status.as_deref() {
        Some("completed") => Some(SubagentEvent::Completed),
        Some("errored") => Some(SubagentEvent::Errored),
        Some("cancelled") => Some(SubagentEvent::Cancelled),
        Some("interrupted") => Some(SubagentEvent::Interrupted),
        _ if !has_tip => Some(SubagentEvent::Started),
        _ => None,
    })
}

fn child_event(update: &RuntimeEvent, target: &str) -> Option<SubagentEvent> {
    if update.name == "subagent-started" && update.payload["sub_conv_id"].as_str() == Some(target) {
        return Some(SubagentEvent::Started);
    }
    if update.payload["agent_id"].as_str() == Some(target)
        && matches!(
            update.name.as_str(),
            "subagent-activity" | "subagent-stopped"
        )
    {
        return match update.payload["status"].as_str()? {
            "running" | "pending_init" => Some(SubagentEvent::Started),
            "completed" => Some(SubagentEvent::Completed),
            "errored" => Some(SubagentEvent::Errored),
            "cancelled" => Some(SubagentEvent::Cancelled),
            // V2's public interrupted status also represents cancellation;
            // chat-cancelled/checkpoint phase carries that precise condition.
            "interrupted" => None,
            _ => None,
        };
    }
    if update.payload["conv_id"].as_str() != Some(target) {
        return None;
    }
    match update.name.as_str() {
        "chat-run-started" | "agent-execution-started" => Some(SubagentEvent::Started),
        "chat-interrupted" => Some(SubagentEvent::Interrupted),
        "chat-cancelled" => Some(SubagentEvent::Cancelled),
        "chat-done" => Some(if update.payload["error"].is_null() {
            SubagentEvent::Completed
        } else {
            SubagentEvent::Errored
        }),
        _ => None,
    }
}

async fn wait_cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow_and_update() || receiver.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_owner_cancelled(
    cancellation: &ChatCancellation,
    receiver: &mut watch::Receiver<bool>,
    generation: u64,
) {
    loop {
        if cancellation.is_cancelled()
            || cancellation.cancellation_generation() != generation
            || receiver.changed().await.is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_conditions_and_removed_terminal_arguments_are_rejected() {
        assert!(compile_pattern(TerminalEvent::Output, None).is_err());
        for pattern in ["", "["] {
            assert!(compile_pattern(TerminalEvent::Exit, Some(pattern)).is_err());
        }
        for extra in [
            serde_json::json!({"delay_minutes":0}),
            serde_json::json!({"role_id":"role"}),
            serde_json::json!({"conv_id":"other"}),
        ] {
            let mut value = serde_json::json!({"message":"resume", "condition":{"kind":"subagent", "target":"child"}});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(validate_args(&serde_json::from_value(value).unwrap(), "parent").is_err());
        }
        for value in [
            serde_json::json!({"kind":"terminal", "session_id":"s", "event":"completed"}),
            serde_json::json!({"kind":"subagent", "target":"child", "pattern":"ready"}),
        ] {
            assert!(serde_json::from_value::<ChatHookCondition>(value).is_err());
        }
        assert!(serde_json::from_value::<crate::terminal::ExecCommandArgs>(
            serde_json::json!({"cmd":"echo ready", "hooks":[]})
        )
        .is_err());
    }

    #[test]
    fn terminal_conditions_match_retained_multiline_output_but_never_a_killed_process() {
        let pattern = Regex::new("ready\\s+now").unwrap();
        assert!(terminal_matches(
            TerminalEvent::Output,
            Some(&pattern),
            &TerminalStatus::Running,
            "ready\nnow"
        ));
        assert!(!terminal_matches(
            TerminalEvent::Exit,
            None,
            &TerminalStatus::Running,
            "ready"
        ));
        assert!(terminal_matches(
            TerminalEvent::Exit,
            None,
            &TerminalStatus::Exited { code: 1 },
            ""
        ));
        assert!(!terminal_matches(
            TerminalEvent::Exit,
            Some(&pattern),
            &TerminalStatus::Exited { code: 0 },
            "other"
        ));
        assert!(!terminal_matches(
            TerminalEvent::Output,
            Some(&pattern),
            &TerminalStatus::Killed,
            "ready now"
        ));
    }

    #[test]
    fn child_events_distinguish_pauses_failures_and_cancellation() {
        let paused = RuntimeEvent::new("chat-interrupted", serde_json::json!({"conv_id":"child"}));
        assert_eq!(
            child_event(&paused, "child"),
            Some(SubagentEvent::Interrupted)
        );
        assert_eq!(child_event(&paused, "other"), None);
        let failed = RuntimeEvent::new(
            "chat-done",
            serde_json::json!({"conv_id":"child", "error":"failure"}),
        );
        assert_eq!(child_event(&failed, "child"), Some(SubagentEvent::Errored));
        let cancelled = RuntimeEvent::new("chat-cancelled", serde_json::json!({"conv_id":"child"}));
        assert_eq!(
            child_event(&cancelled, "child"),
            Some(SubagentEvent::Cancelled)
        );
        let paused_registry = RuntimeEvent::new(
            "subagent-activity",
            serde_json::json!({"agent_id":"child", "status":"interrupted"}),
        );
        assert_eq!(child_event(&paused_registry, "child"), None);
        assert!(SubagentEvent::Stopped.matches(SubagentEvent::Interrupted));
        assert!(!SubagentEvent::Stopped.matches(SubagentEvent::Started));
    }

    #[tokio::test]
    async fn owner_cancellation_survives_a_reset_before_the_watcher_runs() {
        let cancellation = ChatCancellation::new();
        let generation = cancellation.cancellation_generation();
        let mut receiver = cancellation.subscribe();
        cancellation.reset();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            wait_owner_cancelled(&cancellation, &mut receiver, generation)
        )
        .await
        .is_err());
        cancellation.cancel();
        cancellation.reset();
        tokio::time::timeout(
            std::time::Duration::from_millis(10),
            wait_owner_cancelled(&cancellation, &mut receiver, generation),
        )
        .await
        .unwrap();
    }
}
