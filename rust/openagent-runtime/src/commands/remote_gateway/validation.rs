//! validation responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn validate_model_binding(
    state: &GatewayState,
    binding: &ChatModelBinding,
) -> Result<(), GatewayError> {
    let config = state.runtime.state().config.lock().await.clone();
    crate::config::agent_for_binding(
        &config,
        &crate::config::DefaultModelBinding {
            provider_id: binding.provider_id.clone(),
            model: binding.model.clone(),
        },
    )
    .map(|_| ())
    .map_err(GatewayError::bad_request)
}

pub(super) fn validate_message_id(value: &str) -> Result<(), GatewayError> {
    uuid::Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| GatewayError::bad_request("Message IDs must be UUIDs"))
}

pub(super) async fn validate_role(
    state: &GatewayState,
    _workspace: &str,
    role_id: Option<&str>,
) -> Result<(), GatewayError> {
    let Some(role_id) = role_id else {
        return Ok(());
    };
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
    if roles.iter().any(|role| role.id == role_id) {
        Ok(())
    } else {
        Err(GatewayError::forbidden(
            "Role is not available in this workspace",
        ))
    }
}
