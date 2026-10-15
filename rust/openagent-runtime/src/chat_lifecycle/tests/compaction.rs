use super::*;

#[tokio::test]
async fn preflight_compaction_keeps_original_user_before_replay_boundary() {
    let data_dir = std::env::temp_dir().join(format!(
        "openagent-preflight-compaction-test-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(data_dir.clone()).expect("test database");
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(Some(memory))),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        vec![CheckpointMessage {
            provider_state: None,
            id: "stable-user-id".into(),
            role: "user".into(),
            content: vec![SerializableContent::Text {
                text: "continue".into(),
            }],
            items: None,
            status: CheckpointMessageStatus::Completed,
            timestamp: 10,
            first_token_at: None,
            completed_at: None,
            tags: Vec::new(),
            plugin_tags: Vec::new(),
            plugin_user_visible: true,
            plugin_model_visible: true,
            metadata: None,
        }],
    );
    let prompt = rig::completion::Message::user("continue");
    writer.begin_request(&[], &prompt).await;
    writer.persist(&prompt, &[]).await.expect("persist prompt");
    let original_session = writer.context_session().await;
    writer.stage_compaction(&prompt, &[]).await;
    assert_eq!(writer.context_session().await, original_session);

    let summary = messages_from_serializable(&[SerializableMessage::User {
        content: vec![SerializableContent::Text {
            text: "## Compacted Conversation Context\n\nsummary".into(),
        }],
        tag: Some(AgentMessageTag::ContextCompaction),
    }])
    .pop()
    .expect("summary message");
    writer
        .persist_compacted(&prompt, std::slice::from_ref(&summary))
        .await
        .expect("persist compacted request");
    let compacted_session = writer.context_session().await;
    assert_ne!(compacted_session.id, original_session.id);
    assert_eq!(
        compacted_session.previous_id.as_deref(),
        Some(original_session.id.as_str())
    );
    let compacted_checkpoint_id = writer
        .latest_checkpoint_id()
        .await
        .expect("compacted checkpoint");
    writer
        .persist(&prompt, std::slice::from_ref(&summary))
        .await
        .expect("repeat compacted request");
    assert_eq!(
        writer.latest_checkpoint_id().await.as_deref(),
        Some(compacted_checkpoint_id.as_str()),
        "the provider hook must not persist the same compacted snapshot twice"
    );
    assert_eq!(writer.context_session().await, compacted_session);

    let snapshots = snapshots.lock().await;
    let messages = &snapshots
        .get("conversation")
        .expect("active snapshot")
        .messages;
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0].id, "stable-user-id");
    assert!(messages[0].tags.is_empty());
    assert_eq!(messages[1].role, "ui");
    assert_eq!(messages[2].role, "user");
    assert_eq!(messages[2].tags, vec![AgentMessageTag::ContextCompaction]);
    assert_ne!(messages[2].id, messages[0].id);
    assert!(matches!(
        messages[2].content.as_slice(),
        [SerializableContent::Text { text: summary }, SerializableContent::Text { text: prompt }]
            if summary.contains("Compacted Conversation Context") && prompt == "continue"
    ));
    drop(snapshots);
    drop(writer);
    std::fs::remove_dir_all(data_dir).expect("remove test database");
}

#[test]
fn identifies_untagged_compaction_summary_after_rig_round_trip() {
    let messages = vec![
        SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "older request".into(),
            }],
            tag: None,
        },
        // Tags are intentionally absent after conversion through Rig.
        SerializableMessage::System {
            content: "## Compacted Conversation Context\n\nsummary".into(),
            tag: None,
        },
        SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "replayed request".into(),
            }],
            tag: None,
        },
    ];

    assert_eq!(latest_context_compaction_boundary(&messages), Some(1));
}

#[test]
fn identifies_synthetic_interrupt_tool_results() {
    let item = SerializableContent::ToolResult {
        tool_use_id: "tool-1".into(),
        call_id: None,
        content: vec![rig::message::ToolResultContent::text(
            serde_json::json!({
                "__openagent_interrupt": true,
                "kind": "ask_user",
                "request": {
                    "request_id": "request-1",
                    "conv_id": null,
                    "kind": "ask_user",
                    "title": null,
                    "description": null,
                    "fields": [],
                    "submit_label": null,
                    "cancel_label": null
                }
            })
            .to_string(),
        )],
        meta: None,
    };

    assert!(is_interrupt_tool_result(&item));
}

#[test]
fn compaction_replay_prompt_skips_trailing_tool_result() {
    let messages = vec![
        SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "user-authored request".into(),
            }],
            tag: None,
        },
        SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::ToolUse {
                id: "call-1".into(),
                call_id: None,
                name: "read_file".into(),
                input: json!({"path": "src/lib.rs"}),
                signature: None,
                additional_params: None,
            }],
            tag: None,
        },
        SerializableMessage::User {
            content: vec![SerializableContent::ToolResult {
                tool_use_id: "call-1".into(),
                call_id: None,
                content: vec![rig::message::ToolResultContent::text("file contents")],
                meta: None,
            }],
            tag: None,
        },
    ];

    let prompt = latest_text_user_prompt(&messages, &[]).expect("textual user prompt");
    let serialized = serde_json::to_value(crate::checkpoint::to_serializable(&prompt))
        .expect("serializable prompt");
    assert_eq!(serialized["content"][0]["text"], "user-authored request");
}

#[test]
fn compaction_replay_prompt_strips_inline_summary_context() {
    let messages = vec![SerializableMessage::User {
        content: vec![
            SerializableContent::Text {
                text: "## Compacted Conversation Context\n\nsummary".into(),
            },
            SerializableContent::Text {
                text: "user-authored request".into(),
            },
        ],
        tag: Some(AgentMessageTag::ContextCompaction),
    }];

    let prompt = latest_text_user_prompt(&messages, &[]).expect("replayed user prompt");
    let serialized = serde_json::to_value(crate::checkpoint::to_serializable(&prompt))
        .expect("serializable prompt");
    assert_eq!(serialized["content"].as_array().map(Vec::len), Some(1));
    assert_eq!(serialized["content"][0]["text"], "user-authored request");
}
