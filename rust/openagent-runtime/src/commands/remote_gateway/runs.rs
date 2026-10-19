//! runs responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn get_input_queue(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<serde_json::Value>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let workspace = conversation_workspace(&state, &conv_id).await?;
    let snapshot = send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::InputQueue {
            conv_id,
            action: None,
        },
    )
    .await
    .map_err(GatewayError::input_queue)?;
    Ok(Json(snapshot.ok_or_else(|| {
        GatewayError::unavailable("Queue state unavailable")
    })?))
}

pub(super) async fn mutate_input_queue(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(mut action): Json<openagent_protocol::InputQueueAction>,
) -> Result<Json<serde_json::Value>, GatewayError> {
    authorize_write(&state, &headers).await?;
    let workspace = conversation_workspace(&state, &conv_id).await?;
    if let openagent_protocol::InputQueueAction::Add { input, .. } = &mut action {
        if input.conv_id != conv_id {
            return Err(GatewayError::bad_request("Conversation identity mismatch"));
        }
        validate_remote_attachment_paths(
            &input
                .attachments
                .iter()
                .filter(|path| {
                    !path
                        .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
                        .unwrap_or(path)
                        .starts_with("queue-blob:")
                })
                .cloned()
                .collect::<Vec<_>>(),
        )
        .await?;
        if let Some(binding) = input.model_binding.as_ref() {
            validate_model_binding(&state, binding).await?;
        }
    }
    if let openagent_protocol::InputQueueAction::Update { input, .. } = &action {
        validate_remote_attachment_paths(
            &input
                .attachments
                .iter()
                .filter(|path| {
                    !path
                        .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
                        .unwrap_or(path)
                        .starts_with("queue-blob:")
                })
                .cloned()
                .collect::<Vec<_>>(),
        )
        .await?;
        if let Some(binding) = input.model_binding.as_ref() {
            validate_model_binding(&state, binding).await?;
        }
    }
    let snapshot = send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::InputQueue {
            conv_id,
            action: Some(action),
        },
    )
    .await
    .map_err(GatewayError::input_queue)?;
    Ok(Json(snapshot.ok_or_else(|| {
        GatewayError::unavailable("Queue state unavailable")
    })?))
}

pub(super) async fn cancel_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(&workspace, RemoteWorkspaceAction::Cancel { conv_id })
        .await
        .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) async fn set_run_stream_paused(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<StreamPauseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SetStreamPaused {
            conv_id,
            paused: request.paused,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) async fn skip_run_memory_retrieval(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SkipMemoryRetrieval { conv_id },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) async fn run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<RunRequest>,
) -> Result<Response, GatewayError> {
    authorize_write(&state, &headers).await?;
    submit_run(&state, conv_id, request).await
}

pub(super) async fn submit_run(
    state: &GatewayState,
    conv_id: String,
    request: RunRequest,
) -> Result<Response, GatewayError> {
    validate_message_id(&request.user_message_id)?;
    validate_message_id(&request.assistant_message_id)?;
    if (request.text.trim().is_empty() && request.attachments.is_empty())
        || request.text.len() > 64 * 1024
    {
        return Err(GatewayError::bad_request(
            "Instruction must contain 1 to 65536 bytes",
        ));
    }
    if request.attachments.len() > 8 {
        return Err(GatewayError::bad_request(
            "A run can contain at most 8 attachments",
        ));
    }
    validate_remote_attachment_paths(&request.attachments).await?;
    if let Some(binding) = request.model_binding.as_ref() {
        validate_model_binding(state, binding).await?;
    }
    let await_outcome = OpenAgentFacade::submission_requires_synchronous_outcome(&request.text)
        .map_err(GatewayError::bad_request)?;
    let (workspace, branch_id, parent_checkpoint_id) = conversation_route(state, &conv_id).await?;
    let outcome = send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Submit {
            conv_id,
            text: request.text,
            parent_checkpoint_id,
            branch_id,
            user_message_id: request.user_message_id,
            assistant_message_id: request.assistant_message_id,
            attachments: request.attachments,
            contexts: request.contexts,
            model_binding: request.model_binding,
            await_outcome,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    let body = outcome.unwrap_or_else(|| {
        serde_json::to_value(openagent_protocol::SubmissionOutcome::RunAccepted)
            .expect("submission outcome is serializable")
    });
    Ok((StatusCode::OK, Json(body)).into_response())
}

pub(super) async fn fork_run(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<ForkRunRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    validate_message_id(&request.user_message_id)?;
    validate_message_id(&request.assistant_message_id)?;
    if (request.text.trim().is_empty() && request.attachments.is_empty())
        || request.text.len() > 64 * 1024
    {
        return Err(GatewayError::bad_request(
            "Instruction or attachments are required and text cannot exceed 65536 bytes",
        ));
    }
    if request.forked_from_message_id.is_empty() || request.forked_from_message_id.len() > 128 {
        return Err(GatewayError::bad_request("Invalid fork message ID"));
    }
    if request.attachments.len() > 8 {
        return Err(GatewayError::bad_request(
            "A run can contain at most 8 attachments",
        ));
    }
    validate_remote_attachment_inputs(&request.attachments).await?;
    if let Some(binding) = request.model_binding.as_ref() {
        validate_model_binding(&state, binding).await?;
    }

    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let parent_branch_id = validate_fork_point(
        &state,
        &conv_id,
        &request.source_checkpoint_id,
        &request.forked_from_message_id,
        request.parent_checkpoint_id.as_deref(),
    )
    .await?;
    let branch_id = uuid::Uuid::new_v4().to_string();
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::ForkSubmit {
            conv_id,
            text: request.text,
            parent_checkpoint_id: request.parent_checkpoint_id,
            parent_branch_id,
            branch_id,
            forked_from_message_id: request.forked_from_message_id,
            attachments: request.attachments,
            contexts: request.contexts,
            model_binding: request.model_binding,
            user_message_id: request.user_message_id,
            assistant_message_id: request.assistant_message_id,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}
