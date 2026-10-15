use super::*;

#[tokio::test]
async fn follow_up_suggestions_are_restored_with_their_logical_turn() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-follow-up-suggestions-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(test_conversation("conv", "Suggestions", 1, false))
        .await
        .unwrap();
    let data = CheckpointData {
        messages: vec![
            CheckpointMessage {
                provider_state: None,
                id: "user".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "Help me continue".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 1,
                first_token_at: None,
                completed_at: Some(1),
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            },
            CheckpointMessage {
                provider_state: None,
                id: "assistant-record".into(),
                role: "assistant".into(),
                content: vec![SerializableContent::Text {
                    text: "Here is a response".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 2,
                first_token_at: Some(2),
                completed_at: Some(3),
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            },
        ],
        file_change_ids: Vec::new(),
        phase: Some(CheckpointPhase::FinalCompleted),
        flow: None,
    };
    let metadata = CheckpointMetadataFields {
        step: 1,
        tools_used: Vec::new(),
        turn: Some(CheckpointTurnMetadata {
            id: "logical-response".into(),
            input_message_id: "user".into(),
            response_message_id: "logical-response".into(),
            status: CheckpointTurnStatus::Completed,
            started_at: 1,
            first_token_at: Some(2),
            completed_at: Some(3),
            duration_ms: Some(2),
        }),
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "checkpoint".into(),
            None,
            serde_json::to_string(&metadata).unwrap(),
            &data,
        )
        .await
        .unwrap();
    let suggestions = vec![
        "Continue with tests".to_string(),
        "Review the design".to_string(),
        "Summarize the result".to_string(),
    ];
    memory
        .save_follow_up_suggestions(
            "conv".into(),
            "logical-response".into(),
            suggestions.clone(),
        )
        .await
        .unwrap();

    let renderable = memory
        .get_renderable_checkpoints("conv".into())
        .await
        .unwrap();
    assert_eq!(renderable.len(), 1);
    assert_eq!(renderable[0].follow_up_suggestions, suggestions);

    memory.delete_conversation("conv".into()).await.unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM follow_up_suggestions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(remaining, 0);
    drop(conn);
    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn new_conversation_suggestions_are_scoped_by_workspace_and_language() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-new-conversation-suggestions-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let suggestions = vec![
        "Continue with tests".to_string(),
        "Review the design".to_string(),
        "Summarize the result".to_string(),
    ];
    memory
        .save_new_conversation_suggestions("/workspace-a".into(), "en".into(), suggestions.clone())
        .await
        .unwrap();

    assert_eq!(
        memory
            .get_new_conversation_suggestions("/workspace-a".into(), "en".into())
            .await
            .unwrap(),
        suggestions
    );
    assert!(memory
        .get_new_conversation_suggestions("/workspace-a".into(), "zh".into())
        .await
        .unwrap()
        .is_empty());
    assert!(memory
        .get_new_conversation_suggestions("/workspace-b".into(), "en".into())
        .await
        .unwrap()
        .is_empty());

    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}
