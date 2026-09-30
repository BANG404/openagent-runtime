//! Thin application adapters for the standard Chat Groups Agent Plugin.
//!
//! The plugin owns group state, member resolution, message logs, and wake-up
//! scheduling. These functions only preserve the typed desktop operation
//! surface while routing every request through the generic plugin MCP boundary.

use crate::agent_plugins::CHAT_GROUPS_ID;
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroup {
    pub id: String,
    pub workspace: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroupMember {
    pub id: String,
    pub group_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub branch_id: Option<String>,
    pub role_id: Option<String>,
    pub role_name: String,
    pub joined_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroupMessage {
    pub id: String,
    pub group_id: String,
    pub seq: i64,
    pub sender_type: String,
    pub sender_id: Option<String>,
    pub content: String,
    pub mentions: Vec<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessageSendResult {
    pub conversation_id: String,
    pub accepted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroupStartResult {
    pub group: ChatGroup,
    pub members: Vec<ChatGroupMember>,
    pub message: ChatGroupMessage,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroupReadOutput {
    pub messages: Vec<ChatGroupMessage>,
    pub next_seq: i64,
    pub temporary: bool,
}

fn plugin_error(value: &Value) -> Option<String> {
    value
        .get("error")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
}

fn unwrap_mcp_result(value: Value) -> Result<Value, String> {
    if value
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(value
            .get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("Chat Groups plugin tool failed")
            .to_string());
    }
    let payload = value
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .unwrap_or(value);
    if let Some(error) = plugin_error(&payload) {
        return Err(error);
    }
    Ok(payload)
}

async fn call_plugin(state: &AppState, tool: &str, mut arguments: Value) -> Result<Value, String> {
    if let Some(context) = arguments.as_object_mut().and_then(|object| {
        object
            .entry("_openagent")
            .or_insert_with(|| json!({}))
            .as_object_mut()
    }) {
        let workspace = state
            .current_workspace
            .lock()
            .await
            .clone()
            .unwrap_or_default();
        context
            .entry("workspace".to_string())
            .or_insert(Value::String(workspace));
    }
    let value = super::call_agent_plugin_tool(
        state,
        CHAT_GROUPS_ID.to_string(),
        tool.to_string(),
        arguments,
    )
    .await?;
    unwrap_mcp_result(value)
}

pub async fn list_chat_groups(
    state: &AppState,
    workspace: Option<String>,
) -> Result<Vec<ChatGroup>, String> {
    let value = call_plugin(
        state,
        "chat_group_list",
        json!({ "workspace": workspace.unwrap_or_default() }),
    )
    .await?;
    serde_json::from_value(value).map_err(|error| format!("invalid Chat Groups list: {error}"))
}

pub async fn create_chat_group(state: &AppState, title: String) -> Result<ChatGroup, String> {
    let value = call_plugin(state, "chat_group_create", json!({ "title": title })).await?;
    serde_json::from_value(value).map_err(|error| format!("invalid Chat Groups group: {error}"))
}

pub async fn start_chat_group(
    state: &AppState,
    title: String,
    roles: Vec<String>,
    content: String,
) -> Result<ChatGroupStartResult, String> {
    let value = call_plugin(
        state,
        "chat_group_start",
        json!({ "title": title, "roles": roles, "content": content }),
    )
    .await?;
    serde_json::from_value(value)
        .map_err(|error| format!("invalid Chat Groups start result: {error}"))
}

pub async fn list_chat_group_members(
    state: &AppState,
    group_id: String,
) -> Result<Vec<ChatGroupMember>, String> {
    let value = call_plugin(
        state,
        "chat_group_list_members",
        json!({ "group_id": group_id }),
    )
    .await?;
    serde_json::from_value(value).map_err(|error| format!("invalid Chat Groups members: {error}"))
}

pub async fn add_chat_group_member(
    state: &AppState,
    group_id: String,
    conversation_id: String,
    role_id: Option<String>,
    role_name: Option<String>,
) -> Result<ChatGroupMember, String> {
    let value = call_plugin(
        state,
        "chat_group_add_member",
        json!({
            "group_id": group_id,
            "conversation_id": conversation_id,
            "role_id": role_id,
            "role_name": role_name,
        }),
    )
    .await?;
    serde_json::from_value(value).map_err(|error| format!("invalid Chat Groups member: {error}"))
}

pub async fn send_chat_group_message(
    state: &AppState,
    group_id: String,
    content: String,
    mentions: Vec<String>,
) -> Result<ChatGroupMessage, String> {
    let value = call_plugin(
        state,
        "chat_group_send_message",
        json!({ "group_id": group_id, "content": content, "mentions": mentions }),
    )
    .await?;
    serde_json::from_value(value).map_err(|error| format!("invalid Chat Groups message: {error}"))
}

pub async fn read_chat_group_messages(
    state: &AppState,
    group_id: String,
    from_seq: Option<i64>,
    wait_secs: Option<u64>,
    limit: Option<usize>,
) -> Result<ChatGroupReadOutput, String> {
    let value = call_plugin(
        state,
        "chat_group_read_messages",
        json!({
            "group_id": group_id,
            "from_seq": from_seq,
            "wait_secs": wait_secs,
            "limit": limit,
        }),
    )
    .await?;
    serde_json::from_value(value)
        .map_err(|error| format!("invalid Chat Groups read result: {error}"))
}
