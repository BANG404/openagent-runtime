//! Session-scoped, one-shot terminal wake rules. Output is untrusted user input.
use crate::state::{ChatCancellation, OpenAgentRuntime, SharedRuntimeHandle};
use crate::terminal::{TerminalSession, TerminalStatus};
use crate::tools::{ToolCallError, ACTIVE_CONV_ID};
use regex::Regex;
use serde::Deserialize;
use std::sync::{atomic::Ordering, Arc};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalHookEvent {
    #[default]
    Exit,
    Output,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalHookArgs {
    pub message: String,
    #[serde(default)]
    pub event: TerminalHookEvent,
    #[serde(default)]
    pub pattern: Option<String>,
}

pub struct TerminalWakeRule {
    message: String,
    event: TerminalHookEvent,
    pattern: Option<Regex>,
}

impl TerminalWakeRule {
    fn matches(&self, status: &TerminalStatus, output: &str) -> bool {
        let event = match self.event {
            TerminalHookEvent::Exit => matches!(
                status,
                TerminalStatus::Exited { .. } | TerminalStatus::Failed { .. }
            ),
            TerminalHookEvent::Output => !matches!(status, TerminalStatus::Killed),
        };
        event
            && self
                .pattern
                .as_ref()
                .is_none_or(|pattern| pattern.is_match(output))
    }
}

pub fn parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "array", "maxItems": 8,
        "description": "One-shot Agent wake hooks. Default event is exit; output requires a regex pattern. A hooked running session does not require polling. Wake user messages are hidden and sent only to the model.",
        "items": {
            "type": "object", "additionalProperties": false,
            "properties": {
                "message": { "type": "string", "description": "Instruction sent to the Agent when the hook fires (1 to 8192 bytes)." },
                "event": { "type": "string", "enum": ["exit", "output"] },
                "pattern": { "type": "string", "description": "Optional Rust regex matched against retained combined stdout/stderr (256KiB). Required for output events." }
            }, "required": ["message"]
        }
    })
}

pub fn compile(
    args: Vec<TerminalHookArgs>,
    handle: &SharedRuntimeHandle,
) -> Result<Vec<TerminalWakeRule>, ToolCallError> {
    if args.is_empty() {
        return Ok(Vec::new());
    }
    if args.len() > 8 {
        return Err(ToolCallError("At most 8 terminal hooks are allowed".into()));
    }
    if handle.get().is_none() || ACTIVE_CONV_ID.try_with(|id| id.clone()).is_err() {
        return Err(ToolCallError(
            "Terminal hooks require an active Agent conversation".into(),
        ));
    }
    args.into_iter()
        .map(|arg| {
            if arg.message.trim().is_empty() || arg.message.len() > 8192 {
                return Err(ToolCallError(
                    "Terminal hook message must contain 1 to 8192 bytes".into(),
                ));
            }
            if arg.event == TerminalHookEvent::Output && arg.pattern.is_none() {
                return Err(ToolCallError(
                    "An output terminal hook requires a regex pattern".into(),
                ));
            }
            let pattern = arg
                .pattern
                .map(|value| {
                    if value.is_empty() || value.len() > 4096 {
                        return Err(ToolCallError(
                            "Terminal hook pattern must contain 1 to 4096 bytes".into(),
                        ));
                    }
                    regex::RegexBuilder::new(&value)
                        .size_limit(1024 * 1024)
                        .build()
                        .map_err(|error| {
                            ToolCallError(format!("Invalid terminal hook regex: {error}"))
                        })
                })
                .transpose()?;
            Ok(TerminalWakeRule {
                message: arg.message,
                event: arg.event,
                pattern,
            })
        })
        .collect()
}

pub async fn register(
    session: Arc<TerminalSession>,
    rules: Vec<TerminalWakeRule>,
    handle: &SharedRuntimeHandle,
) {
    if rules.is_empty() {
        return;
    }
    let Some(runtime) = handle.get() else {
        return;
    };
    let Some(conv_id) = session.conv_id.as_deref() else {
        return;
    };
    let cancellation = runtime
        .state()
        .cancel_flags
        .lock()
        .await
        .get(conv_id)
        .cloned()
        .unwrap_or_else(|| Arc::new(ChatCancellation::new()));
    session.hook_mode.store(true, Ordering::SeqCst);
    let weak_runtime = Arc::downgrade(&runtime);
    tokio::spawn(async move {
        let mut rules = rules;
        let mut cancelled = cancellation.subscribe();
        loop {
            if cancellation.is_cancelled() {
                return;
            }
            let Some(runtime) = weak_runtime.upgrade() else {
                return;
            };
            let status = session.status.lock().await.clone();
            let (output, _, truncated) = session.output.lock().await.read_from(0);
            let mut index = 0;
            while index < rules.len() {
                if rules[index].matches(&status, &output) {
                    let rule = rules.remove(index);
                    let prompt = serde_json::json!({
                        "kind": "terminal_wake", "session_id": session.id,
                        "event": if rule.event == TerminalHookEvent::Exit { "exit" } else { "output" },
                        "status": status.short(), "instruction": rule.message,
                        "output": output, "truncated": truncated
                    }).to_string();
                    let session = session.clone();
                    let runtime = runtime.clone();
                    let cancellation = cancellation.clone();
                    tokio::spawn(async move {
                        if let Err(error) = wake(runtime, session, prompt, cancellation).await {
                            tracing::warn!(%error, "terminal hook wake failed");
                        }
                    });
                } else {
                    index += 1;
                }
            }
            if rules.is_empty() || !matches!(status, TerminalStatus::Running) {
                return;
            }
            drop(runtime);
            tokio::select! {
                _ = wait_cancelled(&mut cancelled) => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
        }
    });
}

async fn wake(
    runtime: Arc<OpenAgentRuntime>,
    session: Arc<TerminalSession>,
    prompt: String,
    cancellation: Arc<ChatCancellation>,
) -> Result<(), String> {
    let conv_id = session
        .conv_id
        .as_deref()
        .ok_or("terminal owner is missing")?;
    let mut cancelled = cancellation.subscribe();
    if cancellation.is_cancelled() {
        return Ok(());
    }
    let guard = tokio::select! {
        _ = wait_cancelled(&mut cancelled) => return Ok(()),
        guard = runtime.state().conversation_run_locks.acquire(conv_id) => guard
    };
    if cancellation.is_cancelled() || matches!(*session.status.lock().await, TerminalStatus::Killed)
    {
        return Ok(());
    }
    let parent = {
        let memory = runtime.state().conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or("conversation storage is unavailable")?;
        let conversation = memory
            .get_conversation(conv_id.to_string())
            .await
            .map_err(|e| e.to_string())?
            .ok_or("terminal conversation no longer exists")?;
        if runtime.state().current_workspace.lock().await.as_deref()
            != Some(conversation.workspace.as_str())
        {
            return Err("terminal wake belongs to a different workspace".into());
        }
        match session.branch_id.as_deref() {
            Some(id) => {
                memory
                    .get_branches(conv_id.to_string())
                    .await
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|branch| branch.id == id)
                    .ok_or("terminal branch no longer exists")?
                    .head_checkpoint_id
            }
            None => memory
                .get_active_branch_tip(conv_id.to_string())
                .await
                .map_err(|e| e.to_string())?,
        }
    };
    crate::model::scope_model_backends(
        runtime.state().model_backends.clone(),
        crate::commands::run_terminal_wake(
            runtime.clone(),
            conv_id.to_string(),
            session.branch_id.clone(),
            parent,
            prompt,
            guard,
            cancellation,
        ),
    )
    .await
}

async fn wait_cancelled(receiver: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *receiver.borrow_and_update() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_hook_arguments_are_rejected_before_execution() {
        let runtime = OpenAgentRuntime::builder(crate::config::Config::default())
            .build()
            .unwrap()
            .runtime;
        ACTIVE_CONV_ID
            .scope("validation".into(), async {
                for args in [
                    serde_json::json!([{"message":"resume", "event":"output"}]),
                    serde_json::json!([{"message":"resume", "pattern":"["}]),
                    serde_json::json!([{"message":"  "}]),
                    serde_json::json!([{"message":"resume", "pattern":""}]),
                ] {
                    assert!(compile(
                        serde_json::from_value(args).unwrap(),
                        &runtime.state().runtime_handle
                    )
                    .is_err());
                }
                assert!(compile(
                    serde_json::from_value(serde_json::json!([{"message":"resume"}])).unwrap(),
                    &runtime.state().runtime_handle
                )
                .is_ok());
            })
            .await;
    }

    #[test]
    fn exit_and_output_filters_do_not_wake_on_kill_or_nonmatching_output() {
        let rule = TerminalWakeRule {
            message: "resume".into(),
            event: TerminalHookEvent::Output,
            pattern: Some(Regex::new("ready\\s+now").unwrap()),
        };
        assert!(rule.matches(&TerminalStatus::Running, "ready\nnow"));
        assert!(!rule.matches(&TerminalStatus::Running, "still starting"));
        assert!(!rule.matches(&TerminalStatus::Killed, "ready now"));
        let exit = TerminalWakeRule {
            event: TerminalHookEvent::Exit,
            ..rule
        };
        assert!(!exit.matches(&TerminalStatus::Running, "ready now"));
        assert!(exit.matches(&TerminalStatus::Exited { code: 0 }, "ready now"));
        assert!(!exit.matches(&TerminalStatus::Exited { code: 1 }, "other"));
        let unconditional = TerminalWakeRule {
            message: "resume".into(),
            event: TerminalHookEvent::Exit,
            pattern: None,
        };
        assert!(unconditional.matches(&TerminalStatus::Exited { code: 1 }, ""));
    }

    #[tokio::test]
    async fn normal_turn_reset_does_not_cancel_a_waiting_hook() {
        let cancellation = ChatCancellation::new();
        let mut receiver = cancellation.subscribe();
        cancellation.reset();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            wait_cancelled(&mut receiver)
        )
        .await
        .is_err());
        cancellation.cancel();
        tokio::time::timeout(
            std::time::Duration::from_millis(10),
            wait_cancelled(&mut receiver),
        )
        .await
        .unwrap();
    }
}
