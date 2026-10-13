use super::*;

impl ConversationMemory {
    pub(crate) async fn get_context_calibrations(
        &self,
        conv_id: String,
    ) -> Result<Vec<crate::context_compaction::usage::ContextCalibration>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare("SELECT usage FROM task_traces WHERE conv_id = ?1 AND task_kind = 'chat_request' AND usage IS NOT NULL ORDER BY created_at DESC, rowid DESC LIMIT 64")?;
            let mut measurements = stmt.query_map(params![conv_id], |row| row.get::<_, String>(0))?
                .filter_map(|row| row.ok().and_then(|json| serde_json::from_str::<crate::checkpoint::TaskTokenUsage>(&json).ok()).and_then(|usage| usage.context_calibration))
                .collect::<Vec<_>>();
            measurements.reverse();
            Ok::<_, anyhow::Error>(measurements)
        }).await?
    }

    pub async fn get_task_traces(
        &self,
        cursor: Option<crate::checkpoint::TaskTraceCursor>,
        limit: usize,
    ) -> Result<crate::checkpoint::TaskTracePage> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, conv_id, session_id, checkpoint_id, task_kind, model, status, usage, created_at
                 FROM task_traces WHERE (?1 IS NULL OR (created_at, id) < (?1, ?2))
                 ORDER BY created_at DESC, id DESC LIMIT ?3",
            )?;
            let limit = limit.clamp(1, 200);
            let mut traces = stmt
                .query_map(params![cursor.as_ref().map(|c| c.created_at), cursor.as_ref().map(|c| &c.id), limit + 1], |row| Ok(crate::checkpoint::TaskTraceSummary {
                    id: row.get(0)?, conv_id: row.get(1)?, session_id: row.get(2)?, checkpoint_id: row.get(3)?, task_kind: row.get(4)?,
                    model: row.get(5)?, status: row.get(6)?,
                    usage: row.get::<_, Option<String>>(7)?.and_then(|value| serde_json::from_str::<crate::checkpoint::TaskTokenUsage>(&value).ok()).map(|mut usage| { usage.context_calibration = None; usage }),
                    created_at: row.get(8)?,
                }))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let has_more = traces.len() > limit;
            traces.truncate(limit);
            let next_cursor = if has_more { traces.last().map(|trace| crate::checkpoint::TaskTraceCursor { created_at: trace.created_at, id: trace.id.clone() }) } else { None };
            Ok::<_, anyhow::Error>(crate::checkpoint::TaskTracePage { items: traces, next_cursor })
        }).await?
    }

    pub async fn get_task_trace(&self, id: String) -> Result<Option<TaskTrace>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let transaction = conn.transaction()?;
            let trace = transaction.query_row("SELECT id, conv_id, session_id, checkpoint_id, task_kind, model, system_prompt, tools, prompt, completion, status, error, usage, created_at FROM task_traces WHERE id = ?1", [&id], |row| Ok(TaskTrace {
                id: row.get(0)?, conv_id: row.get(1)?, session_id: row.get(2)?, checkpoint_id: row.get(3)?, task_kind: row.get(4)?, model: row.get(5)?,
                system_prompt: row.get(6)?, tools: row.get(7)?, prompt: row.get(8)?, completion: row.get(9)?, status: row.get(10)?, error: row.get(11)?,
                usage: row.get::<_, Option<String>>(12)?.map(|json| serde_json::from_str(&json)).transpose().map_err(|e| rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(e)))?, created_at: row.get(13)?,
            })).optional()?.map(|trace| hydrate_trace(&transaction, trace)).transpose()?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(trace)
        }).await?
    }

    /// Explicit diagnostic access, scoped and bounded; product discovery uses
    /// metadata pages and reads one selected payload with `get_task_trace`.
    pub async fn get_conversation_task_traces(
        &self,
        conv_id: String,
        limit: usize,
    ) -> Result<Vec<TaskTrace>> {
        let db_path = self.db_path.clone();
        let ids = tokio::task::spawn_blocking(move || {
            let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut statement = conn.prepare("SELECT id FROM task_traces WHERE conv_id = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2")?;
            let ids = statement.query_map(params![conv_id, limit.clamp(1, 200)], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>(ids)
        }).await??;
        let mut traces = Vec::new();
        for id in ids {
            if let Some(trace) = self.get_task_trace(id).await? {
                traces.push(trace);
            }
        }
        Ok(traces)
    }

    pub async fn get_chat_task_usages(&self, conv_id: String) -> Result<Vec<ChatTaskUsage>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT checkpoint_id, usage, created_at
                 FROM task_traces
                 WHERE conv_id = ?1 AND task_kind = 'chat_request' AND usage IS NOT NULL
                 ORDER BY created_at ASC",
            )?;
            let usages = stmt
                .query_map(params![conv_id], |row| {
                    let usage: String = row.get(1)?;
                    let checkpoint_id = row.get(0)?;
                    let created_at = row.get(2)?;
                    Ok(serde_json::from_str(&usage).ok().map(
                        |mut usage: crate::checkpoint::TaskTokenUsage| {
                            usage.context_calibration = None;
                            ChatTaskUsage {
                                checkpoint_id,
                                usage,
                                created_at,
                            }
                        },
                    ))
                })?
                .filter_map(|row| row.ok().flatten())
                .collect();
            Ok::<_, anyhow::Error>(usages)
        })
        .await?
    }

    pub async fn save_task_trace(&self, trace: TaskTrace) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            conn.busy_timeout(Duration::from_secs(30))?;
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute(
                "INSERT INTO task_traces (id, conv_id, session_id, checkpoint_id, task_kind, model, system_prompt, tools, prompt, completion, status, error, usage, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![trace.id, trace.conv_id, trace.session_id, trace.checkpoint_id, trace.task_kind, trace.model, trace.system_prompt,
                    trace.tools, trace.prompt, trace.completion, trace.status, trace.error,
                    trace.usage.and_then(|usage| serde_json::to_string(&usage).ok()), trace.created_at],
            )?;
            archive_trace_payload(&transaction, &trace.id)?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(())
        }).await??;
        Ok(())
    }

    pub async fn update_task_trace_result(
        &self,
        id: String,
        completion: Option<String>,
        status: String,
        error: Option<String>,
        usage: Option<crate::checkpoint::TaskTokenUsage>,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            conn.busy_timeout(Duration::from_secs(30))?;
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(payload) = trace_payload(&transaction, &id)? {
                transaction.execute("UPDATE task_traces SET system_prompt = ?2, tools = ?3, prompt = ?4, completion = ?5 WHERE id = ?1",
                    params![id, payload["system_prompt"].as_str().context("Invalid trace system prompt")?, payload["tools"].as_str().context("Invalid trace tools")?, payload["prompt"].as_str().context("Invalid trace prompt")?, payload["completion"].as_str()])?;
            }
            let usage = usage.and_then(|value| serde_json::to_string(&value).ok());
            let changed = transaction.execute(
                "UPDATE task_traces
                 SET completion = ?2, status = ?3, error = ?4, usage = ?5
                 WHERE id = ?1",
                params![id, completion, status, error, usage],
            )?;
            if changed != 0 { archive_trace_payload(&transaction, &id)?; }
            transaction.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
