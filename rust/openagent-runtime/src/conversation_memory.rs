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
const CURRENT_SCHEMA_VERSION: i64 = 13;
const SQLITE_MIGRATION_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const SQLITE_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// Shared startup/migration support window; hosts must not duplicate its range.
pub fn supports_conversation_schema_upgrade(version: i64) -> bool {
    (1..CURRENT_SCHEMA_VERSION).contains(&version)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationSchemaCompatibility {
    MissingOrEmpty,
    Current,
    Legacy(i64),
    Future(i64),
    Invalid,
}

impl ConversationSchemaCompatibility {
    /// Metadata for product policy. This does not grant migration capability.
    pub fn version(self) -> Option<i64> {
        match self {
            Self::MissingOrEmpty => Some(0),
            Self::Current => Some(CURRENT_SCHEMA_VERSION),
            Self::Legacy(version) | Self::Future(version) => Some(version),
            Self::Invalid => None,
        }
    }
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

mod attachments;
mod branches;
mod checkpoints;
mod content_store;
mod conversations;
mod file_changes;
mod mcp_apps;
mod memories;
mod recovery;
mod roles;
mod schema;
mod search;
mod suggestions;
mod trace_export;
pub(crate) use trace_export::ReportTraceTooLarge;
mod input_queue;
mod trace_storage;
mod usage;

use attachments::*;
use checkpoints::*;
use content_store::*;
#[cfg(test)]
use schema::*;
use search::*;
use suggestions::*;
use trace_storage::*;

pub(crate) use memories::normalize_agent_memory_content;
pub use schema::{
    backup_conversation_database, inspect_conversation_schema, reset_conversation_database,
};

impl ConversationMemory {
    pub fn from_path(db_path: PathBuf) -> Self {
        Self { db_path }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests;
