use super::*;

/// Explicit fixture qualification. The original export is opened read-only;
/// only a fresh temporary copy is migrated. Never select installed app state.
#[tokio::test]
#[ignore = "requires an explicit read-only exported beta database"]
async fn exported_database_migration_preserves_every_checkpoint_and_trace() {
    use crate::checkpoint::{tool_result_provider_content, SerializableContent};
    use serde_json::Value;
    let source_path =
        std::env::var_os("OPENAGENT_MIGRATION_SOURCE_DB").expect("Set the exported fixture path");
    let source =
        Connection::open_with_flags(&source_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(schema_version(&source).unwrap(), 10);
    assert_eq!(
        source
            .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let root = tempfile::Builder::new()
        .prefix("openagent-beta80-migration-")
        .tempdir()
        .unwrap();
    let target = root.path().join("messages.db");
    source
        .execute("VACUUM INTO ?1", [target.to_str().unwrap()])
        .unwrap();
    let before = std::fs::metadata(&target).unwrap().len();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let migrated =
        Connection::open_with_flags(&memory.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();

    fn normalize_tool_images(conn: &Connection, mut value: Value) -> Value {
        for message in value["messages"].as_array_mut().unwrap() {
            for part in message["content"].as_array_mut().unwrap() {
                if part["type"] != "tool_result" {
                    continue;
                }
                let SerializableContent::ToolResult {
                    content, mut meta, ..
                } = serde_json::from_value(part.clone()).unwrap()
                else {
                    unreachable!()
                };
                if let Some(meta) = &mut meta {
                    for image in &mut meta.image_attachments {
                        image.data = load_checked_blob(conn, &image.blob_id).unwrap();
                    }
                }
                part["content"] =
                    serde_json::to_value(tool_result_provider_content(&content, meta.as_ref()))
                        .unwrap();
                if let Some(meta) = part.get_mut("meta").and_then(Value::as_object_mut) {
                    meta.remove("image_attachments");
                }
                if part.get("meta").is_some_and(|meta| {
                    meta.is_null() || meta.as_object().is_some_and(|m| m.is_empty())
                }) {
                    part.as_object_mut().unwrap().remove("meta");
                }
            }
        }
        value
    }

    let mut statement = source.prepare("SELECT checkpoint_id, thread_id, parent_checkpoint_id, metadata, checkpoint, created_at FROM checkpoints ORDER BY rowid").unwrap();
    let mut rows = statement.query([]).unwrap();
    let mut count = 0;
    while let Some(row) = rows.next().unwrap() {
        let id: String = row.get(0).unwrap();
        let original: String = row.get(4).unwrap();
        let stored: (String, String, Option<String>, String, i64) = migrated.query_row("SELECT checkpoint, thread_id, parent_checkpoint_id, metadata, created_at FROM checkpoints WHERE checkpoint_id = ?1", [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!(
            stored.1,
            row.get::<_, String>(1).unwrap(),
            "checkpoint {id} owner"
        );
        assert_eq!(
            stored.2,
            row.get::<_, Option<String>>(2).unwrap(),
            "checkpoint {id} parent"
        );
        assert_eq!(
            stored.3,
            row.get::<_, String>(3).unwrap(),
            "checkpoint {id} metadata"
        );
        assert_eq!(
            stored.4,
            row.get::<_, i64>(5).unwrap(),
            "checkpoint {id} timestamp"
        );
        let expected = normalize_tool_images(&source, serde_json::from_str(&original).unwrap());
        let actual = normalize_tool_images(
            &migrated,
            decode_checkpoint_value(&migrated, &id, &stored.0).unwrap(),
        );
        // Avoid printing private content if this fails.
        assert!(
            actual == expected,
            "checkpoint {id} logical/provider content mismatch"
        );
        count += 1;
    }
    assert!(count > 0);
    for table in [
        "conversations",
        "branches",
        "follow_up_suggestions",
        "file_changes",
        "subagent_configs",
    ] {
        let sql = format!("SELECT * FROM {table} ORDER BY rowid");
        fn rows(conn: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
            let mut statement = conn.prepare(sql).unwrap();
            let count = statement.column_count();
            statement
                .query_map([], |r| (0..count).map(|column| r.get(column)).collect())
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        }
        assert!(
            rows(&source, &sql) == rows(&migrated, &sql),
            "{table} metadata mismatch"
        );
    }
    let mut traces = source
        .prepare(
            "SELECT id, system_prompt, tools, prompt, completion FROM task_traces ORDER BY rowid",
        )
        .unwrap();
    let mut rows = traces.query([]).unwrap();
    let mut trace_count = 0;
    while let Some(row) = rows.next().unwrap() {
        let trace = memory
            .get_task_trace(row.get(0).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            trace.system_prompt == row.get::<_, String>(1).unwrap()
                && trace.tools == row.get::<_, String>(2).unwrap()
                && trace.prompt == row.get::<_, String>(3).unwrap()
                && trace.completion == row.get::<_, Option<String>>(4).unwrap(),
            "trace {} payload mismatch",
            trace.id
        );
        trace_count += 1;
    }
    assert_eq!(schema_version(&source).unwrap(), 10);
    assert_eq!(
        migrated
            .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let after = std::fs::metadata(&target).unwrap().len();
    assert!(
        after < before / 2,
        "migration did not eliminate repeated snapshot storage"
    );
    let retained = root.keep();
    println!("Migration fixture retained at {}: {count} checkpoints and {trace_count} traces equivalent; database {before} -> {after} bytes; source unchanged", retained.display());
}

fn snapshot(text: &str, reasoning: &str) -> serde_json::Value {
    serde_json::json!({
        "format_version": 2, "file_change_ids": [], "phase": "before_completion",
        "unknown_snapshot_field": {"retained": true},
        "messages": [{
            "id": "stable-message", "role": "assistant", "timestamp": 123,
            "unknown_message_field": "retained",
            "content": [
                {"type": "text", "text": text},
                {"type": "reasoning", "text": reasoning}
            ],
            "items": "[{\"type\":\"text\",\"text\":\"display\"}]"
        }]
    })
}

#[tokio::test]
async fn migrates_shared_content_without_parent_reconstruction_and_retains_versions() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    let text = "large repeated message\n".repeat(8000);
    let first = snapshot(&text, "first reasoning");
    let second = snapshot(&text, "revised reasoning");
    for (id, value) in [("first", &first), ("second", &second), ("repeat", &second)] {
        conn.execute(
            "INSERT INTO checkpoints(thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at)
             VALUES ('conversation', ?1, 'unavailable-parent', '{}', ?2, 1)",
            params![id, serde_json::to_string(value).unwrap()],
        ).unwrap();
    }
    conn.execute_batch("PRAGMA user_version = 10;").unwrap();
    drop(conn);
    let migrated = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let conn = Connection::open(&migrated.db_path).unwrap();
    for (id, expected) in [("first", &first), ("second", &second), ("repeat", &second)] {
        let stored: String = conn
            .query_row(
                "SELECT checkpoint FROM checkpoints WHERE checkpoint_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.len() < 256);
        assert_eq!(
            decode_checkpoint_value(&conn, id, &stored).unwrap(),
            *expected
        );
    }
    let counts: (i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM checkpoint_content),
                (SELECT COUNT(*) FROM checkpoint_message_versions),
                (SELECT SUM(length(payload)) FROM checkpoint_content)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(counts.0, 4); // shared text + two reasoning versions + shared items
    assert_eq!(counts.1, 2);
    assert!(counts.2 < 2048);
    let backup = Connection::open(migration_backup_path(
        &migrated.db_path,
        CURRENT_SCHEMA_VERSION,
    ))
    .unwrap();
    assert_eq!(schema_version(&backup).unwrap(), 10);
    let old: String = backup
        .query_row(
            "SELECT checkpoint FROM checkpoints WHERE checkpoint_id = 'first'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&old).unwrap(),
        first
    );
    drop(backup);
    drop(conn);
    let (_, restored) = migrated
        .get_checkpoint("second".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.messages[0].id, "stable-message");
    let expected: CheckpointData = serde_json::from_value(second.clone()).unwrap();
    assert!(restored.messages[0].content == expected.messages[0].content);
    let exported: serde_json::Value = {
        let conn = Connection::open(&migrated.db_path).unwrap();
        conn.execute("INSERT INTO conversations(id, title, created_at, updated_at) VALUES ('conversation', '', 1, 1)", []).unwrap();
        drop(conn);
        serde_json::from_str(
            &migrated
                .export_conversation_trace("conversation".into())
                .await
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            exported["checkpoints"][0]["checkpoint"].as_str().unwrap()
        )
        .unwrap(),
        first
    );
}

#[test]
fn malformed_migration_rolls_back_all_snapshots_and_version() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    let valid = serde_json::to_string(&snapshot("preserved", "reasoning")).unwrap();
    for (id, payload) in [("valid", valid.as_str()), ("invalid", "{invalid-json")] {
        conn.execute("INSERT INTO checkpoints(thread_id, checkpoint_id, metadata, checkpoint, created_at) VALUES ('conversation', ?1, '{}', ?2, 1)", params![id, payload]).unwrap();
    }
    conn.execute_batch("PRAGMA user_version = 10;").unwrap();
    drop(conn);
    assert!(ConversationMemory::try_new(root.path().to_path_buf()).is_err());
    let conn = Connection::open(&memory.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), 10);
    let retained: String = conn
        .query_row(
            "SELECT checkpoint FROM checkpoints WHERE checkpoint_id = 'valid'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, valid);
    let references: i64 = conn
        .query_row("SELECT COUNT(*) FROM checkpoint_messages", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(references, 0);
}

#[tokio::test]
async fn corrupted_content_is_rejected_and_update_is_atomic() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let data: CheckpointData = serde_json::from_value(snapshot("original", "reasoning")).unwrap();
    memory
        .create_checkpoint(
            "conversation".into(),
            "checkpoint".into(),
            None,
            "{}".into(),
            &data,
        )
        .await
        .unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute_batch("UPDATE checkpoint_content SET payload = X'7B7D';")
        .unwrap();
    drop(conn);
    assert!(memory.get_checkpoint("checkpoint".into()).await.is_err());
    assert!(!memory
        .update_checkpoint_data("missing".into(), &data)
        .await
        .unwrap());
}

#[tokio::test]
async fn metadata_discovery_does_not_load_hidden_recovery_bodies() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let mut data: CheckpointData = serde_json::from_value(snapshot("text", "reasoning")).unwrap();
    memory
        .create_checkpoint(
            "conversation".into(),
            "internal".into(),
            None,
            "{}".into(),
            &data,
        )
        .await
        .unwrap();
    data.phase = Some(CheckpointPhase::FinalCompleted);
    memory
        .create_checkpoint(
            "conversation".into(),
            "final".into(),
            Some("internal".into()),
            "{}".into(),
            &data,
        )
        .await
        .unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute(
        "DELETE FROM checkpoint_messages WHERE checkpoint_id = 'internal'",
        [],
    )
    .unwrap();
    drop(conn);
    assert!(memory.get_checkpoint("internal".into()).await.is_err());
    let metas = memory
        .get_checkpoint_metas("conversation".into())
        .await
        .unwrap();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].checkpoint_id, "final");
    assert_eq!(metas[0].parent_checkpoint_id, None);
    let renderable = memory
        .get_renderable_checkpoints("conversation".into())
        .await
        .unwrap();
    assert_eq!(renderable.len(), 1);
    assert_eq!(renderable[0].data.messages.len(), 1);
}

#[test]
fn damaged_existing_backup_blocks_migration_without_overwriting_it() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute_batch("PRAGMA user_version = 10;").unwrap();
    drop(conn);
    let backup = migration_backup_path(&memory.db_path, CURRENT_SCHEMA_VERSION);
    std::fs::write(&backup, b"damaged backup").unwrap();
    assert!(ConversationMemory::try_new(root.path().to_path_buf()).is_err());
    assert_eq!(std::fs::read(backup).unwrap(), b"damaged backup");
    let conn = Connection::open(&memory.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), 10);
}

#[tokio::test]
async fn tool_images_share_user_blobs_and_restore_order_and_provider_metadata() {
    use base64::Engine;
    use rig::message::{DocumentSourceKind, Image, ImageDetail, ImageMediaType, ToolResultContent};
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let bytes = b"same-image-bytes".to_vec();
    let blob = memory
        .store_attachment_blob(bytes.clone(), "image/png")
        .await
        .unwrap();
    let image = Image {
        data: DocumentSourceKind::Base64(base64::engine::general_purpose::STANDARD.encode(&bytes)),
        media_type: Some(ImageMediaType::PNG),
        detail: Some(ImageDetail::High),
        native: None,
    };
    let original = vec![
        ToolResultContent::text("before"),
        ToolResultContent::Image(image.clone()),
        ToolResultContent::json(serde_json::json!({"after":true})),
        ToolResultContent::Image(Image {
            data: DocumentSourceKind::Raw(bytes.clone()),
            ..image.clone()
        }),
    ];
    let mut content = original.clone();
    let mut meta = None;
    memory
        .externalize_tool_result_images(&mut content, &mut meta)
        .await
        .unwrap();
    assert_eq!(content.len(), 2);
    let attachments = &meta.as_ref().unwrap().image_attachments;
    assert_eq!(
        attachments
            .iter()
            .map(|image| image.position)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert!(attachments.iter().all(|image| image.blob_id == blob));
    assert_eq!(
        crate::checkpoint::tool_result_provider_content(&content, meta.as_ref()),
        original
    );
    let mut data: CheckpointData = serde_json::from_value(snapshot("text", "reasoning")).unwrap();
    data.messages[0].role = "user".into();
    data.messages[0].content = vec![SerializableContent::ToolResult {
        tool_use_id: "call".into(),
        call_id: Some("provider-call".into()),
        content,
        meta,
    }];
    memory
        .create_checkpoint(
            "conversation".into(),
            "image-checkpoint".into(),
            None,
            "{}".into(),
            &data,
        )
        .await
        .unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM attachment_blobs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    drop(conn);
    let (_, restored) = memory
        .get_checkpoint("image-checkpoint".into())
        .await
        .unwrap()
        .unwrap();
    let SerializableContent::ToolResult { content, meta, .. } = &restored.messages[0].content[0]
    else {
        panic!("tool result")
    };
    assert_eq!(
        serde_json::to_value(crate::checkpoint::tool_result_provider_content(
            content,
            meta.as_ref()
        ))
        .unwrap(),
        serde_json::to_value(&original).unwrap()
    );
    let serialized = serde_json::to_string(&restored).unwrap();
    assert!(!serialized.contains("c2FtZS1pbWFnZS1ieXRlcw=="));
    assert!(!serialized.contains("same-image-bytes"));
    assert!(serialized.contains(&blob));
    let mut paired = restored.messages.clone();
    let mut use_message = paired[0].clone();
    use_message.id = "tool-use".into();
    use_message.role = "assistant".into();
    use_message.content = vec![SerializableContent::ToolUse {
        id: "call".into(),
        call_id: Some("provider-call".into()),
        name: "screenshot".into(),
        input: serde_json::json!({}),
        signature: None,
        additional_params: None,
    }];
    paired.insert(0, use_message);
    let request = crate::checkpoint::messages_for_provider_from_checkpoint(&paired);
    let rig::message::Message::User { content } = &request[1] else {
        panic!("user")
    };
    let Some(rig::message::UserContent::ToolResult(result)) = content.first() else {
        panic!("tool result")
    };
    assert_eq!(
        serde_json::to_value(result.content.iter().cloned().collect::<Vec<_>>()).unwrap(),
        serde_json::to_value(original).unwrap()
    );
}

#[tokio::test]
async fn legacy_inline_images_migrate_and_missing_blobs_fail_model_restore() {
    use base64::Engine;
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(b"legacy image");
    let value = serde_json::json!({"format_version":2, "phase":"final_completed", "file_change_ids":[],
    "messages":[{"id":"result", "role":"user", "timestamp":0,
        "content":[{"type":"tool_result","tool_use_id":"call","content":[
            {"type":"image","data":{"type":"base64","value":encoded},"media_type":"png"}
        ]}]}]});
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute("INSERT INTO checkpoints(thread_id, checkpoint_id, metadata, checkpoint, created_at) VALUES ('conversation', 'legacy-image', '{}', ?1, 1)", [serde_json::to_string(&value).unwrap()]).unwrap();
    conn.execute_batch("PRAGMA user_version = 10;").unwrap();
    drop(conn);
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let renderable = memory
        .get_renderable_checkpoints("conversation".into())
        .await
        .unwrap();
    let ipc = serde_json::to_string(&renderable).unwrap();
    assert!(!ipc.contains(&encoded));
    assert!(ipc.contains("image_attachments"));
    assert!(memory.get_checkpoint("legacy-image".into()).await.is_ok());
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute("DELETE FROM attachment_blobs", []).unwrap();
    drop(conn);
    assert!(memory.get_checkpoint("legacy-image".into()).await.is_err());
    // Blob preview loading is independent from text/history discovery.
    assert!(memory
        .get_renderable_checkpoints("conversation".into())
        .await
        .is_ok());
}

#[tokio::test]
async fn selected_view_loads_one_snapshot_and_rejects_foreign_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let mut data: CheckpointData =
        serde_json::from_value(snapshot("selected", "reasoning")).unwrap();
    data.phase = Some(CheckpointPhase::FinalCompleted);
    data.messages[0].role = "user".into();
    for (conv, id, parent) in [
        ("conversation", "root", None),
        ("conversation", "left", Some("root")),
        ("conversation", "right", Some("root")),
        ("other", "foreign", None),
    ] {
        memory
            .create_checkpoint(
                conv.into(),
                id.into(),
                parent.map(str::to_owned),
                "{}".into(),
                &data,
            )
            .await
            .unwrap();
    }
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute(
        "DELETE FROM checkpoint_messages WHERE checkpoint_id = 'left'",
        [],
    )
    .unwrap();
    drop(conn);
    let owners = memory
        .checkpoint_user_membership("conversation".into(), "stable-message".into())
        .await
        .unwrap();
    assert_eq!(owners, HashSet::from(["root".into(), "right".into()]));
    assert!(memory
        .checkpoint_user_membership("conversation".into(), "foreign-user".into())
        .await
        .unwrap()
        .is_empty());
    let view = memory
        .get_checkpoint_view("conversation".into(), Some("right".into()))
        .await
        .unwrap();
    assert_eq!(view.len(), 3);
    assert_eq!(
        view.iter()
            .filter(|checkpoint| checkpoint.data_loaded == Some(true))
            .count(),
        1
    );
    assert!(view
        .iter()
        .filter(|checkpoint| checkpoint.meta.checkpoint_id != "right")
        .all(|checkpoint| checkpoint.data.messages.is_empty()));
    assert_eq!(
        view.iter()
            .find(|checkpoint| checkpoint.meta.checkpoint_id == "right")
            .unwrap()
            .data
            .messages
            .len(),
        1
    );
    assert!(memory
        .get_checkpoint_view("conversation".into(), Some("left".into()))
        .await
        .is_err());
    assert!(memory
        .get_checkpoint_view("conversation".into(), Some("foreign".into()))
        .await
        .is_err());
}

#[tokio::test]
async fn default_view_follows_active_recovery_ancestry_without_loading_hidden_or_sibling_bodies() {
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    memory
        .create_conversation(test_conversation("conversation", "active", 1, false))
        .await
        .unwrap();
    for (id, parent, phase) in [
        ("ancestor", None, CheckpointPhase::FinalCompleted),
        (
            "recovery-1",
            Some("ancestor"),
            CheckpointPhase::BeforeCompletion,
        ),
        (
            "recovery-2",
            Some("recovery-1"),
            CheckpointPhase::BeforeCompletion,
        ),
        ("newer-sibling", None, CheckpointPhase::FinalCompleted),
        ("initial-recovery", None, CheckpointPhase::BeforeCompletion),
    ] {
        let mut data: CheckpointData = serde_json::from_value(snapshot(id, "reasoning")).unwrap();
        data.phase = Some(phase);
        memory
            .create_checkpoint(
                "conversation".into(),
                id.into(),
                parent.map(str::to_owned),
                "{}".into(),
                &data,
            )
            .await
            .unwrap();
    }
    memory
        .set_active_branch_tip("conversation".into(), "recovery-2".into())
        .await
        .unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute("DELETE FROM checkpoint_messages WHERE checkpoint_id IN ('recovery-1','recovery-2','newer-sibling')", []).unwrap();
    let view = memory
        .get_checkpoint_view("conversation".into(), None)
        .await
        .unwrap();
    assert_eq!(view.len(), 2);
    let loaded = view
        .iter()
        .filter(|checkpoint| checkpoint.data_loaded == Some(true))
        .collect::<Vec<_>>();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].meta.checkpoint_id, "ancestor");
    assert_eq!(loaded[0].data.messages.len(), 1);
    assert!(view
        .iter()
        .filter(|checkpoint| checkpoint.data_loaded == Some(false))
        .all(|checkpoint| checkpoint.data.messages.is_empty()));
    assert!(memory
        .get_checkpoint_view("conversation".into(), Some("recovery-2".into()))
        .await
        .unwrap()
        .iter()
        .all(|checkpoint| checkpoint.data_loaded == Some(false)));
    memory
        .set_active_branch_tip("conversation".into(), "initial-recovery".into())
        .await
        .unwrap();
    let initial = memory
        .get_checkpoint_view("conversation".into(), None)
        .await
        .unwrap();
    assert!(initial
        .iter()
        .all(|checkpoint| checkpoint.data_loaded == Some(false)
            && checkpoint.data.messages.is_empty()));

    // Restore the pointer directly: these recovery bodies were intentionally
    // damaged above, so the normal selection API correctly rejects them.
    conn.execute("UPDATE conversations SET active_tip_checkpoint_id = 'recovery-2' WHERE id = 'conversation'", []).unwrap();
    conn.execute("UPDATE checkpoints SET parent_checkpoint_id = 'recovery-2' WHERE checkpoint_id = 'recovery-1'", []).unwrap();
    assert!(memory
        .get_checkpoint_view("conversation".into(), None)
        .await
        .unwrap_err()
        .to_string()
        .contains("cycle"));
    conn.execute("UPDATE checkpoints SET parent_checkpoint_id = 'outside-conversation' WHERE checkpoint_id = 'recovery-1'", []).unwrap();
    assert!(memory
        .get_checkpoint_view("conversation".into(), None)
        .await
        .unwrap_err()
        .to_string()
        .contains("outside this conversation"));
}

#[tokio::test]
async fn legacy_user_images_restore_exact_provider_metadata_and_share_tool_blobs() {
    use base64::Engine;
    let root = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(b"user-tool-shared-image");
    let image = serde_json::json!({"type":"image","data":{"type":"base64","value":encoded},"media_type":"jpeg","detail":"low","additional_hint":"preserved"});
    let value = serde_json::json!({"format_version":2,"phase":"final_completed","file_change_ids":[],"messages":[
        {"id":"user","role":"user","timestamp":1,"content":[{"type":"multimodal","content":image,"unknown_field":"preserved"}]},
        {"id":"tool","role":"user","timestamp":2,"content":[{"type":"tool_result","tool_use_id":"call","content":[image]}]}
    ]});
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute("INSERT INTO conversations(id,title,created_at,updated_at) VALUES ('legacy-user','','1','1')", []).unwrap();
    conn.execute("INSERT INTO checkpoints(thread_id,checkpoint_id,metadata,checkpoint,created_at) VALUES ('legacy-user','legacy-user','{}',?1,1)", [serde_json::to_string(&value).unwrap()]).unwrap();
    conn.execute_batch("PRAGMA user_version = 10").unwrap();
    drop(conn);
    let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
    let (_, restored) = memory
        .get_checkpoint("legacy-user".into())
        .await
        .unwrap()
        .unwrap();
    let SerializableContent::ImageAttachment { image: reference } =
        &restored.messages[0].content[0]
    else {
        panic!("user image reference")
    };
    let mut typed_image = image.clone();
    typed_image
        .as_object_mut()
        .unwrap()
        .remove("additional_hint");
    assert_eq!(
        serde_json::to_value(rig::message::UserContent::Image(
            crate::checkpoint::attachment_provider_image(reference)
        ))
        .unwrap(),
        typed_image
    );
    assert_eq!(
        reference.additional_params.as_ref().unwrap()["additional_hint"],
        "preserved"
    );
    let SerializableContent::ToolResult {
        meta: Some(meta), ..
    } = &restored.messages[1].content[0]
    else {
        panic!("tool image metadata")
    };
    assert_eq!(
        meta.image_attachments[0]
            .additional_params
            .as_ref()
            .unwrap()["additional_hint"],
        "preserved"
    );
    assert!(!serde_json::to_string(&restored).unwrap().contains(&encoded));
    let conn = Connection::open(&memory.db_path).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM attachment_blobs", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    let export: serde_json::Value = serde_json::from_str(
        &memory
            .export_conversation_trace("legacy-user".into())
            .await
            .unwrap(),
    )
    .unwrap();
    let exported: serde_json::Value =
        serde_json::from_str(export["checkpoints"][0]["checkpoint"].as_str().unwrap()).unwrap();
    assert_eq!(
        exported["messages"][0]["content"][0]["unknown_field"],
        "preserved"
    );
    assert_eq!(export["attachment_blobs"].as_array().unwrap().len(), 1);
    assert_eq!(export["attachment_blobs"][0]["data_base64"], encoded);
    conn.execute("UPDATE attachment_blobs SET data = x'00'", [])
        .unwrap();
    assert!(memory
        .export_conversation_trace("legacy-user".into())
        .await
        .is_err());
    assert!(memory.get_checkpoint("legacy-user".into()).await.is_err());
}
