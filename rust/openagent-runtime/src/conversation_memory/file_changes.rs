use super::*;

impl ConversationMemory {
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
}
pub(super) fn row_to_file_change(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileChange> {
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
