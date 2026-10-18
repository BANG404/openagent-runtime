use super::*;

impl ConversationMemory {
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
            transaction.execute("DELETE FROM conversation_inputs WHERE conv_id = ?1", params![conv_id])?;
            transaction.execute("DELETE FROM conversation_input_queues WHERE conv_id = ?1", params![conv_id])?;
            transaction.execute("DELETE FROM conversations WHERE id = ?1", params![conv_id])?;
            transaction.execute(
                "DELETE FROM checkpoint_messages WHERE checkpoint_id IN (SELECT checkpoint_id FROM checkpoints WHERE thread_id = ?1)",
                params![conv_id],
            )?;
            transaction.execute(
                "DELETE FROM checkpoints WHERE thread_id = ?1",
                params![conv_id],
            )?;
            // Explicit conversation deletion may reclaim unreferenced shared
            // records, but must retain versions/content used by any sibling.
            transaction.execute_batch(
                "DELETE FROM checkpoint_message_versions
                 WHERE version_id NOT IN (SELECT version_id FROM checkpoint_messages);
                 DELETE FROM checkpoint_content WHERE content_id NOT IN (
                    SELECT part.value FROM checkpoint_message_versions mv,
                        json_each(mv.descriptor, '$.content') part
                    UNION SELECT json_extract(descriptor, '$.items')
                        FROM checkpoint_message_versions
                        WHERE json_extract(descriptor, '$.items') IS NOT NULL
                    UNION SELECT content_id FROM task_trace_payloads
                 );",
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
}
pub(super) fn row_to_conv_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationMeta> {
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
