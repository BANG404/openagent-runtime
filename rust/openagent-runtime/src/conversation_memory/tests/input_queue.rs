use super::*;

#[tokio::test]
async fn text_reference_schema_upgrade_preserves_the_inbox_and_pre_upgrade_backup() {
    let (memory, dir) = fixture().await;
    memory
        .mutate_input_queue("conversation".into(), add("retained"))
        .await
        .unwrap();
    let db_path = memory.db_path.clone();
    let conn = Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "user_version", 12).unwrap();
    drop(conn);
    drop(memory);
    let migrated = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    let backup = Connection::open(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION)).unwrap();
    assert_eq!(schema_version(&backup).unwrap(), 12);
    let queue = migrated.input_queue("conversation".into()).await.unwrap();
    assert_eq!(queue.items.len(), 1);
    assert_eq!(queue.items[0].id, "retained");
    assert_eq!(
        backup
            .query_row("SELECT count(*) FROM conversation_inputs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    drop(backup);
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}
use openagent_protocol::{AgentInputRequest, InputDelivery, InputQueueAction, QueuedInputStatus};

async fn fixture() -> (ConversationMemory, PathBuf) {
    let dir = std::env::temp_dir().join(format!("openagent-input-queue-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .create_conversation(test_conversation("conversation", "Queue", 1, false))
        .await
        .unwrap();
    (memory, dir)
}

fn add(id: &str) -> InputQueueAction {
    InputQueueAction::Add {
        input: AgentInputRequest {
            conv_id: "conversation".into(),
            text: id.into(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: vec![],
            contexts: vec![],
            model_binding: None,
            user_message_id: Some(id.into()),
            assistant_message_id: Some(format!("reply-{id}")),
        },
        delivery: InputDelivery::NextTurn,
        expected_run_id: None,
    }
}

#[tokio::test]
async fn durable_queue_claims_once_and_retains_idempotent_receipts() {
    let (memory, dir) = fixture().await;
    let first = memory
        .mutate_input_queue("conversation".into(), add("first"))
        .await
        .unwrap();
    let duplicate = memory
        .mutate_input_queue("conversation".into(), add("first"))
        .await
        .unwrap();
    assert_eq!(first, duplicate);
    let mut changed = add("first");
    if let InputQueueAction::Add { input, .. } = &mut changed {
        input.text = "a different instruction".into();
    }
    assert!(memory
        .mutate_input_queue("conversation".into(), changed)
        .await
        .unwrap_err()
        .to_string()
        .contains("input_id_conflict"));
    memory
        .mutate_input_queue("conversation".into(), add("second"))
        .await
        .unwrap();
    let reopened = ConversationMemory::try_new(dir.clone()).unwrap();
    let (a, b) = tokio::join!(
        memory.claim_queued_input("conversation".into()),
        reopened.claim_queued_input("conversation".into())
    );
    let claims = [a.unwrap(), b.unwrap()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].id, "first");
    memory
        .finish_queued_input(
            "conversation".into(),
            "first".into(),
            QueuedInputStatus::Completed,
            None,
        )
        .await
        .unwrap();
    memory
        .mutate_input_queue("conversation".into(), add("first"))
        .await
        .unwrap();
    assert_eq!(
        memory
            .input_queue("conversation".into())
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        reopened
            .claim_queued_input("conversation".into())
            .await
            .unwrap()
            .unwrap()
            .id,
        "second"
    );
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute(
        "UPDATE conversation_inputs SET payload_version = 2 WHERE id = 'second'",
        [],
    )
    .unwrap();
    assert!(reopened.input_queue("conversation".into()).await.is_err());
    drop(conn);
    memory
        .delete_conversation("conversation".into())
        .await
        .unwrap();
    assert!(reopened
        .input_queue("conversation".into())
        .await
        .unwrap()
        .items
        .is_empty());
    assert!(reopened
        .input_receipt("conversation".into(), "first".into())
        .await
        .unwrap()
        .is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failures_and_crash_recovery_pause_without_losing_followups() {
    let (memory, dir) = fixture().await;
    memory
        .mutate_input_queue("conversation".into(), add("first"))
        .await
        .unwrap();
    memory
        .mutate_input_queue("conversation".into(), add("second"))
        .await
        .unwrap();
    memory
        .claim_queued_input("conversation".into())
        .await
        .unwrap();
    memory
        .recover_queued_inputs("conversation".into())
        .await
        .unwrap();
    let queue = memory.input_queue("conversation".into()).await.unwrap();
    assert!(queue.paused);
    assert_eq!(queue.items[0].status, QueuedInputStatus::Failed);
    assert_eq!(queue.items[1].status, QueuedInputStatus::Queued);
    assert!(memory
        .claim_queued_input("conversation".into())
        .await
        .unwrap()
        .is_none());
    memory
        .mutate_input_queue(
            "conversation".into(),
            InputQueueAction::Retry { id: "first".into() },
        )
        .await
        .unwrap();
    memory
        .mutate_input_queue(
            "conversation".into(),
            InputQueueAction::SetPaused { paused: false },
        )
        .await
        .unwrap();
    assert_eq!(
        memory
            .claim_queued_input("conversation".into())
            .await
            .unwrap()
            .unwrap()
            .id,
        "first"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn stale_reorder_and_edit_cannot_change_a_claimed_input() {
    let (memory, dir) = fixture().await;
    let initial = memory
        .mutate_input_queue("conversation".into(), add("first"))
        .await
        .unwrap();
    memory
        .mutate_input_queue("conversation".into(), add("second"))
        .await
        .unwrap();
    let stale = InputQueueAction::Reorder {
        ids: vec!["second".into(), "first".into()],
        expected_revision: initial.revision,
    };
    assert!(memory
        .mutate_input_queue("conversation".into(), stale)
        .await
        .unwrap_err()
        .to_string()
        .contains("queue_revision_conflict"));
    memory
        .claim_queued_input("conversation".into())
        .await
        .unwrap();
    let current = memory.input_queue("conversation".into()).await.unwrap();
    let mut edited = current.items[0].input.clone();
    edited.text = "changed".into();
    assert!(memory
        .mutate_input_queue(
            "conversation".into(),
            InputQueueAction::Update {
                id: "first".into(),
                input: edited,
                expected_revision: current.revision
            }
        )
        .await
        .is_err());
    memory
        .mutate_input_queue("conversation".into(), InputQueueAction::Clear)
        .await
        .unwrap();
    let current = memory.input_queue("conversation".into()).await.unwrap();
    assert_eq!(current.items.len(), 1);
    assert_eq!(current.items[0].status, QueuedInputStatus::Starting);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_eleven_upgrade_backs_up_and_rejects_malformed_queue_schema_atomically() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-input-migration-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    conn.execute_batch("DROP TABLE conversation_inputs; DROP TABLE conversation_input_queues; PRAGMA user_version = 11;").unwrap();
    drop(conn);
    let upgraded = ConversationMemory::try_new(dir.clone()).unwrap();
    assert!(migration_backup_path(&upgraded.db_path, CURRENT_SCHEMA_VERSION).exists());
    let conn = Connection::open(&upgraded.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    conn.execute_batch("DROP TABLE conversation_inputs; DROP TABLE conversation_input_queues; CREATE TABLE conversation_input_queues(conv_id TEXT PRIMARY KEY); PRAGMA user_version = 11;").unwrap();
    drop(conn);
    assert!(ConversationMemory::try_new(dir.clone()).is_err());
    let conn = Connection::open(&upgraded.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), 11);
    assert!(!schema_object_exists(&conn, "table", "conversation_inputs").unwrap());
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}
