use super::*;

pub(super) fn renderable_checkpoints_from_rows(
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

pub(super) fn checkpoint_rows_for_conversation(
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

pub(super) fn checkpoint_flow_fields(data: &CheckpointData) -> (Option<String>, Option<String>) {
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

impl ConversationMemory {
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
}
impl ConversationMemory {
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
}
pub(super) fn checkpoint_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(CheckpointMeta, String)> {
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

pub(super) fn deserialize_checkpoint_row(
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
