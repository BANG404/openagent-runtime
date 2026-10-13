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
    let target_snapshot = {
        let memory = state.conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?;
        match checkpoint_id {
            Some(checkpoint_id) => {
                let (meta, data) = memory
                    .get_checkpoint(checkpoint_id.to_string())
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "Checkpoint not found".to_string())?;
                if meta.thread_id != conv_id {
                    return Err("Checkpoint does not belong to this conversation".into());
                }
                Some(data)
            }
            None => None,
        }
    };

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
    let memory = app_state.conversation_memory.lock().await.clone();
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let checkpoints = memory
        .get_checkpoint_view(conv_id.to_string(), Some(source_checkpoint_id.to_owned()))
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let membership = memory
        .checkpoint_user_membership(conv_id.to_owned(), message_id.to_owned())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    validate_fork_membership(
        &checkpoints,
        &branches,
        source_checkpoint_id,
        message_id,
        requested_parent,
        Some(&membership),
    )
}

#[cfg(test)]
pub(super) fn validate_renderable_fork_point(
    checkpoints: &[crate::checkpoint::RenderableCheckpoint],
    branches: &[BranchMeta],
    source_checkpoint_id: &str,
    message_id: &str,
    requested_parent: Option<&str>,
) -> Result<String, GatewayError> {
    validate_fork_membership(
        checkpoints,
        branches,
        source_checkpoint_id,
        message_id,
        requested_parent,
        None,
    )
}

fn validate_fork_membership(
    checkpoints: &[crate::checkpoint::RenderableCheckpoint],
    branches: &[BranchMeta],
    source_checkpoint_id: &str,
    message_id: &str,
    requested_parent: Option<&str>,
    membership: Option<&HashSet<String>>,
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
    let mut visited = HashSet::new();
    let mut current = Some(source_checkpoint_id.to_string());
    while let Some(checkpoint_id) = current {
        if !visited.insert(checkpoint_id.clone()) {
            return Err(GatewayError::bad_request("Fork ancestry contains a cycle"));
        }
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
        if membership.is_some_and(|ids| ids.contains(&checkpoint_id))
            || checkpoint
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
