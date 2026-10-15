use super::*;

#[tokio::test]
async fn native_response_replaces_provisional_output_and_retry_keeps_hook_input() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        Vec::new(),
    )
    .with_assistant_message_id(Some("stable-assistant".into()));
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "hello".into(),
            }],
            tag: None,
        })
        .await;
    writer.begin_model_response().await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            tag: None,
            content: vec![SerializableContent::Text {
                text: "provisional".into(),
            }],
        })
        .await;
    let response = rig::completion::CompletionResponse::new(
        vec![rig::message::AssistantContent::text("accepted")],
        rig::completion::Usage::new(),
        rig::message::Origin::new("openai.responses", "openai", "gpt-5"),
        json!({}),
    );
    writer.attach_provider_response(&response).await;
    {
        let snapshots = snapshots.lock().await;
        let snapshot = &snapshots["conversation"];
        assert_eq!(snapshot.messages.len(), 2);
        assert_eq!(snapshot.messages[1].id, "stable-assistant");
        assert_eq!(
            crate::checkpoint::checkpoint_message_text(&snapshot.messages[1].content),
            "accepted"
        );
        assert!(snapshot.messages[1].provider_state.is_some());
    }
    writer
        .append_stream_message(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "hook feedback".into(),
            }],
            tag: None,
        })
        .await;
    writer.discard_model_response().await;
    let snapshots = snapshots.lock().await;
    let snapshot = &snapshots["conversation"];
    assert_eq!(snapshot.messages.len(), 2);
    assert!(snapshot
        .messages
        .iter()
        .all(|message| message.role == "user"));
    assert_eq!(
        crate::checkpoint::checkpoint_message_text(&snapshot.messages[1].content),
        "hook feedback"
    );
}

#[tokio::test]
async fn selected_tool_progress_advances_branch_and_active_tips() {
    let data_dir = std::env::temp_dir().join(format!(
        "openagent-selected-tool-progress-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(data_dir.clone()).expect("test database");
    memory
        .create_conversation(ConversationMeta {
            id: "conversation".into(),
            title: "plugin workflow".into(),
            workspace: String::new(),
            created_at: 1,
            updated_at: 1,
            pinned: false,
            is_last_active: false,
            parent_conv_id: None,
            compacted_from_conv_id: None,
            flow_kind: None,
            flow_status: None,
            role_id: None,
        })
        .await
        .expect("conversation");
    memory
        .create_branch(BranchMeta {
            id: "branch".into(),
            conv_id: "conversation".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .expect("branch");
    let memory = Arc::new(Mutex::new(Some(memory)));
    let snapshots = Arc::new(Mutex::new(HashMap::from([(
        "conversation".to_string(),
        CheckpointData {
            messages: Vec::new(),
            file_change_ids: Vec::new(),
            phase: None,
            flow: Some(
                crate::plugin_flow::plugin_projection(
                    "demo-workflow",
                    serde_json::json!({
                        "plugin_id": "demo-workflow",
                        "flow_id": "plugin:demo-workflow:run",
                        "title": "run package workflow",
                        "package_status": "running",
                    }),
                )
                .unwrap(),
            ),
        },
    )])));
    let writer = PromptCheckpointWriter::new(
        memory.clone(),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots,
        "conversation".into(),
        None,
        Vec::new(),
    )
    .with_branch_id(Some("branch".into()));

    writer
        .persist_current_snapshot_and_select()
        .await
        .expect("persist selected progress");
    let checkpoint_id = writer.latest_checkpoint_id().await.expect("checkpoint id");
    let guard = memory.lock().await;
    let stored_memory = guard.as_ref().expect("memory");
    assert_eq!(
        stored_memory
            .get_active_branch_tip("conversation".into())
            .await
            .expect("active tip")
            .as_deref(),
        Some(checkpoint_id.as_str())
    );
    assert!(stored_memory
        .get_checkpoint_view("conversation".into(), None)
        .await
        .expect("active tool progress must not break product restore")
        .is_empty());
    assert!(stored_memory
        .get_checkpoint_view("conversation".into(), Some(checkpoint_id.clone()))
        .await
        .expect("internal UI event must preserve the live projection")
        .is_empty());
    assert_eq!(
        stored_memory
            .get_branches("conversation".into())
            .await
            .expect("branches")[0]
            .head_checkpoint_id
            .as_deref(),
        Some(checkpoint_id.as_str())
    );
    drop(guard);
    drop(writer);
    drop(memory);
    std::fs::remove_dir_all(data_dir).expect("remove test database");
}

#[tokio::test]
async fn recovery_snapshots_preserve_the_command_user_message_id() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        vec![CheckpointMessage {
            provider_state: None,
            id: "stable-user-id".into(),
            role: "user".into(),
            content: vec![SerializableContent::Text {
                text: "hello".into(),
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

    writer
        .begin_request(&[], &rig::completion::Message::user("hello"))
        .await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::ToolUse {
                id: "ask-1".into(),
                call_id: None,
                name: "ask_user".into(),
                input: json!({}),
                signature: None,
                additional_params: None,
            }],
            tag: None,
        })
        .await;

    let snapshots = snapshots.lock().await;
    let snapshot = snapshots.get("conversation").expect("active snapshot");
    let user = snapshot
        .messages
        .iter()
        .find(|message| message.role == "user")
        .expect("user message");
    assert_eq!(user.id, "stable-user-id");
    assert_eq!(user.timestamp, 10);
    let assistant = snapshot
        .messages
        .iter()
        .find(|message| message.role == "assistant")
        .expect("assistant message");
    assert!(assistant.first_token_at.is_some());
}

#[tokio::test]
async fn stream_snapshot_uses_the_preallocated_assistant_message_id() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        Vec::new(),
    )
    .with_assistant_message_id(Some("stable-assistant-id".into()));

    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "hello".into(),
            }],
            tag: None,
        })
        .await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::Text {
                text: "first".into(),
            }],
            tag: None,
        })
        .await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::Text {
                text: " second".into(),
            }],
            tag: None,
        })
        .await;

    let snapshots = snapshots.lock().await;
    let assistant = snapshots["conversation"]
        .messages
        .iter()
        .find(|message| message.role == "assistant")
        .expect("assistant message");
    assert_eq!(assistant.id, "stable-assistant-id");
    assert_eq!(
        assistant.content,
        vec![SerializableContent::Text {
            text: "first second".into(),
        }]
    );
}

#[tokio::test]
async fn initial_user_prompt_preserves_attachments_and_display_metadata() {
    use rig::message::UserContent;

    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let attachment_items = serde_json::json!([
        {
            "type": "attachment",
            "attachment": {
                "path": "C:\\workspace\\screenshot.png",
                "name": "screenshot.png",
                "kind": "image"
            }
        },
        {
            "type": "attachment",
            "attachment": {
                "path": "C:\\workspace\\notes.pdf",
                "name": "notes.pdf",
                "kind": "document"
            }
        }
    ])
    .to_string();
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        vec![CheckpointMessage {
            provider_state: None,
            id: "stable-user-id".into(),
            role: "user".into(),
            content: vec![SerializableContent::Text {
                text: "inspect these".into(),
            }],
            items: Some(attachment_items.clone()),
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
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![
                SerializableContent::Text {
                    text: "inspect these".into(),
                },
                SerializableContent::Attachment {
                    blob_id: "sha256:image".into(),
                    name: "screenshot.png".into(),
                    mime_type: "image/png".into(),
                    kind: AttachmentKind::Image,
                    data: b"image".to_vec(),
                },
                SerializableContent::Attachment {
                    blob_id: "sha256:document".into(),
                    name: "notes.pdf".into(),
                    mime_type: "application/pdf".into(),
                    kind: AttachmentKind::Document,
                    data: b"document".to_vec(),
                },
            ],
            tag: None,
        })
        .await;

    let snapshot = snapshots
        .lock()
        .await
        .get("conversation")
        .cloned()
        .expect("seeded snapshot");
    assert_eq!(snapshot.messages.len(), 1);
    assert_eq!(snapshot.messages[0].id, "stable-user-id");
    assert_eq!(
        snapshot.messages[0].items.as_deref(),
        Some(attachment_items.as_str())
    );
    assert_eq!(
        checkpoint_agent_messages(&snapshot.messages).len(),
        1,
        "one Rig user message must retain all attachment content"
    );

    let (_, prompt) = request_from_checkpoint(snapshot.clone()).expect("provider request");
    let rig::completion::Message::User { content } = prompt else {
        panic!("expected user prompt");
    };
    assert_eq!(content.len(), 3);
    assert!(matches!(content.iter().nth(1), Some(UserContent::Image(_))));
    assert!(matches!(
        content.iter().nth(2),
        Some(UserContent::Document(_))
    ));

    let persisted = serde_json::to_value(snapshot).expect("checkpoint json");
    assert_eq!(persisted["messages"][0]["items"], attachment_items);
    assert_eq!(persisted["messages"][0]["content"][1]["type"], "attachment");
    assert_eq!(persisted["messages"][0]["content"][2]["name"], "notes.pdf");
    assert!(persisted["messages"][0]["content"][1].get("data").is_none());
}

#[tokio::test]
async fn plugin_command_keeps_raw_input_visible_without_replaying_it_to_provider() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let display = CheckpointMessage::from_chat_record(&ChatMessageRecord {
        id: "plugin-input".into(),
        conv_id: "conversation".into(),
        checkpoint_id: None,
        role: "user".into(),
        content: "/demo-workflow ship the release".into(),
        items: None,
        aborted: false,
        timestamp: 10,
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: vec![AgentMessageTag::PluginCommandInput],
        plugin_tags: Vec::new(),
    });
    assert!(display.plugin_user_visible);
    assert!(!display.plugin_model_visible);

    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        vec![display],
    );
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "Execute the package workflow for: ship the release".into(),
            }],
            tag: None,
        })
        .await;
    writer
        .tag_latest_text_user_with_plugin("plugin:demo-workflow:control".into(), false, true)
        .await;

    let snapshot = snapshots
        .lock()
        .await
        .get("conversation")
        .cloned()
        .expect("seeded plugin snapshot");
    assert_eq!(snapshot.messages.len(), 2);
    assert_eq!(
        checkpoint_message_display_text(&snapshot.messages[0]),
        "/demo-workflow ship the release"
    );
    assert_eq!(
        checkpoint_message_display_text(&snapshot.messages[1]),
        "Execute the package workflow for: ship the release"
    );
    assert!(snapshot.messages[0]
        .tags
        .contains(&AgentMessageTag::PluginCommandInput));
    assert!(!snapshot.messages[0].plugin_model_visible);
    assert!(snapshot.messages[1]
        .plugin_tags
        .iter()
        .any(|tag| tag == "plugin:demo-workflow:control"));
    assert!(!snapshot.messages[1].plugin_user_visible);

    let provider = checkpoint_agent_messages(&snapshot.messages);
    assert_eq!(provider.len(), 1);
    assert_eq!(
        checkpoint_message_display_text(&CheckpointMessage::from_provider(
            provider.into_iter().next().expect("provider prompt"),
        )),
        "Execute the package workflow for: ship the release"
    );
}

#[tokio::test]
async fn cancellation_persists_the_same_stream_snapshot_without_history_merge() {
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
        "conversation".into(),
        None,
        vec![CheckpointMessage {
            provider_state: None,
            id: "stable-user-id".into(),
            role: "user".into(),
            content: vec![SerializableContent::Text {
                text: "hello".into(),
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
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "hello".into(),
            }],
            tag: None,
        })
        .await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::Text {
                text: "partial".into(),
            }],
            tag: None,
        })
        .await;

    let (_, checkpoint, _) = writer
        .persist_terminal_snapshot(
            CheckpointPhase::FinalCancelled,
            None,
            vec!["change-1".into()],
            Vec::new(),
        )
        .await
        .expect("cancelled snapshot");

    assert_eq!(checkpoint.phase, Some(CheckpointPhase::FinalCancelled));
    assert_eq!(checkpoint.file_change_ids, vec!["change-1"]);
    assert_eq!(checkpoint.messages.len(), 3);
    assert_eq!(checkpoint.messages[0].id, "stable-user-id");
    assert_eq!(
        checkpoint.messages[1].status,
        CheckpointMessageStatus::Aborted
    );
    assert!(matches!(
        &checkpoint.messages[1].content[0],
        SerializableContent::Text { text } if text == "partial"
    ));
    assert!(matches!(
        &checkpoint.messages[2].content[0],
        SerializableContent::RuntimeInterrupted { reason }
            if reason == "The agent run was interrupted."
    ));
    assert_eq!(
        checkpoint_agent_messages(&checkpoint.messages).len(),
        2,
        "the UI-only interruption must not enter provider history"
    );
}

#[tokio::test]
async fn failure_persists_a_ui_only_runtime_error_reason() {
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
        "conversation".into(),
        None,
        vec![CheckpointMessage {
            provider_state: None,
            id: "stable-user-id".into(),
            role: "user".into(),
            content: vec![SerializableContent::Text {
                text: "hello".into(),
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
    let reason = "[1/2] primary\nupstream unavailable\n\n[2/2] fallback\ninvalid payload";
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "hello".into(),
            }],
            tag: None,
        })
        .await;

    let (_, checkpoint, _) = writer
        .persist_terminal_snapshot(
            CheckpointPhase::FinalFailed,
            Some(reason.into()),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("failed snapshot");

    assert_eq!(checkpoint.phase, Some(CheckpointPhase::FinalFailed));
    assert_eq!(checkpoint.messages.len(), 2);
    assert!(matches!(
        &checkpoint.messages[1].content[0],
        SerializableContent::RuntimeError {
            reason: persisted_reason
        } if persisted_reason == reason
    ));
    assert_eq!(
        checkpoint_agent_messages(&checkpoint.messages).len(),
        1,
        "the UI-only error must not enter provider history"
    );
}

#[test]
fn restores_history_and_prompt_from_before_completion_checkpoint() {
    let checkpoint = CheckpointData {
        messages: crate::checkpoint::unify_checkpoint_messages(
            vec![
                SerializableMessage::User {
                    content: vec![SerializableContent::Text {
                        text: "original request".into(),
                    }],
                    tag: None,
                },
                SerializableMessage::Assistant {
                    provider_state: None,
                    id: None,
                    content: vec![SerializableContent::Text {
                        text: "completed tool round".into(),
                    }],
                    tag: None,
                },
                SerializableMessage::User {
                    content: vec![SerializableContent::Text {
                        text: "latest provider prompt".into(),
                    }],
                    tag: None,
                },
            ],
            Vec::new(),
            &[],
        ),
        file_change_ids: Vec::new(),
        phase: None,
        flow: None,
    };

    let (history, prompt) = request_from_checkpoint(checkpoint).expect("request snapshot");

    assert_eq!(history.len(), 2);
    let serialized = serde_json::to_value(crate::checkpoint::to_serializable(&prompt))
        .expect("serializable prompt");
    assert_eq!(serialized["role"], "user");
    assert_eq!(serialized["content"][0]["text"], "latest provider prompt");
}
