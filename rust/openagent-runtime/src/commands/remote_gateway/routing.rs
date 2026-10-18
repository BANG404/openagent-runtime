//! routing responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn mark_remote_conversation_active(conv_id: &str) -> Result<(), String> {
    let active = REMOTE_ACTIVE_CONVERSATIONS
        .get_or_init(|| Arc::new(Mutex::new(HashSet::new())))
        .clone();
    let mut active = active.lock().await;
    if active.contains(conv_id) {
        return Err("A remote run is already active for this conversation".to_string());
    }
    if active.len() >= 4 {
        return Err("This workspace already has four active remote runs".to_string());
    }
    if active.insert(conv_id.to_string()) {
        Ok(())
    } else {
        Err("A remote run is already active for this conversation".to_string())
    }
}

pub(super) async fn clear_remote_conversation_active(conv_id: &str) {
    if let Some(active) = REMOTE_ACTIVE_CONVERSATIONS.get() {
        active.lock().await.remove(conv_id);
    }
}

pub(super) async fn is_remote_conversation_active(conv_id: &str) -> bool {
    match REMOTE_ACTIVE_CONVERSATIONS.get() {
        Some(active) => active.lock().await.contains(conv_id),
        None => false,
    }
}

pub(super) async fn validate_local_conversation_workspace(
    state: &AppState,
    conv_id: &str,
) -> Result<(), String> {
    let current = state
        .current_workspace
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Workspace is not active".to_string())?;
    let memory = state.conversation_memory.lock().await;
    let conversation = memory
        .as_ref()
        .ok_or_else(|| "Conversation storage is unavailable".to_string())?
        .get_conversation(conv_id.to_string())
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Conversation not found".to_string())?;
    if workspace_id(&canonical_workspace(&current)?)
        != workspace_id(&canonical_workspace(&conversation.workspace)?)
    {
        return Err("Conversation belongs to a different workspace".to_string());
    }
    Ok(())
}

pub(super) async fn conversation_workspace(
    state: &GatewayState,
    conv_id: &str,
) -> Result<String, GatewayError> {
    let app_state = state.runtime.state();
    let memory = app_state.conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let conversation = memory
        .get_conversation(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?
        .ok_or_else(|| GatewayError::bad_request("Conversation not found"))?;
    let workspace =
        canonical_workspace(&conversation.workspace).map_err(GatewayError::bad_request)?;
    ensure_workspace_allowed(state, &workspace).await?;
    Ok(workspace)
}

pub(super) async fn conversation_route(
    state: &GatewayState,
    conv_id: &str,
) -> Result<(String, String, Option<String>), GatewayError> {
    let workspace = conversation_workspace(state, conv_id).await?;
    let memory = state.runtime.state().conversation_memory.lock().await;
    let memory = memory
        .as_ref()
        .ok_or_else(|| GatewayError::unavailable("Conversation storage is unavailable"))?;
    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let active_tip = memory
        .get_active_branch_tip(conv_id.to_string())
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let branch = active_tip
        .as_ref()
        .and_then(|tip| {
            branches
                .iter()
                .find(|branch| branch.head_checkpoint_id.as_ref() == Some(tip))
        })
        .or_else(|| branches.last())
        .ok_or_else(|| GatewayError::bad_request("Conversation branch not found"))?;
    Ok((workspace, branch.id.clone(), active_tip))
}

pub(super) async fn resolve_allowed_workspace(
    state: &GatewayState,
    id: &str,
) -> Result<String, GatewayError> {
    allowed_workspace_paths(state)
        .await?
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .find(|path| workspace_id(path) == id)
        .ok_or_else(|| GatewayError::forbidden("Workspace is not allowed"))
}

pub(super) async fn ensure_workspace_allowed(
    state: &GatewayState,
    workspace: &str,
) -> Result<(), GatewayError> {
    let allowed = allowed_workspace_paths(state)
        .await?
        .iter()
        .filter_map(|path| canonical_workspace(path).ok())
        .any(|path| workspace_id(&path) == workspace_id(workspace));
    if allowed {
        Ok(())
    } else {
        Err(GatewayError::forbidden(
            "Conversation workspace is no longer allowed",
        ))
    }
}

pub(super) async fn allowed_workspace_paths(
    state: &GatewayState,
) -> Result<Vec<String>, GatewayError> {
    match &state.workspace_authorization {
        WorkspaceAuthorization::RuntimeSelected => {
            let current = state
                .runtime
                .state()
                .current_workspace
                .lock()
                .await
                .clone()
                .filter(|path| Path::new(path).is_dir())
                .ok_or_else(|| GatewayError::forbidden("Runtime workspace is not available"))?;
            Ok(vec![current])
        }
        WorkspaceAuthorization::RemoteConfig => Ok(load_remote_gateway_config()
            .await
            .map_err(GatewayError::unavailable)?
            .allowed_workspaces),
    }
}

pub(super) fn canonical_workspace(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    if !path.is_dir() {
        return Err("Workspace path is not a directory".to_string());
    }
    path.canonicalize()
        .map(|path| {
            let value = path.to_string_lossy().into_owned();
            #[cfg(windows)]
            if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
                return format!(r"\\{unc}");
            }
            value.strip_prefix(r"\\?\").unwrap_or(&value).to_string()
        })
        .map_err(|error| error.to_string())
}

pub(super) fn workspace_id(path: &str) -> String {
    let identity = workspace_identity(Path::new(path)).unwrap_or_else(|_| path.to_string());
    format!("{:x}", Sha256::digest(identity.as_bytes()))[..24].to_string()
}
