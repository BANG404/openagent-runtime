use super::*;

#[tokio::test]
async fn subagent_config_round_trips_through_persistence() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-subagent-config-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let expected = SubAgentPersistedConfig {
        task_name: Some("worker".into()),
        model_binding: Some(r#"{"providerId":"provider","model":"model"}"#.into()),
        reasoning_effort: Some(r#""high""#.into()),
    };

    memory
        .set_subagent_config("child".into(), expected.clone())
        .await
        .unwrap();

    assert_eq!(
        memory.get_subagent_config("child".into()).await.unwrap(),
        Some(expected)
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn chat_task_usages_are_bounded_and_scoped_to_one_conversation() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-chat-task-usages-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let mut calibration =
        crate::context_compaction::usage::ContextCalibration::request("model".into(), &[], 0);
    calibration.input_tokens = 100;
    let usage = crate::checkpoint::TaskTokenUsage {
        input_tokens: 100,
        output_tokens: 10,
        total_tokens: 110,
        cached_input_tokens: 80,
        context_calibration: Some(calibration),
        ..crate::checkpoint::TaskTokenUsage::default()
    };

    memory
        .save_task_trace(test_task_trace(
            "selected",
            "conversation-a",
            "chat_request",
            Some(usage),
            2,
        ))
        .await
        .unwrap();
    memory
        .save_task_trace(test_task_trace(
            "other-conversation",
            "conversation-b",
            "chat_request",
            Some(usage),
            1,
        ))
        .await
        .unwrap();
    memory
        .save_task_trace(test_task_trace(
            "flash",
            "conversation-a",
            "flash_title",
            Some(usage),
            3,
        ))
        .await
        .unwrap();
    memory
        .save_task_trace(test_task_trace(
            "missing-usage",
            "conversation-a",
            "chat_request",
            None,
            4,
        ))
        .await
        .unwrap();

    assert_eq!(
        memory
            .get_chat_task_usages("conversation-a".into())
            .await
            .unwrap(),
        vec![ChatTaskUsage {
            checkpoint_id: Some("checkpoint-selected".into()),
            usage: crate::checkpoint::TaskTokenUsage {
                context_calibration: None,
                ..usage
            },
            created_at: 2,
        }]
    );

    assert_eq!(
        memory
            .get_context_calibrations("conversation-a".into())
            .await
            .unwrap(),
        vec![calibration]
    );
    assert!(memory
        .get_context_calibrations("missing".into())
        .await
        .unwrap()
        .is_empty());

    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn conversation_pages_follow_stable_order_and_filter_search() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-conversation-page-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let mut child = test_conversation("child", "Project child", 4, false);
    child.parent_conv_id = Some("middle".into());
    for conversation in [
        test_conversation("old", "Old note", 1, false),
        test_conversation("middle", "Project discussion", 2, false),
        test_conversation("new", "Newest note", 3, false),
        test_conversation("pinned", "Pinned project", 1, true),
        child,
    ] {
        memory.create_conversation(conversation).await.unwrap();
    }

    let first = memory
        .get_conversation_page(Some("workspace".into()), None, 2, None, false, None)
        .await
        .unwrap();
    assert_eq!(
        first
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["pinned", "new"]
    );
    let second = memory
        .get_conversation_page(
            Some("workspace".into()),
            first.next_cursor,
            2,
            None,
            false,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        second
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["middle", "old"]
    );
    assert!(second.next_cursor.is_none());

    memory
        .set_conversation_role("new".into(), Some("role-a".into()))
        .await
        .unwrap();
    let role_page = memory
        .get_conversation_page(
            Some("workspace".into()),
            None,
            10,
            None,
            true,
            Some("role-a".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        role_page
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["new"]
    );
    assert_eq!(
        memory
            .get_conversation("new".into())
            .await
            .unwrap()
            .unwrap()
            .role_id
            .as_deref(),
        Some("role-a")
    );

    memory
        .set_conversation_role("child".into(), Some("role-b".into()))
        .await
        .unwrap();
    let delegated_role_page = memory
        .get_conversation_page(
            Some("workspace".into()),
            None,
            10,
            None,
            true,
            Some("role-b".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        delegated_role_page
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["child"]
    );
    assert_eq!(
        delegated_role_page.items[0].parent_conv_id.as_deref(),
        Some("middle")
    );
    let dispatching_role_search = memory
        .get_conversation_page(
            Some("workspace".into()),
            None,
            10,
            Some("Project child".into()),
            true,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        dispatching_role_search
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["child"]
    );

    let search = memory
        .get_conversation_page(
            Some("workspace".into()),
            None,
            10,
            Some("project".into()),
            false,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        search
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["pinned", "child", "middle"]
    );

    let mut grandchild = test_conversation("grandchild", "Nested task", 5, false);
    grandchild.parent_conv_id = Some("child".into());
    memory.create_conversation(grandchild).await.unwrap();
    let mut foreign_child = test_conversation("foreign-child", "Foreign task", 6, false);
    foreign_child.parent_conv_id = Some("middle".into());
    foreign_child.workspace = "other-workspace".into();
    memory.create_conversation(foreign_child).await.unwrap();

    let children = memory
        .get_child_conversations("middle".into(), Some("workspace".into()))
        .await
        .unwrap();
    assert_eq!(
        children
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["child"]
    );

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn creating_active_conversation_atomically_replaces_workspace_selection() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-active-conversation-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(test_conversation("existing", "Existing", 1, false))
        .await
        .unwrap();
    memory
        .set_active_conversation("workspace".into(), Some("existing".into()))
        .await
        .unwrap();

    memory
        .create_active_conversation(test_conversation("new", "New", 2, false))
        .await
        .unwrap();

    assert_eq!(
        memory
            .get_active_conv_id("workspace".into())
            .await
            .unwrap()
            .as_deref(),
        Some("new")
    );
    assert!(
        !memory
            .get_conversation("existing".into())
            .await
            .unwrap()
            .unwrap()
            .is_last_active
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn automatic_title_never_overwrites_manual_title() {
    let dir = std::env::temp_dir().join(format!("openagent-title-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(ConversationMeta {
            id: "conv".into(),
            title: "fallback".into(),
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
    memory
        .update_conversation(
            "conv".into(),
            ConvPatch {
                title: Some("manual title".into()),
                title_source: None,
                pinned: None,
                updated_at: Some(2),
            },
        )
        .await
        .unwrap();

    assert!(!memory
        .update_auto_title_if_allowed("conv".into(), "auto title".into(), 3)
        .await
        .unwrap());
    assert_eq!(
        memory.get_conversations(None).await.unwrap()[0].title,
        "manual title"
    );

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn compacted_conversation_records_its_source() {
    let dir = std::env::temp_dir().join(format!("openagent-compaction-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(ConversationMeta {
            id: "derived".into(),
            title: "Source · Compacted".into(),
            workspace: "workspace".into(),
            created_at: 2,
            updated_at: 2,
            pinned: false,
            is_last_active: false,
            parent_conv_id: Some("source".into()),
            compacted_from_conv_id: Some("source".into()),
            flow_kind: None,
            flow_status: None,
            role_id: None,
        })
        .await
        .unwrap();

    let meta = memory
        .get_conversation("derived".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.parent_conv_id.as_deref(), Some("source"));
    assert_eq!(meta.compacted_from_conv_id.as_deref(), Some("source"));

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}
