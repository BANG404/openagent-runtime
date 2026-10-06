//! catalog responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn agent_commands(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<openagent_protocol::CommandSpec>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    Ok(Json(
        crate::commands::agent_commands_for_state(state.runtime.state()).await,
    ))
}

pub(super) async fn remote_preferences(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<RemotePreferences>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let app_state = state.runtime.state();
    let config = app_state.config.lock().await;
    Ok(Json(RemotePreferences {
        theme: config.theme.clone(),
        language: config.language.clone(),
        message_layout: config.message_layout.clone(),
        message_double_column_min_width: config.message_double_column_min_width,
        book_mode_font_size: config.book_mode_font_size,
    }))
}

pub(super) async fn workspaces(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteWorkspace>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let paths = allowed_workspace_paths(&state).await?;
    let values = paths
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .map(|path| RemoteWorkspace {
            id: workspace_id(&path),
            name: Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_string(),
        })
        .collect();
    Ok(Json(values))
}

pub(super) async fn roles(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(workspace_id_value): AxumPath<String>,
) -> Result<Json<Vec<AgentRole>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    resolve_allowed_workspace(&state, &workspace_id_value).await?;
    let app_state = state.runtime.state();
    let db_path = app_state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|memory| memory.db_path.clone())
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let roles = ConversationMemory::from_path(db_path)
        .list_agent_roles(&["global".to_string()])
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    Ok(Json(roles))
}

pub(super) async fn workspace_files(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(workspace_id_value): AxumPath<String>,
    Query(params): Query<WorkspaceFilesQuery>,
) -> Result<Json<Vec<String>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let workspace = resolve_allowed_workspace(&state, &workspace_id_value).await?;
    crate::commands::skills_files_mcp::list_workspace_files_from_root(
        PathBuf::from(workspace),
        params.query,
    )
    .await
    .map(Json)
    .map_err(GatewayError::bad_request)
}

pub(super) async fn models(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteModel>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let config = state.runtime.state().config.lock().await.clone();
    let values = config
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .flat_map(|provider| {
            provider.models.iter().map(|model| RemoteModel {
                provider_id: provider.id.clone(),
                provider_name: provider.name.clone(),
                model: model.clone(),
                is_default: config.defaults.chat_model.provider_id == provider.id
                    && config.defaults.chat_model.model == *model,
            })
        })
        .collect();
    Ok(Json(values))
}
