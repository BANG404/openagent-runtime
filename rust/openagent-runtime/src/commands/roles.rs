use crate::conversation_memory::AgentRole;
use crate::state::AppState;

const GLOBAL_ROLE_SCOPE: &str = "global";

fn validate_global_skill_ids(skill_ids: &[String]) -> Result<(), String> {
    let prefix = format!("{}:", crate::skills::GLOBAL_SKILL_SCOPE);
    if let Some(skill_id) = skill_ids.iter().find(|skill_id| {
        !skill_id
            .strip_prefix(&prefix)
            .is_some_and(|name| !name.is_empty())
    }) {
        return Err(format!(
            "Role skill association '{skill_id}' is not a global skill"
        ));
    }
    Ok(())
}

async fn role_vector(state: &AppState, name: &str, description: &str) -> Option<Vec<u8>> {
    let model = state.embedding_model.lock().await.clone()?;
    let text = format!("{name}\n{description}");
    tokio::task::spawn_blocking(move || {
        model
            .embed(vec![text.as_str()], None)
            .ok()
            .and_then(|embeddings| embeddings.into_iter().next())
            .map(|embedding| {
                embedding
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect()
            })
    })
    .await
    .ok()
    .flatten()
}

pub async fn list_agent_roles(state: &AppState) -> Result<Vec<AgentRole>, String> {
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Ok(Vec::new());
    };
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .list_agent_roles(&[GLOBAL_ROLE_SCOPE.to_string()])
        .await
        .map_err(|error| error.to_string())
}

pub async fn list_agent_roles_for_workspace(
    state: &AppState,
    _workspace: String,
) -> Result<Vec<AgentRole>, String> {
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Ok(Vec::new());
    };
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .list_agent_roles(&[GLOBAL_ROLE_SCOPE.to_string()])
        .await
        .map_err(|error| error.to_string())
}

pub async fn save_agent_role(
    state: &AppState,
    id: Option<String>,
    name: String,
    description: String,
    skill_ids: Vec<String>,
    mcp_server_ids: Vec<String>,
) -> Result<AgentRole, String> {
    validate_global_skill_ids(&skill_ids)?;
    let vector = role_vector(&state, name.trim(), description.trim()).await;
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    }
    .ok_or_else(|| "Role storage is not initialized".to_string())?;
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .save_agent_role(
            id,
            GLOBAL_ROLE_SCOPE.to_string(),
            name,
            description,
            skill_ids,
            mcp_server_ids,
            vector,
        )
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::validate_global_skill_ids;

    #[test]
    fn role_skill_associations_accept_only_global_skills() {
        assert!(validate_global_skill_ids(&[]).is_ok());
        assert!(validate_global_skill_ids(&["global:playwright".to_string()]).is_ok());
        assert!(validate_global_skill_ids(&["local:playwright".to_string()]).is_err());
        assert!(validate_global_skill_ids(&["plugin:example:skill".to_string()]).is_err());
        assert!(validate_global_skill_ids(&["global:".to_string()]).is_err());
    }
}

pub async fn delete_agent_role(state: &AppState, id: String) -> Result<(), String> {
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Ok(());
    };
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .delete_agent_role(&id)
        .await
        .map_err(|error| error.to_string())?;
    let changed_scheduled_hooks = {
        let mut hooks = state.scheduled_chat_hooks.lock().await;
        let mut changed = false;
        for hook in hooks.values_mut() {
            if hook.args.role_id.as_deref() == Some(id.as_str()) {
                hook.args.role_id = None;
                hook.record.role_id = None;
                changed = true;
            }
        }
        changed
    };
    if changed_scheduled_hooks {
        crate::tools::persist_scheduled_chat_hooks(&state)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}
