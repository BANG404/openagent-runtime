//! interrupts responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn resume_interrupt(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((conv_id, interrupt_id)): AxumPath<(String, String)>,
    Json(request): Json<InterruptResponseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    if let Some(binding) = request.model_binding.as_ref() {
        validate_model_binding(&state, binding).await?;
    }
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &conv_id).await;
    let interrupt = snapshot
        .interrupts
        .iter()
        .find(|interrupt| interrupt.id == interrupt_id)
        .ok_or_else(|| GatewayError::bad_request("Interrupt is stale or already resolved"))?;
    validate_interrupt_value(interrupt, &request.response)?;
    let response = serde_json::to_string(&request.response)
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let assistant_message_id = request
        .assistant_message_id
        .ok_or_else(|| GatewayError::bad_request("assistant_message_id is required"))?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Resume {
            conv_id,
            interrupt_id,
            response,
            branch_id: None,
            assistant_message_id,
            model_binding: request.model_binding,
            await_outcome: false,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) async fn submit_remote_interrupt_response(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath((conv_id, interrupt_id)): AxumPath<(String, String)>,
    Json(request): Json<InterruptResponseRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &conv_id).await;
    let durable_interrupt_kind = snapshot
        .interrupts
        .iter()
        .find(|interrupt| interrupt.id == interrupt_id)
        .map(|interrupt| interrupt.kind.as_str());
    if durable_interrupt_kind.is_some_and(|kind| kind != "render_mermaid") {
        return Err(GatewayError::bad_request(
            "Direct interrupt responses are limited to frontend-assisted tools",
        ));
    }
    let durable_interrupt = durable_interrupt_kind == Some("render_mermaid");
    let live_interrupt = state
        .runtime
        .state()
        .interrupt_channels
        .lock()
        .await
        .get(&interrupt_id)
        .is_some_and(|pending| pending.conv_id == conv_id);
    if !durable_interrupt && !live_interrupt {
        return Err(GatewayError::bad_request(
            "Interrupt is stale or already resolved",
        ));
    }
    let response = serde_json::to_string(&request.response)
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::SubmitInterruptResponse {
            conv_id,
            interrupt_id,
            response,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) fn remote_interrupts(snapshot: &CheckpointData) -> Vec<RemoteInterrupt> {
    let accepts_user_response = snapshot.phase == Some(CheckpointPhase::Interrupted);
    let accepts_frontend_tool_response = snapshot.phase == Some(CheckpointPhase::BeforeCompletion);
    let resolved = snapshot
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            SerializableContent::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    snapshot
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| {
            let SerializableContent::ToolUse {
                id, name, input, ..
            } = content
            else {
                return None;
            };
            if resolved.contains(id.as_str()) {
                return None;
            }
            if !accepts_user_response
                && !(accepts_frontend_tool_response && name == "render_mermaid")
            {
                return None;
            }
            let (kind, fields) = if name == "ask_user" {
                let fields = serde_json::from_value::<AskUserArgs>(input.clone())
                    .map(|args| args.fields)
                    .unwrap_or_default();
                ("ask_user", fields)
            } else if name == "render_mermaid" {
                ("render_mermaid", Vec::new())
            } else {
                ("tool_approval", Vec::new())
            };
            Some(RemoteInterrupt {
                id: id.clone(),
                kind: kind.to_string(),
                tool_name: name.clone(),
                arguments: input.clone(),
                fields,
            })
        })
        .collect()
}

pub(super) fn validate_interrupt_value(
    interrupt: &RemoteInterrupt,
    value: &serde_json::Value,
) -> Result<(), GatewayError> {
    if interrupt.kind == "tool_approval" {
        if value
            .pointer("/values/approved")
            .and_then(serde_json::Value::as_bool)
            .is_none()
        {
            return Err(GatewayError::bad_request(
                "Approval requires values.approved boolean",
            ));
        }
    } else if interrupt.kind == "render_mermaid" {
        // Frontend-rendered Mermaid returns the renderer's structured payload,
        // not an ask_user answer envelope.
        return Ok(());
    } else if !value
        .get("cancelled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        && !value
            .get("values")
            .is_some_and(serde_json::Value::is_object)
    {
        return Err(GatewayError::bad_request(
            "Answer requires values object or cancelled=true",
        ));
    }
    Ok(())
}
