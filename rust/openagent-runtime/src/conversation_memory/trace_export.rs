use super::*;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value};

// SQL and table names are fixed by this module, never supplied by the caller.
fn records(conn: &Connection, sql: &str, conv_id: &str) -> Result<Vec<Value>> {
    let mut statement = conn.prepare(sql)?;
    let names = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut rows = statement.query([conv_id])?;
    let mut result = Vec::new();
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
        result.push(Value::Object(record));
    }
    Ok(result)
}

impl ConversationMemory {
    /// Explicit local diagnostics only. Preserve raw persisted JSON strings,
    /// including internal recovery checkpoints, in a single read transaction.
    pub async fn export_conversation_trace(&self, conv_id: String) -> Result<String> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn =
                Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let transaction = conn.transaction()?;
            let conversation = records(
                &transaction,
                "SELECT * FROM conversations WHERE id = ?1",
                &conv_id,
            )?
            .into_iter()
            .next()
            .context("Conversation not found")?;
            let branches = records(
                &transaction,
                "SELECT * FROM branches WHERE conv_id = ?1 ORDER BY created_at, rowid",
                &conv_id,
            )?;
            let mut checkpoints = records(
                &transaction,
                "SELECT * FROM checkpoints WHERE thread_id = ?1 ORDER BY created_at, rowid",
                &conv_id,
            )?;
            // A trace remains self-contained after shared-storage migration.
            // Materialize logical snapshots only for this explicit export.
            for record in &mut checkpoints {
                let id = record["checkpoint_id"]
                    .as_str()
                    .context("Missing checkpoint identity")?;
                let stored = record["checkpoint"]
                    .as_str()
                    .context("Missing checkpoint payload")?;
                if serde_json::from_str::<Value>(stored)?
                    .get("storage_version")
                    .is_some()
                {
                    let value = decode_checkpoint_value(&transaction, id, stored)?;
                    record["checkpoint"] = serde_json::to_string(&value)?.into();
                }
            }
            let mut blob_ids = HashSet::new();
            for record in &checkpoints {
                let value: Value = serde_json::from_str(
                    record["checkpoint"]
                        .as_str()
                        .context("Missing checkpoint JSON")?,
                )?;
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
            }
            let mut blob_ids = blob_ids.into_iter().collect::<Vec<_>>();
            blob_ids.sort();
            let mut attachment_blobs = Vec::new();
            for id in blob_ids {
                use base64::Engine;
                let mime: String = transaction
                    .query_row(
                        "SELECT mime_type FROM attachment_blobs WHERE blob_id = ?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .with_context(|| format!("Missing attachment blob {id} during trace export"))?;
                let bytes = load_checked_blob(&transaction, &id)?;
                attachment_blobs.push(
                    serde_json::json!({"blob_id": id, "mime_type": mime, "byte_length": bytes.len(),
                    "data_base64": base64::engine::general_purpose::STANDARD.encode(bytes)}),
                );
            }
            let mut task_traces = records(
                &transaction,
                "SELECT * FROM task_traces WHERE conv_id = ?1 ORDER BY created_at, rowid",
                &conv_id,
            )?;
            for trace in &mut task_traces {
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
            }
            let follow_up_suggestions = records(
                &transaction,
                "SELECT * FROM follow_up_suggestions WHERE conv_id = ?1 ORDER BY created_at, rowid",
                &conv_id,
            )?;
            let snapshot = serde_json::json!({
                "format": "openagent.conversation-trace",
                "format_version": 2,
                "exported_at": SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
                "conversation": conversation,
                "branches": branches,
                "checkpoints": checkpoints,
                "attachment_blobs": attachment_blobs,
                "task_traces": task_traces,
                "follow_up_suggestions": follow_up_suggestions,
            });
            transaction.commit()?;
            Ok(serde_json::to_string_pretty(&snapshot)?)
        })
        .await?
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
