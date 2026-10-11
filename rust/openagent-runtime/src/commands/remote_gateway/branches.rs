//! branches responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn switch_local_conversation_branch(
    state: &AppState,
    conv_id: &str,
    checkpoint_id: &str,
) -> Result<(), String> {
    restore_local_conversation_branch(state, conv_id, Some(checkpoint_id), true).await
}

pub(super) async fn restore_local_conversation_branch(
    state: &AppState,
    conv_id: &str,
    checkpoint_id: Option<&str>,
    update_active_tip: bool,
) -> Result<(), String> {
    let (current_tip, checkpoint_metas, target_snapshot, file_changes) = {
        let memory = state.conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?;
        let current_tip = memory
            .get_active_branch_tip(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        let checkpoint_metas = memory
            .get_checkpoint_metas(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        let target_snapshot = match checkpoint_id {
            Some(checkpoint_id) => {
                let (target_meta, target_snapshot) = memory
                    .get_checkpoint(checkpoint_id.to_string())
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "Checkpoint not found".to_string())?;
                if target_meta.thread_id != conv_id {
                    return Err("Checkpoint does not belong to this conversation".to_string());
                }
                Some(target_snapshot)
            }
            None => None,
        };
        let file_changes = memory
            .get_file_changes(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        (current_tip, checkpoint_metas, target_snapshot, file_changes)
    };

    let parents = checkpoint_metas
        .into_iter()
        .map(|meta| (meta.checkpoint_id, meta.parent_checkpoint_id))
        .collect::<HashMap<_, _>>();
    let ancestry = |tip: Option<&str>| -> Result<Vec<String>, String> {
        tip.map(|tip| {
            crate::file_change_projection::checkpoint_path(tip, &parents)
                .ok_or_else(|| "Checkpoint ancestry is incomplete or cyclic".to_string())
        })
        .transpose()
        .map(|path| path.unwrap_or_default())
    };
    let source_path = ancestry(current_tip.as_deref())?;
    let target_path = ancestry(checkpoint_id)?;
    let source_ids: HashSet<_> = source_path.iter().collect();
    let target_ids: HashSet<_> = target_path.iter().collect();
    let mut to_revert: Vec<_> = file_changes
        .iter()
        .filter(|change| {
            source_ids.contains(&change.checkpoint_id)
                && !target_ids.contains(&change.checkpoint_id)
        })
        .collect();
    let mut to_apply: Vec<_> = file_changes
        .iter()
        .filter(|change| {
            target_ids.contains(&change.checkpoint_id)
                && !source_ids.contains(&change.checkpoint_id)
        })
        .collect();
    to_revert.sort_by_key(|change| {
        (
            source_path
                .iter()
                .position(|id| id == &change.checkpoint_id),
            change.seq,
        )
    });
    to_apply.sort_by_key(|change| {
        (
            target_path
                .iter()
                .position(|id| id == &change.checkpoint_id),
            change.seq,
        )
    });
    for change in to_revert.into_iter().rev() {
        apply_revert(change).await?;
    }
    for change in to_apply {
        apply_forward(change).await?;
    }

    let messages = target_snapshot
        .as_ref()
        .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
        .unwrap_or_default();
    state
        .conversation_histories
        .lock()
        .await
        .insert(conv_id.to_string(), messages);
    let mut snapshots = state.conversation_snapshots.lock().await;
    if let Some(snapshot) = target_snapshot {
        snapshots.insert(conv_id.to_string(), snapshot);
    } else {
        snapshots.remove(conv_id);
    }
    drop(snapshots);
    if update_active_tip {
        let checkpoint_id = checkpoint_id
            .ok_or_else(|| "An active branch tip requires a checkpoint".to_string())?;
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?
            .set_active_branch_tip(conv_id.to_string(), checkpoint_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) async fn validate_fork_point(
    state: &GatewayState,
    conv_id: &str,
    source_checkpoint_id: &str,
    message_id: &str,
    requested_parent: Option<&str>,
) -> Result<String, GatewayError> {
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let checkpoints = memory
        .get_renderable_checkpoints(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    validate_renderable_fork_point(
        &checkpoints,
        &branches,
        source_checkpoint_id,
        message_id,
        requested_parent,
    )
}

pub(super) fn validate_renderable_fork_point(
    checkpoints: &[crate::checkpoint::RenderableCheckpoint],
    branches: &[BranchMeta],
    source_checkpoint_id: &str,
    message_id: &str,
    requested_parent: Option<&str>,
) -> Result<String, GatewayError> {
    let parent_branch_id = branches
        .iter()
        .find(|branch| branch.head_checkpoint_id.as_deref() == Some(source_checkpoint_id))
        .map(|branch| branch.id.clone())
        .ok_or_else(|| GatewayError::bad_request("Fork source is not a branch head"))?;
    let parents = checkpoints
        .iter()
        .map(|checkpoint| {
            (
                checkpoint.meta.checkpoint_id.clone(),
                checkpoint.meta.parent_checkpoint_id.clone(),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut path = Vec::new();
    let mut current = Some(source_checkpoint_id.to_string());
    while let Some(checkpoint_id) = current {
        path.push(checkpoint_id.clone());
        current = parents.get(&checkpoint_id).cloned().flatten();
    }
    path.reverse();
    for checkpoint_id in path {
        let Some(checkpoint) = checkpoints
            .iter()
            .find(|checkpoint| checkpoint.meta.checkpoint_id == checkpoint_id)
        else {
            continue;
        };
        if checkpoint
            .data
            .messages
            .iter()
            .any(|message| message.role == "user" && message.id == message_id)
        {
            if checkpoint.meta.parent_checkpoint_id.as_deref() == requested_parent {
                return Ok(parent_branch_id);
            }
            return Err(GatewayError::bad_request(
                "Fork checkpoint does not match the selected message",
            ));
        }
    }
    Err(GatewayError::bad_request(
        "Fork message is not on the active branch",
    ))
}
