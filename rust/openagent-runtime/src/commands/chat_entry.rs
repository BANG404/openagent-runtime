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
                let kind = match command {
                    AgentCommand::Goal => "goal",
                    AgentCommand::Graph => "graph",
                    AgentCommand::Compact => unreachable!(),
                };
                start_goal_or_graph_loop(
                    runtime,
                    state,
                    conv_id,
                    kind.to_string(),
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

/// Exposes the canonical command catalog to UI and SDK adapters.
pub fn agent_commands() -> Vec<CommandSpec> {
    command_specs()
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
            persist_assistant: true,
        },
        Some(user_msg_id),
        None,
        if is_chat_group_wake {
            Some(ToolChoice::Required)
        } else {
            None
        },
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
                persist_assistant: true,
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
