use super::*;

impl ConversationMemory {
    pub async fn file_change_path(
        &self,
        conv_id: String,
        tip: String,
    ) -> Result<Option<Vec<String>>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            Ok(crate::file_change_projection::checkpoint_path(
                &tip,
                &file_change_checkpoint_parents(&conn, &conv_id)?,
            ))
        })
        .await?
    }
    /// Persist a reversal as a new child, never mutate shared recovery history.
    pub async fn persist_file_projection_revert(
        &self,
        change: FileChange,
        parent_id: String,
    ) -> Result<CheckpointData> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            let tx = conn.transaction()?;
            let (metadata, payload): (String, String) = tx.query_row(
                "SELECT metadata, checkpoint FROM checkpoints WHERE thread_id = ?1 AND checkpoint_id = ?2",
                params![change.conv_id, parent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut payload: CheckpointData = serde_json::from_str(&payload)?;
            payload.file_change_ids = vec![change.id.clone()];
            tx.execute(
                "INSERT INTO file_changes (id, conv_id, checkpoint_id, path, operation, old_patch, old_content_z, new_content_z, new_hash, seq, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![change.id, change.conv_id, change.checkpoint_id, change.path,
                    change.operation, change.old_patch, change.old_content_z, change.new_content_z,
                    change.new_hash, change.seq, change.created_at],
            )?;
            tx.execute(
                "INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![change.conv_id, change.checkpoint_id, parent_id, metadata, serde_json::to_string(&payload)?, change.created_at],
            )?;
            let branch_id: Option<String> = tx.query_row(
                "SELECT id FROM branches WHERE conv_id = ?1 AND head_checkpoint_id = ?2 ORDER BY created_at DESC LIMIT 1",
                params![change.conv_id, parent_id], |row| row.get(0),
            ).optional()?;
            if let Some(branch_id) = branch_id {
                tx.execute("UPDATE branches SET head_checkpoint_id = ?1, updated_at = ?2 WHERE id = ?3", params![change.checkpoint_id, change.created_at, branch_id])?;
            } else {
                tx.execute("INSERT INTO branches (id, conv_id, forked_from_checkpoint_id, head_checkpoint_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)", params![uuid::Uuid::new_v4().to_string(), change.conv_id, parent_id, change.checkpoint_id, change.created_at])?;
            }
            let updated = tx.execute(
                "UPDATE conversations SET active_tip_checkpoint_id = ?1 WHERE id = ?2 AND active_tip_checkpoint_id = ?3",
                params![change.checkpoint_id, change.conv_id, parent_id],
            )?;
            if updated != 1 { bail!("Selected branch changed during file reversal"); }
            tx.commit()?;
            Ok::<_, anyhow::Error>(payload)
        }).await?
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
            let mut rows = stmt
                .query_map(params![conv_id], row_to_file_change)?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            let parents = file_change_checkpoint_parents(&conn, &conv_id)?;
            crate::file_change_projection::decorate_file_changes(&mut rows, &parents);
            Ok::<_, anyhow::Error>(rows)
        })
        .await?
    }

    /// Extend the durable selected path with the current run's actual snapshots.
    /// This is a projection of the existing pending list, never a second writer.
    pub async fn project_live_file_changes(
        &self,
        conv_id: String,
        tracking_id: String,
        pending: Vec<FileChange>,
    ) -> Result<Vec<FileChange>> {
        let mut changes = self.get_file_changes(conv_id.clone()).await?;
        let pending_ids: std::collections::HashSet<_> =
            pending.iter().map(|change| change.id.clone()).collect();
        changes.retain(|change| !pending_ids.contains(&change.id));
        changes.extend(pending);
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut parents = file_change_checkpoint_parents(&conn, &conv_id)?;
            if !parents.contains_key(&tracking_id) {
                let tip: Option<String> = conn.query_row(
                    "SELECT active_tip_checkpoint_id FROM conversations WHERE id = ?1",
                    params![conv_id],
                    |row| row.get(0),
                )?;
                parents.insert(tracking_id, tip);
            }
            crate::file_change_projection::decorate_file_changes(&mut changes, &parents);
            changes.retain(|change| pending_ids.contains(&change.id));
            Ok::<_, anyhow::Error>(changes)
        })
        .await?
    }
}

fn file_change_checkpoint_parents(
    conn: &Connection,
    conv_id: &str,
) -> Result<HashMap<String, Option<String>>> {
    let mut stmt = conn.prepare(
        "SELECT checkpoint_id, parent_checkpoint_id FROM checkpoints WHERE thread_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![conv_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}
pub(super) fn row_to_file_change(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileChange> {
    Ok(FileChange {
        projection: None,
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
