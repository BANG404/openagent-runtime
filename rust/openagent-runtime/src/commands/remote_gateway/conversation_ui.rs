//! Conversation UI assets, frames, and state for paired clients.

use super::*;

pub(super) async fn conversation_ui_asset(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<ConversationUiAssetRequest>,
) -> Result<Json<Value>, GatewayError> {
    authorize_write(&state, &headers).await?;
    let asset = load_conversation_ui_asset(&state, &conv_id, &request).await?;
    let document_url = format!(
        "/api/conversations/{}/ui/frame?plugin_id={}&entry={}",
        percent_encoding::utf8_percent_encode(&conv_id, percent_encoding::NON_ALPHANUMERIC),
        percent_encoding::utf8_percent_encode(
            &request.plugin_id,
            percent_encoding::NON_ALPHANUMERIC
        ),
        percent_encoding::utf8_percent_encode(&request.entry, percent_encoding::NON_ALPHANUMERIC)
    );
    Ok(Json(
        serde_json::json!({"content":asset.content,"mime":asset.mime,"document_url":document_url}),
    ))
}

pub(super) async fn load_conversation_ui_asset(
    state: &GatewayState,
    conv_id: &str,
    request: &ConversationUiAssetRequest,
) -> Result<crate::agent_plugins::AgentPluginAsset, GatewayError> {
    conversation_route(&state, &conv_id).await?;
    let snapshot = load_conversation_state(state.runtime.state(), &conv_id).await;
    if !snapshot.messages.iter().any(|message| {
        message.role == "ui"
            && message.content.iter().any(|part| {
                matches!(part,
            crate::checkpoint::SerializableContent::Ui { ui }
                if ui.plugin_id.as_deref() == Some(request.plugin_id.as_str())
                    && ui.entry.as_deref() == Some(request.entry.as_str()))
            })
    }) {
        return Err(GatewayError::forbidden(
            "Component is not part of this conversation",
        ));
    }
    crate::commands::read_agent_plugin_asset(
        state.runtime.state(),
        request.plugin_id.clone(),
        request.entry.clone(),
    )
    .await
    .map_err(GatewayError::bad_request)
}

pub(super) async fn conversation_ui_frame(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    axum::extract::Query(request): axum::extract::Query<ConversationUiAssetRequest>,
) -> Result<Response, GatewayError> {
    authorize_read(&state, &headers).await?;
    let asset = load_conversation_ui_asset(&state, &conv_id, &request).await?;
    let mut response = axum::response::Html(asset.content).into_response();
    response.headers_mut().insert("content-security-policy", HeaderValue::from_static("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'; sandbox allow-scripts"));
    response
        .headers_mut()
        .insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    Ok(response)
}

pub(super) async fn conversation_ui_state(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<ConversationUiStateRequest>,
) -> Result<Json<Value>, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let result = if matches!(
        state.workspace_authorization,
        WorkspaceAuthorization::RuntimeSelected
    ) {
        crate::commands::set_conversation_ui_props(
            &state.runtime,
            conv_id,
            request.branch_id,
            request.message_id,
            request.props,
        )
        .await
    } else {
        send_remote_workspace_action(
            &workspace,
            RemoteWorkspaceAction::SetConversationUiProps {
                conv_id,
                branch_id: request.branch_id,
                message_id: request.message_id,
                props: request.props,
            },
        )
        .await
        .and_then(|value| value.ok_or_else(|| "UI state response unavailable".into()))
    };
    result.map(Json).map_err(GatewayError::bad_request)
}
