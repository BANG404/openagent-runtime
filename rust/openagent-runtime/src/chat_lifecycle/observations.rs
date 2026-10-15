//! Bounded authored text from this execution's canonical application snapshot.
use super::*;

const MAX_MESSAGES: usize = 32;
const MAX_TEXT_BYTES: usize = 8192;
const MAX_TOTAL_BYTES: usize = 32768;

fn append_text(
    messages: &mut Vec<serde_json::Value>,
    bytes: &mut usize,
    message: &CheckpointMessage,
) -> bool {
    if messages.len() >= MAX_MESSAGES || *bytes >= MAX_TOTAL_BYTES {
        return true;
    }
    let mut text = String::new();
    let mut truncated = false;
    let limit = MAX_TEXT_BYTES.min(MAX_TOTAL_BYTES - *bytes);
    for content in &message.content {
        let SerializableContent::Text { text: part } = content else {
            continue;
        };
        let remaining = limit - text.len();
        let mut boundary = remaining.min(part.len());
        while !part.is_char_boundary(boundary) {
            boundary -= 1;
        }
        text.push_str(&part[..boundary]);
        truncated |= boundary < part.len();
        // The user-facing input is the first authored text block only.
        if message.role == "user" {
            break;
        }
    }
    if !text.is_empty() {
        *bytes += text.len();
        messages.push(serde_json::json!({"id":message.id,"role":message.role,"text":text,"truncated":truncated}));
    }
    truncated
}

impl PromptCheckpointWriter {
    pub(super) async fn conversation_observation(&self) -> serde_json::Value {
        let mut messages = Vec::new();
        let mut bytes = 0;
        let mut truncated = false;
        let state = self.state.lock().await;
        for message in &state.initial_display_messages {
            if crate::checkpoint::is_user_authored_text_message(message) {
                truncated |= append_text(&mut messages, &mut bytes, message);
            }
        }
        drop(state);
        let snapshots = self.conversation_snapshots.lock().await;
        if let Some(snapshot) = snapshots.get(&self.conv_id) {
            // An interrupt resume has a fresh assistant ID and no new authored input.
            // Never infer its execution boundary from the newest historical user.
            if let Some(start) = self.assistant_message_id.as_ref().and_then(|id| {
                snapshot
                    .messages
                    .iter()
                    .position(|message| message.id == *id)
            }) {
                for message in &snapshot.messages[start..] {
                    if message.role == "assistant"
                        && message.plugin_tags.is_empty()
                        && message.tags.is_empty()
                    {
                        truncated |= append_text(&mut messages, &mut bytes, message);
                    }
                }
            }
        }
        serde_json::json!({"version":1,"messages":messages,"truncated":truncated})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_text_excludes_reasoning_and_bounds_utf8() {
        let mut message = CheckpointMessage::from_provider(SerializableMessage::Assistant {
            provider_state: None,
            content: vec![SerializableContent::Text {
                text: "界".repeat(10000),
            }],
            id: None,
            tag: None,
        });
        message.content.push(SerializableContent::ToolUse {
            id: "private-tool".into(),
            name: "private".into(),
            input: serde_json::json!({"secret":true}),
            call_id: None,
            signature: None,
            additional_params: None,
        });
        message.content.push(SerializableContent::Reasoning {
            id: None,
            text: "private-reasoning".into(),
            provider_content: Vec::new(),
        });
        let mut messages = Vec::new();
        let mut bytes = 0;
        assert!(append_text(&mut messages, &mut bytes, &message));
        assert_eq!(bytes, 8190);
        assert!(!messages[0].to_string().contains("private-tool"));
        assert!(!messages[0].to_string().contains("private-reasoning"));
        assert!(messages[0]["text"].as_str().unwrap().is_char_boundary(8190));
    }

    #[tokio::test]
    async fn execution_projection_excludes_history_and_resume_input() {
        fn text(role: &str, id: &str, text: &str) -> CheckpointMessage {
            let provider = if role == "user" {
                SerializableMessage::User {
                    content: vec![SerializableContent::Text { text: text.into() }],
                    tag: None,
                }
            } else {
                SerializableMessage::Assistant {
                    provider_state: None,
                    content: vec![SerializableContent::Text { text: text.into() }],
                    id: None,
                    tag: None,
                }
            };
            let mut message = CheckpointMessage::from_provider(provider);
            message.id = id.into();
            message.timestamp = 1;
            message
        }
        let input = text("user", "input", "authored-input");
        let mut hidden = text("assistant", "hidden", "private-plugin");
        hidden.plugin_tags.push("plugin:other:hidden".into());
        let snapshots = Arc::new(Mutex::new(HashMap::from([(
            "conversation".into(),
            CheckpointData {
                messages: vec![
                    text("user", "old-input", "private-history"),
                    text("assistant", "old-output", "private-history-output"),
                    input.clone(),
                    text("assistant", "fresh", "partial-output"),
                    hidden,
                    text("assistant", "resume", "resumed-output"),
                ],
                file_change_ids: Vec::new(),
                phase: Some(CheckpointPhase::Interrupted),
                flow: None,
            },
        )])));
        let writer = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots.clone(),
            "conversation".into(),
            None,
            vec![input],
        )
        .with_assistant_message_id(Some("fresh".into()));
        let observation = writer.conversation_observation().await;
        assert_eq!(observation["messages"].as_array().unwrap().len(), 3);
        assert!(!observation.to_string().contains("private-"));
        let resume = PromptCheckpointWriter::new(
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            "conversation".into(),
            None,
            Vec::new(),
        )
        .with_assistant_message_id(Some("resume".into()));
        let observation = resume.conversation_observation().await;
        assert_eq!(observation["messages"].as_array().unwrap().len(), 1);
        assert_eq!(observation["messages"][0]["text"], "resumed-output");
    }
}
