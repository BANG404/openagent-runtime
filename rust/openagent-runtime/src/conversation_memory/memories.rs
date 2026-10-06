use super::*;

pub(crate) fn normalize_agent_memory_content(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

pub(super) fn dedup_agent_memories(entries: Vec<AgentMemoryEntry>) -> Vec<AgentMemoryEntry> {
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

pub(super) fn row_to_agent_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentMemoryEntry> {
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

impl ConversationMemory {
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
}
