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

    // Portable plugin commands are resolved after the shared protocol parser:
    // unknown slash tokens remain ordinary chat unless an enabled installed
    // plugin owns the name.
    if matches!(&resolved, ResolvedInput::Chat { .. }) {
        match resolve_plugin_invocation(state, &text).await? {
            Some(ResolvedPluginInvocation::Command(plugin_command)) => {
                let payload = serde_json::to_vec(&serde_json::json!({
                    "conversation_id": &conv_id,
                    "branch_id": &branch_id,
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
                // A package command may persist its initial projection before
                // returning the model prompt. Resolve the branch head again so
                // the first turn restores that projection instead of using the
                // stale head captured when the slash command was submitted.
                let parent_checkpoint_id = if let Some(branch_id) = branch_id.as_deref() {
                    latest_plugin_branch_head(state, &conv_id, branch_id)
                        .await?
                        .or(parent_checkpoint_id)
                } else {
                    parent_checkpoint_id
                };
                return run_plugin_chat_input(
                    runtime,
                    state,
                    AgentInputRequest {
                        conv_id,
                        text: expanded,
                        parent_checkpoint_id,
                        branch_id,
                        attachments: attachment_paths,
                        contexts,
                        model_binding,
                        user_message_id,
                        assistant_message_id,
                    },
                    PluginAgentOptions {
                        plugin_id: plugin_command.plugin_id,
                        hidden: true,
                        flow: None,
                        display_text: Some(text),
                    },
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
        ResolvedInput::AgentCommand { command, .. } => match command {
            AgentCommand::Compact => {
                compact_conversation(runtime.as_ref(), state, conv_id, model_binding)
                    .await
                    .map(|changed| SubmissionOutcome::ImmediateCommand { command, changed })
            }
        },
        ResolvedInput::ClientAction { action, .. } => Err(format!(
            "slash command maps to a client action and cannot start an agent run: {action:?}"
        )),
    }
}

async fn latest_plugin_branch_head(
    state: &AppState,
    conv_id: &str,
    branch_id: &str,
) -> Result<Option<String>, String> {
    let memory = state.conversation_memory.lock().await;
    let Some(memory) = memory.as_ref() else {
        return Err("conversation storage is unavailable".to_string());
    };
    memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|branch| branch.id == branch_id)
        .map(|branch| branch.head_checkpoint_id)
        .ok_or_else(|| "plugin command branch was not found".to_string())
}

/// A package-owned wake request. The Runtime does not interpret the package's
/// state or schedule its loop; it only applies generic message visibility and
/// checkpoint projection while executing one ordinary Agent turn.
#[derive(Clone, Debug)]
pub(crate) struct PluginAgentOptions {
    pub(crate) plugin_id: String,
    pub(crate) hidden: bool,
    pub(crate) flow: Option<crate::plugin_flow::FlowState>,
    /// The original slash input for a portable command. The package's stdout
    /// is the model prompt, while this value remains the user-visible record.
    pub(crate) display_text: Option<String>,
}

pub(crate) async fn submit_plugin_agent_input_impl(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    request: AgentInputRequest,
    options: PluginAgentOptions,
) -> Result<SubmissionOutcome, String> {
    if options.plugin_id.trim().is_empty() {
        return Err("plugin agent request requires plugin identity".to_string());
    }
    run_plugin_chat_input(runtime, state, request, options)
        .await
        .map(|_| SubmissionOutcome::RunCompleted)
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

/// A namespaced token an enabled package owns. The Runtime decides what
/// owning that name means; the package only declares it.
enum ResolvedPluginInvocation {
    Command(ResolvedPluginCommand),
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
    let config = state.config.lock().await.clone();
    let enabled_plugins = crate::agent_plugins::enabled_plugin_map(&config);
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
    Ok(None)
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

/// Resolve the command catalog against the currently installed and enabled
/// portable plugins. Builtin commands remain sourced from the protocol crate.
pub async fn agent_commands_for_state(state: &AppState) -> Vec<CommandSpec> {
    let config = state.config.lock().await.clone();
    let mut commands = command_specs();
    crate::agent_plugins::retain_enabled_commands(&mut commands, &config);
    let Some(roots) = state.agent_plugin_roots.as_ref() else {
        return commands;
    };
    let enabled_plugins = crate::agent_plugins::enabled_plugin_map(&config);
    commands.extend(
        crate::agent_plugins::installed_plugin_command_specs(
            &roots.packages,
            &roots.data,
            &enabled_plugins,
        )
        .await,
    );
    let mut names = std::collections::BTreeSet::new();
    commands.retain(|command| names.insert(command.name.clone()));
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
        // Package commands are contributed by installed plugins. The protocol
        // catalog contains only host-owned commands, so a package can never
        // be duplicated by a built-in Goal/Graph entry.
        assert!(!commands.iter().any(|command| command.name == "goal"));
        assert!(!commands.iter().any(|command| command.name == "graph"));
        assert!(commands.iter().any(|command| command.name == "compact"));
    }

    #[test]
    fn plugin_enablement_hides_commands_with_a_stale_descriptor() {
        let mut config = Config::default();
        config
            .agent_plugins_enabled
            .insert("demo".to_string(), false);
        let mut commands = vec![CommandSpec {
            name: "demo:run".to_string(),
            owner: openagent_protocol::CommandOwner::Runtime,
            argument: openagent_protocol::CommandArgument::RequiredText,
            label_key: String::new(),
            description_key: String::new(),
            plugin_id: Some("demo".to_string()),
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
    run_chat_input_with_options(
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
        None,
    )
    .await
}

async fn run_plugin_chat_input(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    request: AgentInputRequest,
    options: PluginAgentOptions,
) -> Result<(), String> {
    run_chat_input_with_options(
        runtime,
        state,
        request.conv_id,
        request.text,
        request.parent_checkpoint_id,
        request.branch_id,
        request.attachments,
        request.contexts,
        request.model_binding,
        request.user_message_id,
        request.assistant_message_id,
        Some(options),
    )
    .await
}

async fn run_chat_input_with_options(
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
    plugin_options: Option<PluginAgentOptions>,
) -> Result<(), String> {
    let user_msg_id = user_message_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let display_text = plugin_options
        .as_ref()
        .and_then(|options| options.display_text.clone())
        .unwrap_or_else(|| text.clone());
    let display_is_plugin_command = plugin_options
        .as_ref()
        .filter(|options| options.display_text.is_some())
        .is_some();
    let user_msg = ChatMessageRecord {
        id: user_msg_id.clone(),
        conv_id: conv_id.clone(),
        checkpoint_id: None,
        role: "user".to_string(),
        content: display_text,
        items: None,
        aborted: false,
        timestamp: now_millis(),
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: if display_is_plugin_command {
            vec![crate::checkpoint::AgentMessageTag::PluginCommandInput]
        } else if text.starts_with("[chat_group:") {
            vec![crate::checkpoint::AgentMessageTag::ChatGroupMention]
        } else {
            Vec::new()
        },
        plugin_tags: Vec::new(),
    };
    let run_profile = child_run_profile(state, &conv_id).await;
    let (plugin_message, flow_override) = plugin_options
        .map(|options| {
            (
                options.hidden.then(|| PluginMessageProfile {
                    tag: format!("plugin:{}:control", options.plugin_id),
                    user_visible: false,
                    model_visible: true,
                }),
                options.flow,
            )
        })
        .unwrap_or((None, None));
    let run_profile = ChatRunProfile {
        plugin_message,
        ..run_profile
    };

    send_chat_message_inner_with_profile(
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
        flow_override,
        None,
        run_profile,
    )
    .await
    .map(|_| ())
}

async fn child_run_profile(state: &AppState, conv_id: &str) -> ChatRunProfile {
    // The persisted conversation parent is the single source of truth for
    // inherited cancellation. Plugins create that relationship through
    // conversation.create before calling agent.wake.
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

    let started = super::start_chat_group(
        state,
        group_title.clone(),
        Vec::new(),
        group_message.clone(),
    )
    .await?;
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
                    meta: None,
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
