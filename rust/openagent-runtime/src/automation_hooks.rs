use crate::config::{AutomationHookAction, AutomationHookConfig, AutomationHookEvent, Config};
use crate::process_sandbox::SharedProcessSandbox;
use crate::tools::WorkspaceArc;
use futures::future::join_all;
use regex::Regex;
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::Mutex;

const MAX_AGENT_CONTEXT_BYTES: usize = 16 * 1024;

#[derive(Serialize)]
pub(crate) struct AutomationHookInvocation<'a> {
    pub conversation_id: &'a str,
    pub run_id: &'a str,
    pub turn: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_response: Option<String>,
}

fn event_name(event: AutomationHookEvent) -> &'static str {
    match event {
        AutomationHookEvent::SessionStart => "SessionStart",
        AutomationHookEvent::SessionEnd => "SessionEnd",
        AutomationHookEvent::UserPromptSubmit => "UserPromptSubmit",
        AutomationHookEvent::SubagentStart => "SubagentStart",
        AutomationHookEvent::SubagentStop => "SubagentStop",
        AutomationHookEvent::PermissionRequest => "PermissionRequest",
        AutomationHookEvent::PreCompact => "PreCompact",
        AutomationHookEvent::PostCompact => "PostCompact",
        AutomationHookEvent::Stop => "Stop",
        AutomationHookEvent::Interrupt => "Interrupt",
        AutomationHookEvent::BeforeModel => "BeforeModel",
        AutomationHookEvent::AfterModel => "AfterModel",
        AutomationHookEvent::BeforeTool => "PreToolUse",
        AutomationHookEvent::AfterTool => "PostToolUse",
    }
}

fn matches_hook(hook: &AutomationHookConfig, tool_name: Option<&str>) -> bool {
    if hook.matcher.is_empty() || hook.matcher == "*" {
        return true;
    }
    let Some(tool_name) = tool_name else {
        return true;
    };
    match Regex::new(&hook.matcher) {
        Ok(pattern) => pattern.is_match(tool_name),
        Err(error) => {
            tracing::warn!(hook_id = hook.id, error = %error, "automation hook matcher is invalid");
            false
        }
    }
}

fn truncate_context(mut context: String) -> String {
    if context.len() <= MAX_AGENT_CONTEXT_BYTES {
        return context;
    }
    let mut boundary = MAX_AGENT_CONTEXT_BYTES;
    while !context.is_char_boundary(boundary) {
        boundary -= 1;
    }
    context.truncate(boundary);
    context.push_str("\n[automation hook output truncated]");
    context
}

async fn execute_hook(
    hook: AutomationHookConfig,
    payload: Arc<Vec<u8>>,
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    process_sandbox: Option<SharedProcessSandbox>,
) -> Option<String> {
    let context = match hook.action {
        AutomationHookAction::AgentMessage { message } => message,
        AutomationHookAction::Command { command } => {
            let started = std::time::Instant::now();
            let result = crate::terminal::run_automation_command(
                &config,
                &workspace,
                process_sandbox.as_ref(),
                &command,
                payload.as_slice(),
                hook.timeout_secs,
            )
            .await;
            match result {
                Ok(output) if output.exit_code == Some(0) => {
                    tracing::info!(
                        hook_id = hook.id,
                        elapsed_ms = started.elapsed().as_millis(),
                        "automation hook completed"
                    );
                    output.stdout
                }
                Ok(output) => {
                    tracing::warn!(
                        hook_id = hook.id,
                        exit_code = output.exit_code,
                        timed_out = output.timed_out,
                        has_stderr = !output.stderr.trim().is_empty(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "automation hook command failed"
                    );
                    String::new()
                }
                Err(error) => {
                    tracing::warn!(
                        hook_id = hook.id,
                        error = %error,
                        elapsed_ms = started.elapsed().as_millis(),
                        "automation hook could not run"
                    );
                    String::new()
                }
            }
        }
    };
    let context = context.trim();
    (!context.is_empty()).then(|| {
        let label = if hook.name.is_empty() {
            hook.id
        } else {
            hook.name
        };
        truncate_context(format!("[Automation hook: {label}]\n{context}"))
    })
}

pub(crate) async fn run_automation_hooks(
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    process_sandbox: Option<SharedProcessSandbox>,
    event: AutomationHookEvent,
    invocation: AutomationHookInvocation<'_>,
) -> Vec<String> {
    let hooks = config
        .lock()
        .await
        .automation_hooks
        .iter()
        .filter(|hook| {
            hook.enabled && hook.event == event && matches_hook(hook, invocation.tool_name)
        })
        .cloned()
        .collect::<Vec<_>>();
    if hooks.is_empty() {
        return Vec::new();
    }

    let payload = match serde_json::to_vec(&serde_json::json!({
        "hook_event_name": event_name(event),
        "cwd": workspace.lock().await.clone(),
        "event": invocation,
    })) {
        Ok(payload) => Arc::new(payload),
        Err(error) => {
            tracing::warn!(error = %error, "automation hook event could not be serialized");
            return Vec::new();
        }
    };
    join_all(hooks.into_iter().map(|hook| {
        execute_hook(
            hook,
            payload.clone(),
            config.clone(),
            workspace.clone(),
            process_sandbox.clone(),
        )
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{matches_hook, truncate_context, MAX_AGENT_CONTEXT_BYTES};
    use crate::config::{AutomationHookAction, AutomationHookConfig, AutomationHookEvent};

    fn hook(matcher: &str) -> AutomationHookConfig {
        AutomationHookConfig {
            id: "hook".into(),
            name: String::new(),
            enabled: true,
            event: AutomationHookEvent::BeforeTool,
            matcher: matcher.into(),
            timeout_secs: 30,
            action: AutomationHookAction::AgentMessage {
                message: "review".into(),
            },
        }
    }

    #[test]
    fn tool_matchers_are_regular_expressions() {
        assert!(matches_hook(
            &hook("^(exec_command|apply_patch)$"),
            Some("exec_command")
        ));
        assert!(!matches_hook(&hook("^apply_patch$"), Some("exec_command")));
        assert!(!matches_hook(&hook("["), Some("exec_command")));
    }

    #[test]
    fn command_context_is_bounded_at_a_character_boundary() {
        let context = truncate_context("界".repeat(MAX_AGENT_CONTEXT_BYTES));
        assert!(context.len() <= MAX_AGENT_CONTEXT_BYTES + 40);
        assert!(context.ends_with("[automation hook output truncated]"));
    }
}
