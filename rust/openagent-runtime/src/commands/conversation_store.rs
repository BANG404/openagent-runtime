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

pub async fn get_task_traces(state: &AppState) -> Result<Vec<TaskTrace>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_task_traces().await.map_err(|e| e.to_string())
    } else {
        Ok(Vec::new())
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

pub async fn revert_file_change(state: &AppState, change_id: String) -> Result<String, String> {
    let selected = load_file_change(state, &change_id).await?;
    let _guard = state
        .conversation_run_locks
        .try_acquire(&selected.conv_id)
        .await
        .map_err(|_| "Cannot revert files while a run is active".to_string())?;
    let memory = state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or("Conversation storage is unavailable")?;
    let tip = memory
        .get_active_branch_tip(selected.conv_id.clone())
        .await
        .map_err(|error| error.to_string())?
        .ok_or("No selected checkpoint")?;
    let changes = memory
        .get_file_changes(selected.conv_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    let path = memory
        .file_change_path(selected.conv_id.clone(), tip.clone())
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Selected checkpoint ancestry is incomplete")?;
    let mut chain: Vec<_> = changes
        .iter()
        .filter(|change| change.path == selected.path && path.contains(&change.checkpoint_id))
        .collect();
    chain.sort_by_key(|change| {
        (
            path.iter().position(|id| id == &change.checkpoint_id),
            change.seq,
        )
    });
    if chain.last().map(|change| change.id.as_str()) != Some(change_id.as_str()) {
        return Err("File projection changed; refresh before reverting".into());
    }
    let projection = crate::file_change_projection::project_file_chain(&chain);
    if !projection.available {
        return Err("Cannot revert an incomplete or externally changed snapshot chain".into());
    }
    let before = crate::file_change_projection::old_text(chain[0])
        .map_err(|_| "Original file snapshot is unavailable")?;
    let after = crate::file_change_projection::new_text(chain.last().unwrap())
        .map_err(|_| "Latest file snapshot is unavailable")?;
    // Reversal is itself a durable operation. Keep shared ancestors and sibling
    // histories intact instead of deleting their rollback/replay records.
    let reverse = FileChange {
        projection: None,
        id: uuid::Uuid::new_v4().to_string(),
        conv_id: selected.conv_id.clone(),
        checkpoint_id: uuid::Uuid::new_v4().to_string(),
        path: selected.path.clone(),
        operation: if before.is_none() { "delete" } else { "revert" }.into(),
        old_patch: after
            .as_ref()
            .map(|text| diffy::create_patch(before.as_deref().unwrap_or(""), text).to_string()),
        old_content_z: after
            .as_ref()
            .map(|text| zstd::encode_all(text.as_bytes(), 3))
            .transpose()
            .map_err(|error| error.to_string())?,
        new_content_z: before
            .as_ref()
            .map(|text| zstd::encode_all(text.as_bytes(), 3))
            .transpose()
            .map_err(|error| error.to_string())?,
        new_hash: Some(format!(
            "{:x}",
            sha2::Sha256::digest(before.as_deref().unwrap_or("").as_bytes())
        )),
        seq: 0,
        created_at: now_secs(),
    };
    restore_file_projection(&selected.path, before.as_deref(), after.as_deref()).await?;
    let payload = match memory
        .persist_file_projection_revert(reverse.clone(), tip)
        .await
    {
        Ok(payload) => payload,
        Err(error) => {
            // Persistence failed: restore the pre-action state, without overwriting
            // an external edit that arrived after our filesystem transition.
            let compensation =
                restore_file_projection(&selected.path, after.as_deref(), before.as_deref()).await;
            return Err(format!(
                "Cannot persist file reversal: {error}; compensation: {compensation:?}"
            ));
        }
    };
    state
        .conversation_snapshots
        .lock()
        .await
        .insert(selected.conv_id.clone(), payload);
    Ok(format!(
        "Reverted {} branch changes to {}",
        chain.len(),
        selected.path
    ))
}

async fn restore_file_projection(
    path: &str,
    target: Option<&str>,
    expected: Option<&str>,
) -> Result<(), String> {
    let current = match tokio::fs::read_to_string(path).await {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Cannot inspect {path}: {error}")),
    };
    if current.as_deref() != expected {
        return Err(format!(
            "File changed outside this branch; refusing to overwrite {path}"
        ));
    }
    match target {
        Some(text) => atomic_write_str(path, text).await,
        None if current.is_some() => tokio::fs::remove_file(path)
            .await
            .map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

/// Revert a single file change but keep the SQLite record so it can be replayed forward later.
/// Used when switching off a branch — files go back to their pre-branch state but we retain
/// enough info to re-apply the branch when the user switches back.
pub async fn revert_file_change_keep(
    state: &AppState,
    change_id: String,
) -> Result<String, String> {
    let change = load_file_change(&state, &change_id).await?;
    apply_revert(&change).await
}

/// Re-apply a file change forward — write its stored new_content_z to disk.
/// Used when switching to a branch that previously modified this file.
pub async fn apply_file_change_forward(
    state: &AppState,
    change_id: String,
) -> Result<String, String> {
    let change = load_file_change(&state, &change_id).await?;
    apply_forward(&change).await
}

pub(super) async fn load_file_change(
    state: &AppState,
    change_id: &str,
) -> Result<FileChange, String> {
    let db_path = {
        let mem = state.conversation_memory.lock().await;
        mem.as_ref().map(|cm| cm.db_path.clone())
    };
    if let Some(db_path) = db_path {
        let change_id = change_id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path).map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT id, conv_id, checkpoint_id, path, operation, old_patch, \
                     old_content_z, new_content_z, new_hash, seq, created_at
             FROM file_changes WHERE id = ?1",
                rusqlite::params![change_id],
                |row| {
                    Ok(FileChange {
                        projection: None,
                        id: row.get(0)?,
                        conv_id: row.get(1)?,
                        checkpoint_id: row.get(2)?,
                        path: row.get(3)?,
                        operation: row.get(4)?,
                        old_patch: row.get(5)?,
                        old_content_z: row.get(6)?,
                        new_content_z: row.get(7)?,
                        new_hash: row.get(8)?,
                        seq: row.get(9)?,
                        created_at: row.get(10)?,
                    })
                },
            )
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    } else {
        Err("No conversation memory".to_string())
    }
}

pub(super) async fn apply_forward(change: &FileChange) -> Result<String, String> {
    if change.operation == "delete" {
        tokio::fs::remove_file(&change.path)
            .await
            .map_err(|e| format!("Failed to delete {}: {}", change.path, e))?;
        return Ok(format!("Deleted {}", change.path));
    }
    let z = change.new_content_z.as_ref().ok_or_else(|| {
        format!(
            "Cannot forward-replay {}: no new content stored",
            change.path
        )
    })?;
    let bytes = zstd::decode_all(z.as_slice()).map_err(|e| format!("Decompression failed: {e}"))?;

    if let Some(parent) = std::path::Path::new(&change.path).parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Cannot create parent dir for {}: {}", change.path, e))?;
        }
    }
    atomic_write_bytes(&change.path, &bytes).await?;
    Ok(format!("Applied {}", change.path))
}

pub(super) async fn apply_revert(change: &FileChange) -> Result<String, String> {
    // New file: rollback = delete it
    if change.old_patch.is_none() {
        tokio::fs::remove_file(&change.path)
            .await
            .map_err(|e| format!("Failed to delete {}: {}", change.path, e))?;
        return Ok(format!("Deleted {}", change.path));
    }

    let current = match tokio::fs::read_to_string(&change.path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(z) = &change.old_content_z {
                let old_bytes = zstd::decode_all(z.as_slice())
                    .map_err(|e| format!("Decompression failed: {e}"))?;
                atomic_write_bytes(&change.path, &old_bytes).await?;
                return Ok(format!("Restored {}", change.path));
            }
            return Err(format!("Cannot read {}: {}", change.path, error));
        }
        Err(error) => return Err(format!("Cannot read {}: {}", change.path, error)),
    };

    let current_hash = format!("{:x}", sha2::Sha256::digest(current.as_bytes()));
    let file_unchanged = change.new_hash.as_deref() == Some(current_hash.as_str());

    // Fast path: file unchanged — patch is guaranteed to succeed
    if file_unchanged {
        let patch = diffy::Patch::from_str(change.old_patch.as_ref().unwrap())
            .map_err(|e| format!("Invalid patch: {e}"))?;
        let restored =
            diffy::apply(&current, &patch).map_err(|e| format!("Patch apply failed: {e}"))?;
        atomic_write_str(&change.path, &restored).await?;
        return Ok(format!("Reverted {}", change.path));
    }

    // File drifted — try applying the patch anyway (works if non-overlapping)
    if let Ok(patch) = diffy::Patch::from_str(change.old_patch.as_ref().unwrap()) {
        if let Ok(restored) = diffy::apply(&current, &patch) {
            atomic_write_str(&change.path, &restored).await?;
            return Ok(format!("Reverted {} (fuzzy)", change.path));
        }
    }

    // Last resort: decompress and force-restore the saved old content
    if let Some(z) = &change.old_content_z {
        let old_bytes =
            zstd::decode_all(z.as_slice()).map_err(|e| format!("Decompression failed: {e}"))?;
        atomic_write_bytes(&change.path, &old_bytes).await?;
        return Ok(format!(
            "Force-restored {} (external changes discarded)",
            change.path
        ));
    }

    Err(format!(
        "Cannot revert {}: no fallback available",
        change.path
    ))
}

pub(super) async fn atomic_write_str(path: &str, content: &str) -> Result<(), String> {
    atomic_write_bytes(path, content.as_bytes()).await
}

pub(super) async fn atomic_write_bytes(path: &str, content: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let tmp = format!("{}.tmp", path);
    let mut f = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| format!("Cannot create temp file: {e}"))?;
    f.write_all(content)
        .await
        .map_err(|e| format!("Cannot write temp file: {e}"))?;
    f.flush().await.map_err(|e| format!("Cannot flush: {e}"))?;
    f.sync_all()
        .await
        .map_err(|e| format!("Cannot sync: {e}"))?;
    drop(f);
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| format!("Cannot rename: {e}"))
}
