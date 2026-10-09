//! Conversation-scoped, read-only SQLite cuts and isolated fixture restoration.
use super::{contract::admit_json, ReplayError};
use crate::{
    checkpoint::{
        BranchMeta, CheckpointData, CheckpointMeta, CheckpointPhase, SerializableContent,
    },
    conversation_memory::ConversationMemory,
};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorCheckpoint {
    pub meta: CheckpointMeta,
    pub data: CheckpointData,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAnchor {
    pub version: u32,
    pub active_tip: String,
    pub checkpoints: Vec<AnchorCheckpoint>,
    pub branches: Vec<BranchMeta>,
}
fn error(code: &'static str) -> ReplayError {
    ReplayError::new("capture_incomplete", code)
}

impl RuntimeAnchor {
    pub(super) fn validate(&self, conversation: &str) -> Result<(), ReplayError> {
        if self.version != 1
            || self.checkpoints.is_empty()
            || self.checkpoints.len() > 512
            || self.branches.len() > 128
        {
            return Err(ReplayError::new("unsupported", "anchor-profile"));
        }
        let value = serde_json::to_value(self).map_err(|_| error("anchor-serialization"))?;
        if serde_json::to_vec(&value)
            .map_err(|_| error("anchor-serialization"))?
            .len()
            > 16 * 1024 * 1024
        {
            return Err(error("anchor-budget"));
        }
        admit_json(&value, 0)?;
        let mut ids = HashSet::new();
        for checkpoint in &self.checkpoints {
            if checkpoint.meta.thread_id != conversation
                || checkpoint.meta.checkpoint_id.is_empty()
                || !ids.insert(checkpoint.meta.checkpoint_id.as_str())
            {
                return Err(error("anchor-checkpoint-ownership"));
            }
            let metadata: serde_json::Value = serde_json::from_str(&checkpoint.meta.metadata)
                .map_err(|_| error("anchor-metadata"))?;
            admit_json(&metadata, 0)?;
            let data = &checkpoint.data;
            if data.flow.is_some() || !data.file_change_ids.is_empty() {
                return Err(ReplayError::new("unsupported", "anchor-effects"));
            }
            let mut messages = HashSet::new();
            for message in &data.messages {
                if let Some(items) = &message.items {
                    let items: serde_json::Value =
                        serde_json::from_str(items).map_err(|_| error("anchor-message-items"))?;
                    admit_json(&items, 0)?;
                }
                if message.id.is_empty()
                    || !messages.insert(&message.id)
                    || !message.plugin_tags.is_empty()
                    || !["user", "assistant", "system", "ui"].contains(&message.role.as_str())
                {
                    return Err(ReplayError::new("unsupported", "anchor-message"));
                }
                if message.content.iter().any(|content| {
                    !matches!(
                        content,
                        SerializableContent::Text { .. }
                            | SerializableContent::Reasoning { .. }
                            | SerializableContent::Ui { .. }
                    )
                }) {
                    return Err(ReplayError::new("unsupported", "anchor-content"));
                }
            }
        }
        let tip = self
            .checkpoints
            .iter()
            .find(|checkpoint| checkpoint.meta.checkpoint_id == self.active_tip)
            .ok_or_else(|| error("anchor-tip-missing"))?;
        if tip.data.messages.is_empty()
            || !matches!(
                tip.data.phase,
                Some(
                    CheckpointPhase::FinalCompleted
                        | CheckpointPhase::FinalCancelled
                        | CheckpointPhase::FinalFailed
                )
            )
        {
            return Err(ReplayError::new("unsupported", "anchor-not-idle-terminal"));
        }
        for checkpoint in &self.checkpoints {
            let mut visited = HashSet::new();
            let mut current = Some(checkpoint.meta.checkpoint_id.as_str());
            while let Some(id) = current {
                if !visited.insert(id) {
                    return Err(error("anchor-parent-cycle"));
                }
                let parent = self
                    .checkpoints
                    .iter()
                    .find(|candidate| candidate.meta.checkpoint_id == id)
                    .ok_or_else(|| error("anchor-parent-missing"))?;
                current = parent.meta.parent_checkpoint_id.as_deref();
            }
        }
        let mut branch_ids = HashSet::new();
        for branch in &self.branches {
            if branch.conv_id != conversation
                || branch.id.is_empty()
                || !branch_ids.insert(branch.id.as_str())
                || branch
                    .head_checkpoint_id
                    .as_deref()
                    .is_some_and(|id| !ids.contains(id))
                || branch
                    .forked_from_checkpoint_id
                    .as_deref()
                    .is_some_and(|id| !ids.contains(id))
            {
                return Err(error("anchor-branch-ownership"));
            }
        }
        for branch in &self.branches {
            let mut visited = HashSet::new();
            let mut current = Some(branch.id.as_str());
            while let Some(id) = current {
                if !visited.insert(id) {
                    return Err(error("anchor-branch-cycle"));
                }
                let parent = self
                    .branches
                    .iter()
                    .find(|candidate| candidate.id == id)
                    .ok_or_else(|| error("anchor-branch-parent-missing"))?;
                current = parent.parent_branch_id.as_deref();
            }
        }
        Ok(())
    }
    pub(super) fn permits_parent(&self, parent: Option<&str>, branch: Option<&str>) -> bool {
        parent == Some(self.active_tip.as_str())
            && branch.is_none_or(|id| {
                self.branches.iter().any(|candidate| {
                    candidate.id == id && candidate.head_checkpoint_id.as_deref() == parent
                })
            })
    }
    pub(super) async fn restore(
        &self,
        memory: &ConversationMemory,
        conversation: &str,
    ) -> Result<(), ReplayError> {
        self.validate(conversation)?;
        let anchor = self.clone();
        let conversation = conversation.to_owned();
        let path = memory.db_path.clone();
        tokio::task::spawn_blocking(move || -> Result<(), ReplayError> {
            let mut conn = Connection::open(path).map_err(|_| error("anchor-restore-open"))?;
            let tx = conn.transaction().map_err(|_| error("anchor-restore-transaction"))?;
            let fresh: bool = tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM checkpoints) AND NOT EXISTS(SELECT 1 FROM branches) AND (SELECT COUNT(*) FROM conversations) = 1 AND EXISTS(SELECT 1 FROM conversations WHERE id = ?1)", [&conversation], |row| row.get(0)).map_err(|_| error("anchor-restore-count"))?;
            if !fresh { return Err(error("anchor-restore-not-empty")); }
            for checkpoint in anchor.checkpoints {
                tx.execute("INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![conversation, checkpoint.meta.checkpoint_id, checkpoint.meta.parent_checkpoint_id, checkpoint.meta.metadata, serde_json::to_string(&checkpoint.data).map_err(|_| error("anchor-serialization"))?, checkpoint.meta.created_at]).map_err(|_| error("anchor-restore-checkpoint"))?;
            }
            for branch in anchor.branches {
                tx.execute("INSERT INTO branches (id, conv_id, parent_branch_id, forked_from_checkpoint_id, forked_from_message_id, head_checkpoint_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)", params![branch.id, conversation, branch.parent_branch_id, branch.forked_from_checkpoint_id, branch.forked_from_message_id, branch.head_checkpoint_id, branch.created_at, branch.updated_at]).map_err(|_| error("anchor-restore-branch"))?;
            }
            if tx.execute("UPDATE conversations SET active_tip_checkpoint_id = ?1 WHERE id = ?2", params![anchor.active_tip, conversation]).map_err(|_| error("anchor-restore-tip"))? != 1 { return Err(error("anchor-restore-conversation")); }
            tx.commit().map_err(|_| error("anchor-restore-commit"))?;
            Ok(())
        }).await.map_err(|_| error("anchor-restore-task"))?
    }
}

/// Caller holds the canonical conversation run guard through arming. Every
/// durable field comes from one read-only transaction, including committed WAL.
pub async fn read_runtime_anchor(
    memory: &ConversationMemory,
    conversation: &str,
) -> Result<RuntimeAnchor, ReplayError> {
    let path = memory.db_path.clone();
    let conversation = conversation.to_owned();
    tokio::task::spawn_blocking(move || -> Result<RuntimeAnchor, ReplayError> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|_| error("anchor-open"))?;
        let tx = conn.unchecked_transaction().map_err(|_| error("anchor-transaction"))?;
        let (tip, ordinary): (Option<String>, bool) = tx.query_row("SELECT active_tip_checkpoint_id, parent_conv_id IS NULL AND role_id IS NULL AND flow_kind IS NULL FROM conversations WHERE id = ?1", [&conversation], |row| Ok((row.get(0)?, row.get(1)?))).map_err(|_| error("anchor-conversation"))?;
        if !ordinary { return Err(ReplayError::new("unsupported", "anchor-conversation-profile")); }
        let (count, bytes): (i64, i64) = tx.query_row("SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(checkpoint AS BLOB)) + LENGTH(CAST(metadata AS BLOB)) + LENGTH(CAST(thread_id AS BLOB)) + LENGTH(CAST(checkpoint_id AS BLOB)) + COALESCE(LENGTH(CAST(parent_checkpoint_id AS BLOB)),0)), 0) FROM checkpoints WHERE thread_id = ?1", [&conversation], |row| Ok((row.get(0)?, row.get(1)?))).map_err(|_| error("anchor-count"))?;
        let (branches, branch_bytes): (i64,i64) = tx.query_row("SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(id AS BLOB)) + LENGTH(CAST(conv_id AS BLOB)) + COALESCE(LENGTH(CAST(parent_branch_id AS BLOB)),0) + COALESCE(LENGTH(CAST(forked_from_checkpoint_id AS BLOB)),0) + COALESCE(LENGTH(CAST(forked_from_message_id AS BLOB)),0) + COALESCE(LENGTH(CAST(head_checkpoint_id AS BLOB)),0)),0) FROM branches WHERE conv_id = ?1", [&conversation], |row| Ok((row.get(0)?,row.get(1)?))).map_err(|_| error("anchor-branch-count"))?;
        if !(1..=512).contains(&count) || bytes + branch_bytes > 16 * 1024 * 1024 || branches > 128 { return Err(error("anchor-budget")); }
        let mut statement = tx.prepare("SELECT thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at FROM checkpoints WHERE thread_id = ?1 ORDER BY created_at, rowid").map_err(|_| error("anchor-checkpoints"))?;
        let checkpoints = statement.query_map([&conversation], |row| {
            let data: String = row.get(4)?;
            let data = serde_json::from_str(&data).map_err(|error| rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error)))?;
            Ok(AnchorCheckpoint { meta: CheckpointMeta { thread_id: row.get(0)?, checkpoint_id: row.get(1)?, parent_checkpoint_id: row.get(2)?, metadata: row.get(3)?, created_at: row.get(5)? }, data })
        }).map_err(|_| error("anchor-checkpoints"))?.collect::<Result<Vec<_>, _>>().map_err(|_| error("anchor-checkpoint-data"))?;
        let mut statement = tx.prepare("SELECT id, conv_id, parent_branch_id, forked_from_checkpoint_id, forked_from_message_id, head_checkpoint_id, created_at, updated_at FROM branches WHERE conv_id = ?1 ORDER BY created_at, rowid").map_err(|_| error("anchor-branches"))?;
        let branches = statement.query_map([&conversation], |row| Ok(BranchMeta { id: row.get(0)?, conv_id: row.get(1)?, parent_branch_id: row.get(2)?, forked_from_checkpoint_id: row.get(3)?, forked_from_message_id: row.get(4)?, head_checkpoint_id: row.get(5)?, created_at: row.get(6)?, updated_at: row.get(7)? })).map_err(|_| error("anchor-branches"))?.collect::<Result<Vec<_>, _>>().map_err(|_| error("anchor-branch-data"))?;
        let anchor = RuntimeAnchor { version: 1, active_tip: tip.ok_or_else(|| error("anchor-no-active-tip"))?, checkpoints, branches };
        anchor.validate(&conversation)?;
        Ok(anchor)
    }).await.map_err(|_| error("anchor-read-task"))?
}
