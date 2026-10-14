use super::*;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value};
use std::io::Write;

#[derive(Debug)]
pub(crate) struct ReportTraceTooLarge;
impl std::fmt::Display for ReportTraceTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Report trace record exceeds preparation budget")
    }
}
impl std::error::Error for ReportTraceTooLarge {}

/// Inspect lengths before loading/decompressing an oversized record. This is
/// report policy only; local diagnostic exports retain their complete contract.
fn validate_report_record_sizes(conn: &Connection, conv_id: &str, limit: usize) -> Result<()> {
    let oversized: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM checkpoints WHERE thread_id = ?1
                AND length(CAST(checkpoint AS BLOB)) > ?2
            UNION ALL
            SELECT 1 FROM task_traces WHERE conv_id = ?1 AND
                length(CAST(system_prompt AS BLOB)) + length(CAST(tools AS BLOB)) +
                length(CAST(prompt AS BLOB)) + coalesce(length(CAST(completion AS BLOB)), 0) > ?2
            UNION ALL
            SELECT 1 FROM task_trace_payloads AS p
                JOIN task_traces AS t ON t.id = p.trace_id
                JOIN checkpoint_content AS c ON c.content_id = p.content_id
                WHERE t.conv_id = ?1 AND (c.byte_length > ?2 OR length(c.payload) > ?2)
            UNION ALL
            SELECT 1 FROM checkpoint_messages AS m
                JOIN checkpoints AS k ON k.checkpoint_id = m.checkpoint_id
                JOIN checkpoint_message_versions AS v ON v.version_id = m.version_id
                WHERE k.thread_id = ?1 GROUP BY m.checkpoint_id HAVING sum(
                    length(CAST(v.descriptor AS BLOB)) + coalesce((
                        SELECT sum(max(c.byte_length, length(c.payload))) FROM checkpoint_content AS c
                        WHERE c.content_id = json_extract(v.descriptor, '$.items') OR
                            c.content_id IN (SELECT value FROM json_each(v.descriptor, '$.content'))
                    ), 0)
                ) > ?2
        )", params![conv_id, limit as i64], |row| row.get(0),
    )?;
    if oversized {
        return Err(ReportTraceTooLarge.into());
    }
    Ok(())
}

// Fixed SQL, one materialized row at a time.
fn each_record(
    conn: &Connection,
    sql: &str,
    conv_id: &str,
    mut visit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let mut statement = conn.prepare(sql)?;
    let names = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut rows = statement.query([conv_id])?;
    while let Some(row) = rows.next()? {
        let mut record = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => Value::from(value),
                ValueRef::Real(value) => Value::from(value),
                ValueRef::Text(value) => Value::String(std::str::from_utf8(value)?.to_owned()),
                ValueRef::Blob(_) => bail!("Unexpected binary field in conversation trace"),
            };
            record.insert(name.clone(), value);
        }
        visit(Value::Object(record))?;
    }
    Ok(())
}

fn write_records(
    writer: &mut impl Write,
    conn: &Connection,
    sql: &str,
    conv_id: &str,
    mut transform: impl FnMut(&mut Value) -> Result<()>,
) -> Result<()> {
    writer.write_all(b"[")?;
    let mut first = true;
    each_record(conn, sql, conv_id, |mut record| {
        transform(&mut record)?;
        if !first {
            writer.write_all(b",")?;
        }
        first = false;
        serde_json::to_writer(&mut *writer, &record)?;
        Ok(())
    })?;
    writer.write_all(b"]")?;
    Ok(())
}

impl ConversationMemory {
    pub async fn export_conversation_trace(&self, conv_id: String) -> Result<String> {
        let memory = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            memory.write_conversation_trace(&conv_id, &mut bytes, None)?;
            Ok(String::from_utf8(bytes)?)
        })
        .await?
    }

    /// Blocking worker only. Share one read transaction and logical format with local export.
    pub(crate) fn write_conversation_trace(
        &self,
        conv_id: &str,
        writer: &mut impl Write,
        record_limit: Option<usize>,
    ) -> Result<()> {
        let mut conn =
            Connection::open_with_flags(&self.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = conn.transaction()?;
        if let Some(limit) = record_limit {
            validate_report_record_sizes(&transaction, conv_id, limit)?;
        }
        let mut found = false;
        writer.write_all(
            br#"{"format":"openagent.conversation-trace","format_version":2,"exported_at":"#,
        )?;
        serde_json::to_writer(
            &mut *writer,
            &SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        )?;
        writer.write_all(br#","conversation":"#)?;
        each_record(
            &transaction,
            "SELECT * FROM conversations WHERE id = ?1",
            conv_id,
            |record| {
                found = true;
                serde_json::to_writer(&mut *writer, &record)?;
                Ok(())
            },
        )?;
        if !found {
            bail!("Conversation not found");
        }
        writer.write_all(br#","branches":"#)?;
        write_records(
            writer,
            &transaction,
            "SELECT * FROM branches WHERE conv_id = ?1 ORDER BY created_at, rowid",
            conv_id,
            |_| Ok(()),
        )?;
        writer.write_all(br#","checkpoints":"#)?;
        let mut blob_ids = HashSet::new();
        write_records(
            writer,
            &transaction,
            "SELECT * FROM checkpoints WHERE thread_id = ?1 ORDER BY created_at, rowid",
            conv_id,
            |record| {
                let id = record["checkpoint_id"]
                    .as_str()
                    .context("Missing checkpoint identity")?;
                let stored = record["checkpoint"]
                    .as_str()
                    .context("Missing checkpoint payload")?;
                let mut value: Value = serde_json::from_str(stored)?;
                if value.get("storage_version").is_some() {
                    value = decode_checkpoint_value(&transaction, id, stored)?;
                    record["checkpoint"] = serde_json::to_string(&value)?.into();
                }
                for message in value["messages"].as_array().into_iter().flatten() {
                    for part in message["content"].as_array().into_iter().flatten() {
                        if part["type"] == "attachment" {
                            if let Some(id) = part["blob_id"].as_str() {
                                blob_ids.insert(id.to_owned());
                            }
                        }
                        if part["type"] == "image_attachment" {
                            if let Some(id) = part["image"]["blob_id"].as_str() {
                                blob_ids.insert(id.to_owned());
                            }
                        }
                        if part["type"] == "tool_result" {
                            for image in part["meta"]["image_attachments"]
                                .as_array()
                                .into_iter()
                                .flatten()
                            {
                                if let Some(id) = image["blob_id"].as_str() {
                                    blob_ids.insert(id.to_owned());
                                }
                            }
                        }
                    }
                }
                Ok(())
            },
        )?;
        writer.write_all(br#","attachment_blobs":["#)?;
        let mut blob_ids = blob_ids.into_iter().collect::<Vec<_>>();
        blob_ids.sort();
        for (index, id) in blob_ids.into_iter().enumerate() {
            use base64::Engine;
            if index > 0 {
                writer.write_all(b",")?;
            }
            let mime: String = transaction
                .query_row(
                    "SELECT mime_type FROM attachment_blobs WHERE blob_id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .with_context(|| format!("Missing attachment blob {id} during trace export"))?;
            if let Some(limit) = record_limit {
                let length: i64 = transaction.query_row(
                    "SELECT max(byte_length, length(data)) FROM attachment_blobs WHERE blob_id = ?1",
                    [&id], |row| row.get(0),
                )?;
                if length > (limit.saturating_sub(2) / 4 * 3) as i64 {
                    return Err(ReportTraceTooLarge.into());
                }
            }
            let bytes = load_checked_blob(&transaction, &id)?;
            serde_json::to_writer(
                &mut *writer,
                &serde_json::json!({
                    "blob_id": id, "mime_type": mime, "byte_length": bytes.len(),
                    "data_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
                }),
            )?;
        }
        writer.write_all(br#"],"task_traces":"#)?;
        write_records(
            writer,
            &transaction,
            "SELECT * FROM task_traces WHERE conv_id = ?1 ORDER BY created_at, rowid",
            conv_id,
            |trace| {
                if let Some(payload) = trace_payload(
                    &transaction,
                    trace["id"].as_str().context("Missing trace identity")?,
                )? {
                    for key in ["system_prompt", "tools", "prompt", "completion"] {
                        trace[key] = payload
                            .get(key)
                            .context("Incomplete trace payload")?
                            .clone();
                    }
                }
                Ok(())
            },
        )?;
        writer.write_all(br#","follow_up_suggestions":"#)?;
        write_records(
            writer,
            &transaction,
            "SELECT * FROM follow_up_suggestions WHERE conv_id = ?1 ORDER BY created_at, rowid",
            conv_id,
            |_| Ok(()),
        )?;
        writer.write_all(b"}")?;
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exports_raw_internal_checkpoints_and_only_the_selected_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let memory = ConversationMemory::try_new(directory.path().to_path_buf()).unwrap();
        let conn = Connection::open(&memory.db_path).unwrap();
        for id in ["selected", "unrelated"] {
            conn.execute("INSERT INTO conversations (id, title, created_at, updated_at) VALUES (?1, ?1, 1, 1)", [id]).unwrap();
            conn.execute(
                "INSERT INTO branches (id, conv_id, created_at, updated_at) VALUES (?1, ?1, 1, 1)",
                [id],
            )
            .unwrap();
            // Deliberately preserve raw JSON rather than applying rendering or
            // deserialization that might omit internal state or unknown fields.
            conn.execute("INSERT INTO checkpoints (thread_id, checkpoint_id, metadata, checkpoint, created_at) VALUES (?1, ?1, '{}', ?2, 1)", params![id, r#"{"phase":"before_completion","unknown":"retained","messages":[{"content":"tool result"}]}"#]).unwrap();
            conn.execute(r#"INSERT INTO task_traces (id, conv_id, task_kind, model, system_prompt, tools, prompt, completion, status, created_at) VALUES (?1, ?1, 'chat_request', 'model', 'system', '[{"name":"tool"}]', 'full request', 'full response', 'completed', 1)"#, [id]).unwrap();
        }
        for i in 0..205 {
            conn.execute("INSERT INTO task_traces (id, conv_id, task_kind, model, system_prompt, prompt, status, created_at) VALUES (?1, 'selected', 'chat_request', 'model', '', '', 'failed', ?2)", params![format!("trace-{i}"), i + 2]).unwrap();
        }
        let snapshot: Value = serde_json::from_str(
            &memory
                .export_conversation_trace("selected".into())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot["conversation"]["id"], "selected");
        assert_eq!(snapshot["branches"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["checkpoints"].as_array().unwrap().len(), 1);
        assert!(snapshot["checkpoints"][0]["checkpoint"]
            .as_str()
            .unwrap()
            .contains("before_completion"));
        assert_eq!(snapshot["task_traces"].as_array().unwrap().len(), 206);
        assert_eq!(snapshot["task_traces"][0]["completion"], "full response");
        assert!(!serde_json::to_string(&snapshot)
            .unwrap()
            .contains("unrelated"));
        assert!(memory
            .export_conversation_trace("missing".into())
            .await
            .is_err());
    }
}
