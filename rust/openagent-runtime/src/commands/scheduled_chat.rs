use super::*;

pub(crate) async fn scheduled_chat_hook_target(
    state: &AppState,
    conv_id: &str,
) -> Result<ConversationMeta, String> {
    let conversation = {
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .ok_or("Conversation storage is unavailable")?
            .get_conversation(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("Unknown scheduled chat hook conversation: {conv_id}"))?
    };
    if state.current_workspace.lock().await.as_deref() != Some(conversation.workspace.as_str()) {
        return Err("Scheduled chat hook conversation belongs to a different workspace".into());
    }
    Ok(conversation)
}

pub async fn run_background_chat_hook(
    runtime: Arc<OpenAgentRuntime>,
    conv_id: Option<String>,
    role_id: Option<String>,
    text: String,
) -> Result<BackgroundChatHookResult, String> {
    let state = runtime.state();
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let now = now_secs();

    let (target_conv_id, is_new) = if let Some(id) = conv_id.filter(|id| !id.trim().is_empty()) {
        (id, false)
    } else {
        (uuid::Uuid::new_v4().to_string(), true)
    };

    // Resolve routing only after the preceding turn has committed its head.
    let guard = state.conversation_run_locks.acquire(&target_conv_id).await;
    let target = if is_new {
        None
    } else {
        Some(scheduled_chat_hook_target(state, &target_conv_id).await?)
    };
    let (parent_checkpoint_id, branch_id) = {
        let memory = state.conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or("Conversation storage is unavailable")?;
        if is_new {
            (None, None)
        } else {
            let parent = memory
                .get_active_branch_tip(target_conv_id.clone())
                .await
                .map_err(|error| error.to_string())?;
            let branches = memory
                .get_branches(target_conv_id.clone())
                .await
                .map_err(|error| error.to_string())?;
            let mut selected = branches.iter().filter(|branch| {
                branch.head_checkpoint_id == parent
                    && (parent.is_some() || branch.parent_branch_id.is_none())
            });
            let branch_id = if branches.is_empty() {
                None
            } else {
                Some(
                    selected
                        .next()
                        .ok_or("Scheduled chat hook selected branch was not found")?
                        .id
                        .clone(),
                )
            };
            if selected.next().is_some() {
                return Err("Scheduled chat hook selected branch is ambiguous".into());
            }
            if let Some((_, snapshot)) = memory
                .get_interrupt_resume_checkpoint(target_conv_id.clone(), branch_id.clone())
                .await
                .map_err(|error| error.to_string())?
            {
                if snapshot.phase == Some(CheckpointPhase::Interrupted) {
                    return Err(
                        "Scheduled chat hook is waiting for the interrupted turn to be resolved"
                            .into(),
                    );
                }
            }
            if let Some(role_id) = role_id.clone() {
                memory
                    .set_conversation_role(target_conv_id.clone(), Some(role_id))
                    .await
                    .map_err(|error| error.to_string())?;
            }
            (parent, branch_id)
        }
    };

    let user_msg_id = uuid::Uuid::new_v4().to_string();
    let assistant_msg_id = uuid::Uuid::new_v4().to_string();
    let title: String = text.chars().take(48).collect();
    let message_timestamp = now_millis();
    let user_msg = ChatMessageRecord {
        id: user_msg_id.clone(),
        conv_id: target_conv_id.clone(),
        checkpoint_id: None,
        role: "user".to_string(),
        content: text.clone(),
        items: None,
        aborted: false,
        timestamp: message_timestamp,
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: Vec::new(),
        plugin_tags: Vec::new(),
    };
    {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            if is_new {
                cm.create_conversation(ConversationMeta {
                    id: target_conv_id.clone(),
                    title: if title.is_empty() {
                        "Scheduled chat".to_string()
                    } else {
                        title.clone()
                    },
                    workspace: workspace.clone(),
                    created_at: now,
                    updated_at: now,
                    pinned: false,
                    is_last_active: false,
                    parent_conv_id: None,
                    compacted_from_conv_id: None,
                    flow_kind: None,
                    flow_status: None,
                    role_id: role_id.clone(),
                })
                .await
                .map_err(|e| e.to_string())?;
            }
        }
    }

    emit_chat_run_started(
        state,
        &target_conv_id,
        &text,
        &user_msg_id,
        &assistant_msg_id,
        "hook",
        is_new,
    )
    .await?;

    crate::model::scope_model_backends(
        state.model_backends.clone(),
        send_chat_message_inner_with_profile(
            runtime.clone(),
            state,
            target_conv_id.clone(),
            "hook",
            text,
            parent_checkpoint_id,
            branch_id,
            Vec::new(),
            Vec::new(),
            None,
            BackendChatMessagePersistence {
                user_msg: Some(user_msg),
                assistant_msg_id: Some(assistant_msg_id),
            },
            Some(user_msg_id),
            None,
            None,
            ChatRunProfile {
                run_guard: Some(guard),
                parent_conv_id: target.and_then(|conversation| conversation.parent_conv_id),
                schedule_flash_agents: false,
                ..Default::default()
            },
        ),
    )
    .await?;
    let conversation_title = {
        let mem = state.conversation_memory.lock().await;
        if let Some(cm) = mem.as_ref() {
            cm.get_conversation(target_conv_id.clone())
                .await
                .ok()
                .flatten()
                .map(|conversation| conversation.title)
                .unwrap_or(title)
        } else {
            title
        }
    };
    Ok(BackgroundChatHookResult {
        conv_id: target_conv_id,
        title: conversation_title,
        triggered_at: now_secs(),
    })
}
