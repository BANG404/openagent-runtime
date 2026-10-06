use super::*;

#[tokio::test]
async fn branch_mutations_reject_checkpoints_from_another_conversation() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-branch-isolation-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    for conv_id in ["conversation-a", "conversation-b"] {
        memory
            .create_conversation(test_conversation(conv_id, conv_id, 1, false))
            .await
            .unwrap();
    }
    memory
        .create_branch(BranchMeta {
            id: "branch-b".into(),
            conv_id: "conversation-b".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .unwrap();
    memory
        .create_checkpoint(
            "conversation-a".into(),
            "checkpoint-a".into(),
            None,
            "{}".into(),
            &CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
                flow: None,
            },
        )
        .await
        .unwrap();

    assert!(memory
        .create_branch(BranchMeta {
            id: "cross-parent".into(),
            conv_id: "conversation-a".into(),
            parent_branch_id: Some("branch-b".into()),
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .is_err());
    assert!(memory
        .create_branch(BranchMeta {
            id: "cross-fork".into(),
            conv_id: "conversation-b".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: Some("checkpoint-a".into()),
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .is_err());

    assert!(memory
        .set_branch_head("branch-b".into(), "checkpoint-a".into())
        .await
        .is_err());
    assert!(memory
        .set_active_branch_tip("conversation-b".into(), "checkpoint-a".into())
        .await
        .is_err());

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn subagent_flow_identity_survives_plain_checkpoint_selection_and_restart() {
    let dir =
        std::env::temp_dir().join(format!("openagent-subagent-flow-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(ConversationMeta {
            id: "parent".into(),
            title: "Parent".into(),
            workspace: "workspace".into(),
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
        .unwrap();
    memory
        .create_conversation(ConversationMeta {
            id: "child".into(),
            title: "worker".into(),
            workspace: "workspace".into(),
            created_at: 1,
            updated_at: 1,
            pinned: false,
            is_last_active: false,
            parent_conv_id: Some("parent".into()),
            compacted_from_conv_id: None,
            flow_kind: Some("subagent_v2".into()),
            flow_status: Some("completed".into()),
            role_id: None,
        })
        .await
        .unwrap();
    memory
        .set_subagent_config(
            "child".into(),
            SubAgentPersistedConfig {
                task_name: Some("worker".into()),
                model_binding: None,
                reasoning_effort: None,
            },
        )
        .await
        .unwrap();
    memory
        .create_branch(BranchMeta {
            id: "child-branch".into(),
            conv_id: "child".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: Some("child-checkpoint".into()),
            created_at: 1,
            updated_at: 1,
        })
        .await
        .unwrap();
    memory
        .create_checkpoint(
            "child".into(),
            "child-checkpoint".into(),
            None,
            "{}".into(),
            &CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
                flow: None,
            },
        )
        .await
        .unwrap();
    memory
        .set_active_branch_tip("child".into(), "child-checkpoint".into())
        .await
        .unwrap();

    let selected = memory
        .get_conversation("child".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.flow_kind.as_deref(), Some("subagent_v2"));
    assert_eq!(selected.flow_status.as_deref(), Some("completed"));

    drop(memory);
    let reopened = ConversationMemory::try_new(dir.clone()).unwrap();
    let restored = reopened
        .get_child_conversations("parent".into(), Some("workspace".into()))
        .await
        .unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].flow_kind.as_deref(), Some("subagent_v2"));
    assert_eq!(
        reopened.get_subagent_config("child".into()).await.unwrap(),
        Some(SubAgentPersistedConfig {
            task_name: Some("worker".into()),
            model_binding: None,
            reasoning_effort: None,
        })
    );

    drop(reopened);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn interrupt_resume_uses_selected_branch_head_instead_of_newest_checkpoint() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-interrupt-branch-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(ConversationMeta {
            id: "conv".into(),
            title: "branches".into(),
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
        .unwrap();
    let selected = CheckpointData {
        messages: Vec::new(),
        file_change_ids: Vec::new(),
        phase: Some(crate::checkpoint::CheckpointPhase::Interrupted),
        flow: None,
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "selected".into(),
            None,
            "{}".into(),
            &selected,
        )
        .await
        .unwrap();
    memory
        .create_checkpoint(
            "conv".into(),
            "newer-other-branch".into(),
            None,
            "{}".into(),
            &CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
                flow: None,
            },
        )
        .await
        .unwrap();
    memory
        .create_branch(BranchMeta {
            id: "selected-branch".into(),
            conv_id: "conv".into(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: Some("selected".into()),
            created_at: 1,
            updated_at: 1,
        })
        .await
        .unwrap();
    memory
        .set_active_branch_tip("conv".into(), "selected".into())
        .await
        .unwrap();

    let newest = memory
        .get_latest_checkpoint("conv".into())
        .await
        .unwrap()
        .unwrap();

    let by_branch = memory
        .get_interrupt_resume_checkpoint("conv".into(), Some("selected-branch".into()))
        .await
        .unwrap()
        .unwrap();
    let by_active_tip = memory
        .get_interrupt_resume_checkpoint("conv".into(), None)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(newest.0.checkpoint_id, "newer-other-branch");
    assert_eq!(by_branch.0.checkpoint_id, "selected");
    assert_eq!(by_active_tip.0.checkpoint_id, "selected");
    assert_eq!(
        by_branch.1.phase,
        Some(crate::checkpoint::CheckpointPhase::Interrupted)
    );

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn conversation_flow_metadata_projects_from_the_selected_checkpoint() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-checkpoint-flow-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(ConversationMeta {
            id: "plugin-conv".into(),
            title: "checkpoint plugin".into(),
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
        .unwrap();
    let checkpoint = CheckpointData {
        messages: Vec::new(),
        file_change_ids: Vec::new(),
        phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
        flow: Some(
            crate::plugin_flow::plugin_projection(
                "demo-workflow",
                serde_json::json!({
                    "plugin_id": "demo-workflow",
                    "flow_id": "plugin:demo-workflow:run",
                    "title": "project me",
                    "package_status": "running",
                }),
            )
            .unwrap(),
        ),
    };
    memory
        .create_checkpoint(
            "plugin-conv".into(),
            "plugin-tip".into(),
            None,
            "{}".into(),
            &checkpoint,
        )
        .await
        .unwrap();
    memory
        .set_active_branch_tip("plugin-conv".into(), "plugin-tip".into())
        .await
        .unwrap();

    let conversation = memory
        .get_conversation("plugin-conv".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(conversation.flow_kind.as_deref(), Some("demo-workflow"));
    assert_eq!(
        conversation.flow_status, None,
        "new plugin projection state stays opaque to conversation metadata"
    );

    let conn = Connection::open(&memory.db_path).unwrap();
    let legacy_domain_table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'goal_runs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_domain_table_count, 0);

    drop(conn);
    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn checkpoint_payload_updates_without_replacing_the_chain() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-checkpoint-update-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let metadata = r#"{"step":1,"tools_used":[],"token_count":null}"#.to_string();
    let first = CheckpointData {
        messages: Vec::new(),
        file_change_ids: vec!["first-change".into()],
        phase: None,
        flow: None,
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "first".into(),
            None,
            metadata.clone(),
            &first,
        )
        .await
        .unwrap();
    let latest = CheckpointData {
        messages: Vec::new(),
        file_change_ids: vec!["latest-change".into()],
        phase: None,
        flow: None,
    };
    memory
        .create_checkpoint(
            "conv".into(),
            "latest".into(),
            Some("first".into()),
            metadata,
            &latest,
        )
        .await
        .unwrap();

    let compacted = CheckpointData {
        messages: Vec::new(),
        file_change_ids: latest.file_change_ids.clone(),
        phase: latest.phase,
        flow: latest.flow.clone(),
    };
    assert!(memory
        .update_checkpoint_data("latest".into(), &compacted)
        .await
        .unwrap());

    let (active_meta, active_data) = memory
        .get_latest_checkpoint("conv".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active_meta.checkpoint_id, "latest");
    assert_eq!(active_data.file_change_ids, vec!["latest-change"]);
    let (_, first_data) = memory
        .get_checkpoint("first".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first_data.file_change_ids, vec!["first-change"]);
    assert_eq!(
        memory
            .get_checkpoint_metas("conv".into())
            .await
            .unwrap()
            .len(),
        2
    );

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}
