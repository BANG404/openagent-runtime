use super::*;

#[tokio::test]
async fn trace_pages_skip_payloads_and_compressed_detail_preserves_updates() {
    let directory = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(directory.path().to_path_buf()).unwrap();
    for number in 0..205 {
        let mut trace = test_task_trace(
            &format!("trace-{number:03}"),
            "selected",
            "chat_request",
            None,
            1,
        );
        trace.prompt = "large request".repeat(10000);
        trace.status = "requested".into();
        trace.completion = None;
        memory.save_task_trace(trace).await.unwrap();
    }
    let first = memory.get_task_traces(None, usize::MAX).await.unwrap();
    assert_eq!(first.items.len(), 200);
    assert_eq!(first.items[0].id, "trace-204");
    assert!(!serde_json::to_string(&first)
        .unwrap()
        .contains("large request"));
    let second = memory
        .get_task_traces(first.next_cursor, 200)
        .await
        .unwrap();
    assert_eq!(second.items.len(), 5);
    assert_eq!(second.items[0].id, "trace-004");
    assert!(second.next_cursor.is_none());
    memory
        .update_task_trace_result(
            "trace-204".into(),
            Some("result".repeat(1000)),
            "completed".into(),
            None,
            None,
        )
        .await
        .unwrap();
    let detail = memory
        .get_task_trace("trace-204".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.prompt, "large request".repeat(10000));
    assert_eq!(
        detail.completion.as_deref(),
        Some("result".repeat(1000).as_str())
    );
    assert_eq!(detail.system_prompt, "sensitive system prompt");
    let conn = Connection::open(&memory.db_path).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM task_traces WHERE prompt != ''",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM checkpoint_content", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    let stored_size = conn
        .query_row(
            "SELECT SUM(length(payload)) FROM checkpoint_content",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert!(stored_size < 2000);
    conn.execute("UPDATE checkpoint_content SET payload = x'00' WHERE content_id IN (SELECT content_id FROM task_trace_payloads WHERE trace_id = 'trace-204')", []).unwrap();
    assert!(memory.get_task_trace("trace-204".into()).await.is_err());
    assert_eq!(
        memory.get_task_traces(None, 1).await.unwrap().items.len(),
        1
    );
}

#[tokio::test]
async fn legacy_trace_migration_and_complete_export_are_lossless() {
    let directory = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(directory.path().to_path_buf()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute("INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('selected', 'selected', 1, 1)", []).unwrap();
    conn.execute("INSERT INTO task_traces (id, conv_id, task_kind, model, system_prompt, tools, prompt, completion, status, created_at) VALUES ('legacy', 'selected', 'chat_request', 'model', 'system', '[ ]', ?1, 'result', 'completed', 1)", ["legacy request".repeat(10000)]).unwrap();
    conn.execute_batch("DROP TABLE task_trace_payloads; PRAGMA user_version = 10;")
        .unwrap();
    drop(conn);
    let memory = ConversationMemory::try_new(directory.path().to_path_buf()).unwrap();
    let trace = memory
        .get_task_trace("legacy".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(trace.tools, "[ ]");
    assert_eq!(trace.prompt, "legacy request".repeat(10000));
    let export: serde_json::Value = serde_json::from_str(
        &memory
            .export_conversation_trace("selected".into())
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(export["format_version"], 2);
    assert_eq!(export["task_traces"][0]["prompt"], trace.prompt);
    assert_eq!(export["task_traces"][0]["completion"], "result");
}
