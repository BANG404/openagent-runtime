use super::*;

#[tokio::test]
async fn startup_recovery_terminalizes_an_orphaned_first_run_atomically() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-orphaned-startup-conversation-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_active_conversation(test_conversation("conv", "Orphaned", 1, false))
        .await
        .unwrap();
    memory
        .create_branch(BranchMeta {
            id: "branch".into(),
            conv_id: "conv".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .unwrap();
    let recovery = CheckpointData {
        messages: vec![
            CheckpointMessage {
                provider_state: None,
                id: "user".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "unfinished request".into(),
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
            },
            CheckpointMessage {
                provider_state: None,
                id: "assistant".into(),
                role: "assistant".into(),
                content: vec![SerializableContent::Text {
                    text: "partial response".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 11,
                first_token_at: Some(12),
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            },
        ],
        file_change_ids: vec!["change".into()],
        phase: Some(CheckpointPhase::BeforeCompletion),
        flow: None,
    };
    let metadata = CheckpointMetadataFields {
        step: 1,
        tools_used: vec!["tool".into()],
        turn: Some(CheckpointTurnMetadata {
            id: "assistant".into(),
            input_message_id: "user".into(),
            response_message_id: "assistant".into(),
            status: CheckpointTurnStatus::Running,
            started_at: 10,
            first_token_at: Some(12),
            completed_at: None,
            duration_ms: None,
        }),
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "recovery".into(),
            None,
            serde_json::to_string(&metadata).unwrap(),
            &recovery,
        )
        .await
        .unwrap();

    assert_eq!(
        memory
            .recover_orphaned_startup_conversations("workspace".into(), &["conv".into()])
            .await
            .unwrap(),
        Vec::<String>::new(),
        "an active Runtime conversation must not be recovered"
    );
    assert_eq!(
        memory
            .get_latest_checkpoint("conv".into())
            .await
            .unwrap()
            .unwrap()
            .1
            .phase,
        Some(CheckpointPhase::BeforeCompletion)
    );

    let recovered = memory
        .recover_orphaned_startup_conversations("workspace".into(), &[])
        .await
        .unwrap();
    assert_eq!(recovered, vec!["conv"]);
    let terminal_id = memory
        .get_active_branch_tip("conv".into())
        .await
        .unwrap()
        .expect("orphaned run should be recovered");
    assert_eq!(
        memory.get_active_branch_tip("conv".into()).await.unwrap(),
        Some(terminal_id.clone())
    );
    assert_eq!(
        memory.get_branches("conv".into()).await.unwrap()[0].head_checkpoint_id,
        Some(terminal_id.clone())
    );
    let (terminal_meta, terminal) = memory
        .get_checkpoint(terminal_id.clone())
        .await
        .unwrap()
        .expect("terminal checkpoint");
    assert_eq!(
        terminal_meta.parent_checkpoint_id.as_deref(),
        Some("recovery")
    );
    assert_eq!(terminal.phase, Some(CheckpointPhase::FinalCancelled));
    assert_eq!(terminal.file_change_ids, vec!["change"]);
    assert_eq!(
        terminal.messages[1].status,
        CheckpointMessageStatus::Aborted
    );
    assert!(matches!(
        terminal.messages.last().unwrap().content.as_slice(),
        [SerializableContent::RuntimeInterrupted { .. }]
    ));
    assert_eq!(checkpoint_agent_messages(&terminal.messages).len(), 2);
    let terminal_metadata: CheckpointMetadataFields =
        serde_json::from_str(&terminal_meta.metadata).unwrap();
    assert_eq!(terminal_metadata.tools_used, vec!["tool"]);
    assert_eq!(
        terminal_metadata.turn.unwrap().status,
        CheckpointTurnStatus::Cancelled
    );
    let renderable = memory
        .get_renderable_checkpoints("conv".into())
        .await
        .unwrap();
    assert_eq!(renderable.len(), 1);
    assert_eq!(renderable[0].meta.checkpoint_id, terminal_id);
    assert_eq!(renderable[0].meta.parent_checkpoint_id, None);
    assert_eq!(
        memory
            .recover_orphaned_startup_conversations("workspace".into(), &[])
            .await
            .unwrap(),
        Vec::<String>::new(),
        "startup recovery must be idempotent"
    );

    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn startup_recovery_terminalizes_a_later_orphaned_turn() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-orphaned-later-turn-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_active_conversation(test_conversation("conv", "Orphaned later turn", 1, false))
        .await
        .unwrap();
    memory
        .create_branch(BranchMeta {
            id: "branch".into(),
            conv_id: "conv".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .unwrap();
    let completed = CheckpointData {
        messages: vec![CheckpointMessage {
            provider_state: None,
            id: "previous-user".into(),
            role: "user".into(),
            content: vec![SerializableContent::Text {
                text: "previous request".into(),
            }],
            items: None,
            status: CheckpointMessageStatus::Completed,
            timestamp: 1,
            first_token_at: None,
            completed_at: Some(2),
            tags: Vec::new(),
            plugin_tags: Vec::new(),
            plugin_user_visible: true,
            plugin_model_visible: true,
            metadata: None,
        }],
        file_change_ids: Vec::new(),
        phase: Some(CheckpointPhase::FinalCompleted),
        flow: None,
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "completed".into(),
            None,
            "{\"step\":1,\"tools_used\":[]}".into(),
            &completed,
        )
        .await
        .unwrap();
    memory
        .set_branch_head("branch".into(), "completed".into())
        .await
        .unwrap();
    memory
        .set_active_branch_tip("conv".into(), "completed".into())
        .await
        .unwrap();

    let pending = CheckpointData {
        messages: vec![
            completed.messages[0].clone(),
            CheckpointMessage {
                provider_state: None,
                id: "later-user".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "later request".into(),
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
            },
            CheckpointMessage {
                provider_state: None,
                id: "later-assistant".into(),
                role: "assistant".into(),
                content: vec![SerializableContent::Text {
                    text: "partial later response".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 11,
                first_token_at: Some(12),
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            },
        ],
        file_change_ids: Vec::new(),
        phase: Some(CheckpointPhase::BeforeCompletion),
        flow: None,
    };
    let metadata = CheckpointMetadataFields {
        step: 2,
        tools_used: Vec::new(),
        turn: Some(CheckpointTurnMetadata {
            id: "later-assistant".into(),
            input_message_id: "later-user".into(),
            response_message_id: "later-assistant".into(),
            status: CheckpointTurnStatus::Running,
            started_at: 10,
            first_token_at: Some(12),
            completed_at: None,
            duration_ms: None,
        }),
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "pending".into(),
            Some("completed".into()),
            serde_json::to_string(&metadata).unwrap(),
            &pending,
        )
        .await
        .unwrap();

    assert_eq!(
        memory
            .recover_orphaned_startup_conversations("workspace".into(), &[])
            .await
            .unwrap(),
        vec!["conv"]
    );
    let terminal_id = memory
        .get_active_branch_tip("conv".into())
        .await
        .unwrap()
        .expect("later orphaned turn should be recovered");
    assert_ne!(terminal_id, "completed");
    assert_eq!(
        memory.get_branches("conv".into()).await.unwrap()[0].head_checkpoint_id,
        Some(terminal_id.clone())
    );
    let renderable = memory
        .get_renderable_checkpoints("conv".into())
        .await
        .unwrap();
    assert_eq!(renderable.len(), 2);
    assert_eq!(renderable[0].meta.checkpoint_id, "completed");
    assert_eq!(renderable[1].meta.checkpoint_id, terminal_id);
    assert_eq!(
        renderable[1].meta.parent_checkpoint_id.as_deref(),
        Some("completed")
    );
    assert_eq!(
        renderable[1].data.phase,
        Some(CheckpointPhase::FinalCancelled)
    );

    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn startup_recovery_does_not_guess_between_unheaded_branches() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-ambiguous-startup-conversation-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_active_conversation(test_conversation("conv", "Ambiguous", 1, false))
        .await
        .unwrap();
    for branch_id in ["branch-a", "branch-b"] {
        memory
            .create_branch(BranchMeta {
                id: branch_id.into(),
                conv_id: "conv".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .unwrap();
    }
    memory
        .create_checkpoint(
            "conv".into(),
            "recovery".into(),
            None,
            "{\"step\":1,\"tools_used\":[]}".into(),
            &CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: Some(CheckpointPhase::BeforeCompletion),
                flow: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        memory
            .recover_orphaned_startup_conversations("workspace".into(), &[])
            .await
            .unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(
        memory
            .get_latest_checkpoint("conv".into())
            .await
            .unwrap()
            .unwrap()
            .1
            .phase,
        Some(CheckpointPhase::BeforeCompletion)
    );
    assert!(memory
        .get_renderable_checkpoints("conv".into())
        .await
        .unwrap()
        .is_empty());

    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}
