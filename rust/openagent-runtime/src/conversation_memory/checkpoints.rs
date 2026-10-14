use super::*;

/// Read only metadata and phase. Recovery snapshots may be megabytes each;
/// discovery must not materialize their message bodies.
pub(super) fn checkpoint_headers_for_conversation(
    conn: &Connection,
    conv_id: &str,
) -> Result<Vec<(CheckpointMeta, CheckpointData)>> {
    let mut statement = conn.prepare(
        "SELECT thread_id, checkpoint_id, parent_checkpoint_id, metadata,
                json_extract(checkpoint, '$.phase'), created_at, json_extract(checkpoint, '$.flow')
         FROM checkpoints WHERE thread_id = ?1 ORDER BY created_at ASC, rowid ASC",
    )?;
    let mut rows = statement.query([conv_id])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let phase: Option<String> = row.get(4)?;
        let flow: Option<String> = row.get(6)?;
        result.push((
            CheckpointMeta {
                thread_id: row.get(0)?,
                checkpoint_id: row.get(1)?,
                parent_checkpoint_id: row.get(2)?,
                metadata: row.get(3)?,
                created_at: row.get(5)?,
            },
            CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                flow: flow.map(|flow| serde_json::from_str(&flow)).transpose()?,
                phase: phase
                    .map(|phase| serde_json::from_value(serde_json::Value::String(phase)))
                    .transpose()?,
            },
        ));
    }
    Ok(result)
}

pub(super) fn checkpoint_body(conn: &Connection, checkpoint_id: &str) -> Result<CheckpointData> {
    let stored: String = conn.query_row(
        "SELECT checkpoint FROM checkpoints WHERE checkpoint_id = ?1",
        [checkpoint_id],
        |row| row.get(0),
    )?;
    decode_checkpoint(conn, checkpoint_id, &stored)
}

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
                data_loaded: None,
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
    /// Fork ownership uses immutable message headers, not every snapshot body.
    pub async fn checkpoint_user_membership(
        &self,
        conv_id: String,
        message_id: String,
    ) -> Result<HashSet<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut statement = conn.prepare("SELECT DISTINCT cp.checkpoint_id
                FROM checkpoints cp JOIN checkpoint_messages cm ON cm.checkpoint_id = cp.checkpoint_id
                JOIN checkpoint_message_versions mv ON mv.version_id = cm.version_id
                WHERE cp.thread_id = ?1 AND mv.message_id = ?2 AND json_extract(mv.descriptor, '$.header.role') = 'user'")?;
            let ids = statement.query_map(params![conv_id, message_id], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
            Ok::<_, anyhow::Error>(ids)
        }).await?
    }
    /// Product restore returns metadata for the tree and only the selected
    /// complete snapshot. Inspector retains its explicit full-history API.
    pub async fn get_checkpoint_view(
        &self,
        conv_id: String,
        checkpoint_id: Option<String>,
    ) -> Result<Vec<RenderableCheckpoint>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            let transaction = conn.transaction()?;
            let suggestions = follow_up_suggestions_for_conversation(&transaction, &conv_id)?;
            let headers = checkpoint_headers_for_conversation(&transaction, &conv_id)?;
            let parents = headers
                .iter()
                .map(|(meta, _)| {
                    (
                        meta.checkpoint_id.clone(),
                        meta.parent_checkpoint_id.clone(),
                    )
                })
                .collect::<HashMap<_, _>>();
            let mut checkpoints = renderable_checkpoints_from_rows(headers, &suggestions);
            let selected = match checkpoint_id {
                Some(id) => {
                    if !parents.contains_key(&id) {
                        bail!("Selected checkpoint is outside this conversation");
                    }
                    // Plugin UI updates can emit an internal recovery tip.
                    // Its body must stay hidden while the live UI is retained.
                    checkpoints
                        .iter()
                        .any(|checkpoint| checkpoint.meta.checkpoint_id == id)
                        .then_some(id)
                }
                None => {
                    let active: Option<String> = transaction
                        .query_row(
                            "SELECT active_tip_checkpoint_id FROM conversations WHERE id = ?1",
                            [&conv_id],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .optional()?
                        .flatten();
                    if active.is_none() {
                        checkpoints
                            .last()
                            .map(|checkpoint| checkpoint.meta.checkpoint_id.clone())
                    } else {
                        let visible = checkpoints
                            .iter()
                            .map(|checkpoint| &checkpoint.meta.checkpoint_id)
                            .collect::<HashSet<_>>();
                        let mut selected = active;
                        let mut visited = HashSet::new();
                        while let Some(id) = selected.as_ref() {
                            if visible.contains(id) {
                                break;
                            }
                            if !visited.insert(id.clone()) {
                                bail!("Active checkpoint ancestry contains a cycle");
                            }
                            selected = parents
                                .get(id)
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "Active checkpoint ancestry is outside this conversation"
                                    )
                                })?
                                .clone();
                        }
                        selected
                    }
                }
            };
            for checkpoint in &mut checkpoints {
                let loaded = Some(&checkpoint.meta.checkpoint_id) == selected.as_ref();
                checkpoint.data_loaded = Some(loaded);
                if loaded {
                    checkpoint.data =
                        checkpoint_body(&transaction, &checkpoint.meta.checkpoint_id)?;
                }
            }
            transaction.commit()?;
            Ok(checkpoints)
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
            let mut conn = Connection::open(&db_path)?;
            conn.busy_timeout(SQLITE_MIGRATION_LOCK_TIMEOUT)?;
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let checkpoint_json = encode_checkpoint(&transaction, &checkpoint_id, serde_json::from_str(&checkpoint_json)?)?;
            transaction.execute(
                "INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    thread_id, checkpoint_id, parent_checkpoint_id,
                    metadata_json, checkpoint_json, created_at,
                ],
            )?;
            transaction.commit()?;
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
                    let mut data = decode_checkpoint(&conn, &meta.checkpoint_id, &data_json)?;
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
                    checkpoint_headers_for_conversation(&conn, &conv_id)?,
                    &HashMap::new(),
                )
                .into_iter()
                .map(|checkpoint| checkpoint.meta)
                .collect(),
            )
        })
        .await?
    }

    /// Filter recovery-only checkpoints using small headers before loading
    /// user-facing snapshots. Attachment bodies are hydrated only for models.
    pub async fn get_renderable_checkpoints(
        &self,
        conv_id: String,
    ) -> Result<Vec<RenderableCheckpoint>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let suggestions = follow_up_suggestions_for_conversation(&conn, &conv_id)?;
            let mut checkpoints = renderable_checkpoints_from_rows(
                checkpoint_headers_for_conversation(&conn, &conv_id)?,
                &suggestions,
            );
            for checkpoint in &mut checkpoints {
                checkpoint.data = checkpoint_body(&conn, &checkpoint.meta.checkpoint_id)?;
            }
            Ok::<_, anyhow::Error>(checkpoints)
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
                    let mut data = decode_checkpoint(&conn, &meta.checkpoint_id, &data_json)?;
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
            let mut conn = Connection::open(&db_path)?;
            conn.busy_timeout(SQLITE_MIGRATION_LOCK_TIMEOUT)?;
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM checkpoints WHERE checkpoint_id = ?1)",
                [&checkpoint_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(false);
            }
            let checkpoint_json = encode_checkpoint(
                &transaction,
                &checkpoint_id,
                serde_json::from_str(&checkpoint_json)?,
            )?;
            let changed = transaction.execute(
                "UPDATE checkpoints SET checkpoint = ?2 WHERE checkpoint_id = ?1",
                params![checkpoint_id, checkpoint_json],
            )?;
            transaction.commit()?;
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
            let mut data = decode_checkpoint(conn, &meta.checkpoint_id, &data_json)?;
            hydrate_attachment_blobs(conn, &mut data)?;
            Ok(Some((meta, data)))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(anyhow::Error::from(error)),
    }
}
