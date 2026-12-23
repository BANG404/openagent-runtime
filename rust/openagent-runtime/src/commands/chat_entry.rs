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
    Box::pin(submit_agent_input_with_guard(runtime, state, request, None))
        .await
        .map(|(submission, _)| submission)
}

pub(super) async fn submit_agent_input_with_guard(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    request: AgentInputRequest,
    mut queued_guard: Option<crate::state::ConversationRunGuard>,
) -> Result<(SubmissionOutcome, Option<ChatTurnOutcome>), String> {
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
                // The command can await a sandbox process before the model turn
                // starts. Keep Stop attached to this same submission throughout.
                let is_queued = queued_guard.is_some();
                let run_guard = if let Some(guard) = queued_guard.take() {
                    guard
                } else {
                    state
                        .conversation_run_locks
                        .try_acquire(&conv_id)
                        .await
                        .map_err(|_| {
                            "A chat run is already active for this conversation".to_string()
                        })?
                };
                let cancellation = Arc::new(crate::state::ChatCancellation::new());
                {
                    let mut flags = state.cancel_flags.lock().await;
                    if is_queued {
                        let memory = state.conversation_memory.lock().await.clone();
                        if let Some(memory) = memory {
                            if memory
                                .input_queue(conv_id.clone())
                                .await
                                .map_err(|error| error.to_string())?
                                .paused
                            {
                                cancellation.cancel();
                            }
                        }
                    }
                    flags.insert(conv_id.clone(), cancellation.clone());
                }
                if cancellation.is_cancelled() {
                    return Err("Queued command was stopped before startup".into());
                }
                state
                    .active_run_branches
                    .lock()
                    .await
                    .insert(conv_id.clone(), branch_id.clone());
                // Flow publications during command startup now belong to this
                // guarded turn. Seed the selected branch and carry its updated
                // flow into the model's normal checkpoint restoration.
                let command_head = if let Some(branch) = branch_id.as_deref() {
                    latest_plugin_branch_head(state, &conv_id, branch).await?
                } else {
                    parent_checkpoint_id.clone()
                };
                let initial = {
                    let memory = state.conversation_memory.lock().await;
                    if let (Some(memory), Some(head)) = (memory.as_ref(), command_head) {
                        memory
                            .get_checkpoint(head)
                            .await
                            .map_err(|error| error.to_string())?
                            .map(|(_, data)| data)
                    } else {
                        None
                    }
                };
                if let Some(data) = initial {
                    state
                        .conversation_snapshots
                        .lock()
                        .await
                        .insert(conv_id.clone(), data);
                } else {
                    state.conversation_snapshots.lock().await.remove(&conv_id);
                }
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
                let command_flow = state
                    .conversation_snapshots
                    .lock()
                    .await
                    .get(&conv_id)
                    .and_then(|data| data.flow.clone());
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
                        flow: command_flow,
                        display_text: Some(text),
                        run_guard: Some(run_guard),
                        cancellation: Some(cancellation),
                    },
                )
                .await
                .map(|outcome| (SubmissionOutcome::RunCompleted, Some(outcome)));
            }
            None => {}
        }
    }

    match resolved {
        ResolvedInput::Chat { text } => run_chat_input_with_options(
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
            queued_guard,
        )
        .await
        .map(|outcome| (SubmissionOutcome::RunCompleted, Some(outcome))),
        ResolvedInput::AgentCommand { command, .. } => match command {
            AgentCommand::Compact => {
                let _guard = if let Some(guard) = queued_guard.take() {
                    guard
                } else {
                    state
                        .conversation_run_locks
                        .try_acquire(&conv_id)
                        .await
                        .map_err(|_| {
                            "A chat run is already active for this conversation".to_string()
                        })?
                };
                compact_conversation(runtime.as_ref(), state, conv_id, model_binding)
                    .await
                    .map(|changed| {
                        (
                            SubmissionOutcome::ImmediateCommand { command, changed },
                            None,
                        )
                    })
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
pub(crate) struct PluginAgentOptions {
    pub(crate) plugin_id: String,
    pub(crate) hidden: bool,
    pub(crate) flow: Option<crate::plugin_flow::FlowState>,
    /// The original slash input for a portable command. The package's stdout
    /// is the model prompt, while this value remains the user-visible record.
    pub(crate) display_text: Option<String>,
    pub(crate) run_guard: Option<crate::state::ConversationRunGuard>,
    pub(crate) cancellation: Option<Arc<crate::state::ChatCancellation>>,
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
    commands.retain(|command| {
        // A package command may be returned by an older adapter as either its
        // short id or its fully-qualified `<plugin>:<plugin>` alias. Keep the
        // same canonical route in every catalog consumer so a stale refresh
        // cannot create a second palette item.
        let name = command
            .plugin_id
            .as_deref()
            .map(|plugin_id| {
                if command.name == plugin_id || command.name == format!("{plugin_id}:{plugin_id}") {
                    plugin_id.to_string()
                } else {
                    command.name.clone()
                }
            })
            .unwrap_or_else(|| command.name.clone());
        names.insert(name)
    });
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_plugin_text_accepts_bare_and_parameterized_input() {
        assert!(validate_plugin_argument("demo", "optional_text", "").is_ok());
        assert!(validate_plugin_argument("demo", "optional_text", "pause").is_ok());
        assert!(validate_plugin_argument("demo", "required_text", "").is_err());
        assert!(validate_plugin_argument("demo", "none", "pause").is_err());
        assert_eq!(
            serde_json::to_value(openagent_protocol::CommandArgument::OptionalText).unwrap(),
            serde_json::json!("optional_text")
        );
    }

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
            plugin_i18n: None,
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

async fn run_plugin_chat_input(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    request: AgentInputRequest,
    options: PluginAgentOptions,
) -> Result<ChatTurnOutcome, String> {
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
        None,
    )
    .await
}

fn run_chat_input_with_options(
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
    queued_guard: Option<crate::state::ConversationRunGuard>,
) -> impl std::future::Future<Output = Result<ChatTurnOutcome, String>> + Send + '_ {
    // Construct the large turn future only when this small heap-backed future
    // is polled. Keeping it inline multiplies debug stack frames through input
    // routing before Rig can yield its first streamed item.
    Box::pin(async move {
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
        // A slash command is a user-selected turn on the active branch. Bridge
        // submissions are package-owned continuations and must keep background
        // child branches from moving the visible tip implicitly.
        let plugin_owned = plugin_options
            .as_ref()
            .is_some_and(|options| options.display_text.is_none());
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
            } else {
                Vec::new()
            },
            plugin_tags: Vec::new(),
        };
        let mut run_profile = child_run_profile(state, &conv_id).await;
        if queued_guard.is_some() {
            let cancellation = Arc::new(crate::state::ChatCancellation::new());
            let mut flags = state.cancel_flags.lock().await;
            let memory = state.conversation_memory.lock().await.clone();
            if let Some(memory) = memory {
                if memory
                    .input_queue(conv_id.clone())
                    .await
                    .map_err(|error| error.to_string())?
                    .paused
                {
                    cancellation.cancel();
                }
            }
            flags.insert(conv_id.clone(), cancellation.clone());
            run_profile.cancellation = Some(cancellation);
        }
        run_profile.run_guard = queued_guard;
        let (plugin_message, flow_override) = plugin_options
            .map(|options| {
                if options.run_guard.is_some() {
                    run_profile.run_guard = options.run_guard;
                }
                if options.cancellation.is_some() {
                    run_profile.cancellation = options.cancellation;
                }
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
            plugin_owned,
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
    })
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

/// One ordinary Agent turn seeded by a Runtime condition hook. Scheduling and
/// branch-head resolution happen under the same guard as user submissions.
pub(crate) async fn run_chat_hook_wake(
    runtime: Arc<OpenAgentRuntime>,
    conv_id: String,
    branch_id: Option<String>,
    parent_checkpoint_id: Option<String>,
    text: String,
    guard: crate::state::ConversationRunGuard,
    cancellation: Arc<crate::state::ChatCancellation>,
) -> Result<(), String> {
    let user_id = uuid::Uuid::new_v4().to_string();
    let user = ChatMessageRecord {
        id: user_id.clone(),
        conv_id: conv_id.clone(),
        checkpoint_id: None,
        role: "user".into(),
        content: text.clone(),
        items: None,
        aborted: false,
        timestamp: now_millis(),
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: vec![AgentMessageTag::HookWake],
        plugin_tags: Vec::new(),
    };
    send_chat_message_inner_with_profile(
        runtime.clone(),
        runtime.state(),
        conv_id,
        "condition_hook",
        text,
        parent_checkpoint_id,
        branch_id,
        Vec::new(),
        Vec::new(),
        None,
        BackendChatMessagePersistence {
            user_msg: Some(user),
            assistant_msg_id: Some(uuid::Uuid::new_v4().to_string()),
        },
        Some(user_id),
        None,
        None,
        ChatRunProfile {
            run_guard: Some(guard),
            cancellation: Some(cancellation),
            control_tag: Some(AgentMessageTag::HookWake),
            schedule_flash_agents: false,
            ..Default::default()
        },
    )
    .await
    .map(|_| ())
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
