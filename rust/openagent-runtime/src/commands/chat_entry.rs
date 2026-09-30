use super::*;
use openagent_protocol::{
    command_specs, resolve_input, AgentCommand, AgentInputRequest, CommandSpec, InputError,
    ResolvedInput, SubmissionOutcome,
};

pub(super) async fn submit_agent_input_impl(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    request: AgentInputRequest,
) -> Result<SubmissionOutcome, String> {
    let AgentInputRequest {
        conv_id,
        text,
        parent_checkpoint_id,
        branch_id,
        attachments: attachment_paths,
        contexts,
        model_binding,
        user_message_id,
        assistant_message_id,
    } = request;
    let resolved = resolve_input(&text).map_err(|error| error.to_string())?;

    // Portable plugin commands and flows are intentionally resolved after the
    // shared protocol parser: unknown slash tokens remain ordinary chat unless
    // an enabled installed plugin owns the namespaced name.
    if matches!(&resolved, ResolvedInput::Chat { .. }) {
        match resolve_plugin_invocation(state, &text).await? {
            Some(ResolvedPluginInvocation::Flow(flow)) => {
                return run_plugin_flow(
                    runtime,
                    state,
                    flow,
                    conv_id,
                    text,
                    parent_checkpoint_id,
                    branch_id,
                    attachment_paths,
                    contexts,
                    model_binding,
                    user_message_id,
                    assistant_message_id,
                )
                .await
                .map(|_| SubmissionOutcome::RunCompleted);
            }
            Some(ResolvedPluginInvocation::Command(plugin_command)) => {
                let payload = serde_json::to_vec(&serde_json::json!({
                    "conversation_id": &conv_id,
                    "plugin_id": &plugin_command.plugin_id,
                    "command": &plugin_command.name,
                    "argument": &plugin_command.argument_text,
                    "input": &text,
                }))
                .map_err(|error| error.to_string())?;
                let output = crate::terminal::run_automation_command(
                    &state.config,
                    &state.current_workspace,
                    state.process_sandbox.as_ref(),
                    Some(&plugin_command.process_policy),
                    &plugin_command.env,
                    &plugin_command.command,
                    &payload,
                    plugin_command.timeout_secs,
                )
                .await
                .map_err(|error| error.to_string())?;
                if output.exit_code != Some(0) {
                    let detail = if output.stderr.trim().is_empty() {
                        "plugin command failed".to_string()
                    } else {
                        output.stderr.trim().to_string()
                    };
                    return Err(detail);
                }
                let expanded = output.stdout.trim().to_string();
                if expanded.is_empty() {
                    return Err("plugin command returned an empty prompt".to_string());
                }
                return run_chat_input(
                    runtime,
                    state,
                    conv_id,
                    expanded,
                    parent_checkpoint_id,
                    branch_id,
                    attachment_paths,
                    contexts,
                    model_binding,
                    user_message_id,
                    assistant_message_id,
                )
                .await
                .map(|_| SubmissionOutcome::RunCompleted);
            }
            None => {}
        }
    }

    match resolved {
        ResolvedInput::Chat { text } => run_chat_input(
            runtime,
            state,
            conv_id,
            text,
            parent_checkpoint_id,
            branch_id,
            attachment_paths,
            contexts,
            model_binding,
            user_message_id,
            assistant_message_id,
        )
        .await
        .map(|_| SubmissionOutcome::RunCompleted),
        ResolvedInput::AgentCommand {
            command,
            argument,
            original_text,
        } => match command {
            AgentCommand::Compact => {
                compact_conversation(runtime.as_ref(), state, conv_id, model_binding)
                    .await
                    .map(|changed| SubmissionOutcome::ImmediateCommand { command, changed })
            }
            AgentCommand::Goal | AgentCommand::Graph => {
                let command_name = match command {
                    AgentCommand::Goal => "/goal",
                    AgentCommand::Graph => "/graph",
                    AgentCommand::Compact => unreachable!(),
                };
                // A published product package owns the capability whenever its
                // runtime-bound flow is installed. The standard package gets
                // the same short product command for compatibility, while the
                // Runtime only supplies the generic flow loop and checkpoint
                // mechanics. The local implementation remains a migration
                // fallback until the corresponding package is available.
                let builtin_id = command_name.trim_start_matches('/');
                if let Some(flow) =
                    resolve_installed_builtin_flow_invocation(state, builtin_id, &argument).await?
                {
                    return run_plugin_flow(
                        runtime,
                        state,
                        flow,
                        conv_id,
                        original_text,
                        parent_checkpoint_id,
                        branch_id,
                        attachment_paths,
                        contexts,
                        model_binding,
                        user_message_id,
                        assistant_message_id,
                    )
                    .await
                    .map(|_| SubmissionOutcome::RunCompleted);
                }
                let kind = crate::agent_plugins::builtin_plugin_for_command(command_name)
                    .filter(|plugin| {
                        matches!(
                            plugin.runtime,
                            crate::agent_plugins::BuiltinPluginRuntime::Goal
                                | crate::agent_plugins::BuiltinPluginRuntime::Graph
                        )
                    })
                    .map(|plugin| plugin.id.to_string())
                    .ok_or_else(|| format!("No builtin plugin owns the command {command_name}"))?;
                start_goal_or_graph_loop(
                    runtime,
                    state,
                    conv_id,
                    kind,
                    argument,
                    Some(original_text),
                    parent_checkpoint_id,
                    branch_id,
                    attachment_paths,
                    contexts,
                    model_binding,
                    user_message_id,
                    assistant_message_id,
                )
                .await
                .map(|_| SubmissionOutcome::RunCompleted)
            }
        },
        ResolvedInput::ClientAction { action, .. } => Err(format!(
            "slash command maps to a client action and cannot start an agent run: {action:?}"
        )),
    }
}

async fn resolve_installed_builtin_flow_invocation(
    state: &AppState,
    builtin_id: &str,
    argument_text: &str,
) -> Result<Option<ResolvedPluginFlow>, String> {
    let Some(roots) = state.agent_plugin_roots.as_ref() else {
        return Ok(None);
    };
    let enabled_plugins = state.config.lock().await.agent_plugins_enabled.clone();
    let launch = state.plugin_process_launch().await;
    let Some(flow) = crate::agent_plugins::resolve_installed_builtin_flow(
        &roots.packages,
        &roots.data,
        &enabled_plugins,
        &launch,
        builtin_id,
    )
    .await
    else {
        return Ok(None);
    };
    validate_plugin_argument(&flow.name, &flow.argument, argument_text)?;
    Ok(Some(ResolvedPluginFlow {
        flow,
        argument_text: argument_text.to_string(),
    }))
}

struct ResolvedPluginCommand {
    plugin_id: String,
    name: String,
    command: String,
    timeout_secs: u64,
    argument_text: String,
    env: Vec<(String, String)>,
    /// Resolved by the package loader at launch time; the terminal confines the
    /// command with this policy instead of the session profile.
    process_policy: crate::plugin_process_policy::PluginProcessPolicy,
}

struct ResolvedPluginFlow {
    flow: crate::agent_plugins::InstalledPluginFlow,
    argument_text: String,
}

/// A namespaced token an enabled package owns. The Runtime decides what
/// owning that name means; the package only declares it.
enum ResolvedPluginInvocation {
    Command(ResolvedPluginCommand),
    Flow(ResolvedPluginFlow),
}

async fn resolve_plugin_invocation(
    state: &AppState,
    input: &str,
) -> Result<Option<ResolvedPluginInvocation>, String> {
    let Some(without_slash) = input.strip_prefix('/') else {
        return Ok(None);
    };
    let token_end = without_slash
        .find(char::is_whitespace)
        .unwrap_or(without_slash.len());
    let name = without_slash[..token_end].to_ascii_lowercase();
    if name.is_empty() {
        return Ok(None);
    }
    let argument_text = without_slash[token_end..].trim().to_string();
    let Some(roots) = state.agent_plugin_roots.as_ref() else {
        return Ok(None);
    };
    let enabled_plugins = state.config.lock().await.agent_plugins_enabled.clone();
    let launch = state.plugin_process_launch().await;
    if let Some(command) = crate::agent_plugins::resolve_installed_plugin_command(
        &roots.packages,
        &roots.data,
        &enabled_plugins,
        &launch,
        &name,
    )
    .await
    {
        validate_plugin_argument(&name, &command.argument, &argument_text)?;
        return Ok(Some(ResolvedPluginInvocation::Command(
            ResolvedPluginCommand {
                plugin_id: command.plugin_id,
                name: command.name,
                command: command.command,
                timeout_secs: command.timeout_secs,
                argument_text,
                env: command.env,
                process_policy: command.process_policy,
            },
        )));
    }
    let Some(flow) = crate::agent_plugins::resolve_installed_plugin_flow(
        &roots.packages,
        &roots.data,
        &enabled_plugins,
        &launch,
        &name,
    )
    .await
    else {
        return Ok(None);
    };
    validate_plugin_argument(&name, &flow.argument, &argument_text)?;
    Ok(Some(ResolvedPluginInvocation::Flow(ResolvedPluginFlow {
        flow,
        argument_text,
    })))
}

fn validate_plugin_argument(name: &str, mode: &str, argument_text: &str) -> Result<(), String> {
    match mode {
        "required_text" if argument_text.is_empty() => {
            Err(format!("/{name} requires a text argument"))
        }
        "none" if !argument_text.is_empty() => Err(format!("/{name} does not accept an argument")),
        _ => Ok(()),
    }
}

/// One flow step response. The step returns the prompt for the next turn,
/// whether the flow is complete, and optionally the display projection of its
/// own state; the Runtime interprets nothing else, so a package owns its own
/// state schema and completion rule.
#[derive(serde::Deserialize)]
struct PluginFlowStep {
    prompt: String,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    state: Option<crate::goal::PluginFlowState>,
}

/// Run a package-declared flow. The Runtime owns the loop: it asks the step
/// for each turn's prompt, runs that turn, and stops when the step reports
/// completion, the turn is cancelled or interrupted, or the flow's declared
/// iteration limit is reached. Every decision inside the loop belongs to the
/// package, and its state lives under its own `PLUGIN_DATA`.
#[allow(clippy::too_many_arguments)]
async fn run_plugin_flow(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    invocation: ResolvedPluginFlow,
    conv_id: String,
    original_text: String,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    user_message_id: Option<String>,
    assistant_message_id: Option<String>,
) -> Result<(), String> {
    let ResolvedPluginFlow {
        flow,
        argument_text,
    } = invocation;
    let mut conv_id = conv_id;
    let mut parent_checkpoint_id = parent_checkpoint_id;
    let mut last_output = String::new();

    for iteration in 1..=flow.max_iterations {
        let payload = serde_json::to_vec(&serde_json::json!({
            "conversation_id": &conv_id,
            "plugin_id": &flow.plugin_id,
            "flow_id": &flow.flow_id,
            "iteration": iteration,
            "argument": &argument_text,
            "input": &original_text,
            "last_output": &last_output,
        }))
        .map_err(|error| error.to_string())?;
        let output = crate::terminal::run_automation_command(
            &state.config,
            &state.current_workspace,
            state.process_sandbox.as_ref(),
            Some(&flow.process_policy),
            &flow.env,
            &flow.step,
            &payload,
            flow.timeout_secs,
        )
        .await
        .map_err(|error| error.to_string())?;
        if output.exit_code != Some(0) {
            return Err(if output.stderr.trim().is_empty() {
                "plugin flow step failed".to_string()
            } else {
                output.stderr.trim().to_string()
            });
        }
        let step: PluginFlowStep = serde_json::from_str(output.stdout.trim())
            .map_err(|error| format!("plugin flow step returned invalid JSON: {error}"))?;
        let prompt = step.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("plugin flow step returned an empty prompt".to_string());
        }

        // The Runtime stamps its own identity onto the projection so a package
        // cannot present itself as another package's flow.
        let flow_override = step.state.clone().map(|mut plugin_state| {
            plugin_state.plugin_id = flow.plugin_id.clone();
            plugin_state.flow_id = flow.flow_id.clone();
            crate::goal::FlowState::Plugin(plugin_state)
        });
        if let Some(flow_state) = flow_override.clone() {
            super::goals::emit_goal_run_updated(state, &conv_id, "plugin-flow", flow_state);
        }

        // The step reports completion from the state the previous turn left
        // behind, so the flow ends here rather than spending a turn on a prompt
        // that can only wind down. The first iteration always runs: a flow must
        // produce at least one turn.
        if step.done && iteration > 1 {
            break;
        }

        let first = iteration == 1;
        let user_msg_id = if first {
            user_message_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let assistant_msg_id = super::goals::flow_iteration_assistant_message_id(
            first,
            assistant_message_id.as_deref(),
        );
        let display_user_msg = first.then(|| ChatMessageRecord {
            id: user_msg_id.clone(),
            conv_id: conv_id.clone(),
            checkpoint_id: None,
            role: "user".to_string(),
            content: prompt.clone(),
            items: None,
            aborted: false,
            timestamp: now_millis(),
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: Vec::new(),
            plugin_tags: Vec::new(),
        });
        if !first {
            super::goals::emit_goal_iteration_started(
                state,
                &conv_id,
                "plugin-flow",
                iteration,
                &prompt,
                &user_msg_id,
                &assistant_msg_id,
            );
        }

        let outcome = send_chat_message_inner(
            runtime.clone(),
            state,
            conv_id.clone(),
            "plugin-flow",
            prompt,
            parent_checkpoint_id.clone(),
            branch_id.clone(),
            if first {
                attachment_paths.clone()
            } else {
                Vec::new()
            },
            if first { contexts.clone() } else { Vec::new() },
            model_binding.clone(),
            BackendChatMessagePersistence {
                user_msg: display_user_msg,
                assistant_msg_id: Some(assistant_msg_id),
            },
            Some(user_msg_id),
            flow_override,
            None,
        )
        .await?;
        conv_id = outcome.conv_id.clone();
        last_output = outcome.persisted_response.clone();
        if outcome.was_cancelled || outcome.interrupted || outcome.stream_error.is_some() {
            break;
        }
        parent_checkpoint_id = super::goals::latest_checkpoint_id(state, &conv_id).await;
    }
    Ok(())
}

/// Resolve the command catalog against the currently installed and enabled
/// portable plugins. Builtin commands remain sourced from the protocol crate.
pub async fn agent_commands_for_state(state: &AppState) -> Vec<CommandSpec> {
    let config = state.config.lock().await.clone();
    let mut commands = command_specs();
    crate::agent_plugins::retain_enabled_commands(&mut commands, &config);
    let Some(roots) = state.agent_plugin_roots.as_ref() else {
        return commands;
    };
    let enabled_plugins = config.agent_plugins_enabled.clone();
    commands.extend(
        crate::agent_plugins::installed_plugin_command_specs(
            &roots.packages,
            &roots.data,
            &enabled_plugins,
        )
        .await,
    );
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_disabled_builtin_plugin_commands_through_the_registry() {
        let mut config = Config::default();
        config
            .agent_plugins_enabled
            .insert("goal".to_string(), false);
        config
            .agent_plugins_enabled
            .insert("graph".to_string(), true);
        let mut commands = command_specs();
        crate::agent_plugins::retain_enabled_commands(&mut commands, &config);
        assert!(!commands.iter().any(|command| command.name == "goal"));
        assert!(commands.iter().any(|command| command.name == "graph"));
        assert!(commands.iter().any(|command| command.name == "compact"));
    }

    #[test]
    fn registry_ownership_hides_commands_with_a_stale_descriptor() {
        let mut config = Config::default();
        config
            .agent_plugins_enabled
            .insert("goal".to_string(), false);
        // A descriptor that lost its owner tag must still be gated by the
        // registry entry that owns the command name.
        let mut commands = vec![CommandSpec {
            name: "goal".to_string(),
            owner: openagent_protocol::CommandOwner::Runtime,
            argument: openagent_protocol::CommandArgument::RequiredText,
            label_key: String::new(),
            description_key: String::new(),
            plugin_id: None,
            label: None,
            description: None,
        }];
        crate::agent_plugins::retain_enabled_commands(&mut commands, &config);
        assert!(commands.is_empty());
    }
}

/// Side-effect-free parser endpoint for adapter contract tests.
pub fn resolve_agent_input_text(text: String) -> Result<ResolvedInput, InputError> {
    resolve_input(&text)
}

async fn run_chat_input(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    text: String,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    user_message_id: Option<String>,
    assistant_message_id: Option<String>,
) -> Result<(), String> {
    let continuation_conv_id = conv_id.clone();
    let user_msg_id = user_message_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let user_msg = ChatMessageRecord {
        id: user_msg_id.clone(),
        conv_id: conv_id.clone(),
        checkpoint_id: None,
        role: "user".to_string(),
        content: text.clone(),
        items: None,
        aborted: false,
        timestamp: now_millis(),
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: if text.starts_with("[chat_group:") {
            vec![crate::checkpoint::AgentMessageTag::ChatGroupMention]
        } else {
            Vec::new()
        },
        plugin_tags: Vec::new(),
    };
    let is_chat_group_wake = text.starts_with("[chat_group:");

    // Group wake tasks are spawned after the sender's tool call returns. A
    // parent cancellation can therefore race with this submission. Bind the
    // wake to a freshly registered child cancellation so an already-cancelled
    // parent is inherited instead of being cleared by the ordinary turn reset.
    let run_profile = if is_chat_group_wake {
        group_wake_run_profile(state, &conv_id).await
    } else {
        ChatRunProfile::default()
    };

    let outcome = send_chat_message_inner_with_profile(
        runtime.clone(),
        state,
        conv_id,
        "chat",
        text,
        parent_checkpoint_id,
        branch_id,
        attachment_paths,
        contexts,
        model_binding,
        BackendChatMessagePersistence {
            user_msg: Some(user_msg),
            assistant_msg_id: Some(
                assistant_message_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
        },
        Some(user_msg_id),
        None,
        None,
        run_profile,
    )
    .await?;

    // Continue a Goal created by ordinary chat after the current run guard is released.
    crate::commands::continue_running_goal_after_chat(
        runtime,
        state,
        continuation_conv_id,
        outcome.persisted_response,
    )
    .await
}

async fn group_wake_run_profile(state: &AppState, conv_id: &str) -> ChatRunProfile {
    let parent_conv_id = {
        let memory = state.conversation_memory.lock().await;
        let Some(memory) = memory.as_ref() else {
            return ChatRunProfile::default();
        };
        memory
            .get_conversation(conv_id.to_string())
            .await
            .ok()
            .flatten()
            .and_then(|conversation| conversation.parent_conv_id)
    };

    let Some(parent_conv_id) = parent_conv_id else {
        return ChatRunProfile::default();
    };

    ChatRunProfile {
        parent_conv_id: Some(parent_conv_id),
        ..ChatRunProfile::default()
    }
}

/// Start a real, isolated conversation that exercises the boundary between a
/// completed tool result and the next agent completion request.
pub async fn create_context_compaction_diagnostic(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
) -> Result<String, String> {
    let conv_id = uuid::Uuid::new_v4().to_string();
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let now = now_secs();
    {
        let mem = state.conversation_memory.lock().await;
        if let Some(cm) = mem.as_ref() {
            cm.create_conversation(ConversationMeta {
                id: conv_id.clone(),
                title: "Context compaction diagnostic".to_string(),
                workspace,
                created_at: now,
                updated_at: now,
                pinned: false,
                is_last_active: false,
                parent_conv_id: None,
                compacted_from_conv_id: None,
                flow_kind: Some("debug_context_compaction".to_string()),
                flow_status: Some("running".to_string()),
                role_id: None,
            })
            .await
            .map_err(|error| error.to_string())?;
        }
    }

    let prompt = "Development diagnostic: call one read-only tool first. Do not modify files and do not ask the user a question. After receiving its result, continue with a concise explanation of what the tool returned.".to_string();
    let user_msg_id = uuid::Uuid::new_v4().to_string();
    let user_msg = ChatMessageRecord {
        id: user_msg_id.clone(),
        conv_id: conv_id.clone(),
        checkpoint_id: None,
        role: "user".to_string(),
        content: prompt.clone(),
        items: None,
        aborted: false,
        timestamp: now_millis(),
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: Vec::new(),
        plugin_tags: Vec::new(),
    };
    let runtime_for_task = runtime;
    let conv_id_for_task = conv_id.clone();
    tokio::spawn(async move {
        let state = runtime_for_task.state();
        if let Err(error) = send_chat_message_inner(
            runtime_for_task.clone(),
            &state,
            conv_id_for_task.clone(),
            "debug_context_compaction",
            prompt,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            BackendChatMessagePersistence {
                user_msg: Some(user_msg),
                assistant_msg_id: Some(uuid::Uuid::new_v4().to_string()),
            },
            Some(user_msg_id),
            None,
            // The explicit instruction above keeps this read-only. Auto is
            // deliberate here: Required would also force tools on the
            // post-compaction continuation request and prevent a final answer.
            Some(ToolChoice::Auto),
        )
        .await
        {
            tracing::warn!(%error, conv_id = %conv_id_for_task, "context compaction diagnostic failed");
            state
                .events
                .emit(
                    "chat-done",
                    serde_json::json!({ "conv_id": conv_id_for_task, "error": error }),
                )
                .ok();
        }
    });
    Ok(conv_id)
}

#[derive(Serialize)]
pub struct ChatGroupConversationDiagnostic {
    pub conv_id: String,
    pub checkpoint_id: String,
    pub group_id: String,
    pub title: String,
}

/// Seed an isolated conversation whose durable transcript already contains a
/// completed chat-group tool round. Debug-only: the group is registered through
/// the product tool and the checkpoint is written in the canonical shape, so
/// the chat-group sidebar and its scope reader can be verified without a
/// provider run and without committing a database fixture.
pub async fn create_chat_group_conversation_diagnostic(
    state: &AppState,
) -> Result<ChatGroupConversationDiagnostic, String> {
    let conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let title = "Chat group sidebar diagnostic".to_string();
    let group_title = "Diagnostic group".to_string();
    let group_message =
        "Deterministic first message recorded by the chat-group diagnostic.".to_string();

    let started = crate::sub_agent::ChatGroupStartTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        runtime_handle: state.runtime_handle.clone(),
        conversation_memory: state.conversation_memory.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        crate::sub_agent::ChatGroupStartArgs {
            title: group_title.clone(),
            roles: Vec::new(),
            content: group_message.clone(),
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    let group_id = started.group.id.clone();
    let tool_result = serde_json::to_string(&started).map_err(|error| error.to_string())?;

    let now = now_millis();
    let tool_call_id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let prompt = format!(
        "Start a collaboration group titled \"{group_title}\" and record its first message."
    );
    let message = |role: &str, content: Vec<SerializableContent>| CheckpointMessage {
        id: uuid::Uuid::new_v4().to_string(),
        role: role.to_string(),
        content,
        items: None,
        status: crate::checkpoint::CheckpointMessageStatus::Completed,
        timestamp: now,
        first_token_at: None,
        completed_at: Some(now),
        tags: Vec::new(),
        plugin_tags: Vec::new(),
        plugin_user_visible: true,
        plugin_model_visible: true,
        metadata: None,
    };
    let data = CheckpointData {
        messages: vec![
            message("user", vec![SerializableContent::Text { text: prompt }]),
            CheckpointMessage {
                id: assistant_message_id.clone(),
                first_token_at: Some(now),
                content: vec![SerializableContent::ToolUse {
                    id: tool_call_id.clone(),
                    call_id: None,
                    name: "chat_group_start".to_string(),
                    input: serde_json::json!({
                        "title": group_title,
                        "content": group_message,
                    }),
                    signature: None,
                    additional_params: None,
                }],
                ..message("assistant", Vec::new())
            },
            message(
                "user",
                vec![SerializableContent::ToolResult {
                    tool_use_id: tool_call_id,
                    call_id: None,
                    content: vec![rig::message::ToolResultContent::text(tool_result)],
                }],
            ),
        ],
        file_change_ids: Vec::new(),
        phase: Some(CheckpointPhase::FinalCompleted),
        flow: None,
    };
    let turn = checkpoint_turn_metadata(
        &data.messages,
        Some(&assistant_message_id),
        CheckpointPhase::FinalCompleted,
        now,
    );
    let metadata = serde_json::to_string(&CheckpointMetadataFields {
        step: 1,
        tools_used: vec!["chat_group_start".to_string()],
        turn,
    })
    .map_err(|error| error.to_string())?;
    let checkpoint_id = uuid::Uuid::new_v4().to_string();
    let memory = state.conversation_memory.lock().await;
    let store = memory
        .as_ref()
        .ok_or_else(|| "Conversation storage is unavailable".to_string())?;
    store
        .create_conversation(ConversationMeta {
            id: conv_id.clone(),
            title: title.clone(),
            workspace,
            created_at: now_secs(),
            updated_at: now_secs(),
            pinned: false,
            is_last_active: false,
            parent_conv_id: None,
            compacted_from_conv_id: None,
            flow_kind: Some("debug_chat_group".to_string()),
            flow_status: Some("completed".to_string()),
            role_id: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    store
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: conv_id.clone(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now_secs(),
            updated_at: now_secs(),
        })
        .await
        .map_err(|error| error.to_string())?;
    store
        .create_checkpoint(
            conv_id.clone(),
            checkpoint_id.clone(),
            None,
            metadata,
            &data,
        )
        .await
        .map_err(|error| error.to_string())?;
    store
        .set_branch_head(branch_id, checkpoint_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    store
        .set_active_branch_tip(conv_id.clone(), checkpoint_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(ChatGroupConversationDiagnostic {
        conv_id,
        checkpoint_id,
        group_id,
        title,
    })
}
