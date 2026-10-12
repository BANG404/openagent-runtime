use crate::agent_plugins::AgentPluginRoots;
use crate::config::{AutomationHookAction, AutomationHookConfig, AutomationHookEvent, Config};
use crate::process_sandbox::SharedProcessSandbox;
use crate::tools::WorkspaceArc;
use futures::future::join_all;
use regex::Regex;
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::Mutex;

const MAX_AGENT_CONTEXT_BYTES: usize = 16 * 1024;

/// A lifecycle message returned by a hook. Plugin tagged messages carry the
/// policy-resolved audience chosen by the Runtime and are safe to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutomationHookMessage {
    pub text: String,
    pub tag: Option<String>,
    pub user_visible: bool,
    pub model_visible: bool,
}

#[derive(serde::Deserialize)]
struct StructuredHookOutput {
    message: String,
    #[serde(default)]
    tag: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct AutomationHookInvocation<'a> {
    pub conversation_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_session: Option<crate::chat_lifecycle::context_session::ContextSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_conv_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_id: Option<&'a str>,
    pub run_id: &'a str,
    /// Unique for one Runtime execution; stable across its cloned hooks.
    pub execution_id: &'a str,
    pub turn: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<crate::checkpoint::CheckpointPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_response: Option<String>,
    #[serde(skip)]
    pub model_observation: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_request_id: Option<String>,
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
    observation: Option<Arc<serde_json::Value>>,
    model_observation: Option<Arc<serde_json::Value>>,
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    process_sandbox: Option<SharedProcessSandbox>,
    plugin_roots: Option<&AgentPluginRoots>,
    plugin_bridge: Option<crate::plugin_bridge::PluginBridgeConfig>,
    plugin_launch: Option<crate::plugin_process_policy::PluginProcessLaunch>,
) -> Option<AutomationHookMessage> {
    let context = match &hook.action {
        AutomationHookAction::AgentMessage { message } => message.clone(),
        AutomationHookAction::Command { command } => {
            let started = std::time::Instant::now();
            let mut payload = payload;
            let (plugin_policy, plugin_env) = if let Some(plugin_id) = hook.plugin_id.as_deref() {
                let Some(roots) = plugin_roots else {
                    tracing::warn!(
                        hook_id = hook.id,
                        "plugin hook has no installed package roots"
                    );
                    return None;
                };
                let Some(launch) = plugin_launch.as_ref() else {
                    tracing::warn!(hook_id = hook.id, "plugin hook has no launch policy");
                    return None;
                };
                let Some(identity) = crate::agent_plugins::plugin_hook_identity(roots, plugin_id)
                else {
                    tracing::warn!(
                        hook_id = hook.id,
                        plugin = plugin_id,
                        "plugin hook identity could not be resolved"
                    );
                    return None;
                };
                // Serialize private content only for its independently consenting owner.
                if let Some(model_observation) = model_observation.as_ref() {
                    let owner = identity.clone();
                    let permitted = tokio::task::spawn_blocking(move || {
                        crate::agent_plugins::observations::permitted_kind(&owner, true)
                    })
                    .await
                    .unwrap_or(false);
                    if permitted {
                        let mut envelope: serde_json::Value =
                            serde_json::from_slice(&payload).ok()?;
                        envelope["model_observation"] = model_observation.as_ref().clone();
                        payload = Arc::new(serde_json::to_vec(&envelope).ok()?);
                    }
                }
                if let Some(observation) = observation.as_ref() {
                    let owner = identity.clone();
                    let permitted = tokio::task::spawn_blocking(move || {
                        crate::agent_plugins::observations::permitted(&owner)
                    })
                    .await
                    .unwrap_or(false);
                    if permitted {
                        let mut envelope: serde_json::Value =
                            serde_json::from_slice(&payload).ok()?;
                        envelope["observation"] = observation.as_ref().clone();
                        payload = Arc::new(serde_json::to_vec(&envelope).ok()?);
                    }
                }
                (
                    Some(launch.resolve(&identity)),
                    crate::agent_plugins::plugin_child_environment(
                        &identity,
                        plugin_bridge.as_ref(),
                    )
                    .ok()?,
                )
            } else {
                (None, Vec::new())
            };
            let result = crate::terminal::run_automation_command(
                &config,
                &workspace,
                process_sandbox.as_ref(),
                plugin_policy.as_ref(),
                &plugin_env,
                command,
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
    if context.is_empty() {
        return None;
    }
    let structured = serde_json::from_str::<StructuredHookOutput>(context).ok();
    let (text, tag, user_visible, model_visible) = if let Some(output) = structured {
        let text = output.message.trim();
        if text.is_empty() {
            return None;
        }
        let Some(raw_tag) = output.tag.filter(|tag| !tag.trim().is_empty()) else {
            return Some(AutomationHookMessage {
                text: format_hook_context(&hook, text),
                tag: None,
                user_visible: false,
                model_visible: true,
            });
        };
        let Some(plugin_id) = hook
            .id
            .strip_prefix("plugin:")
            .and_then(|id| id.split(':').next())
        else {
            tracing::warn!(
                hook_id = hook.id,
                "untrusted hook cannot emit a plugin message tag"
            );
            return None;
        };
        let namespaced_tag = if raw_tag.starts_with("plugin:") {
            raw_tag.to_string()
        } else {
            format!("plugin:{plugin_id}:{}", raw_tag.trim())
        };
        let Some(roots) = plugin_roots else {
            tracing::warn!(
                hook_id = hook.id,
                "plugin message tag rejected without plugin roots"
            );
            return None;
        };
        let Some(policy) = crate::agent_plugins::installed_plugin_message_policy(
            &roots.packages,
            &roots.data,
            plugin_id,
            &namespaced_tag,
        ) else {
            tracing::warn!(
                hook_id = hook.id,
                tag = namespaced_tag,
                "plugin message tag has no declared policy"
            );
            return None;
        };
        (
            text.to_string(),
            Some(namespaced_tag),
            policy.user_visible,
            policy.model_visible,
        )
    } else {
        (format_hook_context(&hook, context), None, false, true)
    };
    (user_visible || model_visible).then(|| AutomationHookMessage {
        text: if tag.is_some() {
            truncate_context(text)
        } else {
            text
        },
        tag,
        user_visible,
        model_visible,
    })
}

fn format_hook_context(hook: &AutomationHookConfig, context: &str) -> String {
    let label = if hook.name.is_empty() {
        &hook.id
    } else {
        &hook.name
    };
    truncate_context(format!("[Automation hook: {label}]\n{context}"))
}

pub(crate) async fn run_automation_hook_messages(
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    process_sandbox: Option<SharedProcessSandbox>,
    event: AutomationHookEvent,
    invocation: AutomationHookInvocation<'_>,
    observation: Option<serde_json::Value>,
    plugin_roots: Option<&AgentPluginRoots>,
    runtime_handle: Option<&crate::state::SharedRuntimeHandle>,
) -> Vec<AutomationHookMessage> {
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
    let plugin_bridge = runtime_handle.and_then(|handle| handle.get());
    let plugin_bridge_config = plugin_bridge.as_ref().and_then(|runtime| {
        let bridge = runtime.state().plugin_bridge.clone();
        bridge.ensure_started(Some(runtime.clone()))
    });
    let plugin_launch = if let Some(runtime) = plugin_bridge.as_ref() {
        Some(runtime.state().plugin_process_launch().await)
    } else {
        None
    };

    let model_observation = invocation.model_observation.clone().map(Arc::new);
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
    let observation = observation.map(Arc::new);
    join_all(hooks.into_iter().map(|hook| {
        execute_hook(
            hook,
            payload.clone(),
            observation.clone(),
            model_observation.clone(),
            config.clone(),
            workspace.clone(),
            process_sandbox.clone(),
            plugin_roots,
            plugin_bridge_config.clone(),
            plugin_launch.clone(),
        )
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

#[allow(dead_code)]
pub(crate) async fn run_automation_hooks(
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    process_sandbox: Option<SharedProcessSandbox>,
    event: AutomationHookEvent,
    invocation: AutomationHookInvocation<'_>,
) -> Vec<String> {
    run_automation_hook_messages(
        config,
        workspace,
        process_sandbox,
        event,
        invocation,
        None,
        None,
        None,
    )
    .await
    .into_iter()
    .filter(|message| message.model_visible)
    .map(|message| message.text)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        matches_hook, truncate_context, AutomationHookInvocation, MAX_AGENT_CONTEXT_BYTES,
    };
    use crate::config::{AutomationHookAction, AutomationHookConfig, AutomationHookEvent};

    fn hook(matcher: &str) -> AutomationHookConfig {
        AutomationHookConfig {
            id: "hook".into(),
            plugin_id: None,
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

    #[test]
    fn hook_payload_carries_branch_context_without_model_data() {
        let payload = serde_json::to_value(AutomationHookInvocation {
            conversation_id: "conversation",
            branch_id: Some("branch"),
            context_session: None,
            parent_conv_id: Some("parent"),
            role_id: Some("role"),
            run_id: "run",
            execution_id: "execution",
            turn: 2,
            phase: Some(crate::checkpoint::CheckpointPhase::Interrupted),
            tool_name: None,
            tool_use_id: None,
            tool_input: None,
            tool_response: None,
            model_observation: Some(
                serde_json::json!({"messages":[{"content":"private-model-body"}]}),
            ),
            model_request_id: Some("request-id".into()),
        })
        .expect("hook payload serializes");
        assert_eq!(payload["conversation_id"], "conversation");
        assert_eq!(payload["branch_id"], "branch");
        assert_eq!(payload["parent_conv_id"], "parent");
        assert_eq!(payload["role_id"], "role");
        assert_eq!(payload["phase"], "interrupted");
        assert_eq!(payload["execution_id"], "execution");
        assert!(payload.get("prompt").is_none());
        assert_eq!(payload["model_request_id"], "request-id");
        assert!(payload.get("model_observation").is_none());
        assert!(!payload.to_string().contains("private-model-body"));
    }
}
