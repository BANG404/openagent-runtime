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

    pub async fn get_task_traces(&self) -> Result<Vec<TaskTrace>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, conv_id, session_id, checkpoint_id, task_kind, model, system_prompt, tools, prompt, completion, status, error, usage, created_at
                 FROM task_traces ORDER BY created_at DESC",
            )?;
            let traces = stmt
                .query_map([], |row| Ok(TaskTrace {
                    id: row.get(0)?, conv_id: row.get(1)?, session_id: row.get(2)?, checkpoint_id: row.get(3)?, task_kind: row.get(4)?,
                    model: row.get(5)?, system_prompt: row.get(6)?, tools: row.get(7)?, prompt: row.get(8)?,
                    completion: row.get(9)?, status: row.get(10)?, error: row.get(11)?,
                    usage: row.get::<_, Option<String>>(12)?.and_then(|value| serde_json::from_str(&value).ok()),
                    created_at: row.get(13)?,
                }))?
                .filter_map(|row| row.ok())
                .collect();
            Ok::<_, anyhow::Error>(traces)
        }).await?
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
            let conn = Connection::open(db_path)?;
            conn.execute(
                "INSERT INTO task_traces (id, conv_id, session_id, checkpoint_id, task_kind, model, system_prompt, tools, prompt, completion, status, error, usage, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![trace.id, trace.conv_id, trace.session_id, trace.checkpoint_id, trace.task_kind, trace.model, trace.system_prompt,
                    trace.tools, trace.prompt, trace.completion, trace.status, trace.error,
                    trace.usage.and_then(|usage| serde_json::to_string(&usage).ok()), trace.created_at],
            )?;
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
            let conn = Connection::open(db_path)?;
            let usage = usage.and_then(|value| serde_json::to_string(&value).ok());
            conn.execute(
                "UPDATE task_traces
                 SET completion = ?2, status = ?3, error = ?4, usage = ?5
                 WHERE id = ?1",
                params![id, completion, status, error, usage],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
