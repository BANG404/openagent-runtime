//! conversations responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn conversations(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(workspace_id_value): AxumPath<String>,
) -> Result<Json<Vec<RemoteConversationMeta>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let workspace = resolve_allowed_workspace(&state, &workspace_id_value).await?;
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let values = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?
        .get_conversations(Some(workspace))
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?
        .into_iter()
        .map(RemoteConversationMeta::from)
        .collect();
    Ok(Json(values))
}

pub(super) async fn create_conversation(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<CreateConversationRequest>,
) -> Result<Json<CreateConversationResponse>, GatewayError> {
    authorize_write(&state, &headers).await?;
    create_conversation_record(&state, request, "Remote conversation", "remote_gateway").await
}

pub(super) async fn create_conversation_record(
    state: &GatewayState,
    request: CreateConversationRequest,
    title: &str,
    flow_kind: &str,
) -> Result<Json<CreateConversationResponse>, GatewayError> {
    let workspace = resolve_allowed_workspace(&state, &request.workspace_id).await?;
    validate_role(&state, &workspace, request.role_id.as_deref()).await?;
    let conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    memory
        .create_conversation(ConversationMeta {
            id: conv_id.clone(),
            title: title.to_string(),
            workspace,
            created_at: now,
            updated_at: now,
            pinned: false,
            is_last_active: false,
            parent_conv_id: None,
            compacted_from_conv_id: None,
            flow_kind: Some(flow_kind.to_string()),
            flow_status: Some("running".to_string()),
            role_id: request.role_id,
        })
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    memory
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: conv_id.clone(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    Ok(Json(CreateConversationResponse { conv_id, branch_id }))
}

pub(super) async fn update_conversation_remote(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<UpdateConversationRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    conversation_route(&state, &conv_id).await?;
    let title_was_supplied = request.patch.title.is_some();
    let title = request.patch.title.map(|title| title.trim().to_string());
    if title
        .as_ref()
        .is_some_and(|title| title.is_empty() || title.len() > 200)
    {
        return Err(GatewayError::bad_request(
            "Conversation title must contain 1 to 200 bytes",
        ));
    }
    if title.is_none() && request.patch.pinned.is_none() {
        return Err(GatewayError::bad_request("Conversation patch is empty"));
    }
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?
        .update_conversation(
            conv_id,
            ConvPatch {
                title,
                title_source: title_was_supplied.then(|| "manual".to_string()),
                pinned: request.patch.pinned,
                updated_at: Some(now_secs()),
            },
        )
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_conversation_remote(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    if is_remote_conversation_active(&conv_id).await {
        return Err(GatewayError::bad_request(
            "Cancel the active run before deleting this conversation",
        ));
    }
    send_remote_workspace_action(&workspace, RemoteWorkspaceAction::Delete { conv_id })
        .await
        .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn conversation_history(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<RemoteConversationHistory>, GatewayError> {
    authorize_read(&state, &headers).await?;
    conversation_route(&state, &conv_id).await?;
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let checkpoints = memory
        .get_renderable_checkpoints(conv_id.clone())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branches = memory
        .get_branches(conv_id.clone())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let active_branch_tip = memory
        .get_active_branch_tip(conv_id.clone())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let mut file_changes = memory
        .get_file_changes(conv_id)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    for change in &mut file_changes {
        change.old_content_z = None;
        change.new_content_z = None;
        change.new_hash = None;
    }
    Ok(Json(RemoteConversationHistory {
        checkpoints,
        branches,
        active_branch_tip,
        file_changes,
    }))
}

pub(super) async fn switch_conversation_branch(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<SwitchBranchRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SwitchBranch {
            conv_id,
            checkpoint_id: request.checkpoint_id,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn revert_remote_file_change(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((conv_id, change_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::RevertFileChange { conv_id, change_id },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}
