use super::*;

pub(super) fn is_sqlite_lock_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(
                inner.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

pub(super) fn configure_sqlite_journal_mode(conn: &Connection) -> Result<()> {
    let started = Instant::now();
    loop {
        match conn.execute_batch("PRAGMA journal_mode=WAL;") {
            Ok(()) => return Ok(()),
            Err(error)
                if is_sqlite_lock_error(&error)
                    && started.elapsed() < SQLITE_MIGRATION_LOCK_TIMEOUT =>
            {
                std::thread::sleep(SQLITE_LOCK_RETRY_INTERVAL);
            }
            Err(error) => return Err(error).context("Failed to configure SQLite journal mode"),
        }
    }
}

pub(super) fn schema_version(conn: &Connection) -> Result<i64> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .context("Failed to read SQLite schema version")
}

pub(super) fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("Failed to inspect {table} schema"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .with_context(|| format!("Failed to read {table} schema"))?;
    Ok(columns)
}

pub(super) fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<bool> {
    if table_columns(conn, table)?.contains(column) {
        return Ok(false);
    }
    conn.execute_batch(&format!(
        "ALTER TABLE {table} ADD COLUMN {column} {declaration};"
    ))
    .with_context(|| format!("Failed to add {table}.{column}"))?;
    Ok(true)
}

pub(super) fn require_columns(conn: &Connection, table: &str, expected: &[&str]) -> Result<()> {
    let actual = table_columns(conn, table)?;
    let missing = expected
        .iter()
        .filter(|column| !actual.contains(**column))
        .copied()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        bail!(
            "Unsupported {table} schema: missing required columns {}",
            missing.join(", ")
        );
    }
    Ok(())
}

pub(super) fn schema_object_exists(
    conn: &Connection,
    object_type: &str,
    name: &str,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2
         )",
        params![object_type, name],
        |row| row.get(0),
    )
    .with_context(|| format!("Failed to inspect SQLite {object_type} {name}"))
}

pub(super) fn require_schema_object(
    conn: &Connection,
    object_type: &str,
    name: &str,
) -> Result<()> {
    if !schema_object_exists(conn, object_type, name)? {
        bail!("Invalid OpenAgent schema: missing {object_type} {name}");
    }
    Ok(())
}

pub(super) fn validate_schema(
    conn: &Connection,
    require_follow_up_suggestions: bool,
    require_new_conversation_suggestions: bool,
) -> Result<()> {
    require_columns(
        conn,
        "agent_memories",
        &[
            "id",
            "scope",
            "content",
            "vector",
            "created_at",
            "updated_at",
            "last_accessed_at",
            "last_confirmed_at",
            "status",
            "source_conv_id",
            "source_message_id",
        ],
    )?;
    require_columns(
        conn,
        "agent_roles",
        &[
            "id",
            "scope",
            "name",
            "description",
            "vector",
            "usage_count",
            "created_at",
            "updated_at",
            "last_used_at",
        ],
    )?;
    require_columns(
        conn,
        "conversations",
        &[
            "id",
            "title",
            "title_source",
            "workspace",
            "created_at",
            "updated_at",
            "pinned",
            "is_last_active",
            "parent_conv_id",
            "compacted_from_conv_id",
            "active_tip_checkpoint_id",
            "flow_kind",
            "flow_status",
            "role_id",
        ],
    )?;
    require_columns(
        conn,
        "branches",
        &[
            "id",
            "conv_id",
            "parent_branch_id",
            "forked_from_checkpoint_id",
            "forked_from_message_id",
            "head_checkpoint_id",
            "created_at",
            "updated_at",
        ],
    )?;
    require_columns(
        conn,
        "checkpoints",
        &[
            "thread_id",
            "checkpoint_id",
            "parent_checkpoint_id",
            "metadata",
            "checkpoint",
            "created_at",
        ],
    )?;
    require_columns(
        conn,
        "attachment_blobs",
        &["blob_id", "mime_type", "data", "byte_length", "created_at"],
    )?;
    require_columns(
        conn,
        "task_traces",
        &[
            "id",
            "conv_id",
            "session_id",
            "checkpoint_id",
            "task_kind",
            "model",
            "system_prompt",
            "tools",
            "prompt",
            "completion",
            "status",
            "error",
            "usage",
            "created_at",
        ],
    )?;
    require_columns(
        conn,
        "file_changes",
        &[
            "id",
            "conv_id",
            "checkpoint_id",
            "path",
            "operation",
            "old_patch",
            "old_content_z",
            "new_content_z",
            "new_hash",
            "seq",
            "created_at",
        ],
    )?;
    if require_follow_up_suggestions {
        require_columns(
            conn,
            "follow_up_suggestions",
            &[
                "conv_id",
                "response_message_id",
                "suggestions",
                "created_at",
            ],
        )?;
    }
    if require_new_conversation_suggestions {
        require_columns(
            conn,
            "new_conversation_suggestions",
            &["workspace", "language", "suggestions", "updated_at"],
        )?;
    }

    for table in ["agent_memories_fts", "agent_roles_fts"] {
        require_schema_object(conn, "table", table)?;
    }
    for index in [
        "idx_agent_memories_scope",
        "idx_agent_roles_scope_usage",
        "idx_conversations_workspace_page",
        "idx_branches_conv",
        "idx_checkpoints_thread",
        "idx_task_traces_created",
        "idx_task_traces_conv",
        "idx_task_traces_session_checkpoint",
        "idx_file_changes_checkpoint",
        "idx_file_changes_conv",
    ] {
        require_schema_object(conn, "index", index)?;
    }
    if require_follow_up_suggestions {
        require_schema_object(conn, "index", "idx_follow_up_suggestions_conv")?;
    }
    for trigger in [
        "agent_memories_ai",
        "agent_memories_ad",
        "agent_memories_au",
        "agent_roles_ai",
        "agent_roles_ad",
        "agent_roles_au",
    ] {
        require_schema_object(conn, "trigger", trigger)?;
    }
    Ok(())
}

pub(super) fn validate_current_schema(conn: &Connection) -> Result<()> {
    validate_schema(conn, true, true)?;
    require_columns(
        conn,
        "checkpoint_content",
        &["content_id", "encoding", "byte_length", "payload"],
    )?;
    require_columns(
        conn,
        "checkpoint_message_versions",
        &["version_id", "message_id", "descriptor"],
    )?;
    require_columns(
        conn,
        "checkpoint_messages",
        &["checkpoint_id", "ordinal", "version_id"],
    )?;
    require_schema_object(conn, "index", "idx_checkpoint_messages_version")?;
    require_columns(conn, "task_trace_payloads", &["trace_id", "content_id"])?;
    require_schema_object(conn, "index", "idx_task_trace_payloads_content")?;
    require_columns(
        conn,
        "subagent_configs",
        &["conv_id", "task_name", "model_binding", "reasoning_effort"],
    )?;
    require_schema_object(conn, "table", "subagent_configs")?;
    require_columns(conn, "agent_roles", &["skill_ids", "mcp_server_ids"])?;
    require_columns(
        conn,
        "mcp_app_state",
        &[
            "state_key",
            "conversation_id",
            "widget_state",
            "model_context",
            "updated_at",
        ],
    )?;
    require_columns(
        conn,
        "conversation_input_queues",
        &["conv_id", "revision", "paused"],
    )?;
    require_columns(
        conn,
        "conversation_inputs",
        &[
            "id",
            "conv_id",
            "payload_version",
            "payload_json",
            "source_digest",
            "delivery",
            "status",
            "run_id",
            "error",
            "queue_order",
            "created_at",
            "updated_at",
        ],
    )?;
    require_schema_object(conn, "index", "idx_conversation_inputs_order")?;
    require_schema_object(conn, "index", "idx_conversation_inputs_active")?;
    require_schema_object(conn, "index", "idx_conversation_inputs_assistant")?;
    Ok(())
}

pub(super) fn contains_application_tables(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM sqlite_schema
             WHERE type = 'table'
               AND name IN (
                   'agent_memories', 'agent_roles', 'conversations', 'branches',
                   'checkpoints', 'attachment_blobs', 'task_traces', 'file_changes',
                   'follow_up_suggestions', 'new_conversation_suggestions',
                   'chat_groups', 'chat_group_members', 'chat_group_roles', 'chat_group_messages',
                   'mcp_app_state'
               )
         )",
        [],
        |row| row.get(0),
    )
    .context("Failed to inspect existing OpenAgent tables")
}

pub(super) fn migration_backup_path(db_path: &Path, target_version: i64) -> PathBuf {
    db_path.with_file_name(format!(
        "{}.pre-schema-v{target_version}.bak",
        db_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("messages.db")
    ))
}

pub(super) fn backup_before_migration(
    conn: &Connection,
    db_path: &Path,
    target_version: i64,
) -> Result<Option<PathBuf>> {
    if !contains_application_tables(conn)? {
        return Ok(None);
    }
    let backup_path = migration_backup_path(db_path, target_version);
    if backup_path.exists() {
        validate_migration_backup(&backup_path, target_version)?;
        return Ok(Some(backup_path));
    }
    let temporary_path = backup_path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        conn.execute(
            "VACUUM main INTO ?1",
            [temporary_path.to_string_lossy().as_ref()],
        )?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&temporary_path)?
            .sync_all()?;
        if backup_path.exists() {
            validate_migration_backup(&backup_path, target_version)?;
            return Ok(());
        }
        validate_migration_backup(&temporary_path, target_version)?;
        // Linking publishes immutable backup bytes atomically without replacing
        // a concurrent opener's backup or accepting its partial VACUUM output.
        if let Err(error) = std::fs::hard_link(&temporary_path, &backup_path) {
            if backup_path.exists() {
                validate_migration_backup(&backup_path, target_version)?;
            } else {
                return Err(error.into());
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&temporary_path);
    result.with_context(|| {
        format!(
            "Failed to create pre-migration database backup at {}",
            backup_path.display()
        )
    })?;
    Ok(Some(backup_path))
}

fn validate_migration_backup(path: &Path, target_version: i64) -> Result<()> {
    let backup = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = backup.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok"
        || schema_version(&backup)? >= target_version
        || !contains_application_tables(&backup)?
    {
        bail!("Existing pre-migration backup is invalid; preserve it and repair the backup before upgrading");
    }
    Ok(())
}

fn reclaim_migrated_space(conn: &Connection) {
    // The consistent pre-upgrade backup remains intact. Shrinking the active
    // database cannot erase historical snapshots: they now share content.
    if let Err(error) = conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);") {
        tracing::warn!(%error, "Checkpoint migration committed; database space reclamation deferred");
    }
}

pub fn inspect_conversation_schema(data_dir: &Path) -> ConversationSchemaCompatibility {
    let db_path = data_dir.join("messages.db");
    if !db_path.exists() {
        return ConversationSchemaCompatibility::MissingOrEmpty;
    }

    let Ok(conn) =
        Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return ConversationSchemaCompatibility::Invalid;
    };
    let Ok(version) = schema_version(&conn) else {
        return ConversationSchemaCompatibility::Invalid;
    };
    if version > CURRENT_SCHEMA_VERSION {
        return ConversationSchemaCompatibility::Future(version);
    }
    if version == CURRENT_SCHEMA_VERSION {
        return if validate_current_schema(&conn).is_ok() {
            ConversationSchemaCompatibility::Current
        } else {
            ConversationSchemaCompatibility::Invalid
        };
    }
    if (1..CURRENT_SCHEMA_VERSION).contains(&version) {
        // Every schema below the current version has an explicit migration in
        // `ConversationMemory::try_new`. Keep the read-only inspector aligned
        // with that support window so a compatible upgrade is never routed
        // through the destructive transition path.
        let valid = validate_schema(&conn, version >= 2, false);
        return if valid.is_ok() {
            ConversationSchemaCompatibility::Legacy(version)
        } else {
            ConversationSchemaCompatibility::Invalid
        };
    }
    if version == 0 && contains_application_tables(&conn).ok() == Some(false) {
        return ConversationSchemaCompatibility::MissingOrEmpty;
    }
    ConversationSchemaCompatibility::Legacy(version)
}

/// Remove this engine's database files after its owner has stopped writers and
/// completed a confirmed backup. Storage names remain an engine detail.
pub fn reset_conversation_database(data_dir: &Path) -> Result<()> {
    for name in ["messages.db", "messages.db-wal", "messages.db-shm"] {
        match std::fs::remove_file(data_dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Failed to reset conversation storage"),
        }
    }
    Ok(())
}

pub fn backup_conversation_database(data_dir: &Path, destination: &Path) -> Result<()> {
    let db_path = data_dir.join("messages.db");
    if !db_path.exists() {
        return Ok(());
    }
    if destination.exists() {
        bail!("Conversation backup destination already exists");
    }
    let conn = Connection::open(&db_path).context("Failed to open conversation database")?;
    let destination = destination.to_string_lossy().into_owned();
    conn.execute("VACUUM main INTO ?1", params![destination])
        .context("Failed to create a consistent conversation database backup")?;
    drop(conn);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&destination)?
        .sync_all()
        .context("Failed to synchronize conversation database backup")?;
    Ok(())
}

impl ConversationMemory {
    pub fn try_new(data_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let db_path = data_dir.join("messages.db");

        let mut conn = Connection::open(&db_path).context("Failed to open SQLite database")?;
        conn.busy_timeout(SQLITE_MIGRATION_LOCK_TIMEOUT)
            .context("Failed to configure SQLite migration lock timeout")?;
        configure_sqlite_journal_mode(&conn)?;
        let version = schema_version(&conn)?;
        if version > CURRENT_SCHEMA_VERSION {
            bail!(
                "Database schema version {version} is newer than this OpenAgent build supports ({CURRENT_SCHEMA_VERSION})"
            );
        }
        if version == CURRENT_SCHEMA_VERSION {
            validate_current_schema(&conn)?;
            return Ok(Self { db_path });
        }

        backup_before_migration(&conn, &db_path, CURRENT_SCHEMA_VERSION)?;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Failed to begin SQLite schema migration")?;
        let version = schema_version(&transaction)?;
        if version > CURRENT_SCHEMA_VERSION {
            bail!(
                "Database schema version {version} is newer than this OpenAgent build supports ({CURRENT_SCHEMA_VERSION})"
            );
        }
        if version == CURRENT_SCHEMA_VERSION {
            transaction
                .commit()
                .context("Failed to release SQLite schema migration lock")?;
            validate_current_schema(&conn)?;
            return Ok(Self { db_path });
        }
        if (11..=12).contains(&version) {
            if version == 11 {
                super::input_queue::create_schema(&transaction)?;
            }
            // Schema 13 admits the text_reference checkpoint attachment kind.
            // Its existing blob-backed tables require no data transformation.
            validate_current_schema(&transaction)?;
            transaction.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
            transaction.commit()?;
            validate_current_schema(&conn)?;
            return Ok(Self { db_path });
        }
        if (1..=10).contains(&version) {
            if version == 1 {
                validate_schema(&transaction, false, false)?;
            } else {
                validate_schema(&transaction, true, false)?;
            }
            if version == 1 {
                transaction
                    .execute_batch(
                        "CREATE TABLE follow_up_suggestions (
                             conv_id             TEXT NOT NULL,
                             response_message_id TEXT PRIMARY KEY,
                             suggestions         TEXT NOT NULL,
                             created_at          INTEGER NOT NULL
                         );
                         CREATE INDEX idx_follow_up_suggestions_conv
                             ON follow_up_suggestions(conv_id);",
                    )
                    .context("Failed to migrate durable follow-up suggestions")?;
            }
            if version <= 2 {
                transaction
                    .execute_batch(
                        "CREATE TABLE new_conversation_suggestions (
                         workspace   TEXT NOT NULL,
                         language    TEXT NOT NULL,
                         suggestions TEXT NOT NULL,
                         updated_at  INTEGER NOT NULL,
                         PRIMARY KEY (workspace, language)
                     );",
                    )
                    .context("Failed to migrate durable new-conversation suggestions")?;
            }
            add_column_if_missing(
                &transaction,
                "agent_roles",
                "skill_ids",
                "TEXT NOT NULL DEFAULT '[]'",
            )?;
            add_column_if_missing(
                &transaction,
                "agent_roles",
                "mcp_server_ids",
                "TEXT NOT NULL DEFAULT '[]'",
            )?;
            transaction
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS mcp_app_state (
                     state_key       TEXT PRIMARY KEY,
                     conversation_id TEXT,
                     widget_state    TEXT,
                     model_context   TEXT,
                     updated_at      INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_mcp_app_state_conversation
                     ON mcp_app_state(conversation_id, updated_at DESC);
                 CREATE TABLE IF NOT EXISTS subagent_configs (
                     conv_id TEXT PRIMARY KEY,
                     task_name TEXT,
                     model_binding TEXT,
                     reasoning_effort TEXT
                 );",
                )
                .context("Failed to migrate MCP app state")?;
            add_column_if_missing(&transaction, "subagent_configs", "task_name", "TEXT")?;
            migrate_checkpoint_content(&transaction)?;
            migrate_trace_payloads(&transaction)?;
            super::input_queue::create_schema(&transaction)?;
            transaction
                .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
                .context("Failed to record SQLite schema version")?;
            transaction.commit().with_context(|| {
                format!(
                    "Failed to migrate SQLite schema from version {version} to {CURRENT_SCHEMA_VERSION}"
                )
            })?;
            validate_current_schema(&conn)?;
            reclaim_migrated_space(&conn);
            return Ok(Self { db_path });
        }
        if version != 0 {
            bail!(
                "No SQLite schema migration is registered from version {version} to {CURRENT_SCHEMA_VERSION}"
            );
        }
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_memories (
                 id TEXT PRIMARY KEY,
                 scope TEXT NOT NULL,
                 content TEXT NOT NULL,
                 vector BLOB,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL,
                 last_accessed_at INTEGER NOT NULL DEFAULT 0,
                 last_confirmed_at INTEGER NOT NULL DEFAULT 0,
                 status TEXT NOT NULL DEFAULT 'active'
                 ,source_conv_id TEXT
                 ,source_message_id TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_agent_memories_scope ON agent_memories(scope, status, updated_at DESC);

             CREATE VIRTUAL TABLE IF NOT EXISTS agent_memories_fts USING fts5(
                 content,
                 content='agent_memories',
                 content_rowid='rowid'
             );

             CREATE TRIGGER IF NOT EXISTS agent_memories_ai AFTER INSERT ON agent_memories BEGIN
                 INSERT INTO agent_memories_fts(rowid, content) VALUES (new.rowid, new.content);
             END;

             CREATE TRIGGER IF NOT EXISTS agent_memories_ad AFTER DELETE ON agent_memories BEGIN
                 INSERT INTO agent_memories_fts(agent_memories_fts, rowid, content)
                 VALUES('delete', old.rowid, old.content);
             END;

             CREATE TRIGGER IF NOT EXISTS agent_memories_au AFTER UPDATE ON agent_memories BEGIN
                 INSERT INTO agent_memories_fts(agent_memories_fts, rowid, content)
                 VALUES('delete', old.rowid, old.content);
                 INSERT INTO agent_memories_fts(rowid, content)
                 VALUES(new.rowid, new.content);
             END;

             CREATE TABLE IF NOT EXISTS agent_roles (
                 id TEXT PRIMARY KEY,
                 scope TEXT NOT NULL,
                 name TEXT NOT NULL COLLATE NOCASE,
                 description TEXT NOT NULL,
                 skill_ids TEXT NOT NULL DEFAULT '[]',
                 mcp_server_ids TEXT NOT NULL DEFAULT '[]',
                 vector BLOB,
                 usage_count INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL,
                 last_used_at INTEGER NOT NULL DEFAULT 0,
                 UNIQUE(scope, name)
             );
             CREATE INDEX IF NOT EXISTS idx_agent_roles_usage
                 ON agent_roles(usage_count DESC, last_used_at DESC, name COLLATE NOCASE);

             CREATE VIRTUAL TABLE IF NOT EXISTS agent_roles_fts USING fts5(
                 name,
                 description,
                 content='agent_roles',
                 content_rowid='rowid'
             );

             CREATE TRIGGER IF NOT EXISTS agent_roles_ai AFTER INSERT ON agent_roles BEGIN
                 INSERT INTO agent_roles_fts(rowid, name, description)
                 VALUES(new.rowid, new.name, new.description);
             END;

             CREATE TRIGGER IF NOT EXISTS agent_roles_ad AFTER DELETE ON agent_roles BEGIN
                 INSERT INTO agent_roles_fts(agent_roles_fts, rowid, name, description)
                 VALUES('delete', old.rowid, old.name, old.description);
             END;

             CREATE TRIGGER IF NOT EXISTS agent_roles_au AFTER UPDATE OF name, description ON agent_roles BEGIN
                 INSERT INTO agent_roles_fts(agent_roles_fts, rowid, name, description)
                 VALUES('delete', old.rowid, old.name, old.description);
                 INSERT INTO agent_roles_fts(rowid, name, description)
                 VALUES(new.rowid, new.name, new.description);
             END;

             -- Conversation metadata (replaces localStorage conversation list)
             CREATE TABLE IF NOT EXISTS conversations (
                 id             TEXT PRIMARY KEY,
                 title          TEXT NOT NULL DEFAULT '',
                 title_source   TEXT NOT NULL DEFAULT 'fallback',
                 workspace      TEXT NOT NULL DEFAULT '',
                 created_at     INTEGER NOT NULL,
                 updated_at     INTEGER NOT NULL,
                 pinned         INTEGER NOT NULL DEFAULT 0,
                 is_last_active INTEGER NOT NULL DEFAULT 0,
                 parent_conv_id TEXT,
                 compacted_from_conv_id TEXT,
                 active_tip_checkpoint_id TEXT,
                 flow_kind TEXT,
                 flow_status TEXT,
                 role_id TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_conversations_workspace_page
                 ON conversations(workspace, pinned DESC, updated_at DESC, id DESC);

             CREATE TABLE IF NOT EXISTS subagent_configs (
                 conv_id TEXT PRIMARY KEY,
                 task_name TEXT,
                 model_binding TEXT,
                 reasoning_effort TEXT
             );

             -- User-visible paths are explicit. Checkpoints are recovery
             -- snapshots and can be created many times while a branch stays
             -- on the same visible message.
             CREATE TABLE IF NOT EXISTS branches (
                 id                        TEXT PRIMARY KEY,
                 conv_id                   TEXT NOT NULL,
                 parent_branch_id          TEXT,
                 forked_from_checkpoint_id TEXT,
                 forked_from_message_id    TEXT,
                 head_checkpoint_id        TEXT,
                 created_at                INTEGER NOT NULL,
                 updated_at                INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_branches_conv ON branches(conv_id, created_at);

             -- Agent State snapshots (LangGraph checkpoint style)
             CREATE TABLE IF NOT EXISTS checkpoints (
                 thread_id            TEXT NOT NULL,
                 checkpoint_id        TEXT PRIMARY KEY,
                 parent_checkpoint_id TEXT,
                 metadata             TEXT NOT NULL,
                 checkpoint           TEXT NOT NULL,
                 created_at           INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_checkpoints_thread
                 ON checkpoints(thread_id, created_at DESC);

             -- Follow-up suggestions are keyed to the stable logical Turn
             -- response ID so branch navigation and restoration can recover
             -- them without WebView-local state.
             CREATE TABLE IF NOT EXISTS follow_up_suggestions (
                 conv_id             TEXT NOT NULL,
                 response_message_id TEXT PRIMARY KEY,
                 suggestions         TEXT NOT NULL,
                 created_at          INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_follow_up_suggestions_conv
                 ON follow_up_suggestions(conv_id);

             CREATE TABLE IF NOT EXISTS new_conversation_suggestions (
                 workspace   TEXT NOT NULL,
                 language    TEXT NOT NULL,
                 suggestions TEXT NOT NULL,
                 updated_at  INTEGER NOT NULL,
                 PRIMARY KEY (workspace, language)
             );

             -- Content-addressed attachment payloads. Checkpoint messages keep
             -- only stable blob references and display metadata.
             CREATE TABLE IF NOT EXISTS attachment_blobs (
                 blob_id     TEXT PRIMARY KEY,
                 mime_type   TEXT NOT NULL,
                 data        BLOB NOT NULL,
                 byte_length INTEGER NOT NULL,
                 created_at  INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS mcp_app_state (
                 state_key       TEXT PRIMARY KEY,
                 conversation_id TEXT,
                 widget_state    TEXT,
                 model_context   TEXT,
                 updated_at      INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_mcp_app_state_conversation
                 ON mcp_app_state(conversation_id, updated_at DESC);

             -- Compaction boundaries are represented by complete tagged System
             -- messages in checkpoint payloads; the old marker table is no
             -- longer needed.
             DROP TABLE IF EXISTS compaction_markers;

             -- Background model work shown in the development inspector.
             CREATE TABLE IF NOT EXISTS task_traces (
                 id            TEXT PRIMARY KEY,
                 conv_id       TEXT,
                 session_id    TEXT,
                 checkpoint_id TEXT,
                 task_kind     TEXT NOT NULL,
                 model         TEXT NOT NULL,
                 system_prompt TEXT NOT NULL,
                 tools         TEXT NOT NULL DEFAULT '[]',
                 prompt        TEXT NOT NULL,
                 completion    TEXT,
                 status        TEXT NOT NULL,
                 error         TEXT,
                 usage         TEXT,
                 created_at    INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_task_traces_created ON task_traces(created_at DESC);
             CREATE INDEX IF NOT EXISTS idx_task_traces_conv ON task_traces(conv_id, created_at DESC);

             -- File change records (for rollback / branch replay)
             CREATE TABLE IF NOT EXISTS file_changes (
                 id            TEXT PRIMARY KEY,
                 conv_id       TEXT NOT NULL,
                 checkpoint_id TEXT NOT NULL,
                 path          TEXT NOT NULL,
                 operation     TEXT NOT NULL,
                 old_patch     TEXT,
                 old_content_z BLOB,
                 new_content_z BLOB,
                 new_hash      TEXT,
                 seq           INTEGER NOT NULL DEFAULT 0,
                 created_at    INTEGER NOT NULL
             );
             ",
        )
        .context("Failed to initialize schema")?;

        let role_columns = table_columns(&transaction, "agent_roles")?;
        if !role_columns.contains("scope") {
            transaction.execute_batch(
                "DROP TRIGGER IF EXISTS agent_roles_ai;
                 DROP TRIGGER IF EXISTS agent_roles_ad;
                 DROP TRIGGER IF EXISTS agent_roles_au;
                 DROP TABLE IF EXISTS agent_roles_fts;
                 ALTER TABLE agent_roles RENAME TO agent_roles_legacy;
                 CREATE TABLE agent_roles (
                     id TEXT PRIMARY KEY,
                     scope TEXT NOT NULL,
                     name TEXT NOT NULL COLLATE NOCASE,
                     description TEXT NOT NULL,
                     vector BLOB,
                     usage_count INTEGER NOT NULL DEFAULT 0,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL,
                     last_used_at INTEGER NOT NULL DEFAULT 0,
                     UNIQUE(scope, name)
                 );
                 INSERT INTO agent_roles
                     (id, scope, name, description, vector, usage_count, created_at, updated_at, last_used_at)
                 SELECT id, 'global', name, description, vector, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles_legacy;
                 DROP TABLE agent_roles_legacy;",
            )
            .context("Failed to migrate delegated role scopes")?;
        }
        transaction.execute_batch(
            "DROP INDEX IF EXISTS idx_agent_roles_usage;
             CREATE INDEX IF NOT EXISTS idx_agent_roles_scope_usage
                 ON agent_roles(scope, usage_count DESC, last_used_at DESC, name COLLATE NOCASE);
             CREATE VIRTUAL TABLE IF NOT EXISTS agent_roles_fts USING fts5(
                 name,
                 description,
                 content='agent_roles',
                 content_rowid='rowid'
             );
             CREATE TRIGGER IF NOT EXISTS agent_roles_ai AFTER INSERT ON agent_roles BEGIN
                 INSERT INTO agent_roles_fts(rowid, name, description)
                 VALUES(new.rowid, new.name, new.description);
             END;
             CREATE TRIGGER IF NOT EXISTS agent_roles_ad AFTER DELETE ON agent_roles BEGIN
                 INSERT INTO agent_roles_fts(agent_roles_fts, rowid, name, description)
                 VALUES('delete', old.rowid, old.name, old.description);
             END;
             CREATE TRIGGER IF NOT EXISTS agent_roles_au AFTER UPDATE OF name, description ON agent_roles BEGIN
                 INSERT INTO agent_roles_fts(agent_roles_fts, rowid, name, description)
                 VALUES('delete', old.rowid, old.name, old.description);
                 INSERT INTO agent_roles_fts(rowid, name, description)
                 VALUES(new.rowid, new.name, new.description);
             END;
             INSERT INTO agent_roles_fts(agent_roles_fts) VALUES('rebuild');",
        )
        .context("Failed to initialize delegated role search")?;

        add_column_if_missing(&transaction, "agent_memories", "source_conv_id", "TEXT")?;
        add_column_if_missing(&transaction, "agent_memories", "source_message_id", "TEXT")?;
        add_column_if_missing(
            &transaction,
            "task_traces",
            "tools",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        add_column_if_missing(&transaction, "task_traces", "session_id", "TEXT")?;
        add_column_if_missing(&transaction, "task_traces", "checkpoint_id", "TEXT")?;
        add_column_if_missing(&transaction, "task_traces", "usage", "TEXT")?;
        add_column_if_missing(
            &transaction,
            "conversations",
            "title_source",
            "TEXT NOT NULL DEFAULT 'fallback'",
        )?;
        add_column_if_missing(&transaction, "conversations", "parent_conv_id", "TEXT")?;
        add_column_if_missing(
            &transaction,
            "conversations",
            "compacted_from_conv_id",
            "TEXT",
        )?;
        add_column_if_missing(
            &transaction,
            "conversations",
            "active_tip_checkpoint_id",
            "TEXT",
        )?;
        let flow_kind_added =
            add_column_if_missing(&transaction, "conversations", "flow_kind", "TEXT")?;
        let flow_status_added =
            add_column_if_missing(&transaction, "conversations", "flow_status", "TEXT")?;
        add_column_if_missing(&transaction, "conversations", "role_id", "TEXT")?;
        add_column_if_missing(
            &transaction,
            "agent_roles",
            "skill_ids",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        add_column_if_missing(
            &transaction,
            "agent_roles",
            "mcp_server_ids",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        if flow_kind_added || flow_status_added {
            let active_checkpoints = {
                let mut stmt = transaction.prepare(
                    "SELECT c.id, cp.checkpoint_id, cp.checkpoint
                     FROM conversations c
                     JOIN checkpoints cp ON cp.checkpoint_id = c.active_tip_checkpoint_id",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for (conv_id, checkpoint_id, checkpoint_json) in active_checkpoints {
                let Ok(checkpoint) =
                    decode_checkpoint(&transaction, &checkpoint_id, &checkpoint_json)
                else {
                    continue;
                };
                let (flow_kind, flow_status) = checkpoint_flow_fields(&checkpoint);
                transaction.execute(
                    "UPDATE conversations
                     SET flow_kind = CASE
                           WHEN ?1 IS NULL AND flow_kind = 'subagent_v2' THEN flow_kind
                           ELSE ?1
                         END,
                         flow_status = CASE
                           WHEN ?2 IS NULL AND flow_kind = 'subagent_v2' THEN flow_status
                           ELSE ?2
                         END
                     WHERE id = ?3",
                    params![flow_kind, flow_status, conv_id],
                )?;
            }
        }
        add_column_if_missing(&transaction, "branches", "forked_from_message_id", "TEXT")?;
        add_column_if_missing(
            &transaction,
            "attachment_blobs",
            "mime_type",
            "TEXT NOT NULL DEFAULT 'application/octet-stream'",
        )?;
        add_column_if_missing(&transaction, "file_changes", "old_patch", "TEXT")?;
        add_column_if_missing(&transaction, "file_changes", "old_content_z", "BLOB")?;
        add_column_if_missing(&transaction, "file_changes", "new_content_z", "BLOB")?;
        add_column_if_missing(&transaction, "file_changes", "new_hash", "TEXT")?;
        add_column_if_missing(
            &transaction,
            "file_changes",
            "seq",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        transaction.execute(
            "CREATE INDEX IF NOT EXISTS idx_task_traces_session_checkpoint ON task_traces(session_id, checkpoint_id, created_at DESC)",
            [],
        )?;
        transaction.execute(
            "CREATE INDEX IF NOT EXISTS idx_file_changes_checkpoint ON file_changes(checkpoint_id, seq)",
            [],
        )?;
        transaction.execute(
            "CREATE INDEX IF NOT EXISTS idx_file_changes_conv ON file_changes(conv_id)",
            [],
        )?;
        migrate_checkpoint_content(&transaction)?;
        migrate_trace_payloads(&transaction)?;
        super::input_queue::create_schema(&transaction)?;
        transaction
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
            .context("Failed to record SQLite schema version")?;
        transaction
            .commit()
            .with_context(|| {
                format!(
                    "Failed to migrate SQLite schema from version {version} to {CURRENT_SCHEMA_VERSION}"
                )
            })?;
        validate_current_schema(&conn)?;
        if version != 0 {
            reclaim_migrated_space(&conn);
        }
        Ok(Self { db_path })
    }
}
