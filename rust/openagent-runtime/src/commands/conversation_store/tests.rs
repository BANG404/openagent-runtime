use super::*;
use crate::chat_lifecycle::PromptCheckpointWriter;

pub(crate) async fn fixture() -> (tempfile::TempDir, Arc<OpenAgentRuntime>) {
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
            provider_state: None,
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
