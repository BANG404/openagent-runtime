use super::*;

#[tokio::test]
async fn retry_request_sequence_tracks_requests_without_persistence() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots,
        "conversation".into(),
        None,
        Vec::new(),
    );
    writer
        .begin_request(&[], &rig::completion::Message::user("hello"))
        .await;

    writer
        .persist_current_snapshot()
        .await
        .expect("first request");
    assert_eq!(writer.retry_request_sequence().await, 1);
    writer
        .persist_current_snapshot()
        .await
        .expect("same request retry");
    assert_eq!(writer.retry_request_sequence().await, 1);

    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::Text {
                text: "next request".into(),
            }],
            tag: None,
        })
        .await;
    writer
        .persist_current_snapshot()
        .await
        .expect("next request");
    assert_eq!(writer.retry_request_sequence().await, 2);
}

#[tokio::test]
async fn retry_record_repeats_only_attempt_output_the_turn_has_not_persisted() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = retry_test_writer(snapshots.clone());
    append_durable_turn(
        &writer,
        "今日的科技新闻",
        vec![
            SerializableContent::Text {
                text: "我为您搜索今天的科技新闻。".into(),
            },
            SerializableContent::ToolUse {
                id: "call-1".into(),
                call_id: None,
                name: "web_search_exa".into(),
                input: json!({"query": "今日科技新闻"}),
                signature: None,
                additional_params: None,
            },
        ],
    )
    .await;

    writer
        .append_retry_attempt(
            vec![
                json!({"type": "text", "content": "我为您搜索今天的科技新闻。"}),
                json!({
                    "type": "tool_call",
                    "name": "web_search_exa",
                    "args": "{\n  \"query\": \"今日科技新闻\"\n}",
                    "result": "Title: RAMageddon",
                }),
                json!({"type": "text", "content": "搜索失败前的临时输出"}),
            ],
            1,
            4,
            "MiniMax-M3",
            "invalid status code 400",
        )
        .await
        .expect("retry record");

    let snapshots = snapshots.lock().await;
    let record = retry_record(&snapshots["conversation"]);
    assert_eq!(record["attempt"], 1);
    assert_eq!(record["maxAttempts"], 4);
    assert_eq!(record["model"], "MiniMax-M3");
    assert_eq!(record["error"], "invalid status code 400");
    assert_eq!(
        record["items"],
        json!([{"type": "text", "content": "搜索失败前的临时输出"}]),
        "output the restored snapshot already renders must not repeat in the retry record"
    );
    assert_eq!(
        checkpoint_agent_messages(&snapshots["conversation"].messages).len(),
        2,
        "the retry record stays UI-only"
    );
}

#[tokio::test]
async fn retry_record_keeps_attempt_output_only_an_earlier_turn_renders() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = retry_test_writer(snapshots.clone());
    append_durable_turn(
        &writer,
        "first request",
        vec![SerializableContent::Text {
            text: "same words".into(),
        }],
    )
    .await;
    writer
        .append_stream_message(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "second request".into(),
            }],
            tag: None,
        })
        .await;

    writer
        .append_retry_attempt(
            vec![json!({"type": "text", "content": "same words"})],
            2,
            4,
            "MiniMax-M3",
            "boom",
        )
        .await
        .expect("retry record");

    let snapshots = snapshots.lock().await;
    assert_eq!(
        retry_record(&snapshots["conversation"])["items"],
        json!([{"type": "text", "content": "same words"}]),
        "an earlier turn's identical text must not hide this attempt's output"
    );
}

#[tokio::test]
async fn retry_record_matches_calls_by_payload_and_keeps_the_repeats_the_turn_missed() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = retry_test_writer(snapshots.clone());
    append_durable_turn(
        &writer,
        "inspect the workspace",
        vec![
            SerializableContent::ToolUse {
                id: "call-1".into(),
                call_id: None,
                name: "exec_command".into(),
                input: json!({"cmd": "ls"}),
                signature: None,
                additional_params: None,
            },
            // A provider may deliver the arguments as an encoded string,
            // and the item then carries them verbatim.
            SerializableContent::ToolUse {
                id: "call-2".into(),
                call_id: None,
                name: "exec_command".into(),
                input: json!("{\"cmd\":\"pwd\"}"),
                signature: None,
                additional_params: None,
            },
        ],
    )
    .await;

    writer
        .append_retry_attempt(
            vec![
                json!({"type": "tool_call", "name": "exec_command", "args": "{\n  \"cmd\": \"ls\"\n}"}),
                json!({"type": "tool_call", "name": "exec_command", "args": "{\"cmd\":\"pwd\"}"}),
                json!({"type": "tool_call", "name": "exec_command", "args": "{\n  \"cmd\": \"ls\"\n}"}),
            ],
            1,
            4,
            "MiniMax-M3",
            "boom",
        )
        .await
        .expect("retry record");

    let snapshots = snapshots.lock().await;
    assert_eq!(
        retry_record(&snapshots["conversation"])["items"],
        json!([{"type": "tool_call", "name": "exec_command", "args": "{\n  \"cmd\": \"ls\"\n}"}]),
        "a durable call covers one item, so the unpersisted repeat survives"
    );
}

#[test]
fn retry_restores_the_complete_system_compaction_boundary() {
    let summary = "This summary replaces older checkpoint messages.\n\nKeep exact state.";
    let checkpoint = CheckpointData {
        messages: crate::checkpoint::unify_checkpoint_messages(
            vec![
                SerializableMessage::User {
                    content: vec![SerializableContent::Text {
                        text: "old request".into(),
                    }],
                    tag: None,
                },
                SerializableMessage::System {
                    content: summary.into(),
                    tag: Some(AgentMessageTag::ContextCompaction),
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

    assert_eq!(
        history,
        vec![rig::completion::Message::System {
            content: summary.into(),
        }]
    );
    assert!(matches!(prompt, rig::completion::Message::User { .. }));
}
