use crate::conversation_memory::AgentRole;
use crate::state::AppState;

async fn resolve_role_scope(state: &AppState, scope: &str) -> Result<String, String> {
    match scope {
        "global" => Ok("global".to_string()),
        "local" | "project" => state
            .current_workspace
            .lock()
            .await
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Project role scope requires an active workspace".to_string()),
        _ => Err(format!("Unknown role scope '{scope}'")),
    }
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

pub async fn list_agent_roles(state: &AppState, scope: String) -> Result<Vec<AgentRole>, String> {
    let scope = resolve_role_scope(&state, &scope).await?;
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Ok(Vec::new());
    };
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .list_agent_roles(&[scope])
        .await
        .map_err(|error| error.to_string())
}

pub async fn list_agent_roles_for_workspace(
    state: &AppState,
    workspace: String,
) -> Result<Vec<AgentRole>, String> {
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Ok(Vec::new());
    };
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .list_agent_roles(&["global".to_string(), workspace])
        .await
        .map_err(|error| error.to_string())
}

pub async fn save_agent_role(
    state: &AppState,
    id: Option<String>,
    scope: String,
    name: String,
    description: String,
    skill_ids: Vec<String>,
    mcp_server_ids: Vec<String>,
) -> Result<AgentRole, String> {
    let scope = resolve_role_scope(&state, &scope).await?;
    let vector = role_vector(&state, name.trim(), description.trim()).await;
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    }
    .ok_or_else(|| "Role storage is not initialized".to_string())?;
    crate::conversation_memory::ConversationMemory::from_path(db_path)
        .save_agent_role(
            id,
            scope,
            name,
            description,
            skill_ids,
            mcp_server_ids,
            vector,
        )
        .await
        .map_err(|error| error.to_string())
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
