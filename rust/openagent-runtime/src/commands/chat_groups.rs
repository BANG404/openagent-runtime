use super::*;
use crate::chat_groups::{
    ChatGroup, ChatGroupAddMemberArgs, ChatGroupAddMemberTool, ChatGroupCreateArgs,
    ChatGroupCreateTool, ChatGroupListMembersArgs, ChatGroupListMembersTool, ChatGroupMember,
    ChatGroupMessage, ChatGroupReadArgs, ChatGroupReadOutput, ChatGroupReadTool, ChatGroupSendArgs,
    ChatGroupSendTool,
};

fn tool_error(error: crate::tools::ToolCallError) -> String {
    error.to_string()
}

pub async fn list_chat_groups(
    state: &AppState,
    workspace: Option<String>,
) -> Result<Vec<ChatGroup>, String> {
    let plugin_enabled = {
        let config = state.config.lock().await;
        crate::config::agent_plugin_enabled(&config, crate::agent_plugins::CHAT_GROUPS_ID)
    };
    if !plugin_enabled {
        return Err("Chat groups are disabled in settings".into());
    }
    let current_workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let workspace = workspace.unwrap_or_else(|| current_workspace.clone());
    if workspace != current_workspace {
        return Err("Chat group workspace does not match the active workspace".into());
    }
    let db_path = state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|value| value.db_path.clone());
    match db_path {
        Some(db_path) => crate::conversation_memory::ConversationMemory::from_path(db_path)
            .list_chat_groups(Some(workspace))
            .await
            .map_err(|e| e.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn create_chat_group(state: &AppState, title: String) -> Result<ChatGroup, String> {
    ChatGroupCreateTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        conversation_memory: state.conversation_memory.clone(),
        runtime_handle: state.runtime_handle.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        ChatGroupCreateArgs { title },
    )
    .await
    .map_err(tool_error)
}

pub async fn add_chat_group_member(
    state: &AppState,
    group_id: String,
    conversation_id: String,
    role_id: Option<String>,
    role_name: Option<String>,
) -> Result<ChatGroupMember, String> {
    ChatGroupAddMemberTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        conversation_memory: state.conversation_memory.clone(),
        runtime_handle: state.runtime_handle.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        ChatGroupAddMemberArgs {
            group_id,
            conversation_id,
            role_id,
            role_name,
        },
    )
    .await
    .map_err(tool_error)
}

pub async fn list_chat_group_members(
    state: &AppState,
    group_id: String,
) -> Result<Vec<ChatGroupMember>, String> {
    ChatGroupListMembersTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        conversation_memory: state.conversation_memory.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        ChatGroupListMembersArgs { group_id },
    )
    .await
    .map_err(tool_error)
}

pub async fn send_chat_group_message(
    state: &AppState,
    group_id: String,
    content: String,
    mentions: Vec<String>,
) -> Result<ChatGroupMessage, String> {
    ChatGroupSendTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        conversation_memory: state.conversation_memory.clone(),
        runtime_handle: state.runtime_handle.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        ChatGroupSendArgs {
            group_id,
            content,
            mentions,
        },
    )
    .await
    .map_err(tool_error)
}

pub async fn read_chat_group_messages(
    state: &AppState,
    group_id: String,
    from_seq: Option<i64>,
    wait_secs: Option<u64>,
    limit: Option<usize>,
) -> Result<ChatGroupReadOutput, String> {
    ChatGroupReadTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        conversation_memory: state.conversation_memory.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        ChatGroupReadArgs {
            group_id,
            from_seq,
            wait_secs,
            limit,
        },
    )
    .await
    .map_err(tool_error)
}
