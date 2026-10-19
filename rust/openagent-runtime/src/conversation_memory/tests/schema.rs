use super::*;

#[test]
fn text_reference_schema_upgrade_rejects_damaged_v12_without_advancing_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(dir.path().to_path_buf()).unwrap();
    let db_path = memory.db_path.clone();
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("DROP TABLE conversation_inputs; PRAGMA user_version = 12;")
        .unwrap();
    drop(conn);
    drop(memory);
    assert!(ConversationMemory::try_new(dir.path().to_path_buf()).is_err());
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), 12);
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());
}

#[test]
fn fresh_database_is_created_at_current_schema_without_backup() {
    let dir = std::env::temp_dir().join(format!("openagent-fresh-schema-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();

    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    assert!(!migration_backup_path(&memory.db_path, CURRENT_SCHEMA_VERSION).exists());
    assert!(!schema_object_exists(&conn, "table", "chat_groups").unwrap());
    assert!(!schema_object_exists(&conn, "table", "chat_group_messages").unwrap());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_v9_migration_adds_subagent_config_storage() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-v9-subagent-config-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let db_path = memory.db_path.clone();
    drop(memory);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "DROP TABLE subagent_configs;
         PRAGMA user_version = 9;",
    )
    .unwrap();
    drop(conn);

    let migrated = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&migrated.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_v6_migration_does_not_create_plugin_owned_chat_group_tables() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-v6-chat-group-roles-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let db_path = memory.db_path.clone();
    drop(memory);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("PRAGMA user_version = 6;").unwrap();
    drop(conn);

    let migrated = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&migrated.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    assert!(!schema_object_exists(&conn, "table", "chat_groups").unwrap());
    assert!(!schema_object_exists(&conn, "table", "chat_group_roles").unwrap());
    assert!(migration_backup_path(&migrated.db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_v1_is_backed_up_and_migrated_to_current_suggestions() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-v1-migration-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let db_path = memory.db_path.clone();
    drop(memory);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "DROP TABLE follow_up_suggestions;
         DROP TABLE new_conversation_suggestions;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(conn);

    let migrated = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&migrated.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_v2_is_backed_up_and_migrated_to_new_conversation_suggestions() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-v2-migration-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let db_path = memory.db_path.clone();
    drop(memory);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "DROP TABLE new_conversation_suggestions;
         PRAGMA user_version = 2;",
    )
    .unwrap();
    drop(conn);

    let migrated = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&migrated.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_v3_is_backed_up_and_migrated_to_role_resources() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-v3-migration-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let db_path = memory.db_path.clone();
    drop(memory);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "ALTER TABLE agent_roles DROP COLUMN skill_ids;
         ALTER TABLE agent_roles DROP COLUMN mcp_server_ids;
         PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(conn);

    let migrated = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&migrated.db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_schema_v1_migration_rolls_back_and_preserves_source() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-v1-rollback-{}",
        uuid::Uuid::new_v4()
    ));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let db_path = memory.db_path.clone();
    drop(memory);

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "DROP TABLE follow_up_suggestions;
         DROP TABLE new_conversation_suggestions;
         CREATE TABLE follow_up_suggestions (legacy_value TEXT NOT NULL);
         INSERT INTO follow_up_suggestions VALUES ('preserve me');
         PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(conn);

    assert!(ConversationMemory::try_new(dir.clone()).is_err());
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), 1);
    let value: String = conn
        .query_row(
            "SELECT legacy_value FROM follow_up_suggestions",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "preserve me");
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unversioned_database_adds_known_legacy_columns_and_preserves_data() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-known-schema-migration-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("messages.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE agent_memories (
             id TEXT PRIMARY KEY,
             scope TEXT NOT NULL,
             content TEXT NOT NULL,
             vector BLOB,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             last_accessed_at INTEGER NOT NULL DEFAULT 0,
             last_confirmed_at INTEGER NOT NULL DEFAULT 0,
             status TEXT NOT NULL DEFAULT 'active'
         );
         INSERT INTO agent_memories
             (id, scope, content, created_at, updated_at)
         VALUES ('memory-1', 'global', 'keep me', 1, 2);

         CREATE TABLE conversations (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL DEFAULT '',
             workspace TEXT NOT NULL DEFAULT '',
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             pinned INTEGER NOT NULL DEFAULT 0,
             is_last_active INTEGER NOT NULL DEFAULT 0
         );
         INSERT INTO conversations
             (id, title, workspace, created_at, updated_at)
         VALUES ('conv-1', 'Legacy conversation', 'workspace', 1, 2);

         CREATE TABLE branches (
             id TEXT PRIMARY KEY,
             conv_id TEXT NOT NULL,
             parent_branch_id TEXT,
             forked_from_checkpoint_id TEXT,
             head_checkpoint_id TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );

         CREATE TABLE attachment_blobs (
             blob_id TEXT PRIMARY KEY,
             data BLOB NOT NULL,
             byte_length INTEGER NOT NULL,
             created_at INTEGER NOT NULL
         );

         CREATE TABLE task_traces (
             id TEXT PRIMARY KEY,
             conv_id TEXT,
             task_kind TEXT NOT NULL,
             model TEXT NOT NULL,
             system_prompt TEXT NOT NULL,
             prompt TEXT NOT NULL,
             completion TEXT,
             status TEXT NOT NULL,
             error TEXT,
             created_at INTEGER NOT NULL
         );

         CREATE TABLE file_changes (
             id TEXT PRIMARY KEY,
             conv_id TEXT NOT NULL,
             checkpoint_id TEXT NOT NULL,
             path TEXT NOT NULL,
             operation TEXT NOT NULL,
             created_at INTEGER NOT NULL
         );",
    )
    .unwrap();
    drop(conn);

    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let conn = Connection::open(&memory.db_path).unwrap();
    validate_current_schema(&conn).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    let content: String = conn
        .query_row(
            "SELECT content FROM agent_memories WHERE id = 'memory-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(content, "keep me");
    let (title, title_source): (String, String) = conn
        .query_row(
            "SELECT title, title_source FROM conversations WHERE id = 'conv-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(title, "Legacy conversation");
    assert_eq!(title_source, "fallback");
    assert!(migration_backup_path(&memory.db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn concurrent_openers_run_legacy_migration_once() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-concurrent-schema-migration-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("messages.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversations (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL DEFAULT '',
             workspace TEXT NOT NULL DEFAULT '',
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             pinned INTEGER NOT NULL DEFAULT 0,
             is_last_active INTEGER NOT NULL DEFAULT 0
         );",
    )
    .unwrap();
    drop(conn);

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let handles = (0..2)
        .map(|_| {
            let dir = dir.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                ConversationMemory::try_new(dir)
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    for handle in handles {
        handle
            .join()
            .expect("migration thread panicked")
            .expect("concurrent migration failed");
    }

    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
    validate_current_schema(&conn).unwrap();
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn newer_database_version_is_rejected_without_mutation() {
    let dir =
        std::env::temp_dir().join(format!("openagent-future-schema-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("messages.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE future_data (value TEXT NOT NULL);
         INSERT INTO future_data VALUES ('untouched');
         PRAGMA user_version = {};",
        CURRENT_SCHEMA_VERSION + 1
    ))
    .unwrap();
    drop(conn);

    let error = ConversationMemory::try_new(dir.clone())
        .err()
        .expect("future schema must be rejected");
    assert!(error
        .to_string()
        .contains("newer than this OpenAgent build"));
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION + 1);
    let value: String = conn
        .query_row("SELECT value FROM future_data", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "untouched");
    assert!(!migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_legacy_migration_rolls_back_all_schema_changes() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-schema-rollback-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("messages.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversations (id TEXT PRIMARY KEY);
         INSERT INTO conversations VALUES ('legacy');",
    )
    .unwrap();
    drop(conn);

    assert!(ConversationMemory::try_new(dir.clone()).is_err());
    let conn = Connection::open(&db_path).unwrap();
    assert_eq!(schema_version(&conn).unwrap(), 0);
    assert!(schema_object_exists(&conn, "table", "conversations").unwrap());
    assert!(!schema_object_exists(&conn, "table", "agent_memories").unwrap());
    let id: String = conn
        .query_row("SELECT id FROM conversations", [], |row| row.get(0))
        .unwrap();
    assert_eq!(id, "legacy");
    assert!(migration_backup_path(&db_path, CURRENT_SCHEMA_VERSION).exists());

    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn attachment_blob_schema_adds_mime_type_without_silent_insert_loss() {
    let dir = std::env::temp_dir().join(format!(
        "openagent-attachment-schema-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("messages.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE attachment_blobs (
            blob_id TEXT PRIMARY KEY,
            data BLOB NOT NULL,
            byte_length INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        );",
    )
    .unwrap();
    drop(conn);

    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    let blob_id = memory
        .store_attachment_blob(b"preview".to_vec(), "image/png")
        .await
        .unwrap();
    let conn = Connection::open(&db_path).unwrap();
    let mime_type: String = conn
        .query_row(
            "SELECT mime_type FROM attachment_blobs WHERE blob_id = ?1",
            params![blob_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mime_type, "image/png");

    drop(conn);
    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}
