use super::*;

#[cfg(test)]
pub(super) mod tests;

pub async fn get_conversations(
    state: &AppState,
    workspace: Option<String>,
) -> Result<Vec<ConversationMeta>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_conversations(workspace)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(Vec::new())
    }
}

pub async fn get_conversation_page(
    state: &AppState,
    workspace: Option<String>,
    cursor: Option<ConversationPageCursor>,
    limit: usize,
    search_query: Option<String>,
    filter_by_role: Option<bool>,
    role_id: Option<String>,
) -> Result<ConversationPage, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_conversation_page(
            workspace,
            cursor,
            limit.clamp(1, 100),
            search_query,
            filter_by_role.unwrap_or(false),
            role_id,
        )
        .await
        .map_err(|error| error.to_string())
    } else {
        Ok(ConversationPage {
            items: Vec::new(),
            next_cursor: None,
        })
    }
}

pub async fn get_conversation_meta(
    state: &AppState,
    conv_id: String,
) -> Result<Option<ConversationMeta>, String> {
    let mem = state.conversation_memory.lock().await;
    match mem.as_ref() {
        Some(cm) => cm
            .get_conversation(conv_id)
            .await
            .map_err(|error| error.to_string()),
        None => Ok(None),
    }
}

pub async fn get_child_conversations(
    state: &AppState,
    parent_conv_id: String,
    workspace: Option<String>,
) -> Result<Vec<ConversationMeta>, String> {
    let mem = state.conversation_memory.lock().await;
    match mem.as_ref() {
        Some(cm) => cm
            .get_child_conversations(parent_conv_id, workspace)
            .await
            .map_err(|error| error.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn create_conversation(
    state: &AppState,
    id: String,
    title: String,
    workspace: String,
    parent_conv_id: Option<String>,
    role_id: Option<String>,
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        let now = now_secs();
        cm.create_active_conversation(ConversationMeta {
            id,
            title,
            workspace,
            created_at: now,
            updated_at: now,
            pinned: false,
            is_last_active: true,
            parent_conv_id,
            compacted_from_conv_id: None,
            flow_kind: None,
            flow_status: None,
            role_id,
        })
        .await
        .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

pub async fn update_conversation(
    state: &AppState,
    conv_id: String,
    patch: ConvPatch,
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.update_conversation(conv_id, patch)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

pub async fn create_branch(
    state: &AppState,
    id: String,
    conv_id: String,
    parent_branch_id: Option<String>,
    forked_from_checkpoint_id: Option<String>,
    forked_from_message_id: Option<String>,
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(cm) = mem.as_ref() {
        let now = now_secs();
        cm.create_branch(BranchMeta {
            id,
            conv_id,
            parent_branch_id,
            forked_from_checkpoint_id,
            forked_from_message_id,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

pub async fn get_branches(state: &AppState, conv_id: String) -> Result<Vec<BranchMeta>, String> {
    let mem = state.conversation_memory.lock().await;
    match mem.as_ref() {
        Some(cm) => cm.get_branches(conv_id).await.map_err(|e| e.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn set_branch_head(
    state: &AppState,
    branch_id: String,
    checkpoint_id: String,
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    match mem.as_ref() {
        Some(cm) => cm
            .set_branch_head(branch_id, checkpoint_id)
            .await
            .map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

pub async fn set_active_branch_tip(
    state: &AppState,
    conv_id: String,
    checkpoint_id: String,
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.set_active_branch_tip(conv_id, checkpoint_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

pub async fn get_active_branch_tip(
    state: &AppState,
    conv_id: String,
) -> Result<Option<String>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_active_branch_tip(conv_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(None)
    }
}

pub async fn delete_conversation(state: &AppState, conv_id: String) -> Result<(), String> {
    state.conversation_histories.lock().await.remove(&conv_id);
    state.conversation_snapshots.lock().await.remove(&conv_id);
    state.session_ids.lock().await.remove(&conv_id);
    state.title_versions.lock().await.remove(&conv_id);
    if let Some(task) = state.title_tasks.lock().await.remove(&conv_id) {
        task.abort();
    }
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.delete_conversation(conv_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

pub async fn export_conversation_trace(
    state: &AppState,
    conv_id: String,
) -> Result<String, String> {
    let memory = state
        .conversation_memory
        .lock()
        .await
        .clone()
        .ok_or("Conversation storage unavailable")?;
    memory
        .export_conversation_trace(conv_id)
        .await
        .map_err(|error| error.to_string())
}

pub async fn get_task_traces(
    state: &AppState,
    cursor: Option<crate::checkpoint::TaskTraceCursor>,
    limit: Option<usize>,
) -> Result<crate::checkpoint::TaskTracePage, String> {
    let memory = state.conversation_memory.lock().await.clone();
    if let Some(cm) = memory {
        cm.get_task_traces(cursor, limit.unwrap_or(100))
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(crate::checkpoint::TaskTracePage {
            items: Vec::new(),
            next_cursor: None,
        })
    }
}

pub async fn get_task_trace(state: &AppState, id: String) -> Result<Option<TaskTrace>, String> {
    let memory = state.conversation_memory.lock().await.clone();
    match memory {
        Some(cm) => cm.get_task_trace(id).await.map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

pub async fn get_chat_task_usages(
    state: &AppState,
    conv_id: String,
) -> Result<Vec<ChatTaskUsage>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_chat_task_usages(conv_id)
            .await
            .map_err(|error| error.to_string())
    } else {
        Ok(Vec::new())
    }
}

// ─── Checkpoint Commands ──────────────────────────────────────────────────────

pub async fn get_latest_checkpoint(
    state: &AppState,
    conv_id: String,
) -> Result<Option<crate::checkpoint::CheckpointMeta>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        let result = cm
            .get_latest_checkpoint(conv_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.map(|(meta, _)| meta))
    } else {
        Ok(None)
    }
}

pub async fn get_checkpoint_metas(
    state: &AppState,
    conv_id: String,
) -> Result<Vec<crate::checkpoint::CheckpointMeta>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_checkpoint_metas(conv_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(Vec::new())
    }
}

/// Return the user-facing checkpoint nodes together with their rendering data.
/// This keeps branch state and the visible transcript atomic.
pub async fn get_renderable_checkpoints(
    state: &AppState,
    conv_id: String,
) -> Result<Vec<crate::checkpoint::RenderableCheckpoint>, String> {
    let mem = state.conversation_memory.lock().await;
    let Some(cm) = mem.as_ref() else {
        return Ok(Vec::new());
    };
    cm.get_renderable_checkpoints(conv_id)
        .await
        .map_err(|e| e.to_string())
}

pub async fn get_checkpoint_view(
    state: &AppState,
    conv_id: String,
    checkpoint_id: Option<String>,
) -> Result<Vec<crate::checkpoint::RenderableCheckpoint>, String> {
    let memory = state.conversation_memory.lock().await.clone();
    match memory {
        Some(memory) => memory
            .get_checkpoint_view(conv_id, checkpoint_id)
            .await
            .map_err(|error| error.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn rollback_to_checkpoint(
    state: &AppState,
    conv_id: String,
    checkpoint_id: String,
) -> Result<(), String> {
    // The checkpoint stores state AFTER the turn (user msg + assistant response).
    // To re-execute from that turn, we need state BEFORE it, which is in the parent checkpoint.
    let snapshot = {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            let result = cm
                .get_checkpoint(checkpoint_id.clone())
                .await
                .map_err(|e| e.to_string())?;
            match result {
                Some((meta, _)) => match meta.parent_checkpoint_id {
                    Some(parent_id) => {
                        let parent = cm
                            .get_checkpoint(parent_id)
                            .await
                            .map_err(|e| e.to_string())?;
                        parent.map(|(_, data)| data)
                    }
                    None => None, // First turn: restore to empty history
                },
                None => return Err(format!("Checkpoint not found: {checkpoint_id}")),
            }
        } else {
            None
        }
    };
    let messages = snapshot
        .as_ref()
        .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
        .unwrap_or_default();
    state
        .conversation_histories
        .lock()
        .await
        .insert(conv_id.clone(), messages);
    let mut snapshots = state.conversation_snapshots.lock().await;
    if let Some(snapshot) = snapshot {
        snapshots.insert(conv_id, snapshot);
    } else {
        snapshots.remove(&conv_id);
    }
    Ok(())
}

/// Restore the agent's in-memory history to the state captured AT a given checkpoint
/// (i.e., after that turn finished). Used when switching branches so the next
/// `submit_agent_input` continues from the displayed branch tip rather than the
/// most-recently-streamed branch. Pass `checkpoint_id: None` to clear history.
pub async fn restore_agent_history(
    state: &AppState,
    conv_id: String,
    checkpoint_id: Option<String>,
) -> Result<(), String> {
    tracing::info!(
        target: "openagent::app",
        conversation_id = %conv_id,
        checkpoint_id = checkpoint_id.as_deref().unwrap_or(""),
        action = if checkpoint_id.is_some() { "restore" } else { "clear" },
        "agent history restore requested"
    );
    // Hold the same guard as chat execution through the complete read/write.
    // A navigation request must never reset a live reducer, even before that
    // surface has received chat-run-started.
    let _restore_guard = state
        .conversation_run_locks
        .try_acquire(&conv_id)
        .await
        .map_err(|_| {
            tracing::warn!(
                target: "openagent::app",
                conversation_id = %conv_id,
                checkpoint_id = checkpoint_id.as_deref().unwrap_or(""),
                reason = "active_run",
                "agent history restore rejected"
            );
            "Cannot restore agent history while a chat run is active".to_string()
        })?;
    let snapshot = match checkpoint_id.as_ref() {
        None => None,
        Some(ck_id) => {
            let mem = state.conversation_memory.lock().await;
            if let Some(ref cm) = *mem {
                let result = cm
                    .get_checkpoint(ck_id.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                match result {
                    Some((meta, data)) if meta.thread_id == conv_id => Some(data),
                    Some(_) => {
                        tracing::warn!(
                            target: "openagent::app",
                            conversation_id = %conv_id,
                            checkpoint_id = %ck_id,
                            reason = "foreign_checkpoint",
                            "agent history restore rejected"
                        );
                        return Err("Checkpoint belongs to another conversation".to_string());
                    }
                    None => return Err(format!("Checkpoint not found: {ck_id}")),
                }
            } else {
                None
            }
        }
    };
    let messages = snapshot
        .as_ref()
        .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
        .unwrap_or_default();
    state
        .conversation_histories
        .lock()
        .await
        .insert(conv_id.clone(), messages);
    let mut snapshots = state.conversation_snapshots.lock().await;
    tracing::info!(
        target: "openagent::app",
        conversation_id = %conv_id,
        checkpoint_id = checkpoint_id.as_deref().unwrap_or(""),
        action = if checkpoint_id.is_some() { "restore" } else { "clear" },
        previous_message_count = snapshots.get(&conv_id).map(|data| data.messages.len()).unwrap_or(0),
        message_count = snapshot.as_ref().map(|data| data.messages.len()).unwrap_or(0),
        phase = ?snapshot.as_ref().and_then(|data| data.phase),
        "agent history restore applied"
    );
    if let Some(snapshot) = snapshot {
        snapshots.insert(conv_id, snapshot);
    } else {
        snapshots.remove(&conv_id);
    }
    Ok(())
}

// ─── File Change Commands ─────────────────────────────────────────────────────

pub async fn get_file_changes(
    state: &AppState,
    conv_id: String,
) -> Result<Vec<FileChange>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_file_changes(conv_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(Vec::new())
    }
}
