use super::memories::dedup_agent_memories;
use super::*;
use crate::checkpoint::{
    checkpoint_agent_messages, CheckpointMessage, CheckpointMessageStatus, CheckpointTurnMetadata,
    CheckpointTurnStatus, SerializableContent,
};

fn test_conversation(id: &str, title: &str, updated_at: i64, pinned: bool) -> ConversationMeta {
    ConversationMeta {
        id: id.into(),
        title: title.into(),
        workspace: "workspace".into(),
        created_at: updated_at,
        updated_at,
        pinned,
        is_last_active: false,
        parent_conv_id: None,
        compacted_from_conv_id: None,
        flow_kind: None,
        flow_status: None,
        role_id: None,
    }
}

fn test_task_trace(
    id: &str,
    conv_id: &str,
    task_kind: &str,
    usage: Option<crate::checkpoint::TaskTokenUsage>,
    created_at: i64,
) -> TaskTrace {
    TaskTrace {
        id: id.into(),
        conv_id: Some(conv_id.into()),
        session_id: Some("session".into()),
        checkpoint_id: Some(format!("checkpoint-{id}")),
        task_kind: task_kind.into(),
        model: "model".into(),
        system_prompt: "sensitive system prompt".into(),
        tools: "sensitive tools".into(),
        prompt: "sensitive prompt".into(),
        completion: Some("sensitive completion".into()),
        status: "completed".into(),
        error: None,
        usage,
        created_at,
    }
}

mod attachments;
mod checkpoints;
mod content_store;
mod conversations;
mod input_queue;
mod memories_roles;
mod recovery;
mod schema;
mod suggestions;
mod traces;
