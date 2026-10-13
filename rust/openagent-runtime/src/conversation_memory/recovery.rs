use super::*;

impl ConversationMemory {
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

            let checkpoints = checkpoint_headers_for_conversation(&transaction, &conv_id)?;
            if checkpoints.is_empty() {
                return Ok(None);
            }
            let (latest_meta, latest_header) = checkpoints
                .last()
                .cloned()
                .expect("a non-empty checkpoint list");
            if latest_header.phase != Some(CheckpointPhase::BeforeCompletion) {
                return Ok(None);
            }
            let checkpoints_by_id = checkpoints
                .iter()
                .map(|(meta, data)| (meta.checkpoint_id.as_str(), (meta, data)))
                .collect::<HashMap<_, _>>();
            let mut cursor = &latest_meta;
            let mut visited = HashSet::new();
            loop {
                if !visited.insert(cursor.checkpoint_id.clone()) { return Ok(None); }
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

            let mut terminal_data = checkpoint_body(&transaction, &latest_meta.checkpoint_id)?;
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
            let checkpoint_json = encode_checkpoint(&transaction, &terminal_checkpoint_id, serde_json::to_value(&terminal_data)?)?;
            transaction.execute(
                "INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    conv_id,
                    terminal_checkpoint_id,
                    latest_meta.checkpoint_id,
                    serde_json::to_string(&metadata)?,
                    checkpoint_json,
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
}
