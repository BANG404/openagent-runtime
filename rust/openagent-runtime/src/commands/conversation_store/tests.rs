use super::*;
use crate::chat_lifecycle::PromptCheckpointWriter;

pub(crate) async fn file_revert_fixture(
) -> (tempfile::TempDir, Arc<OpenAgentRuntime>, Vec<FileChange>) {
    let (root, runtime) = fixture().await;
    let path = root.path().join("demo.txt");
    tokio::fs::write(&path, "one\ntwo\n").await.unwrap();
    let mut changes = crate::commands::chat_common::file_changes_from_snapshots(
        vec![(
            path.to_string_lossy().into_owned(),
            None,
            "apply_patch".into(),
        )],
        "conversation",
        "tip",
        0,
    )
    .await;
    tokio::fs::write(&path, "one\nTWO\nthree\nfour\n")
        .await
        .unwrap();
    changes.extend(
        crate::commands::chat_common::file_changes_from_snapshots(
            vec![(
                path.to_string_lossy().into_owned(),
                Some("one\ntwo\n".into()),
                "apply_patch".into(),
            )],
            "conversation",
            "tip",
            1,
        )
        .await,
    );
    {
        let guard = runtime.state().conversation_memory.lock().await;
        let memory = guard.as_ref().unwrap();
        let payload = CheckpointData {
            messages: Vec::new(),
            file_change_ids: changes.iter().map(|change| change.id.clone()).collect(),
            phase: Some(CheckpointPhase::FinalCompleted),
            flow: None,
        };
        memory
            .create_checkpoint(
                "conversation".into(),
                "tip".into(),
                None,
                "{}".into(),
                &payload,
            )
            .await
            .unwrap();
        memory
            .set_active_branch_tip("conversation".into(), "tip".into())
            .await
            .unwrap();
        for change in &changes {
            memory.insert_file_change(change.clone()).await.unwrap();
        }
    }
    (root, runtime, changes)
}

#[tokio::test]
async fn cumulative_revert_preserves_history_and_records_a_replayable_reversal() {
    let (_root, runtime, changes) = file_revert_fixture().await;
    revert_file_change(runtime.state(), changes[1].id.clone())
        .await
        .unwrap();
    assert!(!std::path::Path::new(&changes[0].path).exists());
    let projected = get_file_changes(runtime.state(), "conversation".into())
        .await
        .unwrap();
    assert_eq!(projected.len(), 3);
    let reversal = projected
        .iter()
        .find(|change| change.operation == "delete")
        .unwrap();
    assert_eq!(
        reversal.projection.as_ref().unwrap().kind,
        crate::file_change_projection::FileChangeKind::Unchanged
    );
    let guard = runtime.state().conversation_memory.lock().await;
    let memory = guard.as_ref().unwrap();
    let new_tip = memory
        .get_active_branch_tip("conversation".into())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(new_tip, "tip");
    let (_, original) = memory.get_checkpoint("tip".into()).await.unwrap().unwrap();
    assert_eq!(original.file_change_ids.len(), 2);
    let (meta, checkpoint) = memory.get_checkpoint(new_tip).await.unwrap().unwrap();
    assert_eq!(meta.parent_checkpoint_id.as_deref(), Some("tip"));
    assert_eq!(checkpoint.file_change_ids, [reversal.id.clone()]);
    for id in &checkpoint.file_change_ids {
        assert!(projected.iter().any(|change| &change.id == id));
    }
    drop(guard);
    apply_revert(reversal).await.unwrap();
    assert_eq!(
        tokio::fs::read_to_string(&changes[0].path).await.unwrap(),
        "one\nTWO\nthree\nfour\n"
    );
    apply_forward(reversal).await.unwrap();
    assert!(!std::path::Path::new(&changes[0].path).exists());
}

#[tokio::test]
async fn cumulative_revert_rejects_stale_selection_external_changes_and_active_runs() {
    let (_root, runtime, changes) = file_revert_fixture().await;
    let error = revert_file_change(runtime.state(), changes[0].id.clone())
        .await
        .unwrap_err();
    assert!(error.contains("refresh"));
    let guard = runtime
        .state()
        .conversation_run_locks
        .try_acquire("conversation")
        .await
        .unwrap();
    let error = revert_file_change(runtime.state(), changes[1].id.clone())
        .await
        .unwrap_err();
    assert!(error.contains("run is active"));
    drop(guard);
    tokio::fs::write(&changes[0].path, "external edit\n")
        .await
        .unwrap();
    let error = revert_file_change(runtime.state(), changes[1].id.clone())
        .await
        .unwrap_err();
    assert!(error.contains("outside this branch"));
    assert_eq!(
        tokio::fs::read_to_string(&changes[0].path).await.unwrap(),
        "external edit\n"
    );
    assert_eq!(
        get_file_changes(runtime.state(), "conversation".into())
            .await
            .unwrap()
            .len(),
        2
    );
}

async fn fixture() -> (tempfile::TempDir, Arc<OpenAgentRuntime>) {
    let root = tempfile::tempdir().unwrap();
    let runtime = OpenAgentRuntime::builder(Config::default())
        .sqlite_store(root.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    create_conversation(
        runtime.state(),
        "conversation".into(),
        "History restoration".into(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    (root, runtime)
}

fn writer(runtime: &OpenAgentRuntime) -> PromptCheckpointWriter {
    let mut display = CheckpointMessage::from_provider(SerializableMessage::User {
        content: vec![SerializableContent::Text {
            text: "Hidden member wake".into(),
        }],
        tag: None,
    });
    display.id = "hidden-input".into();
    display.timestamp = 1;
    display.plugin_tags = vec!["plugin:chat-groups:control".into()];
    display.plugin_user_visible = false;
    PromptCheckpointWriter::new(
        runtime.state().conversation_memory.clone(),
        runtime.state().conversation_histories.clone(),
        runtime.state().conversation_snapshots.clone(),
        "conversation".into(),
        None,
        vec![display],
    )
}

async fn seed(writer: &PromptCheckpointWriter) {
    writer
        .seed_initial_prompt(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "Hidden member wake".into(),
            }],
            tag: None,
        })
        .await;
}

#[tokio::test]
async fn active_restore_cannot_erase_pending_approval_or_its_terminal_snapshot() {
    let (_root, runtime) = fixture().await;
    let writer = writer(&runtime);
    let guard = runtime
        .state()
        .conversation_run_locks
        .acquire("conversation")
        .await;
    seed(&writer).await;
    writer.persist_current_snapshot().await.unwrap();
    let stale_checkpoint = writer.latest_checkpoint_id().await.unwrap();
    writer
        .append_stream_message(SerializableMessage::Assistant {
            id: None,
            content: vec![SerializableContent::ToolUse {
                id: "pending-call".into(),
                call_id: None,
                name: "load_tool".into(),
                input: serde_json::json!({"name": "plugin:chat-groups:chat-groups"}),
                signature: None,
                additional_params: None,
            }],
            tag: None,
        })
        .await;

    for checkpoint in [None, Some(stale_checkpoint)] {
        let error = restore_agent_history(runtime.state(), "conversation".into(), checkpoint)
            .await
            .unwrap_err();
        assert!(error.contains("chat run is active"));
        assert_eq!(writer.live_history().await.len(), 2);
    }
    writer
        .snapshot_live_messages(CheckpointPhase::Interrupted)
        .await;
    let (checkpoint_id, terminal, _) = writer
        .persist_terminal_snapshot(
            CheckpointPhase::Interrupted,
            None,
            Vec::new(),
            vec!["load_tool".into()],
        )
        .await
        .unwrap();
    assert_eq!(terminal.messages.len(), 2);
    assert_eq!(terminal.messages[0].id, "hidden-input");
    assert!(!terminal.messages[0].plugin_user_visible);
    assert_eq!(terminal.phase, Some(CheckpointPhase::Interrupted));
    assert!(matches!(
        &terminal.messages[1].content[0],
        SerializableContent::ToolUse { id, .. } if id == "pending-call"
    ));
    drop(guard);
    restore_agent_history(runtime.state(), "conversation".into(), Some(checkpoint_id))
        .await
        .unwrap();
    assert_eq!(writer.live_history().await.len(), 2);
    let renderable = get_renderable_checkpoints(runtime.state(), "conversation".into())
        .await
        .unwrap();
    assert_eq!(renderable.len(), 1);
    assert_eq!(renderable[0].data.messages.len(), 2);
}

#[tokio::test]
async fn idle_history_can_restore_and_clear_without_changing_durable_checkpoint() {
    let (_root, runtime) = fixture().await;
    let writer = writer(&runtime);
    seed(&writer).await;
    writer.persist_current_snapshot().await.unwrap();
    let checkpoint_id = writer.latest_checkpoint_id().await.unwrap();
    restore_agent_history(runtime.state(), "conversation".into(), None)
        .await
        .unwrap();
    assert!(!runtime
        .state()
        .conversation_snapshots
        .lock()
        .await
        .contains_key("conversation"));
    restore_agent_history(runtime.state(), "conversation".into(), Some(checkpoint_id))
        .await
        .unwrap();
    assert_eq!(writer.live_history().await.len(), 1);
}

#[tokio::test]
async fn history_restore_holds_run_guard_while_waiting_for_checkpoint_read() {
    let (_root, runtime) = fixture().await;
    let writer = writer(&runtime);
    seed(&writer).await;
    writer.persist_current_snapshot().await.unwrap();
    let checkpoint_id = writer.latest_checkpoint_id().await.unwrap();
    let memory = runtime.state().conversation_memory.lock().await;
    let task_runtime = runtime.clone();
    let restore = tokio::spawn(async move {
        restore_agent_history(
            task_runtime.state(),
            "conversation".into(),
            Some(checkpoint_id),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !runtime
            .state()
            .conversation_run_locks
            .is_active("conversation")
            .await
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(runtime
        .state()
        .conversation_run_locks
        .try_acquire("conversation")
        .await
        .is_err());
    drop(memory);
    restore.await.unwrap().unwrap();
    assert!(runtime
        .state()
        .conversation_run_locks
        .try_acquire("conversation")
        .await
        .is_ok());
}

#[tokio::test]
async fn foreign_checkpoint_restore_leaves_target_history_intact() {
    let (_root, runtime) = fixture().await;
    let writer = writer(&runtime);
    seed(&writer).await;
    writer.persist_current_snapshot().await.unwrap();
    let checkpoint_id = writer.latest_checkpoint_id().await.unwrap();
    let error = restore_agent_history(runtime.state(), "other".into(), Some(checkpoint_id))
        .await
        .unwrap_err();
    assert_eq!(error, "Checkpoint belongs to another conversation");
    assert!(!runtime
        .state()
        .conversation_snapshots
        .lock()
        .await
        .contains_key("other"));
    assert_eq!(writer.live_history().await.len(), 1);
}

#[tokio::test]
async fn cumulative_revert_compensates_when_persistence_fails() {
    let (_root, runtime, changes) = file_revert_fixture().await;
    {
        let guard = runtime.state().conversation_memory.lock().await;
        let conn = rusqlite::Connection::open(&guard.as_ref().unwrap().db_path).unwrap();
        conn.execute_batch("CREATE TRIGGER deny_reversal BEFORE INSERT ON file_changes WHEN NEW.operation = 'delete' BEGIN SELECT RAISE(ABORT, 'fixture persistence failure'); END;").unwrap();
    }
    let error = revert_file_change(runtime.state(), changes[1].id.clone())
        .await
        .unwrap_err();
    assert!(error.contains("Cannot persist"));
    assert_eq!(
        tokio::fs::read_to_string(&changes[0].path).await.unwrap(),
        "one\nTWO\nthree\nfour\n"
    );
    let guard = runtime.state().conversation_memory.lock().await;
    let memory = guard.as_ref().unwrap();
    assert_eq!(
        memory
            .get_active_branch_tip("conversation".into())
            .await
            .unwrap()
            .as_deref(),
        Some("tip")
    );
    assert_eq!(
        memory
            .get_file_changes("conversation".into())
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn live_file_projection_extends_the_durable_selected_path() {
    let (_root, runtime, changes) = file_revert_fixture().await;
    tokio::fs::write(&changes[0].path, "one\nTWO\nTHREE\nfour\n")
        .await
        .unwrap();
    let pending = crate::commands::chat_common::file_changes_from_snapshots(
        vec![(
            changes[0].path.clone(),
            Some("one\nTWO\nthree\nfour\n".into()),
            "apply_patch".into(),
        )],
        "conversation",
        "live",
        0,
    )
    .await;
    let guard = runtime.state().conversation_memory.lock().await;
    let projected = guard
        .as_ref()
        .unwrap()
        .project_live_file_changes("conversation".into(), "live".into(), pending.clone())
        .await
        .unwrap();
    let projection = projected[0].projection.as_ref().unwrap();
    assert!(projection.available);
    assert_eq!(
        projection.change_ids,
        [
            changes[0].id.clone(),
            changes[1].id.clone(),
            pending[0].id.clone()
        ]
    );
    assert_eq!(
        projection.content.as_deref(),
        Some("one\nTWO\nTHREE\nfour\n")
    );
    assert_eq!(
        projection.kind,
        crate::file_change_projection::FileChangeKind::Created
    );
}
