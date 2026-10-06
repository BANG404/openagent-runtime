use super::*;

pub(super) fn row_to_agent_role(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRole> {
    let skill_ids = row
        .get::<_, String>(4)
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    let mcp_server_ids = row
        .get::<_, String>(5)
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    Ok(AgentRole {
        id: row.get(0)?,
        scope: row.get(1)?,
        name: row.get(2)?,
        description: row.get(3)?,
        skill_ids,
        mcp_server_ids,
        usage_count: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        last_used_at: row.get(9)?,
    })
}

impl ConversationMemory {
    pub async fn use_agent_role(
        &self,
        name: String,
        description: Option<String>,
        create_scope: Option<String>,
        visible_scopes: Vec<String>,
        vector: Option<Vec<u8>>,
    ) -> Result<AgentRole> {
        let name = name.trim().to_string();
        if name.is_empty() {
            anyhow::bail!("Role name is empty");
        }
        if name.chars().count() > 120 || name.contains('\r') || name.contains('\n') {
            anyhow::bail!("Role name must be a single line of at most 120 characters");
        }
        let description = description
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let create_scope = create_scope
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let db_path = self.db_path.clone();

        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let now = now_secs();
            if let Some(description) = description {
                let scope = create_scope
                    .ok_or_else(|| anyhow::anyhow!("Role scope is required when creating a role"))?;
                let id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO agent_roles
                         (id, scope, name, description, vector, usage_count, created_at, updated_at, last_used_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6, ?6)
                     ON CONFLICT(scope, name) DO UPDATE SET
                         description = excluded.description,
                         vector = excluded.vector,
                         usage_count = agent_roles.usage_count + 1,
                         updated_at = excluded.updated_at,
                         last_used_at = excluded.last_used_at",
                    params![id, scope, name, description, vector, now],
                )?;
                return conn
                    .query_row(
                        "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                         FROM agent_roles
                         WHERE scope = ?1 AND name = ?2 COLLATE NOCASE",
                        params![scope, name],
                        row_to_agent_role,
                    )
                    .map_err(Into::into);
            } else {
                for scope in visible_scopes {
                    let role_id = conn
                        .query_row(
                            "SELECT id FROM agent_roles
                             WHERE scope = ?1 AND name = ?2 COLLATE NOCASE",
                            params![scope, name],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?;
                    if let Some(role_id) = role_id {
                        conn.execute(
                            "UPDATE agent_roles
                             SET usage_count = usage_count + 1, last_used_at = ?1
                             WHERE id = ?2",
                            params![now, role_id],
                        )?;
                        return conn
                            .query_row(
                                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                                 FROM agent_roles WHERE id = ?1",
                                params![role_id],
                                row_to_agent_role,
                            )
                            .map_err(Into::into);
                    }
                }
                anyhow::bail!(
                    "Unknown role '{name}'. Search roles first or provide role_description and scope to create it."
                );
            }
        })
        .await?
    }

    pub async fn list_agent_roles(&self, scopes: &[String]) -> Result<Vec<AgentRole>> {
        let db_path = self.db_path.clone();
        let scopes = scopes.to_vec();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            if scopes.is_empty() {
                return Ok(Vec::new());
            }
            let placeholders = (1..=scopes.len())
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE scope IN ({placeholders})
                 ORDER BY usage_count DESC, last_used_at DESC, name COLLATE NOCASE"
            );
            let mut stmt = conn.prepare(&sql)?;
            let roles = stmt
                .query_map(rusqlite::params_from_iter(scopes.iter()), row_to_agent_role)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>(roles)
        })
        .await?
    }

    pub async fn get_agent_role(&self, id: &str) -> Result<Option<AgentRole>> {
        let db_path = self.db_path.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.query_row(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE id = ?1",
                params![id],
                row_to_agent_role,
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn update_agent_role_resources(
        &self,
        id: &str,
        skill_ids: Vec<String>,
        mcp_server_ids: Vec<String>,
    ) -> Result<AgentRole> {
        let db_path = self.db_path.clone();
        let id = id.to_string();
        let skill_ids = serde_json::to_string(&skill_ids)?;
        let mcp_server_ids = serde_json::to_string(&mcp_server_ids)?;
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "UPDATE agent_roles SET skill_ids = ?1, mcp_server_ids = ?2 WHERE id = ?3",
                params![skill_ids, mcp_server_ids, id],
            )?;
            conn.query_row(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE id = ?1",
                params![id],
                row_to_agent_role,
            )
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn hybrid_search_agent_roles(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
        scopes: &[String],
    ) -> Result<Vec<AgentRole>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let candidate_limit = limit.max(1).saturating_mul(8).max(40);
        let ann_ids = query_embedding
            .as_deref()
            .map(|embedding| role_ann_candidates(&self.db_path, embedding, candidate_limit))
            .transpose()?
            .unwrap_or_default();
        let fts_ids = role_fts_candidates(&self.db_path, query, candidate_limit)
            .await
            .unwrap_or_default();

        let mut ranks: HashMap<String, f64> = HashMap::new();
        for (rank, id) in ann_ids.iter().enumerate() {
            *ranks.entry(id.clone()).or_default() += 1.0 / (60.0 + rank as f64 + 1.0);
        }
        for (rank, id) in fts_ids.iter().enumerate() {
            *ranks.entry(id.clone()).or_default() += 1.0 / (60.0 + rank as f64 + 1.0);
        }
        if ranks.is_empty() {
            return Ok(Vec::new());
        }

        let roles = self.list_agent_roles(scopes).await?;
        let mut scored = roles
            .into_iter()
            .filter_map(|role| {
                let relevance = ranks.get(&role.id).copied()?;
                let popularity = (role.usage_count.max(0) as f64 + 1.0).ln() * 0.0001;
                Some((role, relevance + popularity))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(scored
            .into_iter()
            .map(|(role, _)| role)
            .take(limit.max(1))
            .collect())
    }

    pub async fn delete_agent_role(&self, id: &str) -> Result<()> {
        let db_path = self.db_path.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(&db_path)?;
            let transaction = conn.transaction()?;
            transaction.execute(
                "UPDATE conversations SET role_id = NULL WHERE role_id = ?1",
                params![id],
            )?;
            transaction.execute("DELETE FROM agent_roles WHERE id = ?1", params![id])?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn save_agent_role(
        &self,
        id: Option<String>,
        scope: String,
        name: String,
        description: String,
        skill_ids: Vec<String>,
        mcp_server_ids: Vec<String>,
        vector: Option<Vec<u8>>,
    ) -> Result<AgentRole> {
        let scope = scope.trim().to_string();
        let name = name.trim().to_string();
        let description = description.trim().to_string();
        let skill_ids = serde_json::to_string(&skill_ids)?;
        let mcp_server_ids = serde_json::to_string(&mcp_server_ids)?;
        if scope.is_empty() {
            anyhow::bail!("Role scope is empty");
        }
        if name.is_empty() {
            anyhow::bail!("Role name is empty");
        }
        if name.chars().count() > 120 || name.contains('\r') || name.contains('\n') {
            anyhow::bail!("Role name must be a single line of at most 120 characters");
        }
        if description.is_empty() {
            anyhow::bail!("Role description is empty");
        }
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let now = now_secs();
            let role_id = if let Some(role_id) = id {
                let updated = conn.execute(
                    "UPDATE agent_roles
                     SET name = ?1, description = ?2, skill_ids = ?3, mcp_server_ids = ?4,
                         vector = ?5, updated_at = ?6
                     WHERE id = ?7 AND scope = ?8",
                    params![name, description, skill_ids, mcp_server_ids, vector, now, role_id, scope],
                )?;
                if updated == 0 {
                    anyhow::bail!("Role does not exist in the selected scope");
                }
                role_id
            } else {
                let role_id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO agent_roles
                         (id, scope, name, description, skill_ids, mcp_server_ids, vector, usage_count, created_at, updated_at, last_used_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?8, 0)",
                    params![role_id, scope, name, description, skill_ids, mcp_server_ids, vector, now],
                )?;
                role_id
            };
            conn.query_row(
                "SELECT id, scope, name, description, skill_ids, mcp_server_ids, usage_count, created_at, updated_at, last_used_at
                 FROM agent_roles WHERE id = ?1",
                params![role_id],
                row_to_agent_role,
            )
            .map_err(Into::into)
        })
        .await?
    }
}
