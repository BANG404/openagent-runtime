use super::*;

#[tokio::test]
async fn roles_are_created_reused_ranked_and_hybrid_searched() {
    let dir = std::env::temp_dir().join(format!("openagent-agent-roles-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let vector_blob = |values: &[f32]| {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>()
    };
    let global_scope = "global".to_string();
    let project_scope = "C:\\workspace".to_string();
    let global_scopes = vec![global_scope.clone()];
    let visible_scopes = vec![project_scope.clone(), global_scope.clone()];

    let reviewer = memory
        .use_agent_role(
            "Release reviewer".into(),
            Some("Review release readiness, changelogs, and rollback plans.".into()),
            Some(global_scope.clone()),
            Vec::new(),
            Some(vector_blob(&[1.0, 0.0])),
        )
        .await
        .unwrap();
    assert_eq!(reviewer.usage_count, 1);

    let reused = memory
        .use_agent_role(
            "release REVIEWER".into(),
            None,
            None,
            visible_scopes.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(reused.id, reviewer.id);
    assert_eq!(reused.usage_count, 2);
    assert_eq!(
        reused.description,
        "Review release readiness, changelogs, and rollback plans."
    );

    memory
        .use_agent_role(
            "Accessibility auditor".into(),
            Some("Audit keyboard navigation and screen reader semantics.".into()),
            Some(global_scope.clone()),
            Vec::new(),
            Some(vector_blob(&[0.0, 1.0])),
        )
        .await
        .unwrap();

    let listed = memory.list_agent_roles(&global_scopes).await.unwrap();
    assert_eq!(listed[0].name, "Release reviewer");
    assert_eq!(listed[0].usage_count, 2);

    let searched = memory
        .hybrid_search_agent_roles("keyboard navigation", None, 5, &global_scopes)
        .await
        .unwrap();
    assert_eq!(searched.len(), 1);
    assert_eq!(searched[0].name, "Accessibility auditor");

    let semantic = memory
        .hybrid_search_agent_roles(
            "semantic-only-query",
            Some(vec![0.0, 1.0]),
            2,
            &global_scopes,
        )
        .await
        .unwrap();
    assert_eq!(semantic[0].name, "Accessibility auditor");

    let missing = memory
        .use_agent_role(
            "Unknown role".into(),
            None,
            None,
            visible_scopes.clone(),
            None,
        )
        .await;
    assert!(missing.is_err());
    let missing_scope = memory
        .use_agent_role(
            "Unscoped role".into(),
            Some("This role must not be created without a scope.".into()),
            None,
            Vec::new(),
            None,
        )
        .await;
    assert!(missing_scope.is_err());

    let project_reviewer = memory
        .use_agent_role(
            "Release reviewer".into(),
            Some("Review only this project's release automation.".into()),
            Some(project_scope.clone()),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    let configured_reviewer = memory
        .save_agent_role(
            Some(project_reviewer.id.clone()),
            project_scope.clone(),
            "Release reviewer".into(),
            "Review only this project's release automation.".into(),
            vec!["local:release-checks".into()],
            vec!["release-mcp".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(configured_reviewer.skill_ids, ["local:release-checks"]);
    assert_eq!(configured_reviewer.mcp_server_ids, ["release-mcp"]);
    let wrong_scope_update = memory
        .save_agent_role(
            Some(project_reviewer.id.clone()),
            global_scope.clone(),
            "Release reviewer".into(),
            "Must not move across scopes through an update.".into(),
            Vec::new(),
            Vec::new(),
            None,
        )
        .await;
    assert!(wrong_scope_update.is_err());
    let preferred = memory
        .use_agent_role("Release reviewer".into(), None, None, visible_scopes, None)
        .await
        .unwrap();
    assert_eq!(preferred.id, project_reviewer.id);
    assert_eq!(
        memory
            .list_agent_roles(&[project_scope])
            .await
            .unwrap()
            .len(),
        1
    );

    memory.delete_agent_role(&reviewer.id).await.unwrap();
    assert_eq!(
        memory.list_agent_roles(&global_scopes).await.unwrap().len(),
        1
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_roles_are_migrated_to_global_scope() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-agent-role-migration-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("messages.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE agent_roles (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL COLLATE NOCASE UNIQUE,
             description TEXT NOT NULL,
             vector BLOB,
             usage_count INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             last_used_at INTEGER NOT NULL DEFAULT 0
         );
         INSERT INTO agent_roles
             (id, name, description, usage_count, created_at, updated_at, last_used_at)
         VALUES ('legacy-role', 'Legacy reviewer', 'Review legacy releases.', 3, 1, 2, 2);",
    )
    .unwrap();
    drop(conn);

    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    let migrated_scope: String = conn
        .query_row(
            "SELECT scope FROM agent_roles WHERE id = 'legacy-role'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated_scope, "global");
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    assert!(migration_backup_path(&memory.db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn attachment_blobs_are_deduplicated_and_hydrated_outside_checkpoint_json() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-attachment-blob-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let bytes = b"same-image".to_vec();
    let first = memory
        .store_attachment_blob(bytes.clone(), "image/png")
        .await
        .unwrap();
    let second = memory
        .store_attachment_blob(bytes.clone(), "image/png")
        .await
        .unwrap();
    assert_eq!(first, second);

    let checkpoint_id = uuid::Uuid::new_v4().to_string();
    let data = CheckpointData {
        messages: vec![crate::checkpoint::CheckpointMessage {
            provider_state: None,
            id: "user".into(),
            role: "user".into(),
            content: vec![crate::checkpoint::SerializableContent::Attachment {
                blob_id: first.clone(),
                name: "diagram.png".into(),
                mime_type: "image/png".into(),
                kind: crate::checkpoint::AttachmentKind::Image,
                data: bytes.clone(),
            }],
            items: None,
            status: crate::checkpoint::CheckpointMessageStatus::Completed,
            timestamp: 1,
            first_token_at: None,
            completed_at: None,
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
            "conversation".into(),
            checkpoint_id.clone(),
            None,
            "{}".into(),
            &data,
        )
        .await
        .unwrap();

    let conn = Connection::open(&memory.db_path).unwrap();
    let blob_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM attachment_blobs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(blob_count, 1);
    let checkpoint_json: String = conn
        .query_row(
            "SELECT checkpoint FROM checkpoints WHERE checkpoint_id = ?1",
            params![checkpoint_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!checkpoint_json.contains("same-image"));
    drop(conn);

    let renderable = memory
        .get_renderable_checkpoints("conversation".into())
        .await
        .unwrap();
    let crate::checkpoint::SerializableContent::Attachment { data, .. } =
        &renderable[0].data.messages[0].content[0]
    else {
        panic!("expected renderable attachment content");
    };
    assert!(data.is_empty());

    let (_, restored) = memory
        .get_checkpoint(checkpoint_id)
        .await
        .unwrap()
        .expect("checkpoint");
    let crate::checkpoint::SerializableContent::Attachment { data, name, .. } =
        &restored.messages[0].content[0]
    else {
        panic!("expected attachment content");
    };
    assert_eq!(name, "diagram.png");
    assert_eq!(data, &bytes);
    drop(memory);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn normalize_collapses_whitespace() {
    assert_eq!(
        normalize_agent_memory_content("  用户 在 任务 前 先 对话  \n 确认  "),
        "用户 在 任务 前 先 对话 确认"
    );
}

#[test]
fn dedup_keeps_first_unique_content() {
    let entries = vec![
        AgentMemoryEntry {
            id: "1".into(),
            scope: "global".into(),
            content: "用户偏好先对话确认".into(),
            created_at: 3,
            updated_at: 3,
            last_accessed_at: 3,
            last_confirmed_at: 3,
            status: "active".into(),
            source_conv_id: None,
            source_message_id: None,
        },
        AgentMemoryEntry {
            id: "2".into(),
            scope: "project".into(),
            content: "用户偏好先对话确认".into(),
            created_at: 2,
            updated_at: 2,
            last_accessed_at: 2,
            last_confirmed_at: 2,
            status: "active".into(),
            source_conv_id: None,
            source_message_id: None,
        },
        AgentMemoryEntry {
            id: "3".into(),
            scope: "global".into(),
            content: "用户信息查询类任务偏好主代理直接完成研究".into(),
            created_at: 1,
            updated_at: 1,
            last_accessed_at: 1,
            last_confirmed_at: 1,
            status: "active".into(),
            source_conv_id: None,
            source_message_id: None,
        },
    ];

    let deduped = dedup_agent_memories(entries);
    assert_eq!(deduped.len(), 2);
    assert_eq!(deduped[0].id, "1");
    assert_eq!(deduped[1].id, "3");
}

#[tokio::test]
async fn save_agent_memory_filters_exact_duplicates() {
    let dir = std::env::temp_dir().join(format!("openagent-memory-save-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();

    let first = memory
        .save_agent_memory_with_similarity_filter(
            "global".into(),
            "User prefers concise answers.".into(),
            None,
            0.94,
            Some(("conversation-1".into(), "user-message-1".into())),
        )
        .await
        .unwrap();
    assert!(matches!(first, AgentMemorySaveOutcome::Saved { .. }));
    let saved = memory.get_agent_memories("global", None, 10).await.unwrap();
    assert_eq!(saved[0].source_conv_id.as_deref(), Some("conversation-1"));
    assert_eq!(
        saved[0].source_message_id.as_deref(),
        Some("user-message-1")
    );

    let second = memory
        .save_agent_memory_with_similarity_filter(
            "global".into(),
            "User prefers concise answers.".into(),
            None,
            0.94,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        second,
        AgentMemorySaveOutcome::DuplicateExact { .. }
    ));

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn active_scopes_support_hybrid_search_without_an_fts_match() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-memory-all-scopes-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .save_agent_memory_with_similarity_filter(
            "global".into(),
            "The user prefers concise answers.".into(),
            None,
            0.94,
            None,
        )
        .await
        .unwrap();
    memory
        .save_agent_memory_with_similarity_filter(
            "project-a".into(),
            "The project uses Rust and Svelte.".into(),
            None,
            0.94,
            None,
        )
        .await
        .unwrap();

    let scopes = memory.active_agent_memory_scopes().await.unwrap();
    assert_eq!(scopes, vec!["global", "project-a"]);
    let results = memory
        .hybrid_search_agent_memories("completely unrelated query", None, scopes, 5)
        .await
        .unwrap();
    assert_eq!(results.len(), 2);

    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}
