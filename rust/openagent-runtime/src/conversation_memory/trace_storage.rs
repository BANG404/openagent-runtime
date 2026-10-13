//! Lossless trace bodies share the verified compressed content store. Indexes
//! and token accounting remain queryable without reading provider payloads.
use super::*;
use serde_json::Value;

pub(super) fn create_trace_storage(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS task_trace_payloads (
        trace_id TEXT PRIMARY KEY REFERENCES task_traces(id),
        content_id TEXT NOT NULL REFERENCES checkpoint_content(content_id)
    ); CREATE INDEX IF NOT EXISTS idx_task_trace_payloads_content ON task_trace_payloads(content_id);")?;
    Ok(())
}

pub(super) fn trace_payload(conn: &Connection, id: &str) -> Result<Option<Value>> {
    conn.query_row(
        "SELECT content_id FROM task_trace_payloads WHERE trace_id = ?1",
        [id],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|id| load_content(conn, &id))
    .transpose()
}

pub(super) fn archive_trace_payload(conn: &Connection, id: &str) -> Result<()> {
    let value = conn.query_row("SELECT system_prompt, tools, prompt, completion FROM task_traces WHERE id = ?1", [id], |row| {
        Ok(serde_json::json!({"system_prompt": row.get::<_, String>(0)?, "tools": row.get::<_, String>(1)?,
            "prompt": row.get::<_, String>(2)?, "completion": row.get::<_, Option<String>>(3)?}))
    })?;
    let content_id = store_content(conn, &value)?;
    let previous = conn
        .query_row(
            "SELECT content_id FROM task_trace_payloads WHERE trace_id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    conn.execute("INSERT INTO task_trace_payloads(trace_id, content_id) VALUES (?1, ?2) ON CONFLICT(trace_id) DO UPDATE SET content_id = excluded.content_id", params![id, content_id])?;
    conn.execute("UPDATE task_traces SET system_prompt = '', tools = '', prompt = '', completion = NULL WHERE id = ?1", [id])?;
    if let Some(previous) = previous.filter(|previous| previous != &content_id) {
        // Both checkpoints and other traces can share this immutable content.
        conn.execute("DELETE FROM checkpoint_content WHERE content_id = ?1
            AND NOT EXISTS (SELECT 1 FROM task_trace_payloads WHERE content_id = ?1)
            AND NOT EXISTS (SELECT 1 FROM checkpoint_message_versions AS v, json_each(v.descriptor, '$.content') AS c WHERE c.value = ?1)
            AND NOT EXISTS (SELECT 1 FROM checkpoint_message_versions WHERE json_extract(descriptor, '$.items') = ?1)", [&previous])?;
    }
    Ok(())
}

pub(super) fn migrate_trace_payloads(conn: &Connection) -> Result<()> {
    create_trace_storage(conn)?;
    let mut last = i64::MIN;
    loop {
        let next = conn
            .query_row(
                "SELECT rowid, id FROM task_traces WHERE rowid > ?1 ORDER BY rowid LIMIT 1",
                [last],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((rowid, id)) = next else { break };
        if trace_payload(conn, &id)?.is_none() {
            archive_trace_payload(conn, &id)?;
        }
        last = rowid;
    }
    Ok(())
}

pub(super) fn hydrate_trace(conn: &Connection, mut trace: TaskTrace) -> Result<TaskTrace> {
    if let Some(payload) = trace_payload(conn, &trace.id)? {
        trace.system_prompt = payload["system_prompt"]
            .as_str()
            .context("Invalid trace system prompt")?
            .to_owned();
        trace.tools = payload["tools"]
            .as_str()
            .context("Invalid trace tools")?
            .to_owned();
        trace.prompt = payload["prompt"]
            .as_str()
            .context("Invalid trace prompt")?
            .to_owned();
        trace.completion = match &payload["completion"] {
            Value::Null => None,
            Value::String(value) => Some(value.clone()),
            _ => bail!("Invalid trace completion"),
        };
    }
    Ok(trace)
}
