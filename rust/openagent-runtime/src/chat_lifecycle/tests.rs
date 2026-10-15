use super::{
    is_interrupt_tool_result, is_observable_model_response, latest_context_compaction_boundary,
    latest_text_user_prompt, may_recover_unavailable_tool_call, rejected_tool_call,
    request_from_checkpoint, unavailable_tool_call_reason, ChatLifecycleHook,
    PromptCheckpointWriter, UnavailableToolCall, MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS,
    TERMINAL_POLL_TOOL_CHOICE,
};
use crate::checkpoint::{
    checkpoint_agent_messages, checkpoint_message_display_text, messages_from_serializable,
    AgentMessageTag, AttachmentKind, BranchMeta, ChatMessageRecord, CheckpointData,
    CheckpointMessage, CheckpointMessageStatus, CheckpointPhase, ConversationMeta,
    SerializableContent, SerializableMessage,
};
use crate::conversation_memory::ConversationMemory;
use crate::state::ChatCancellation;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Mutex;

fn test_hook() -> ChatLifecycleHook {
    ChatLifecycleHook::new(
        Arc::new(Mutex::new(crate::config::Config::default())),
        crate::state::SharedRuntimeHandle::default(),
        crate::RuntimeEventBus::default().emitter(),
        "conversation".into(),
        None,
        false,
        24_000,
        Arc::new(ChatCancellation::new()),
        Arc::new(Mutex::new(None)),
        None,
    )
}

fn assistant_tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> rig::completion::Message {
    let content = calls
        .iter()
        .map(|(id, name, arguments)| {
            rig::message::AssistantContent::ToolCall(rig::message::ToolCall::from_wire(
                (*id).to_string(),
                rig::message::ToolFunction::new(
                    rig::message::ToolName::new(*name).unwrap(),
                    arguments.clone(),
                ),
            ))
        })
        .collect::<Vec<_>>();
    rig::completion::Message::Assistant(rig::message::AssistantMessage::new(
        (content).into_iter().collect::<Vec<_>>(),
    ))
}

fn rejected_tool_result(tool_use_id: &str) -> SerializableMessage {
    SerializableMessage::User {
        content: vec![SerializableContent::ToolResult {
            tool_use_id: tool_use_id.into(),
            call_id: None,
            content: vec![rig::message::ToolResultContent::text(
                "The tool `web_search` does not exist, so it was not executed.",
            )],
            meta: None,
        }],
        tag: None,
    }
}

fn retry_test_writer(
    snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
) -> PromptCheckpointWriter {
    PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots,
        "conversation".into(),
        None,
        Vec::new(),
    )
}

fn retry_record(snapshot: &CheckpointData) -> serde_json::Value {
    let message = snapshot.messages.last().expect("retry record");
    assert_eq!(message.role, "assistant");
    assert!(message.content.is_empty());
    let record =
        serde_json::from_str::<serde_json::Value>(message.items.as_deref().expect("retry items"))
            .expect("retry payload");
    record[0].clone()
}

async fn append_durable_turn(
    writer: &PromptCheckpointWriter,
    prompt: &str,
    content: Vec<SerializableContent>,
) {
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: prompt.into(),
            }],
            tag: None,
        })
        .await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content,
            tag: None,
        })
        .await;
}

mod compaction;
mod hook;
mod retry;
mod snapshots;
mod tool_validation;
mod unavailable_tools;
