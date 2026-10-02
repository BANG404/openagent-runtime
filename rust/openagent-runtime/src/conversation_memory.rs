use crate::checkpoint::{
    checkpoint_turn_metadata, finalize_cancelled_checkpoint, BranchMeta, ChatTaskUsage,
    CheckpointData, CheckpointMeta, CheckpointMetadataFields, CheckpointPhase, ConvPatch,
    ConversationMeta, FileChange, RenderableCheckpoint, TaskTrace,
};
use anyhow::{bail, Context, Result};
use hnsw_rs::prelude::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMemoryEntry {
    pub id: String,
    pub scope: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_accessed_at: i64,
    pub last_confirmed_at: i64,
    pub status: String,
    pub source_conv_id: Option<String>,
    pub source_message_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRole {
    pub id: String,
    pub scope: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub skill_ids: Vec<String>,
    #[serde(default)]
    pub mcp_server_ids: Vec<String>,
    pub usage_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_used_at: i64,
}

#[derive(Debug, Clone)]
pub struct AgentMemoryImportEntry {
    pub entry: AgentMemoryEntry,
    pub vector: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct AgentMemoryExportEntry {
    pub entry: AgentMemoryEntry,
    pub vector: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub enum AgentMemorySaveOutcome {
    Saved {
        id: String,
    },
    DuplicateExact {
        id: String,
        scope: String,
    },
    MergedSimilar {
        id: String,
        scope: String,
        similarity: f32,
    },
}

#[derive(Clone)]
pub struct ConversationMemory {
    pub db_path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubAgentPersistedConfig {
    pub task_name: Option<String>,
    pub model_binding: Option<String>,
    pub reasoning_effort: Option<String>,
}
const CURRENT_SCHEMA_VERSION: i64 = 10;
const SQLITE_MIGRATION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const SQLITE_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationSchemaCompatibility {
    MissingOrEmpty,
    Current,
    Legacy(i64),
    Future(i64),
    Invalid,
}

fn is_sqlite_lock_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(
                inner.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn configure_sqlite_journal_mode(conn: &Connection) -> Result<()> {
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

fn schema_version(conn: &Connection) -> Result<i64> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .context("Failed to read SQLite schema version")
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("Failed to inspect {table} schema"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .with_context(|| format!("Failed to read {table} schema"))?;
    Ok(columns)
}

fn add_column_if_missing(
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

fn require_columns(conn: &Connection, table: &str, expected: &[&str]) -> Result<()> {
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

fn schema_object_exists(conn: &Connection, object_type: &str, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2
         )",
        params![object_type, name],
        |row| row.get(0),
    )
    .with_context(|| format!("Failed to inspect SQLite {object_type} {name}"))
}

fn require_schema_object(conn: &Connection, object_type: &str, name: &str) -> Result<()> {
    if !schema_object_exists(conn, object_type, name)? {
        bail!("Invalid OpenAgent schema: missing {object_type} {name}");
    }
    Ok(())
}

fn validate_schema(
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

fn validate_current_schema(conn: &Connection) -> Result<()> {
    validate_schema(conn, true, true)?;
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
    Ok(())
}

fn contains_application_tables(conn: &Connection) -> Result<bool> {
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

fn migration_backup_path(db_path: &Path, target_version: i64) -> PathBuf {
    db_path.with_file_name(format!(
        "{}.pre-schema-v{target_version}.bak",
        db_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("messages.db")
    ))
}

fn backup_before_migration(
    conn: &Connection,
    db_path: &Path,
    target_version: i64,
) -> Result<Option<PathBuf>> {
    if !contains_application_tables(conn)? {
        return Ok(None);
    }
    let backup_path = migration_backup_path(db_path, target_version);
    if backup_path.exists() {
        return Ok(Some(backup_path));
    }
    let backup_path_text = backup_path.to_string_lossy().into_owned();
    if let Err(error) = conn.execute("VACUUM main INTO ?1", params![backup_path_text]) {
        if backup_path.exists() {
            return Ok(Some(backup_path));
        }
        return Err(error).with_context(|| {
            format!(
                "Failed to create pre-migration database backup at {}",
                backup_path.display()
            )
        });
    }
    Ok(Some(backup_path))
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationPageCursor {
    pub pinned: bool,
    pub updated_at: i64,
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConversationPage {
    pub items: Vec<ConversationMeta>,
    pub next_cursor: Option<ConversationPageCursor>,
}

fn renderable_checkpoints_from_rows(
    all: Vec<(CheckpointMeta, CheckpointData)>,
    follow_up_suggestions: &HashMap<String, Vec<String>>,
) -> Vec<RenderableCheckpoint> {
    let referenced_parent_ids = all
        .iter()
        .filter_map(|(meta, _)| meta.parent_checkpoint_id.clone())
        .collect::<HashSet<_>>();
    let internal_ids = all
        .iter()
        .filter_map(|(meta, data)| {
            let phase = data.phase;
            (phase == Some(CheckpointPhase::BeforeCompletion)
                || (phase == Some(CheckpointPhase::Interrupted)
                    && referenced_parent_ids.contains(&meta.checkpoint_id)))
            .then(|| meta.checkpoint_id.clone())
        })
        .collect::<HashSet<_>>();
    let parents = all
        .iter()
        .map(|(meta, _)| {
            (
                meta.checkpoint_id.clone(),
                meta.parent_checkpoint_id.clone(),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut out = all
        .into_iter()
        .filter(|(meta, _)| !internal_ids.contains(&meta.checkpoint_id))
        .map(|(meta, data)| {
            let suggestions = serde_json::from_str::<CheckpointMetadataFields>(&meta.metadata)
                .ok()
                .and_then(|metadata| metadata.turn)
                .and_then(|turn| {
                    follow_up_suggestions
                        .get(&turn.response_message_id)
                        .cloned()
                })
                .unwrap_or_default();
            RenderableCheckpoint {
                meta,
                data,
                follow_up_suggestions: suggestions,
            }
        })
        .collect::<Vec<_>>();
    for checkpoint in &mut out {
        // Guard against corrupt internal ancestry. A parent cycle would keep
        // checkpoint projection running forever and surface as a render timeout.
        let mut visited = HashSet::new();
        while checkpoint
            .meta
            .parent_checkpoint_id
            .as_ref()
            .is_some_and(|parent| internal_ids.contains(parent))
        {
            let parent = checkpoint.meta.parent_checkpoint_id.clone().unwrap();
            if !visited.insert(parent.clone()) {
                checkpoint.meta.parent_checkpoint_id = None;
                break;
            }
            checkpoint.meta.parent_checkpoint_id = checkpoint
                .meta
                .parent_checkpoint_id
                .as_ref()
                .and_then(|parent| parents.get(parent))
                .cloned()
                .flatten();
        }
    }
    // Per-completion snapshots are recovery state, not user-facing branch
    // nodes. Collapse their parent links so visible finals keep their existing
    // branch-tree topology.
    out
}

fn checkpoint_rows_for_conversation(
    conn: &Connection,
    conv_id: &str,
) -> Result<Vec<(CheckpointMeta, CheckpointData)>> {
    let mut stmt = conn.prepare(
        "SELECT thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at
         FROM checkpoints WHERE thread_id = ?1
         ORDER BY created_at ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(params![conv_id], |row| {
        let checkpoint_json: String = row.get(4)?;
        let data = serde_json::from_str::<CheckpointData>(&checkpoint_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        Ok((
            CheckpointMeta {
                thread_id: row.get(0)?,
                checkpoint_id: row.get(1)?,
                parent_checkpoint_id: row.get(2)?,
                metadata: row.get(3)?,
                created_at: row.get(5)?,
            },
            data,
        ))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn follow_up_suggestions_for_conversation(
    conn: &Connection,
    conv_id: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT response_message_id, suggestions
         FROM follow_up_suggestions
         WHERE conv_id = ?1",
    )?;
    let rows = stmt.query_map(params![conv_id], |row| {
        let suggestions_json: String = row.get(1)?;
        let suggestions =
            serde_json::from_str::<Vec<String>>(&suggestions_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        Ok((row.get::<_, String>(0)?, suggestions))
    })?;
    rows.collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(Into::into)
}

fn checkpoint_flow_fields(data: &CheckpointData) -> (Option<String>, Option<String>) {
    match data.flow.as_ref() {
        Some(crate::plugin_flow::FlowState::Plugin(plugin)) => {
            // New package projections are opaque. Persist only the identity
            // needed to scope a conversation list entry; status belongs to the
            // package projection and is read by the package-owned UI state.
            (Some(plugin.plugin_id.clone()), None)
        }
        Some(crate::plugin_flow::FlowState::Legacy { kind, state }) => {
            // Old Goal/Graph checkpoints remain readable. Keep their legacy
            // metadata for existing conversation lists without applying that
            // schema to new plugin projections.
            let status = state
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            (Some(format!("legacy:{kind}")), status)
        }
        None => (None, None),
    }
}

pub(crate) fn normalize_agent_memory_content(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

fn dedup_agent_memories(entries: Vec<AgentMemoryEntry>) -> Vec<AgentMemoryEntry> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(entries.len());

    for entry in entries {
        let key = normalize_agent_memory_content(&entry.content);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        deduped.push(entry);
    }

    deduped
}

fn row_to_agent_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentMemoryEntry> {
    Ok(AgentMemoryEntry {
        id: row.get(0)?,
        scope: row.get(1)?,
        content: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        last_accessed_at: row.get(5)?,
        last_confirmed_at: row.get(6)?,
        status: row.get(7)?,
        source_conv_id: row.get(8)?,
        source_message_id: row.get(9)?,
    })
}

fn row_to_agent_role(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRole> {
    let skill_ids = row
        .get::<_, String>(4)
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    let mcp_server_ids = row
        .get::<_, String>(5)
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    Ok(AgentRole {
        id: row.get(0)?,
        scope: row.get(1)?,
        name: row.get(2)?,
        description: row.get(3)?,
        skill_ids,
        mcp_server_ids,
        usage_count: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        last_used_at: row.get(9)?,
    })
}

fn ann_candidates(db_path: &PathBuf, query: &[f32], limit: usize) -> Result<Vec<String>> {
    let conn = Connection::open(db_path)?;
    let mut stmt = conn.prepare(
        "SELECT id, vector FROM agent_memories WHERE vector IS NOT NULL AND status = 'active'",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    let vectors = rows
        .into_iter()
        .filter_map(|(id, blob)| {
            let vector = blob
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect::<Vec<_>>();
            (vector.len() == query.len()).then_some((id, vector))
        })
        .collect::<Vec<_>>();
    let hnsw = Hnsw::<f32, DistCosine>::new(16, vectors.len().max(1), 16, 200, DistCosine {});
    for (position, (_, vector)) in vectors.iter().enumerate() {
        hnsw.insert((vector, position));
    }
    Ok(hnsw
        .search(query, limit, (limit * 3).max(32))
        .into_iter()
        .filter_map(|neighbor| vectors.get(neighbor.d_id).map(|(id, _)| id.clone()))
        .collect())
}

fn role_ann_candidates(db_path: &PathBuf, query: &[f32], limit: usize) -> Result<Vec<String>> {
    let conn = Connection::open(db_path)?;
    let mut stmt = conn.prepare("SELECT id, vector FROM agent_roles WHERE vector IS NOT NULL")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();
    let vectors = rows
        .into_iter()
        .filter_map(|(id, blob)| {
            let vector = blob
                .chunks_exact(4)
                .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                .collect::<Vec<_>>();
            (vector.len() == query.len()).then_some((id, vector))
        })
        .collect::<Vec<_>>();
    if vectors.is_empty() {
        return Ok(Vec::new());
    }
    let hnsw = Hnsw::<f32, DistCosine>::new(16, vectors.len().max(1), 16, 200, DistCosine {});
    for (position, (_, vector)) in vectors.iter().enumerate() {
        hnsw.insert((vector, position));
    }
    Ok(hnsw
        .search(query, limit, (limit * 3).max(32))
        .into_iter()
        .filter_map(|neighbor| vectors.get(neighbor.d_id).map(|(id, _)| id.clone()))
        .collect())
}

async fn fts_candidates(
    db_path: &PathBuf,
    query: &str,
    scopes: &[String],
    limit: usize,
) -> Result<Vec<String>> {
    let db_path = db_path.clone();
    let query = fts_query(query);
    let scopes = scopes.to_vec();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(db_path)?;
        let placeholders = (2..=scopes.len() + 1).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
        let sql = format!("SELECT am.id FROM agent_memories_fts f JOIN agent_memories am ON am.rowid = f.rowid WHERE f.content MATCH ?1 AND am.scope IN ({placeholders}) AND am.status = 'active' ORDER BY bm25(agent_memories_fts) LIMIT ?{}", scopes.len() + 2);
        let mut values: Vec<rusqlite::types::Value> = vec![query.into()];
        values.extend(scopes.into_iter().map(Into::into)); values.push((limit as i64).into());
        let mut stmt = conn.prepare(&sql)?;
        let ids = stmt.query_map(rusqlite::params_from_iter(values), |row| row.get(0))?
            .filter_map(|r| r.ok()).collect();
        Ok::<_, anyhow::Error>(ids)
    }).await?
}

async fn role_fts_candidates(db_path: &PathBuf, query: &str, limit: usize) -> Result<Vec<String>> {
    let db_path = db_path.clone();
    let query = fts_query(query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(db_path)?;
        let mut stmt = conn.prepare(
            "SELECT ar.id
             FROM agent_roles_fts f
             JOIN agent_roles ar ON ar.rowid = f.rowid
             WHERE agent_roles_fts MATCH ?1
             ORDER BY bm25(agent_roles_fts, 4.0, 1.0)
             LIMIT ?2",
        )?;
        let ids = stmt
            .query_map(params![query, limit as i64], |row| row.get(0))?
            .filter_map(|row| row.ok())
            .collect();
        Ok::<_, anyhow::Error>(ids)
    })
    .await?
}

fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .filter_map(|term| {
            let term = term.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
            (!term.is_empty()).then(|| format!("\"{}\"", term.replace('"', "")))
        })
        .collect::<Vec<_>>()
        .join(" OR ")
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
        if (1..=9).contains(&version) {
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
            transaction
                .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
                .context("Failed to record SQLite schema version")?;
            transaction.commit().with_context(|| {
                format!(
                    "Failed to migrate SQLite schema from version {version} to {CURRENT_SCHEMA_VERSION}"
                )
            })?;
            validate_current_schema(&conn)?;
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
                    "SELECT c.id, cp.checkpoint
                     FROM conversations c
                     JOIN checkpoints cp ON cp.checkpoint_id = c.active_tip_checkpoint_id",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for (conv_id, checkpoint_json) in active_checkpoints {
                let Ok(checkpoint) = serde_json::from_str::<CheckpointData>(&checkpoint_json)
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
        Ok(Self { db_path })
    }

    pub fn from_path(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    // ─── Conversation CRUD ─────────────────────────────────────────────────────

    pub async fn get_conversations(
        &self,
        workspace: Option<String>,
    ) -> Result<Vec<ConversationMeta>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let (sql, params_vec): (&str, Vec<String>) = if let Some(ref ws) = workspace {
                (
                    "SELECT c.id, c.title, c.workspace, c.created_at, c.updated_at, c.pinned, c.is_last_active, c.parent_conv_id, c.compacted_from_conv_id, c.flow_kind, c.flow_status, c.role_id
                     FROM conversations c
                     WHERE c.workspace = ?1
                     ORDER BY c.pinned DESC, c.updated_at DESC",
                    vec![ws.clone()],
                )
            } else {
                (
                    "SELECT c.id, c.title, c.workspace, c.created_at, c.updated_at, c.pinned, c.is_last_active, c.parent_conv_id, c.compacted_from_conv_id, c.flow_kind, c.flow_status, c.role_id
                     FROM conversations c
                     ORDER BY c.pinned DESC, c.updated_at DESC",
                    vec![],
                )
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = if params_vec.is_empty() {
                stmt.query_map([], row_to_conv_meta)?
                    .filter_map(|r| r.ok())
                    .collect()
            } else {
                stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), row_to_conv_meta)?
                    .filter_map(|r| r.ok())
                    .collect()
            };
            Ok::<_, anyhow::Error>(rows)
        })
        .await?
    }

    pub async fn get_existing_conversation_workspaces(&self) -> Result<Vec<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT workspace, MAX(updated_at) AS last_updated
                 FROM conversations
                 WHERE workspace <> ''
                 GROUP BY workspace
                 ORDER BY last_updated DESC",
            )?;
            let workspaces = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .filter_map(|row| row.ok())
                .filter(|workspace| std::path::Path::new(workspace).is_dir())
                .collect();
            Ok::<_, anyhow::Error>(workspaces)
        })
        .await?
    }

    pub async fn get_conversation_page(
        &self,
        workspace: Option<String>,
        cursor: Option<ConversationPageCursor>,
        limit: usize,
        search_query: Option<String>,
        filter_by_role: bool,
        role_id: Option<String>,
    ) -> Result<ConversationPage> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let search_query = search_query.filter(|query| !query.trim().is_empty());
            // A delegated role conversation keeps its parent link so the
            // dispatching conversation can still render it as a child. When
            // filtering by a concrete role, include those matching children
            // as standalone entries in that role's conversation list.
            let include_children = i64::from(
                search_query.is_some() || (filter_by_role && role_id.is_some()),
            );
            let cursor_pinned = cursor.as_ref().map(|value| i64::from(value.pinned));
            let cursor_updated_at = cursor.as_ref().map(|value| value.updated_at);
            let cursor_id = cursor.as_ref().map(|value| value.id.as_str());
            let fetch_limit = limit.saturating_add(1) as i64;
            let mut stmt = conn.prepare(
                "SELECT c.id, c.title, c.workspace, c.created_at, c.updated_at, c.pinned, c.is_last_active, c.parent_conv_id, c.compacted_from_conv_id, c.flow_kind, c.flow_status, c.role_id
                 FROM conversations c
                 WHERE (?1 IS NULL OR c.workspace = ?1)
                   AND (?2 IS NULL OR LOWER(c.title) LIKE '%' || LOWER(?2) || '%')
                   AND (
                     ?3 IS NULL
                     OR (c.pinned, c.updated_at, c.id) < (?3, ?4, ?5)
                   )
                   AND (?7 = 1 OR c.parent_conv_id IS NULL)
                   AND (
                     ?8 = 0
                     OR (
                       ?9 IS NULL
                       AND (
                         c.role_id IS NULL
                         OR (
                           c.parent_conv_id IS NOT NULL
                           AND (SELECT parent.role_id FROM conversations parent WHERE parent.id = c.parent_conv_id) IS NULL
                         )
                       )
                     )
                     OR c.role_id = ?9
                     OR (SELECT parent.role_id FROM conversations parent WHERE parent.id = c.parent_conv_id) = ?9
                   )
                 ORDER BY c.pinned DESC, c.updated_at DESC, c.id DESC
                 LIMIT ?6",
            )?;
            let mut items = stmt
                .query_map(
                    params![
                        workspace,
                        search_query,
                        cursor_pinned,
                        cursor_updated_at,
                        cursor_id,
                        fetch_limit,
                        include_children,
                        i64::from(filter_by_role),
                        role_id,
                    ],
                    row_to_conv_meta,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let has_more = items.len() > limit;
            if has_more {
                items.truncate(limit);
            }
            let next_cursor = has_more && !items.is_empty();
            let next_cursor = next_cursor.then(|| {
                let last = items.last().expect("non-empty page");
                ConversationPageCursor {
                    pinned: last.pinned,
                    updated_at: last.updated_at,
                    id: last.id.clone(),
                }
            });
            Ok::<_, anyhow::Error>(ConversationPage { items, next_cursor })
        })
        .await?
    }

    pub async fn get_child_conversations(
        &self,
        parent_conv_id: String,
        workspace: Option<String>,
    ) -> Result<Vec<ConversationMeta>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT c.id, c.title, c.workspace, c.created_at, c.updated_at, c.pinned, c.is_last_active, c.parent_conv_id, c.compacted_from_conv_id, c.flow_kind, c.flow_status, c.role_id
                 FROM conversations c
                 WHERE c.parent_conv_id = ?1
                   AND (?2 IS NULL OR c.workspace = ?2)
                 ORDER BY c.updated_at DESC, c.id DESC",
            )?;
            let items = stmt
                .query_map(params![parent_conv_id, workspace], row_to_conv_meta)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>(items)
        })
        .await?
    }

    pub async fn get_conversation(&self, conv_id: String) -> Result<Option<ConversationMeta>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.query_row(
                "SELECT c.id, c.title, c.workspace, c.created_at, c.updated_at, c.pinned, c.is_last_active, c.parent_conv_id, c.compacted_from_conv_id, c.flow_kind, c.flow_status, c.role_id
                 FROM conversations c
                 WHERE c.id = ?1",
                params![conv_id],
                row_to_conv_meta,
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .await?
    }

    pub async fn create_conversation(&self, meta: ConversationMeta) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT OR IGNORE INTO conversations (id, title, workspace, created_at, updated_at, pinned, parent_conv_id, compacted_from_conv_id, flow_kind, flow_status, role_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    meta.id, meta.title, meta.workspace,
                    meta.created_at, meta.updated_at,
                    meta.pinned as i64,
                    meta.parent_conv_id,
                    meta.compacted_from_conv_id,
                    meta.flow_kind,
                    meta.flow_status,
                    meta.role_id,
                ],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn create_active_conversation(&self, meta: ConversationMeta) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(&db_path)?;
            let transaction = conn.transaction()?;
            transaction.execute(
                "UPDATE conversations SET is_last_active = 0 WHERE workspace = ?1",
                params![meta.workspace],
            )?;
            transaction.execute(
                "INSERT OR IGNORE INTO conversations (id, title, workspace, created_at, updated_at, pinned, is_last_active, parent_conv_id, compacted_from_conv_id, flow_kind, flow_status, role_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, ?11)",
                params![
                    meta.id,
                    meta.title,
                    meta.workspace,
                    meta.created_at,
                    meta.updated_at,
                    meta.pinned as i64,
                    meta.parent_conv_id,
                    meta.compacted_from_conv_id,
                    meta.flow_kind,
                    meta.flow_status,
                    meta.role_id,
                ],
            )?;
            let updated = transaction.execute(
                "UPDATE conversations SET is_last_active = 1 WHERE id = ?1 AND workspace = ?2",
                params![meta.id, meta.workspace],
            )?;
            if updated != 1 {
                anyhow::bail!("failed to activate newly created conversation");
            }
            transaction.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn update_conversation(&self, conv_id: String, patch: ConvPatch) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let now = now_secs();
            let updated_at = patch.updated_at.unwrap_or(now);
            if let Some(ref title) = patch.title {
                // Only the initial frontend fallback may opt out of manual
                // protection. Automatic titles use update_auto_title_if_allowed.
                let title_source = if patch.title_source.as_deref() == Some("fallback") {
                    "fallback"
                } else {
                    "manual"
                };
                if title_source == "fallback" {
                    conn.execute(
                        "UPDATE conversations
                         SET title = ?1, title_source = 'fallback', updated_at = ?2
                         WHERE id = ?3 AND title_source = 'fallback'",
                        params![title, updated_at, conv_id],
                    )?;
                } else {
                    conn.execute(
                        "UPDATE conversations SET title = ?1, title_source = ?2, updated_at = ?3 WHERE id = ?4",
                        params![title, title_source, updated_at, conv_id],
                    )?;
                }
            }
            if let Some(pinned) = patch.pinned {
                conn.execute(
                    "UPDATE conversations SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
                    params![pinned as i64, updated_at, conv_id],
                )?;
            }
            if patch.title.is_none() && patch.pinned.is_none() {
                conn.execute(
                    "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
                    params![updated_at, conv_id],
                )?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn set_conversation_flow_status(
        &self,
        conv_id: String,
        flow_status: Option<String>,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "UPDATE conversations SET flow_status = ?1, updated_at = ?2 WHERE id = ?3",
                params![flow_status, now_secs(), conv_id],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn set_subagent_config(
        &self,
        conv_id: String,
        config: SubAgentPersistedConfig,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO subagent_configs (conv_id, task_name, model_binding, reasoning_effort)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(conv_id) DO UPDATE SET
                   task_name = excluded.task_name,
                   model_binding = excluded.model_binding,
                   reasoning_effort = excluded.reasoning_effort",
                params![
                    conv_id,
                    config.task_name,
                    config.model_binding,
                    config.reasoning_effort
                ],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_subagent_config(
        &self,
        conv_id: String,
    ) -> Result<Option<SubAgentPersistedConfig>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.query_row(
                "SELECT task_name, model_binding, reasoning_effort FROM subagent_configs WHERE conv_id = ?1",
                params![conv_id],
                |row| {
                    Ok(SubAgentPersistedConfig {
                        task_name: row.get(0)?,
                        model_binding: row.get(1)?,
                        reasoning_effort: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .await?
    }

    pub async fn set_conversation_role(
        &self,
        conv_id: String,
        role_id: Option<String>,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "UPDATE conversations SET role_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![role_id, now_secs(), conv_id],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn update_auto_title_if_allowed(
        &self,
        conv_id: String,
        title: String,
        updated_at: i64,
    ) -> Result<bool> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let changed = conn.execute(
                "UPDATE conversations
                 SET title = ?1, title_source = 'auto', updated_at = ?2
                 WHERE id = ?3 AND title_source != 'manual'",
                params![title, updated_at, conv_id],
            )?;
            Ok::<_, anyhow::Error>(changed > 0)
        })
        .await?
    }

    pub async fn delete_conversation(&self, conv_id: String) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(&db_path)?;
            let transaction = conn.transaction()?;
            transaction.execute("DELETE FROM conversations WHERE id = ?1", params![conv_id])?;
            transaction.execute(
                "DELETE FROM checkpoints WHERE thread_id = ?1",
                params![conv_id],
            )?;
            transaction.execute(
                "DELETE FROM file_changes WHERE conv_id = ?1",
                params![conv_id],
            )?;
            transaction.execute(
                "DELETE FROM follow_up_suggestions WHERE conv_id = ?1",
                params![conv_id],
            )?;
            transaction.execute(
                "DELETE FROM subagent_configs WHERE conv_id = ?1",
                params![conv_id],
            )?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn set_active_conversation(
        &self,
        workspace: String,
        conv_id: Option<String>,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "UPDATE conversations SET is_last_active = 0 WHERE workspace = ?1",
                params![workspace],
            )?;
            if let Some(id) = conv_id {
                conn.execute(
                    "UPDATE conversations SET is_last_active = 1 WHERE id = ?1",
                    params![id],
                )?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_active_conv_id(&self, workspace: String) -> Result<Option<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let result = conn.query_row(
                "SELECT id FROM conversations WHERE workspace = ?1 AND is_last_active = 1 LIMIT 1",
                params![workspace],
                |row| row.get::<_, String>(0),
            );
            match result {
                Ok(id) => Ok(Some(id)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(anyhow::anyhow!(e)),
            }
        })
        .await?
    }

    pub async fn set_active_branch_tip(
        &self,
        conv_id: String,
        checkpoint_id: String,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let (thread_id, checkpoint_json) = conn.query_row(
                "SELECT thread_id, checkpoint FROM checkpoints WHERE checkpoint_id = ?1",
                params![checkpoint_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            if thread_id != conv_id {
                bail!("checkpoint does not belong to conversation");
            }
            let checkpoint: CheckpointData = serde_json::from_str(&checkpoint_json)?;
            let (flow_kind, flow_status) = checkpoint_flow_fields(&checkpoint);
            let changed = conn.execute(
                "UPDATE conversations
                 SET active_tip_checkpoint_id = ?1,
                     flow_kind = CASE
                       WHEN ?2 IS NULL AND flow_kind = 'subagent_v2' THEN flow_kind
                       ELSE ?2
                     END,
                     flow_status = CASE
                       WHEN ?3 IS NULL AND flow_kind = 'subagent_v2' THEN flow_status
                       ELSE ?3
                     END
                 WHERE id = ?4",
                params![checkpoint_id, flow_kind, flow_status, conv_id],
            )?;
            if changed != 1 {
                bail!("conversation was not found");
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_active_branch_tip(&self, conv_id: String) -> Result<Option<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.query_row(
                "SELECT active_tip_checkpoint_id FROM conversations WHERE id = ?1",
                params![conv_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(|value| value.flatten())
            .map_err(anyhow::Error::from)
        })
        .await?
    }

    pub async fn create_branch(&self, branch: BranchMeta) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let conversation_exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM conversations WHERE id = ?1",
                    params![branch.conv_id],
                    |row| row.get(0),
                )
                .optional()?;
            if conversation_exists.is_none() {
                bail!("conversation was not found");
            }
            if let Some(parent_branch_id) = branch.parent_branch_id.as_deref() {
                let parent_conv_id: Option<String> = conn
                    .query_row(
                        "SELECT conv_id FROM branches WHERE id = ?1",
                        params![parent_branch_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if parent_conv_id.as_deref() != Some(branch.conv_id.as_str()) {
                    bail!("parent branch does not belong to conversation");
                }
            }
            if let Some(forked_from_checkpoint_id) = branch.forked_from_checkpoint_id.as_deref() {
                let checkpoint_conv_id: Option<String> = conn
                    .query_row(
                        "SELECT thread_id FROM checkpoints WHERE checkpoint_id = ?1",
                        params![forked_from_checkpoint_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if checkpoint_conv_id.as_deref() != Some(branch.conv_id.as_str()) {
                    bail!("fork checkpoint does not belong to conversation");
                }
            }
            conn.execute(
                "INSERT INTO branches (id, conv_id, parent_branch_id, forked_from_checkpoint_id, forked_from_message_id, head_checkpoint_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![branch.id, branch.conv_id, branch.parent_branch_id,
                    branch.forked_from_checkpoint_id, branch.forked_from_message_id,
                    branch.head_checkpoint_id, branch.created_at, branch.updated_at],
            )?;
            Ok::<_, anyhow::Error>(())
        }).await??;
        Ok(())
    }

    pub async fn get_branches(&self, conv_id: String) -> Result<Vec<BranchMeta>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, conv_id, parent_branch_id, forked_from_checkpoint_id, forked_from_message_id, head_checkpoint_id, created_at, updated_at
                 FROM branches WHERE conv_id = ?1 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![conv_id], |row| Ok(BranchMeta {
                id: row.get(0)?, conv_id: row.get(1)?, parent_branch_id: row.get(2)?,
                forked_from_checkpoint_id: row.get(3)?, forked_from_message_id: row.get(4)?, head_checkpoint_id: row.get(5)?,
                created_at: row.get(6)?, updated_at: row.get(7)?,
            }))?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(anyhow::Error::from)
        }).await?
    }

    pub async fn set_branch_head(&self, branch_id: String, checkpoint_id: String) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let changed = conn.execute(
                "UPDATE branches
                 SET head_checkpoint_id = ?1, updated_at = ?2
                 WHERE id = ?3
                   AND EXISTS (
                     SELECT 1 FROM checkpoints c
                     WHERE c.checkpoint_id = ?1
                       AND c.thread_id = branches.conv_id
                   )",
                params![checkpoint_id, now_secs(), branch_id],
            )?;
            if changed != 1 {
                bail!("branch or checkpoint was not found for this conversation");
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_task_traces(&self) -> Result<Vec<TaskTrace>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, conv_id, session_id, checkpoint_id, task_kind, model, system_prompt, tools, prompt, completion, status, error, usage, created_at
                 FROM task_traces ORDER BY created_at DESC",
            )?;
            let traces = stmt
                .query_map([], |row| Ok(TaskTrace {
                    id: row.get(0)?, conv_id: row.get(1)?, session_id: row.get(2)?, checkpoint_id: row.get(3)?, task_kind: row.get(4)?,
                    model: row.get(5)?, system_prompt: row.get(6)?, tools: row.get(7)?, prompt: row.get(8)?,
                    completion: row.get(9)?, status: row.get(10)?, error: row.get(11)?,
                    usage: row.get::<_, Option<String>>(12)?.and_then(|value| serde_json::from_str(&value).ok()),
                    created_at: row.get(13)?,
                }))?
                .filter_map(|row| row.ok())
                .collect();
            Ok::<_, anyhow::Error>(traces)
        }).await?
    }

    pub async fn get_chat_task_usages(&self, conv_id: String) -> Result<Vec<ChatTaskUsage>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT checkpoint_id, usage, created_at
                 FROM task_traces
                 WHERE conv_id = ?1 AND task_kind = 'chat_request' AND usage IS NOT NULL
                 ORDER BY created_at ASC",
            )?;
            let usages = stmt
                .query_map(params![conv_id], |row| {
                    let usage: String = row.get(1)?;
                    let checkpoint_id = row.get(0)?;
                    let created_at = row.get(2)?;
                    Ok(serde_json::from_str(&usage)
                        .ok()
                        .map(|usage| ChatTaskUsage {
                            checkpoint_id,
                            usage,
                            created_at,
                        }))
                })?
                .filter_map(|row| row.ok().flatten())
                .collect();
            Ok::<_, anyhow::Error>(usages)
        })
        .await?
    }

    pub async fn save_task_trace(&self, trace: TaskTrace) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            conn.execute(
                "INSERT INTO task_traces (id, conv_id, session_id, checkpoint_id, task_kind, model, system_prompt, tools, prompt, completion, status, error, usage, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![trace.id, trace.conv_id, trace.session_id, trace.checkpoint_id, trace.task_kind, trace.model, trace.system_prompt,
                    trace.tools, trace.prompt, trace.completion, trace.status, trace.error,
                    trace.usage.and_then(|usage| serde_json::to_string(&usage).ok()), trace.created_at],
            )?;
            Ok::<_, anyhow::Error>(())
        }).await??;
        Ok(())
    }

    pub async fn update_task_trace_result(
        &self,
        id: String,
        completion: Option<String>,
        status: String,
        error: Option<String>,
        usage: Option<crate::checkpoint::TaskTokenUsage>,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let usage = usage.and_then(|value| serde_json::to_string(&value).ok());
            conn.execute(
                "UPDATE task_traces
                 SET completion = ?2, status = ?3, error = ?4, usage = ?5
                 WHERE id = ?1",
                params![id, completion, status, error, usage],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    // ─── Checkpoints ──────────────────────────────────────────────────────────

    pub async fn store_attachment_blob(&self, data: Vec<u8>, mime_type: &str) -> Result<String> {
        use sha2::Digest;

        let blob_id = format!("sha256:{:x}", sha2::Sha256::digest(&data));
        let stored_blob_id = blob_id.clone();
        let mime_type = mime_type.to_string();
        let byte_length = data.len() as i64;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO attachment_blobs
                 (blob_id, mime_type, data, byte_length, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(blob_id) DO NOTHING",
                params![stored_blob_id, mime_type, data, byte_length, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(blob_id)
    }

    pub async fn get_attachment_blob(&self, blob_id: String) -> Result<Option<Vec<u8>>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let data = conn
                .query_row(
                    "SELECT data FROM attachment_blobs WHERE blob_id = ?1",
                    params![blob_id],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?;
            Ok::<_, anyhow::Error>(data)
        })
        .await?
    }

    pub async fn get_attachment_blob_with_mime(
        &self,
        blob_id: String,
    ) -> Result<Option<(Vec<u8>, String)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let data = conn
                .query_row(
                    "SELECT data, mime_type FROM attachment_blobs WHERE blob_id = ?1",
                    params![blob_id],
                    |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            Ok::<_, anyhow::Error>(data)
        })
        .await?
    }

    pub async fn get_mcp_app_widget_state(
        &self,
        state_key: String,
    ) -> Result<Option<serde_json::Value>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let value = conn
                .query_row(
                    "SELECT widget_state FROM mcp_app_state WHERE state_key = ?1",
                    params![state_key],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(|value| serde_json::from_str(&value))
                .transpose()?;
            Ok::<_, anyhow::Error>(value)
        })
        .await?
    }

    pub async fn set_mcp_app_widget_state(
        &self,
        state_key: String,
        conversation_id: Option<String>,
        widget_state: serde_json::Value,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        let widget_state = serde_json::to_string(&widget_state)?;
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            conn.execute(
                "INSERT INTO mcp_app_state
                 (state_key, conversation_id, widget_state, model_context, updated_at)
                 VALUES (?1, ?2, ?3, NULL, ?4)
                 ON CONFLICT(state_key) DO UPDATE SET
                   conversation_id = excluded.conversation_id,
                   widget_state = excluded.widget_state,
                   updated_at = excluded.updated_at",
                params![state_key, conversation_id, widget_state, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn set_mcp_app_model_context(
        &self,
        conversation_id: String,
        model_context: serde_json::Value,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        let model_context = serde_json::to_string(&model_context)?;
        let state_key = format!("model-context:{conversation_id}");
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            conn.execute(
                "INSERT INTO mcp_app_state
                 (state_key, conversation_id, widget_state, model_context, updated_at)
                 VALUES (?1, ?2, NULL, ?3, ?4)
                 ON CONFLICT(state_key) DO UPDATE SET
                   conversation_id = excluded.conversation_id,
                   model_context = excluded.model_context,
                   updated_at = excluded.updated_at",
                params![state_key, conversation_id, model_context, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn take_mcp_app_model_context(
        &self,
        conversation_id: String,
    ) -> Result<Option<serde_json::Value>> {
        let db_path = self.db_path.clone();
        let state_key = format!("model-context:{conversation_id}");
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            let transaction = conn.transaction()?;
            let value = transaction
                .query_row(
                    "SELECT model_context FROM mcp_app_state WHERE state_key = ?1",
                    params![state_key],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(|value| serde_json::from_str(&value))
                .transpose()?;
            transaction.execute(
                "DELETE FROM mcp_app_state WHERE state_key = ?1",
                params![state_key],
            )?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(value)
        })
        .await?
    }

    pub async fn create_checkpoint(
        &self,
        thread_id: String,
        checkpoint_id: String,
        parent_checkpoint_id: Option<String>,
        metadata_json: String,
        data: &CheckpointData,
    ) -> Result<()> {
        let checkpoint_json = serde_json::to_string(data)?;
        let db_path = self.db_path.clone();
        let created_at = now_secs();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    thread_id, checkpoint_id, parent_checkpoint_id,
                    metadata_json, checkpoint_json, created_at,
                ],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_latest_checkpoint(
        &self,
        conv_id: String,
    ) -> Result<Option<(CheckpointMeta, CheckpointData)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let row = conn.query_row(
                "SELECT thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at
                 FROM checkpoints WHERE thread_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![conv_id],
                |row| {
                    Ok((
                        CheckpointMeta {
                            thread_id: row.get(0)?,
                            checkpoint_id: row.get(1)?,
                            parent_checkpoint_id: row.get(2)?,
                            metadata: row.get(3)?,
                            created_at: row.get(5)?,
                        },
                        row.get::<_, String>(4)?,
                    ))
                },
            );
            match row {
                Ok((meta, data_json)) => {
                    let mut data: CheckpointData = serde_json::from_str(&data_json)
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                    hydrate_attachment_blobs(&conn, &mut data)?;
                    Ok(Some((meta, data)))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(anyhow::anyhow!(e)),
            }
        })
        .await?
    }

    /// Return the checkpoint selected for an interrupt resume. A branch id is
    /// authoritative when supplied; otherwise use the conversation's durable
    /// active tip. Creation time must not decide which branch gets approved.
    pub async fn get_interrupt_resume_checkpoint(
        &self,
        conv_id: String,
        branch_id: Option<String>,
    ) -> Result<Option<(CheckpointMeta, CheckpointData)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let row = if let Some(branch_id) = branch_id {
                conn.query_row(
                    "SELECT c.thread_id, c.checkpoint_id, c.parent_checkpoint_id, c.metadata, c.checkpoint, c.created_at
                     FROM branches b
                     JOIN checkpoints c ON c.checkpoint_id = b.head_checkpoint_id
                     WHERE b.id = ?1 AND b.conv_id = ?2",
                    params![branch_id, conv_id],
                    checkpoint_row,
                )
            } else {
                conn.query_row(
                    "SELECT c.thread_id, c.checkpoint_id, c.parent_checkpoint_id, c.metadata, c.checkpoint, c.created_at
                     FROM conversations v
                     JOIN checkpoints c ON c.checkpoint_id = v.active_tip_checkpoint_id
                     WHERE v.id = ?1",
                    params![conv_id],
                    checkpoint_row,
                )
            };
            deserialize_checkpoint_row(&conn, row)
        })
        .await?
    }

    pub async fn get_checkpoint_metas(&self, conv_id: String) -> Result<Vec<CheckpointMeta>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            Ok::<_, anyhow::Error>(
                renderable_checkpoints_from_rows(
                    checkpoint_rows_for_conversation(&conn, &conv_id)?,
                    &HashMap::new(),
                )
                .into_iter()
                .map(|checkpoint| checkpoint.meta)
                .collect(),
            )
        })
        .await?
    }

    /// Load all user-facing checkpoints for a conversation in one SQLite
    /// operation. Checkpoint JSON never contains attachment bytes, so this is
    /// safe to serialize directly for transcript rendering.
    pub async fn get_renderable_checkpoints(
        &self,
        conv_id: String,
    ) -> Result<Vec<RenderableCheckpoint>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let suggestions = follow_up_suggestions_for_conversation(&conn, &conv_id)?;
            Ok::<_, anyhow::Error>(renderable_checkpoints_from_rows(
                checkpoint_rows_for_conversation(&conn, &conv_id)?,
                &suggestions,
            ))
        })
        .await?
    }

    pub async fn save_follow_up_suggestions(
        &self,
        conv_id: String,
        response_message_id: String,
        suggestions: Vec<String>,
    ) -> Result<()> {
        if suggestions.len() != 3 {
            bail!("Follow-up suggestions must contain exactly three items");
        }
        let mut unique = HashSet::new();
        for suggestion in &suggestions {
            if suggestion.is_empty()
                || suggestion.chars().count() > 120
                || suggestion.contains(['\n', '\r'])
                || !unique.insert(suggestion.to_lowercase())
            {
                bail!("Follow-up suggestions contain an invalid item");
            }
        }
        let suggestions_json = serde_json::to_string(&suggestions)?;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let changed = conn.execute(
                "INSERT INTO follow_up_suggestions
                     (conv_id, response_message_id, suggestions, created_at)
                 SELECT ?1, ?2, ?3, ?4
                 WHERE EXISTS (SELECT 1 FROM conversations WHERE id = ?1)
                 ON CONFLICT(response_message_id) DO UPDATE SET
                     conv_id = excluded.conv_id,
                     suggestions = excluded.suggestions,
                     created_at = excluded.created_at",
                params![conv_id, response_message_id, suggestions_json, now_secs()],
            )?;
            if changed == 0 {
                bail!("Conversation no longer exists");
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_new_conversation_suggestions(
        &self,
        workspace: String,
        language: String,
    ) -> Result<Vec<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let suggestions = conn
                .query_row(
                    "SELECT suggestions FROM new_conversation_suggestions
                     WHERE workspace = ?1 AND language = ?2",
                    params![workspace, language],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(|value| serde_json::from_str::<Vec<String>>(&value))
                .transpose()?;
            Ok::<_, anyhow::Error>(suggestions.unwrap_or_default())
        })
        .await?
    }

    pub async fn save_new_conversation_suggestions(
        &self,
        workspace: String,
        language: String,
        suggestions: Vec<String>,
    ) -> Result<()> {
        if suggestions.len() != 3 {
            bail!("New-conversation suggestions must contain exactly three items");
        }
        let mut unique = HashSet::new();
        for suggestion in &suggestions {
            if suggestion.is_empty()
                || suggestion.chars().count() > 120
                || suggestion.contains(['\n', '\r'])
                || !unique.insert(suggestion.to_lowercase())
            {
                bail!("New-conversation suggestions contain an invalid item");
            }
        }
        let suggestions_json = serde_json::to_string(&suggestions)?;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO new_conversation_suggestions
                     (workspace, language, suggestions, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(workspace, language) DO UPDATE SET
                     suggestions = excluded.suggestions,
                     updated_at = excluded.updated_at",
                params![workspace, language, suggestions_json, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    /// Recover every orphaned run owned by the workspace being started.
    /// Workspace ownership is established before this scan, so another process's
    /// active workspace conversations remain outside the recovery boundary.
    pub(crate) async fn recover_orphaned_startup_conversations(
        &self,
        workspace: String,
        active_conversations: &[String],
    ) -> Result<Vec<String>> {
        let db_path = self.db_path.clone();
        let candidates = tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut statement = conn.prepare(
                "SELECT c.id FROM conversations c
                 WHERE c.workspace = ?1
                   AND EXISTS (
                     SELECT 1 FROM checkpoints cp
                     WHERE cp.thread_id = c.id
                       AND (c.active_tip_checkpoint_id IS NULL
                            OR cp.parent_checkpoint_id = c.active_tip_checkpoint_id)
                   )
                 ORDER BY c.created_at ASC, c.id ASC",
            )?;
            let rows = statement
                .query_map(params![workspace], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok::<_, anyhow::Error>(rows)
        })
        .await??;
        let mut recovered = Vec::new();
        for conv_id in candidates {
            // A repeated bootstrap can run while this Runtime still owns an
            // active chat task. Its durable tail looks orphaned, but recovering
            // it here would create a sibling cancellation checkpoint while the
            // live task continues writing from the same parent.
            if active_conversations.iter().any(|active| active == &conv_id) {
                continue;
            }
            if self
                .recover_orphaned_startup_conversation(conv_id.clone())
                .await?
                .is_some()
            {
                recovered.push(conv_id);
            }
        }
        Ok(recovered)
    }

    /// The transaction follows only the selected branch head into one linear
    /// `before_completion` tail. This covers both a first run and a later turn
    /// without guessing between branch lineages or rewriting a completed turn.
    async fn recover_orphaned_startup_conversation(
        &self,
        conv_id: String,
    ) -> Result<Option<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(&db_path)?;
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let active_tip = transaction
                .query_row(
                    "SELECT active_tip_checkpoint_id FROM conversations WHERE id = ?1",
                    params![conv_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            let branches = {
                let mut statement = transaction.prepare(
                    "SELECT id, head_checkpoint_id FROM branches WHERE conv_id = ?1 ORDER BY created_at ASC",
                )?;
                let rows = statement
                    .query_map(params![conv_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let matching_branches = branches
                .iter()
                .filter(|(_, head)| head.as_ref() == active_tip.as_ref())
                .collect::<Vec<_>>();
            if matching_branches.len() != 1 {
                return Ok(None);
            }
            if active_tip.is_none() && branches.len() != 1 {
                return Ok(None);
            }
            let selected_branch_id = matching_branches[0].0.clone();

            let checkpoints = checkpoint_rows_for_conversation(&transaction, &conv_id)?;
            if checkpoints.is_empty() {
                return Ok(None);
            }
            let (latest_meta, mut terminal_data) = checkpoints
                .last()
                .cloned()
                .expect("a non-empty checkpoint list");
            if terminal_data.phase != Some(CheckpointPhase::BeforeCompletion) {
                return Ok(None);
            }
            let checkpoints_by_id = checkpoints
                .iter()
                .map(|(meta, data)| (meta.checkpoint_id.as_str(), (meta, data)))
                .collect::<HashMap<_, _>>();
            let mut cursor = &latest_meta;
            loop {
                let Some(parent_id) = cursor.parent_checkpoint_id.as_deref() else {
                    if active_tip.is_some() {
                        return Ok(None);
                    }
                    break;
                };
                if active_tip.as_deref() == Some(parent_id) {
                    break;
                }
                let Some((parent_meta, parent_data)) = checkpoints_by_id.get(parent_id) else {
                    return Ok(None);
                };
                if parent_data.phase != Some(CheckpointPhase::BeforeCompletion) {
                    return Ok(None);
                }
                cursor = parent_meta;
            }
            if active_tip.is_none()
                && !renderable_checkpoints_from_rows(checkpoints.clone(), &HashMap::new()).is_empty()
            {
                return Ok(None);
            }

            let completed_at = now_secs().saturating_mul(1000);
            finalize_cancelled_checkpoint(&mut terminal_data, completed_at);
            let mut metadata =
                serde_json::from_str::<CheckpointMetadataFields>(&latest_meta.metadata)?;
            let response_message_id = metadata
                .turn
                .as_ref()
                .map(|turn| turn.response_message_id.clone());
            metadata.turn = checkpoint_turn_metadata(
                &terminal_data.messages,
                response_message_id.as_deref(),
                CheckpointPhase::FinalCancelled,
                completed_at,
            );
            let terminal_checkpoint_id = uuid::Uuid::new_v4().to_string();
            transaction.execute(
                "INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    conv_id,
                    terminal_checkpoint_id,
                    latest_meta.checkpoint_id,
                    serde_json::to_string(&metadata)?,
                    serde_json::to_string(&terminal_data)?,
                    now_secs(),
                ],
            )?;
            let branch_updated = transaction.execute(
                "UPDATE branches SET head_checkpoint_id = ?1, updated_at = ?2
                 WHERE id = ?3 AND head_checkpoint_id IS ?4",
                params![terminal_checkpoint_id, now_secs(), selected_branch_id, active_tip],
            )?;
            let (flow_kind, flow_status) = checkpoint_flow_fields(&terminal_data);
            let conversation_updated = transaction.execute(
                "UPDATE conversations
                 SET active_tip_checkpoint_id = ?1, flow_kind = ?2, flow_status = ?3
                 WHERE id = ?4 AND active_tip_checkpoint_id IS ?5",
                params![
                    terminal_checkpoint_id,
                    flow_kind,
                    flow_status,
                    conv_id,
                    active_tip,
                ],
            )?;
            if branch_updated != 1 || conversation_updated != 1 {
                bail!("orphaned startup conversation changed during recovery");
            }
            transaction.commit()?;
            Ok(Some(terminal_checkpoint_id))
        })
        .await?
    }

    pub async fn get_checkpoint(
        &self,
        checkpoint_id: String,
    ) -> Result<Option<(CheckpointMeta, CheckpointData)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let row = conn.query_row(
                "SELECT thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at
                 FROM checkpoints WHERE checkpoint_id = ?1",
                params![checkpoint_id],
                |row| {
                    Ok((
                        CheckpointMeta {
                            thread_id: row.get(0)?,
                            checkpoint_id: row.get(1)?,
                            parent_checkpoint_id: row.get(2)?,
                            metadata: row.get(3)?,
                            created_at: row.get(5)?,
                        },
                        row.get::<_, String>(4)?,
                    ))
                },
            );
            match row {
                Ok((meta, data_json)) => {
                    let mut data: CheckpointData = serde_json::from_str(&data_json)
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                    hydrate_attachment_blobs(&conn, &mut data)?;
                    Ok(Some((meta, data)))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(anyhow::anyhow!(e)),
            }
        })
        .await?
    }

    pub async fn update_checkpoint_data(
        &self,
        checkpoint_id: String,
        data: &CheckpointData,
    ) -> Result<bool> {
        let checkpoint_json = serde_json::to_string(data)?;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let changed = conn.execute(
                "UPDATE checkpoints SET checkpoint = ?2 WHERE checkpoint_id = ?1",
                params![checkpoint_id, checkpoint_json],
            )?;
            Ok::<_, anyhow::Error>(changed > 0)
        })
        .await?
    }

    // ─── File changes ──────────────────────────────────────────────────────────

    pub async fn insert_file_change(&self, change: FileChange) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO file_changes
                 (id, conv_id, checkpoint_id, path, operation, old_patch, old_content_z, new_content_z, new_hash, seq, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    change.id, change.conv_id, change.checkpoint_id,
                    change.path, change.operation,
                    change.old_patch, change.old_content_z, change.new_content_z, change.new_hash,
                    change.seq, change.created_at,
                ],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_file_changes(&self, conv_id: String) -> Result<Vec<FileChange>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, conv_id, checkpoint_id, path, operation, old_patch, old_content_z, new_content_z, new_hash, seq, created_at
                 FROM file_changes WHERE conv_id = ?1
                 ORDER BY created_at ASC, seq ASC",
            )?;
            let rows = stmt
                .query_map(params![conv_id], row_to_file_change)?
                .filter_map(|r| r.ok())
                .collect();
            Ok::<_, anyhow::Error>(rows)
        })
        .await?
    }

    // ─── Agent memories ────────────────────────────────────────────────────────

    pub async fn get_agent_memories(
        &self,
        scope: &str,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentMemoryEntry>> {
        let db_path = self.db_path.clone();
        let scope = scope.to_string();
        let all_scopes = scope.trim().is_empty();
        let query = query
            .filter(|q| !q.trim().is_empty())
            .map(|q| q.to_string());

        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;

            if let Some(ref q) = query {
                let sql = if all_scopes {
                    "SELECT am.id, am.scope, am.content, am.created_at, am.updated_at, am.source_conv_id, am.source_message_id
                     FROM agent_memories am
                     WHERE am.rowid IN (
                         SELECT rowid FROM agent_memories_fts WHERE agent_memories_fts MATCH ?1
                     )
                     ORDER BY am.created_at DESC
                     LIMIT ?2"
                } else {
                    "SELECT am.id, am.scope, am.content, am.created_at, am.updated_at, am.source_conv_id, am.source_message_id
                     FROM agent_memories am
                     WHERE am.rowid IN (
                         SELECT rowid FROM agent_memories_fts WHERE agent_memories_fts MATCH ?1
                     )
                     AND am.scope = ?2
                     ORDER BY am.created_at DESC
                     LIMIT ?3"
                };
                let mut stmt = conn.prepare(sql)?;
                let entries: Vec<AgentMemoryEntry> = if all_scopes {
                    stmt.query_map(params![q, limit as i64], |row| {
                        Ok(AgentMemoryEntry {
                            id: row.get(0)?,
                            scope: row.get(1)?,
                            content: row.get(2)?,
                            created_at: row.get(3)?,
                            updated_at: row.get(4)?,
                            last_accessed_at: row.get(4)?,
                            last_confirmed_at: row.get(4)?,
                            status: "active".into(),
                            source_conv_id: row.get(5)?,
                            source_message_id: row.get(6)?,
                        })
                    })?
                    .filter_map(|r| r.ok())
                    .collect()
                } else {
                    stmt.query_map(params![q, scope, limit as i64], |row| {
                        Ok(AgentMemoryEntry {
                            id: row.get(0)?,
                            scope: row.get(1)?,
                            content: row.get(2)?,
                            created_at: row.get(3)?,
                            updated_at: row.get(4)?,
                            last_accessed_at: row.get(4)?,
                            last_confirmed_at: row.get(4)?,
                            status: "active".into(),
                            source_conv_id: row.get(5)?,
                            source_message_id: row.get(6)?,
                        })
                    })?
                    .filter_map(|r| r.ok())
                    .collect()
                };
                return Ok(dedup_agent_memories(entries));
            }

            if all_scopes {
                let mut stmt = conn.prepare(
                    "SELECT id, scope, content, created_at, updated_at, source_conv_id, source_message_id
                     FROM agent_memories
                     ORDER BY created_at DESC
                     LIMIT ?1",
                )?;
                let entries = stmt
                    .query_map(params![limit as i64], |row| {
                        Ok(AgentMemoryEntry {
                            id: row.get(0)?,
                            scope: row.get(1)?,
                            content: row.get(2)?,
                            created_at: row.get(3)?,
                            updated_at: row.get(4)?,
                            last_accessed_at: row.get(4)?,
                            last_confirmed_at: row.get(4)?,
                            status: "active".into(),
                            source_conv_id: row.get(5)?,
                            source_message_id: row.get(6)?,
                        })
                    })?
                    .filter_map(|r| r.ok())
                    .collect();
                return Ok(dedup_agent_memories(entries));
            }

            let mut stmt = conn.prepare(
                "SELECT id, scope, content, created_at, updated_at, source_conv_id, source_message_id
                 FROM agent_memories
                 WHERE scope = ?1
                 ORDER BY created_at DESC
                 LIMIT ?2",
            )?;
            let entries = stmt
                .query_map(params![scope, limit as i64], |row| {
                    Ok(AgentMemoryEntry {
                        id: row.get(0)?,
                        scope: row.get(1)?,
                        content: row.get(2)?,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                        last_accessed_at: row.get(4)?,
                        last_confirmed_at: row.get(4)?,
                        status: "active".into(),
                        source_conv_id: row.get(5)?,
                        source_message_id: row.get(6)?,
                    })
                })?
                .filter_map(|r| r.ok())
                .collect();
            Ok(dedup_agent_memories(entries))
        })
        .await?
    }

    pub async fn get_agent_memories_with_vectors(
        &self,
        scope: &str,
        limit: usize,
    ) -> Result<Vec<AgentMemoryExportEntry>> {
        let db_path = self.db_path.clone();
        let scope = scope.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, scope, content, vector, created_at, updated_at, source_conv_id, source_message_id
                 FROM agent_memories
                 WHERE scope = ?1
                 ORDER BY created_at DESC
                 LIMIT ?2",
            )?;
            let entries = stmt
                .query_map(params![scope, limit as i64], |row| {
                    Ok(AgentMemoryExportEntry {
                        entry: AgentMemoryEntry {
                            id: row.get(0)?,
                            scope: row.get(1)?,
                            content: row.get(2)?,
                            created_at: row.get(4)?,
                            updated_at: row.get(5)?,
                            last_accessed_at: row.get(5)?,
                            last_confirmed_at: row.get(5)?,
                            status: "active".into(),
                            source_conv_id: row.get(6)?,
                            source_message_id: row.get(7)?,
                        },
                        vector: row.get(3)?,
                    })
                })?
                .filter_map(|r| r.ok())
                .collect();
            Ok(entries)
        })
        .await?
    }

    /// Return every scope that currently has searchable memories.  Callers use
    /// this to run the same hybrid retrieval path for an all-scope query.
    pub async fn active_agent_memory_scopes(&self) -> Result<Vec<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT DISTINCT scope FROM agent_memories WHERE status = 'active' ORDER BY scope",
            )?;
            let scopes = stmt
                .query_map([], |row| row.get(0))?
                .filter_map(|row| row.ok())
                .collect();
            Ok::<_, anyhow::Error>(scopes)
        })
        .await?
    }

    pub async fn hybrid_search_agent_memories(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        scopes: Vec<String>,
        limit: usize,
    ) -> Result<Vec<AgentMemoryEntry>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }

        let db_path = self.db_path.clone();
        let query = query.to_string();
        let scopes_for_sql = scopes.clone();
        let ann_ids = query_embedding
            .as_deref()
            .map(|embedding| ann_candidates(&db_path, embedding, 40))
            .transpose()?
            .unwrap_or_default();

        let entries = tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let placeholders = (1..=scopes_for_sql.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
            let sql = format!(
                "SELECT id, scope, content, created_at, updated_at, last_accessed_at, last_confirmed_at, status, source_conv_id, source_message_id
                 FROM agent_memories WHERE scope IN ({placeholders}) AND status = 'active'"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(scopes_for_sql.iter()), row_to_agent_memory)?
                .filter_map(|r| r.ok()).collect::<Vec<_>>();
            Ok::<_, anyhow::Error>(rows)
        }).await??;

        // Reciprocal-rank fusion keeps lexical exact matches and ANN semantic matches useful
        // without requiring comparable score scales.
        let mut ranks: HashMap<String, f64> = HashMap::new();
        for (rank, id) in ann_ids.iter().enumerate() {
            *ranks.entry(id.clone()).or_default() += 1.0 / (60.0 + rank as f64 + 1.0);
        }
        let fts_ids = fts_candidates(&self.db_path, &query, &scopes, 40)
            .await
            .unwrap_or_default();
        for (rank, id) in fts_ids.iter().enumerate() {
            *ranks.entry(id.clone()).or_default() += 1.0 / (60.0 + rank as f64 + 1.0);
        }
        let now = now_secs();
        let mut scored: Vec<_> = entries
            .into_iter()
            .map(|entry| {
                let recency_days =
                    (now - entry.last_confirmed_at.max(entry.updated_at)).max(0) as f64 / 86_400.0;
                let freshness = (-0.01_f64 * recency_days).exp() * 0.002;
                let score = ranks.get(&entry.id).copied().unwrap_or_default() + freshness;
                (entry, score)
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let results = dedup_agent_memories(
            scored
                .into_iter()
                .map(|(entry, _)| entry)
                .take(limit)
                .collect(),
        );
        self.touch_agent_memories(results.iter().map(|entry| entry.id.clone()).collect())
            .await?;
        Ok(results)
    }

    pub async fn save_agent_memory_with_similarity_filter(
        &self,
        scope: String,
        content: String,
        vector_blob: Option<Vec<u8>>,
        similarity_threshold: f32,
        source: Option<(String, String)>,
    ) -> Result<AgentMemorySaveOutcome> {
        let normalized_content = normalize_agent_memory_content(&content);
        if normalized_content.is_empty() {
            anyhow::bail!("Memory content is empty");
        }

        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;

            let mut stmt = conn.prepare(
                "SELECT id, scope, content, vector FROM agent_memories WHERE scope = ?1 AND status = 'active' ORDER BY updated_at DESC",
            )?;
            let existing = stmt.query_map([&scope], |row| {
                let blob: Option<Vec<u8>> = row.get(3)?;
                let vector = blob.map(|b| {
                    b.chunks_exact(4)
                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect::<Vec<f32>>()
                });
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    vector,
                ))
            })?;

            let candidate_vector = vector_blob.as_ref().map(|blob| {
                blob.chunks_exact(4)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect::<Vec<f32>>()
            });
            let mut best_similar: Option<(String, String, f32)> = None;

            for row in existing {
                let (existing_id, existing_scope, existing_content, existing_vector) = row?;
                if normalize_agent_memory_content(&existing_content) == normalized_content {
                    let ts = now_secs();
                    conn.execute("UPDATE agent_memories SET last_confirmed_at = ?1, updated_at = ?1 WHERE id = ?2", params![ts, existing_id])?;
                    return Ok(AgentMemorySaveOutcome::DuplicateExact {
                        id: existing_id,
                        scope: existing_scope,
                    });
                }

                let Some(candidate_vector) = candidate_vector.as_ref() else {
                    continue;
                };
                let Some(existing_vector) = existing_vector.as_ref() else {
                    continue;
                };
                let similarity = cosine_similarity(candidate_vector, existing_vector);
                if similarity >= similarity_threshold
                    && best_similar
                        .as_ref()
                        .map(|(_, _, best)| similarity > *best)
                        .unwrap_or(true)
                {
                    best_similar = Some((existing_id, existing_scope, similarity));
                }
            }

            if let Some((id, scope, similarity)) = best_similar {
                let ts = now_secs();
                conn.execute("UPDATE agent_memories SET last_confirmed_at = ?1, updated_at = ?1 WHERE id = ?2", params![ts, id])?;
                return Ok(AgentMemorySaveOutcome::MergedSimilar {
                    id,
                    scope,
                    similarity,
                });
            }

            let id = uuid::Uuid::new_v4().to_string();
            let ts = now_secs();
            let (source_conv_id, source_message_id) = source
                .map(|(conv_id, message_id)| (Some(conv_id), Some(message_id)))
                .unwrap_or((None, None));
            conn.execute(
                "INSERT INTO agent_memories (id, scope, content, vector, created_at, updated_at, last_accessed_at, last_confirmed_at, status, source_conv_id, source_message_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?5, ?5, 'active', ?6, ?7)",
                params![id, scope, content, vector_blob, ts, source_conv_id, source_message_id],
            )?;
            Ok(AgentMemorySaveOutcome::Saved { id })
        })
        .await?
    }

    async fn touch_agent_memories(&self, ids: Vec<String>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let now = now_secs();
            for id in ids {
                conn.execute(
                    "UPDATE agent_memories SET last_accessed_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn delete_agent_memory(&self, id: &str) -> Result<()> {
        let db_path = self.db_path.clone();
        let id = id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute("DELETE FROM agent_memories WHERE id = ?1", params![id])?;
            Ok::<(), anyhow::Error>(())
        })
        .await??;

        Ok(())
    }

    pub async fn delete_agent_memories_by_scope(&self, scope: &str) -> Result<usize> {
        let db_path = self.db_path.clone();
        let scope = scope.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let affected = conn.execute(
                "DELETE FROM agent_memories WHERE scope = ?1",
                params![scope],
            )?;
            Ok::<usize, anyhow::Error>(affected)
        })
        .await?
    }

    pub async fn insert_agent_memories(
        &self,
        entries: Vec<AgentMemoryImportEntry>,
    ) -> Result<usize> {
        let db_path = self.db_path.clone();

        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(&db_path)?;
            let tx = conn.transaction()?;
            let mut inserted = 0usize;
            for item in entries {
                let entry = item.entry;
                let content = normalize_agent_memory_content(&entry.content);
                if content.is_empty() {
                    continue;
                }
                let id = if entry.id.trim().is_empty() {
                    uuid::Uuid::new_v4().to_string()
                } else {
                    entry.id
                };
                let now = now_secs();
                let created_at = if entry.created_at > 0 { entry.created_at } else { now };
                let updated_at = if entry.updated_at > 0 { entry.updated_at } else { created_at };
                tx.execute(
                    "INSERT OR REPLACE INTO agent_memories (id, scope, content, vector, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![id, entry.scope, content, item.vector, created_at, updated_at],
                )?;
                inserted += 1;
            }
            tx.commit()?;
            Ok::<usize, anyhow::Error>(inserted)
        })
        .await?
    }

    pub async fn use_agent_role(
        &self,
        name: String,
        description: Option<String>,
        create_scope: Option<String>,
        visible_scopes: Vec<String>,
        vector: Option<Vec<u8>>,
    ) -> Result<AgentRole> {
        let name = name.trim().to_string();
        if name.is_empty() {
            anyhow::bail!("Role name is empty");
        }
        if name.chars().count() > 120 || name.contains('\r') || name.contains('\n') {
            anyhow::bail!("Role name must be a single line of at most 120 characters");
        }
        let description = description
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let create_scope = create_scope
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let db_path = self.db_path.clone();

        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let now = now_secs();
            if let Some(description) = description {
                let scope = create_scope
                    .ok_or_else(|| anyhow::anyhow!("Role scope is required when creating a role"))?;
                let id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO agent_roles
                         (id, scope, name, description, vector, usage_count, created_at, updated_at, last_used_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6, ?6)
                     ON CONFLICT(scope, name) DO UPDATE SET
                         description = excluded.description,
                         vector = excluded.vector,
                         usage_count = agent_roles.usage_count + 1,
                         updated_at = excluded.updated_at,
                         last_used_at = excluded.last_used_at",
                    params![id, scope, name, description, vector, now],
                )?;
                return conn
                    .query_row(
                        "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                         FROM agent_roles
                         WHERE scope = ?1 AND name = ?2 COLLATE NOCASE",
                        params![scope, name],
                        row_to_agent_role,
                    )
                    .map_err(Into::into);
            } else {
                for scope in visible_scopes {
                    let role_id = conn
                        .query_row(
                            "SELECT id FROM agent_roles
                             WHERE scope = ?1 AND name = ?2 COLLATE NOCASE",
                            params![scope, name],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?;
                    if let Some(role_id) = role_id {
                        conn.execute(
                            "UPDATE agent_roles
                             SET usage_count = usage_count + 1, last_used_at = ?1
                             WHERE id = ?2",
                            params![now, role_id],
                        )?;
                        return conn
                            .query_row(
                                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                                 FROM agent_roles WHERE id = ?1",
                                params![role_id],
                                row_to_agent_role,
                            )
                            .map_err(Into::into);
                    }
                }
                anyhow::bail!(
                    "Unknown role '{name}'. Search roles first or provide role_description and scope to create it."
                );
            }
        })
        .await?
    }

    pub async fn list_agent_roles(&self, scopes: &[String]) -> Result<Vec<AgentRole>> {
        let db_path = self.db_path.clone();
        let scopes = scopes.to_vec();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            if scopes.is_empty() {
                return Ok(Vec::new());
            }
            let placeholders = (1..=scopes.len())
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE scope IN ({placeholders})
                 ORDER BY usage_count DESC, last_used_at DESC, name COLLATE NOCASE"
            );
            let mut stmt = conn.prepare(&sql)?;
            let roles = stmt
                .query_map(rusqlite::params_from_iter(scopes.iter()), row_to_agent_role)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>(roles)
        })
        .await?
    }

    pub async fn get_agent_role(&self, id: &str) -> Result<Option<AgentRole>> {
        let db_path = self.db_path.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.query_row(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE id = ?1",
                params![id],
                row_to_agent_role,
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn update_agent_role_resources(
        &self,
        id: &str,
        skill_ids: Vec<String>,
        mcp_server_ids: Vec<String>,
    ) -> Result<AgentRole> {
        let db_path = self.db_path.clone();
        let id = id.to_string();
        let skill_ids = serde_json::to_string(&skill_ids)?;
        let mcp_server_ids = serde_json::to_string(&mcp_server_ids)?;
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "UPDATE agent_roles SET skill_ids = ?1, mcp_server_ids = ?2 WHERE id = ?3",
                params![skill_ids, mcp_server_ids, id],
            )?;
            conn.query_row(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE id = ?1",
                params![id],
                row_to_agent_role,
            )
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn hybrid_search_agent_roles(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
        scopes: &[String],
    ) -> Result<Vec<AgentRole>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let candidate_limit = limit.max(1).saturating_mul(8).max(40);
        let ann_ids = query_embedding
            .as_deref()
            .map(|embedding| role_ann_candidates(&self.db_path, embedding, candidate_limit))
            .transpose()?
            .unwrap_or_default();
        let fts_ids = role_fts_candidates(&self.db_path, query, candidate_limit)
            .await
            .unwrap_or_default();

        let mut ranks: HashMap<String, f64> = HashMap::new();
        for (rank, id) in ann_ids.iter().enumerate() {
            *ranks.entry(id.clone()).or_default() += 1.0 / (60.0 + rank as f64 + 1.0);
        }
        for (rank, id) in fts_ids.iter().enumerate() {
            *ranks.entry(id.clone()).or_default() += 1.0 / (60.0 + rank as f64 + 1.0);
        }
        if ranks.is_empty() {
            return Ok(Vec::new());
        }

        let roles = self.list_agent_roles(scopes).await?;
        let mut scored = roles
            .into_iter()
            .filter_map(|role| {
                let relevance = ranks.get(&role.id).copied()?;
                let popularity = (role.usage_count.max(0) as f64 + 1.0).ln() * 0.0001;
                Some((role, relevance + popularity))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(scored
            .into_iter()
            .map(|(role, _)| role)
            .take(limit.max(1))
            .collect())
    }

    pub async fn delete_agent_role(&self, id: &str) -> Result<()> {
        let db_path = self.db_path.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(&db_path)?;
            let transaction = conn.transaction()?;
            transaction.execute(
                "UPDATE conversations SET role_id = NULL WHERE role_id = ?1",
                params![id],
            )?;
            transaction.execute("DELETE FROM agent_roles WHERE id = ?1", params![id])?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn save_agent_role(
        &self,
        id: Option<String>,
        scope: String,
        name: String,
        description: String,
        skill_ids: Vec<String>,
        mcp_server_ids: Vec<String>,
        vector: Option<Vec<u8>>,
    ) -> Result<AgentRole> {
        let scope = scope.trim().to_string();
        let name = name.trim().to_string();
        let description = description.trim().to_string();
        let skill_ids = serde_json::to_string(&skill_ids)?;
        let mcp_server_ids = serde_json::to_string(&mcp_server_ids)?;
        if scope.is_empty() {
            anyhow::bail!("Role scope is empty");
        }
        if name.is_empty() {
            anyhow::bail!("Role name is empty");
        }
        if name.chars().count() > 120 || name.contains('\r') || name.contains('\n') {
            anyhow::bail!("Role name must be a single line of at most 120 characters");
        }
        if description.is_empty() {
            anyhow::bail!("Role description is empty");
        }
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let now = now_secs();
            let role_id = if let Some(role_id) = id {
                let updated = conn.execute(
                    "UPDATE agent_roles
                     SET name = ?1, description = ?2, skill_ids = ?3, mcp_server_ids = ?4,
                         vector = ?5, updated_at = ?6
                     WHERE id = ?7 AND scope = ?8",
                    params![name, description, skill_ids, mcp_server_ids, vector, now, role_id, scope],
                )?;
                if updated == 0 {
                    anyhow::bail!("Role does not exist in the selected scope");
                }
                role_id
            } else {
                let role_id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO agent_roles
                         (id, scope, name, description, skill_ids, mcp_server_ids, vector, usage_count, created_at, updated_at, last_used_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?8, 0)",
                    params![role_id, scope, name, description, skill_ids, mcp_server_ids, vector, now],
                )?;
                role_id
            };
            conn.query_row(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE id = ?1",
                params![role_id],
                row_to_agent_role,
            )
            .map_err(Into::into)
        })
        .await?
    }
}

// ─── Row helpers ──────────────────────────────────────────────────────────────

fn row_to_conv_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationMeta> {
    let parent_conv_id = row.get::<_, Option<String>>(7).unwrap_or(None);
    Ok(ConversationMeta {
        id: row.get(0)?,
        title: row.get(1)?,
        workspace: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        pinned: row.get::<_, i64>(5)? != 0,
        is_last_active: row.get::<_, i64>(6).unwrap_or(0) != 0,
        parent_conv_id: parent_conv_id.clone(),
        compacted_from_conv_id: row.get(8).unwrap_or(None),
        flow_kind: row.get(9).unwrap_or(None),
        flow_status: row.get(10).unwrap_or(None),
        role_id: row.get(11).unwrap_or(None),
    })
}

fn checkpoint_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(CheckpointMeta, String)> {
    Ok((
        CheckpointMeta {
            thread_id: row.get(0)?,
            checkpoint_id: row.get(1)?,
            parent_checkpoint_id: row.get(2)?,
            metadata: row.get(3)?,
            created_at: row.get(5)?,
        },
        row.get(4)?,
    ))
}

fn deserialize_checkpoint_row(
    conn: &Connection,
    row: rusqlite::Result<(CheckpointMeta, String)>,
) -> Result<Option<(CheckpointMeta, CheckpointData)>> {
    match row {
        Ok((meta, data_json)) => {
            let mut data = serde_json::from_str(&data_json)?;
            hydrate_attachment_blobs(conn, &mut data)?;
            Ok(Some((meta, data)))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(anyhow::Error::from(error)),
    }
}

fn hydrate_attachment_blobs(conn: &Connection, data: &mut CheckpointData) -> Result<()> {
    for content in data
        .messages
        .iter_mut()
        .flat_map(|message| message.content.iter_mut())
    {
        let crate::checkpoint::SerializableContent::Attachment { blob_id, data, .. } = content
        else {
            continue;
        };
        let bytes = conn.query_row(
            "SELECT data FROM attachment_blobs WHERE blob_id = ?1",
            params![blob_id.as_str()],
            |row| row.get::<_, Vec<u8>>(0),
        )?;
        *data = bytes;
    }
    Ok(())
}

fn row_to_file_change(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileChange> {
    Ok(FileChange {
        id: row.get(0)?,
        conv_id: row.get(1)?,
        checkpoint_id: row.get(2)?,
        path: row.get(3)?,
        operation: row.get(4)?,
        old_patch: row.get(5)?,
        old_content_z: row.get(6)?,
        new_content_z: row.get(7)?,
        new_hash: row.get(8)?,
        seq: row.get(9)?,
        created_at: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::{
        checkpoint_agent_messages, CheckpointMessage, CheckpointMessageStatus,
        CheckpointTurnMetadata, CheckpointTurnStatus, SerializableContent,
    };

    fn test_conversation(id: &str, title: &str, updated_at: i64, pinned: bool) -> ConversationMeta {
        ConversationMeta {
            id: id.into(),
            title: title.into(),
            workspace: "workspace".into(),
            created_at: updated_at,
            updated_at,
            pinned,
            is_last_active: false,
            parent_conv_id: None,
            compacted_from_conv_id: None,
            flow_kind: None,
            flow_status: None,
            role_id: None,
        }
    }

    fn test_task_trace(
        id: &str,
        conv_id: &str,
        task_kind: &str,
        usage: Option<crate::checkpoint::TaskTokenUsage>,
        created_at: i64,
    ) -> TaskTrace {
        TaskTrace {
            id: id.into(),
            conv_id: Some(conv_id.into()),
            session_id: Some("session".into()),
            checkpoint_id: Some(format!("checkpoint-{id}")),
            task_kind: task_kind.into(),
            model: "model".into(),
            system_prompt: "sensitive system prompt".into(),
            tools: "sensitive tools".into(),
            prompt: "sensitive prompt".into(),
            completion: Some("sensitive completion".into()),
            status: "completed".into(),
            error: None,
            usage,
            created_at,
        }
    }

    #[tokio::test]
    async fn branch_mutations_reject_checkpoints_from_another_conversation() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-branch-isolation-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        for conv_id in ["conversation-a", "conversation-b"] {
            memory
                .create_conversation(test_conversation(conv_id, conv_id, 1, false))
                .await
                .unwrap();
        }
        memory
            .create_branch(BranchMeta {
                id: "branch-b".into(),
                conv_id: "conversation-b".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .unwrap();
        memory
            .create_checkpoint(
                "conversation-a".into(),
                "checkpoint-a".into(),
                None,
                "{}".into(),
                &CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
                    flow: None,
                },
            )
            .await
            .unwrap();

        assert!(memory
            .create_branch(BranchMeta {
                id: "cross-parent".into(),
                conv_id: "conversation-a".into(),
                parent_branch_id: Some("branch-b".into()),
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .is_err());
        assert!(memory
            .create_branch(BranchMeta {
                id: "cross-fork".into(),
                conv_id: "conversation-b".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: Some("checkpoint-a".into()),
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .is_err());

        assert!(memory
            .set_branch_head("branch-b".into(), "checkpoint-a".into())
            .await
            .is_err());
        assert!(memory
            .set_active_branch_tip("conversation-b".into(), "checkpoint-a".into())
            .await
            .is_err());

        drop(memory);
        let _ = std::fs::remove_dir_all(dir);
    }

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
    async fn subagent_flow_identity_survives_plain_checkpoint_selection_and_restart() {
        let dir =
            std::env::temp_dir().join(format!("openagent-subagent-flow-{}", uuid::Uuid::new_v4()));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_conversation(ConversationMeta {
                id: "parent".into(),
                title: "Parent".into(),
                workspace: "workspace".into(),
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
            .create_conversation(ConversationMeta {
                id: "child".into(),
                title: "worker".into(),
                workspace: "workspace".into(),
                created_at: 1,
                updated_at: 1,
                pinned: false,
                is_last_active: false,
                parent_conv_id: Some("parent".into()),
                compacted_from_conv_id: None,
                flow_kind: Some("subagent_v2".into()),
                flow_status: Some("completed".into()),
                role_id: None,
            })
            .await
            .unwrap();
        memory
            .set_subagent_config(
                "child".into(),
                SubAgentPersistedConfig {
                    task_name: Some("worker".into()),
                    model_binding: None,
                    reasoning_effort: None,
                },
            )
            .await
            .unwrap();
        memory
            .create_branch(BranchMeta {
                id: "child-branch".into(),
                conv_id: "child".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: Some("child-checkpoint".into()),
                created_at: 1,
                updated_at: 1,
            })
            .await
            .unwrap();
        memory
            .create_checkpoint(
                "child".into(),
                "child-checkpoint".into(),
                None,
                "{}".into(),
                &CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
                    flow: None,
                },
            )
            .await
            .unwrap();
        memory
            .set_active_branch_tip("child".into(), "child-checkpoint".into())
            .await
            .unwrap();

        let selected = memory
            .get_conversation("child".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.flow_kind.as_deref(), Some("subagent_v2"));
        assert_eq!(selected.flow_status.as_deref(), Some("completed"));

        drop(memory);
        let reopened = ConversationMemory::try_new(dir.clone()).unwrap();
        let restored = reopened
            .get_child_conversations("parent".into(), Some("workspace".into()))
            .await
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].flow_kind.as_deref(), Some("subagent_v2"));
        assert_eq!(
            reopened.get_subagent_config("child".into()).await.unwrap(),
            Some(SubAgentPersistedConfig {
                task_name: Some("worker".into()),
                model_binding: None,
                reasoning_effort: None,
            })
        );

        drop(reopened);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn chat_task_usages_are_bounded_and_scoped_to_one_conversation() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-chat-task-usages-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        let usage = crate::checkpoint::TaskTokenUsage {
            input_tokens: 100,
            output_tokens: 10,
            total_tokens: 110,
            cached_input_tokens: 80,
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
                usage,
                created_at: 2,
            }]
        );

        drop(memory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_recovery_terminalizes_an_orphaned_first_run_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-orphaned-startup-conversation-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_active_conversation(test_conversation("conv", "Orphaned", 1, false))
            .await
            .unwrap();
        memory
            .create_branch(BranchMeta {
                id: "branch".into(),
                conv_id: "conv".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .unwrap();
        let recovery = CheckpointData {
            messages: vec![
                CheckpointMessage {
                    id: "user".into(),
                    role: "user".into(),
                    content: vec![SerializableContent::Text {
                        text: "unfinished request".into(),
                    }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: 10,
                    first_token_at: None,
                    completed_at: None,
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
                CheckpointMessage {
                    id: "assistant".into(),
                    role: "assistant".into(),
                    content: vec![SerializableContent::Text {
                        text: "partial response".into(),
                    }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: 11,
                    first_token_at: Some(12),
                    completed_at: None,
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
            ],
            file_change_ids: vec!["change".into()],
            phase: Some(CheckpointPhase::BeforeCompletion),
            flow: None,
        };
        let metadata = CheckpointMetadataFields {
            step: 1,
            tools_used: vec!["tool".into()],
            turn: Some(CheckpointTurnMetadata {
                id: "assistant".into(),
                input_message_id: "user".into(),
                response_message_id: "assistant".into(),
                status: CheckpointTurnStatus::Running,
                started_at: 10,
                first_token_at: Some(12),
                completed_at: None,
                duration_ms: None,
            }),
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "recovery".into(),
                None,
                serde_json::to_string(&metadata).unwrap(),
                &recovery,
            )
            .await
            .unwrap();

        assert_eq!(
            memory
                .recover_orphaned_startup_conversations("workspace".into(), &["conv".into()])
                .await
                .unwrap(),
            Vec::<String>::new(),
            "an active Runtime conversation must not be recovered"
        );
        assert_eq!(
            memory
                .get_latest_checkpoint("conv".into())
                .await
                .unwrap()
                .unwrap()
                .1
                .phase,
            Some(CheckpointPhase::BeforeCompletion)
        );

        let recovered = memory
            .recover_orphaned_startup_conversations("workspace".into(), &[])
            .await
            .unwrap();
        assert_eq!(recovered, vec!["conv"]);
        let terminal_id = memory
            .get_active_branch_tip("conv".into())
            .await
            .unwrap()
            .expect("orphaned run should be recovered");
        assert_eq!(
            memory.get_active_branch_tip("conv".into()).await.unwrap(),
            Some(terminal_id.clone())
        );
        assert_eq!(
            memory.get_branches("conv".into()).await.unwrap()[0].head_checkpoint_id,
            Some(terminal_id.clone())
        );
        let (terminal_meta, terminal) = memory
            .get_checkpoint(terminal_id.clone())
            .await
            .unwrap()
            .expect("terminal checkpoint");
        assert_eq!(
            terminal_meta.parent_checkpoint_id.as_deref(),
            Some("recovery")
        );
        assert_eq!(terminal.phase, Some(CheckpointPhase::FinalCancelled));
        assert_eq!(terminal.file_change_ids, vec!["change"]);
        assert_eq!(
            terminal.messages[1].status,
            CheckpointMessageStatus::Aborted
        );
        assert!(matches!(
            terminal.messages.last().unwrap().content.as_slice(),
            [SerializableContent::RuntimeInterrupted { .. }]
        ));
        assert_eq!(checkpoint_agent_messages(&terminal.messages).len(), 2);
        let terminal_metadata: CheckpointMetadataFields =
            serde_json::from_str(&terminal_meta.metadata).unwrap();
        assert_eq!(terminal_metadata.tools_used, vec!["tool"]);
        assert_eq!(
            terminal_metadata.turn.unwrap().status,
            CheckpointTurnStatus::Cancelled
        );
        let renderable = memory
            .get_renderable_checkpoints("conv".into())
            .await
            .unwrap();
        assert_eq!(renderable.len(), 1);
        assert_eq!(renderable[0].meta.checkpoint_id, terminal_id);
        assert_eq!(renderable[0].meta.parent_checkpoint_id, None);
        assert_eq!(
            memory
                .recover_orphaned_startup_conversations("workspace".into(), &[])
                .await
                .unwrap(),
            Vec::<String>::new(),
            "startup recovery must be idempotent"
        );

        drop(memory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_recovery_terminalizes_a_later_orphaned_turn() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-orphaned-later-turn-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_active_conversation(test_conversation("conv", "Orphaned later turn", 1, false))
            .await
            .unwrap();
        memory
            .create_branch(BranchMeta {
                id: "branch".into(),
                conv_id: "conv".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .unwrap();
        let completed = CheckpointData {
            messages: vec![CheckpointMessage {
                id: "previous-user".into(),
                role: "user".into(),
                content: vec![SerializableContent::Text {
                    text: "previous request".into(),
                }],
                items: None,
                status: CheckpointMessageStatus::Completed,
                timestamp: 1,
                first_token_at: None,
                completed_at: Some(2),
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
                "conv".into(),
                "completed".into(),
                None,
                "{\"step\":1,\"tools_used\":[]}".into(),
                &completed,
            )
            .await
            .unwrap();
        memory
            .set_branch_head("branch".into(), "completed".into())
            .await
            .unwrap();
        memory
            .set_active_branch_tip("conv".into(), "completed".into())
            .await
            .unwrap();

        let pending = CheckpointData {
            messages: vec![
                completed.messages[0].clone(),
                CheckpointMessage {
                    id: "later-user".into(),
                    role: "user".into(),
                    content: vec![SerializableContent::Text {
                        text: "later request".into(),
                    }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: 10,
                    first_token_at: None,
                    completed_at: None,
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
                CheckpointMessage {
                    id: "later-assistant".into(),
                    role: "assistant".into(),
                    content: vec![SerializableContent::Text {
                        text: "partial later response".into(),
                    }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: 11,
                    first_token_at: Some(12),
                    completed_at: None,
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
            ],
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::BeforeCompletion),
            flow: None,
        };
        let metadata = CheckpointMetadataFields {
            step: 2,
            tools_used: Vec::new(),
            turn: Some(CheckpointTurnMetadata {
                id: "later-assistant".into(),
                input_message_id: "later-user".into(),
                response_message_id: "later-assistant".into(),
                status: CheckpointTurnStatus::Running,
                started_at: 10,
                first_token_at: Some(12),
                completed_at: None,
                duration_ms: None,
            }),
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "pending".into(),
                Some("completed".into()),
                serde_json::to_string(&metadata).unwrap(),
                &pending,
            )
            .await
            .unwrap();

        assert_eq!(
            memory
                .recover_orphaned_startup_conversations("workspace".into(), &[])
                .await
                .unwrap(),
            vec!["conv"]
        );
        let terminal_id = memory
            .get_active_branch_tip("conv".into())
            .await
            .unwrap()
            .expect("later orphaned turn should be recovered");
        assert_ne!(terminal_id, "completed");
        assert_eq!(
            memory.get_branches("conv".into()).await.unwrap()[0].head_checkpoint_id,
            Some(terminal_id.clone())
        );
        let renderable = memory
            .get_renderable_checkpoints("conv".into())
            .await
            .unwrap();
        assert_eq!(renderable.len(), 2);
        assert_eq!(renderable[0].meta.checkpoint_id, "completed");
        assert_eq!(renderable[1].meta.checkpoint_id, terminal_id);
        assert_eq!(
            renderable[1].meta.parent_checkpoint_id.as_deref(),
            Some("completed")
        );
        assert_eq!(
            renderable[1].data.phase,
            Some(CheckpointPhase::FinalCancelled)
        );

        drop(memory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_recovery_does_not_guess_between_unheaded_branches() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-ambiguous-startup-conversation-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_active_conversation(test_conversation("conv", "Ambiguous", 1, false))
            .await
            .unwrap();
        for branch_id in ["branch-a", "branch-b"] {
            memory
                .create_branch(BranchMeta {
                    id: branch_id.into(),
                    conv_id: "conv".into(),
                    parent_branch_id: None,
                    forked_from_checkpoint_id: None,
                    forked_from_message_id: None,
                    head_checkpoint_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .await
                .unwrap();
        }
        memory
            .create_checkpoint(
                "conv".into(),
                "recovery".into(),
                None,
                "{\"step\":1,\"tools_used\":[]}".into(),
                &CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: Some(CheckpointPhase::BeforeCompletion),
                    flow: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(
            memory
                .recover_orphaned_startup_conversations("workspace".into(), &[])
                .await
                .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            memory
                .get_latest_checkpoint("conv".into())
                .await
                .unwrap()
                .unwrap()
                .1
                .phase,
            Some(CheckpointPhase::BeforeCompletion)
        );
        assert!(memory
            .get_renderable_checkpoints("conv".into())
            .await
            .unwrap()
            .is_empty());

        drop(memory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn roles_are_created_reused_ranked_and_hybrid_searched() {
        let dir =
            std::env::temp_dir().join(format!("openagent-agent-roles-{}", uuid::Uuid::new_v4()));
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

    #[test]
    fn fresh_database_is_created_at_current_schema_without_backup() {
        let dir =
            std::env::temp_dir().join(format!("openagent-fresh-schema-{}", uuid::Uuid::new_v4()));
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

    #[tokio::test]
    async fn follow_up_suggestions_are_restored_with_their_logical_turn() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-follow-up-suggestions-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_conversation(test_conversation("conv", "Suggestions", 1, false))
            .await
            .unwrap();
        let data = CheckpointData {
            messages: vec![
                CheckpointMessage {
                    id: "user".into(),
                    role: "user".into(),
                    content: vec![SerializableContent::Text {
                        text: "Help me continue".into(),
                    }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: 1,
                    first_token_at: None,
                    completed_at: Some(1),
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
                CheckpointMessage {
                    id: "assistant-record".into(),
                    role: "assistant".into(),
                    content: vec![SerializableContent::Text {
                        text: "Here is a response".into(),
                    }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: 2,
                    first_token_at: Some(2),
                    completed_at: Some(3),
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                },
            ],
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::FinalCompleted),
            flow: None,
        };
        let metadata = CheckpointMetadataFields {
            step: 1,
            tools_used: Vec::new(),
            turn: Some(CheckpointTurnMetadata {
                id: "logical-response".into(),
                input_message_id: "user".into(),
                response_message_id: "logical-response".into(),
                status: CheckpointTurnStatus::Completed,
                started_at: 1,
                first_token_at: Some(2),
                completed_at: Some(3),
                duration_ms: Some(2),
            }),
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "checkpoint".into(),
                None,
                serde_json::to_string(&metadata).unwrap(),
                &data,
            )
            .await
            .unwrap();
        let suggestions = vec![
            "Continue with tests".to_string(),
            "Review the design".to_string(),
            "Summarize the result".to_string(),
        ];
        memory
            .save_follow_up_suggestions(
                "conv".into(),
                "logical-response".into(),
                suggestions.clone(),
            )
            .await
            .unwrap();

        let renderable = memory
            .get_renderable_checkpoints("conv".into())
            .await
            .unwrap();
        assert_eq!(renderable.len(), 1);
        assert_eq!(renderable[0].follow_up_suggestions, suggestions);

        memory.delete_conversation("conv".into()).await.unwrap();
        let conn = Connection::open(&memory.db_path).unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM follow_up_suggestions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);
        drop(conn);
        drop(memory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn new_conversation_suggestions_are_scoped_by_workspace_and_language() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-new-conversation-suggestions-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        let suggestions = vec![
            "Continue with tests".to_string(),
            "Review the design".to_string(),
            "Summarize the result".to_string(),
        ];
        memory
            .save_new_conversation_suggestions(
                "/workspace-a".into(),
                "en".into(),
                suggestions.clone(),
            )
            .await
            .unwrap();

        assert_eq!(
            memory
                .get_new_conversation_suggestions("/workspace-a".into(), "en".into())
                .await
                .unwrap(),
            suggestions
        );
        assert!(memory
            .get_new_conversation_suggestions("/workspace-a".into(), "zh".into())
            .await
            .unwrap()
            .is_empty());
        assert!(memory
            .get_new_conversation_suggestions("/workspace-b".into(), "en".into())
            .await
            .unwrap()
            .is_empty());

        drop(memory);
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
        let dir =
            std::env::temp_dir().join(format!("openagent-compaction-{}", uuid::Uuid::new_v4()));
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

    #[tokio::test]
    async fn interrupt_resume_uses_selected_branch_head_instead_of_newest_checkpoint() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-interrupt-branch-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_conversation(ConversationMeta {
                id: "conv".into(),
                title: "branches".into(),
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
        let selected = CheckpointData {
            messages: Vec::new(),
            file_change_ids: Vec::new(),
            phase: Some(crate::checkpoint::CheckpointPhase::Interrupted),
            flow: None,
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "selected".into(),
                None,
                "{}".into(),
                &selected,
            )
            .await
            .unwrap();
        memory
            .create_checkpoint(
                "conv".into(),
                "newer-other-branch".into(),
                None,
                "{}".into(),
                &CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
                    flow: None,
                },
            )
            .await
            .unwrap();
        memory
            .create_branch(BranchMeta {
                id: "selected-branch".into(),
                conv_id: "conv".into(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: Some("selected".into()),
                created_at: 1,
                updated_at: 1,
            })
            .await
            .unwrap();
        memory
            .set_active_branch_tip("conv".into(), "selected".into())
            .await
            .unwrap();

        let newest = memory
            .get_latest_checkpoint("conv".into())
            .await
            .unwrap()
            .unwrap();

        let by_branch = memory
            .get_interrupt_resume_checkpoint("conv".into(), Some("selected-branch".into()))
            .await
            .unwrap()
            .unwrap();
        let by_active_tip = memory
            .get_interrupt_resume_checkpoint("conv".into(), None)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(newest.0.checkpoint_id, "newer-other-branch");
        assert_eq!(by_branch.0.checkpoint_id, "selected");
        assert_eq!(by_active_tip.0.checkpoint_id, "selected");
        assert_eq!(
            by_branch.1.phase,
            Some(crate::checkpoint::CheckpointPhase::Interrupted)
        );

        drop(memory);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn conversation_flow_metadata_projects_from_the_selected_checkpoint() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-checkpoint-flow-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .create_conversation(ConversationMeta {
                id: "plugin-conv".into(),
                title: "checkpoint plugin".into(),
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
        let checkpoint = CheckpointData {
            messages: Vec::new(),
            file_change_ids: Vec::new(),
            phase: Some(crate::checkpoint::CheckpointPhase::FinalCompleted),
            flow: Some(
                crate::plugin_flow::plugin_projection(
                    "demo-workflow",
                    serde_json::json!({
                        "plugin_id": "demo-workflow",
                        "flow_id": "plugin:demo-workflow:run",
                        "title": "project me",
                        "package_status": "running",
                    }),
                )
                .unwrap(),
            ),
        };
        memory
            .create_checkpoint(
                "plugin-conv".into(),
                "plugin-tip".into(),
                None,
                "{}".into(),
                &checkpoint,
            )
            .await
            .unwrap();
        memory
            .set_active_branch_tip("plugin-conv".into(), "plugin-tip".into())
            .await
            .unwrap();

        let conversation = memory
            .get_conversation("plugin-conv".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conversation.flow_kind.as_deref(), Some("demo-workflow"));
        assert_eq!(
            conversation.flow_status, None,
            "new plugin projection state stays opaque to conversation metadata"
        );

        let conn = Connection::open(&memory.db_path).unwrap();
        let legacy_domain_table_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'goal_runs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_domain_table_count, 0);

        drop(conn);
        drop(memory);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn checkpoint_payload_updates_without_replacing_the_chain() {
        let dir = std::env::temp_dir().join(format!(
            "openagent-checkpoint-update-{}",
            uuid::Uuid::new_v4()
        ));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        let metadata = r#"{"step":1,"tools_used":[],"token_count":null}"#.to_string();
        let first = CheckpointData {
            messages: Vec::new(),
            file_change_ids: vec!["first-change".into()],
            phase: None,
            flow: None,
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "first".into(),
                None,
                metadata.clone(),
                &first,
            )
            .await
            .unwrap();
        let latest = CheckpointData {
            messages: Vec::new(),
            file_change_ids: vec!["latest-change".into()],
            phase: None,
            flow: None,
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "latest".into(),
                Some("first".into()),
                metadata,
                &latest,
            )
            .await
            .unwrap();

        let compacted = CheckpointData {
            messages: Vec::new(),
            file_change_ids: latest.file_change_ids.clone(),
            phase: latest.phase,
            flow: latest.flow.clone(),
        };
        assert!(memory
            .update_checkpoint_data("latest".into(), &compacted)
            .await
            .unwrap());

        let (active_meta, active_data) = memory
            .get_latest_checkpoint("conv".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(active_meta.checkpoint_id, "latest");
        assert_eq!(active_data.file_change_ids, vec!["latest-change"]);
        let (_, first_data) = memory
            .get_checkpoint("first".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_data.file_change_ids, vec!["first-change"]);
        assert_eq!(
            memory
                .get_checkpoint_metas("conv".into())
                .await
                .unwrap()
                .len(),
            2
        );

        drop(memory);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn save_agent_memory_filters_exact_duplicates() {
        let dir =
            std::env::temp_dir().join(format!("openagent-memory-save-{}", uuid::Uuid::new_v4()));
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

    #[tokio::test]
    async fn mcp_app_state_and_model_context_survive_reload() {
        let dir =
            std::env::temp_dir().join(format!("openagent-mcp-app-state-{}", uuid::Uuid::new_v4()));
        let memory = ConversationMemory::try_new(dir.clone()).unwrap();
        memory
            .set_mcp_app_widget_state(
                "conv\u{1f}server\u{1f}ui://widget/app".into(),
                Some("conv".into()),
                serde_json::json!({"selected": 2}),
            )
            .await
            .unwrap();
        memory
            .set_mcp_app_model_context(
                "conv".into(),
                serde_json::json!({"structuredContent": {"ready": true}}),
            )
            .await
            .unwrap();
        drop(memory);

        let reloaded = ConversationMemory::try_new(dir.clone()).unwrap();
        assert_eq!(
            reloaded
                .get_mcp_app_widget_state("conv\u{1f}server\u{1f}ui://widget/app".into())
                .await
                .unwrap(),
            Some(serde_json::json!({"selected": 2}))
        );
        assert_eq!(
            reloaded
                .take_mcp_app_model_context("conv".into())
                .await
                .unwrap(),
            Some(serde_json::json!({"structuredContent": {"ready": true}}))
        );
        assert_eq!(
            reloaded
                .take_mcp_app_model_context("conv".into())
                .await
                .unwrap(),
            None
        );
        drop(reloaded);
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ─── Cosine similarity ────────────────────────────────────────────────────────

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a < f32::EPSILON || norm_b < f32::EPSILON {
        return 0.0;
    }
    (dot / (norm_a * norm_b)).clamp(-1.0, 1.0)
}
