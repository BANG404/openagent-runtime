use super::*;

#[test]
fn remote_preferences_include_transcript_reading_preferences() {
    let preferences = RemotePreferences {
        theme: "dark".into(),
        language: "zh".into(),
        message_layout: "responsive_double".into(),
        message_double_column_min_width: 1440,
        book_mode_font_size: 19,
    };

    assert_eq!(
        serde_json::to_value(preferences).unwrap(),
        serde_json::json!({
            "theme": "dark",
            "language": "zh",
            "message_layout": "responsive_double",
            "message_double_column_min_width": 1440,
            "book_mode_font_size": 19,
        })
    );
}

#[test]
fn fork_request_requires_the_selected_source_checkpoint() {
    let request = serde_json::json!({
        "text": "edited",
        "source_checkpoint_id": "selected-tip",
        "parent_checkpoint_id": "fork-parent",
        "forked_from_message_id": "edited-message",
        "user_message_id": "new-user",
        "assistant_message_id": "new-assistant"
    });

    let parsed: ForkRunRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(parsed.source_checkpoint_id, "selected-tip");

    let mut missing_source = request;
    missing_source
        .as_object_mut()
        .unwrap()
        .remove("source_checkpoint_id");
    assert!(serde_json::from_value::<ForkRunRequest>(missing_source).is_err());
}

#[test]
fn fork_validation_uses_the_renderable_parent_after_recovery_nodes_are_collapsed() {
    let checkpoints = vec![crate::checkpoint::RenderableCheckpoint {
        meta: crate::checkpoint::CheckpointMeta {
            thread_id: "conversation".into(),
            checkpoint_id: "visible-final".into(),
            parent_checkpoint_id: None,
            metadata: "{}".into(),
            created_at: 2,
        },
        data: CheckpointData {
            messages: vec![CheckpointMessage {
                id: "edited-message".into(),
                role: "user".into(),
                content: Vec::new(),
                items: None,
                status: crate::checkpoint::CheckpointMessageStatus::Completed,
                timestamp: 1,
                first_token_at: None,
                completed_at: Some(1),
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::FinalCompleted),
            flow: None,
        },
        follow_up_suggestions: Vec::new(),
    }];
    let branches = vec![BranchMeta {
        id: "selected-branch".into(),
        conv_id: "conversation".into(),
        parent_branch_id: None,
        forked_from_checkpoint_id: None,
        forked_from_message_id: None,
        head_checkpoint_id: Some("visible-final".into()),
        created_at: 1,
        updated_at: 2,
    }];

    assert_eq!(
        validate_renderable_fork_point(
            &checkpoints,
            &branches,
            "visible-final",
            "edited-message",
            None,
        )
        .unwrap(),
        "selected-branch"
    );
    assert!(validate_renderable_fork_point(
        &checkpoints,
        &branches,
        "visible-final",
        "edited-message",
        Some("hidden-before-completion"),
    )
    .is_err());
}

#[test]
fn run_request_accepts_transport_neutral_attachments_and_model_binding() {
    let request: RunRequest = serde_json::from_value(serde_json::json!({
        "text": "inspect",
        "user_message_id": "user-1",
        "assistant_message_id": "assistant-1",
        "attachments": ["C:/data/file.png"],
        "model_binding": {"providerId": "provider-1", "model": "model-1"}
    }))
    .unwrap();
    assert_eq!(request.attachments, ["C:/data/file.png"]);
    assert_eq!(request.model_binding.unwrap().provider_id, "provider-1");
}
