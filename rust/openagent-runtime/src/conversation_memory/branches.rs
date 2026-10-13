use super::*;

impl ConversationMemory {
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
            let checkpoint = decode_checkpoint(&conn, &checkpoint_id, &checkpoint_json)?;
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
}
