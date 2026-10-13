//! Each checkpoint owns its complete ordered snapshot; ancestry never rebuilds it.
use super::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;

pub(super) fn create_content_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS checkpoint_content (
            content_id TEXT PRIMARY KEY,
            encoding TEXT NOT NULL CHECK(encoding IN ('json', 'zstd')),
            byte_length INTEGER NOT NULL CHECK(byte_length >= 0),
            payload BLOB NOT NULL
         );
         CREATE TABLE IF NOT EXISTS checkpoint_message_versions (
            version_id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            descriptor TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS checkpoint_messages (
            checkpoint_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
            version_id TEXT NOT NULL REFERENCES checkpoint_message_versions(version_id),
            PRIMARY KEY(checkpoint_id, ordinal)
         );
         CREATE INDEX IF NOT EXISTS idx_checkpoint_messages_version
            ON checkpoint_messages(version_id);",
    )?;
    Ok(())
}

fn identifier(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub(super) fn store_content(conn: &Connection, value: &Value) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    let id = identifier(&bytes);
    if conn
        .query_row(
            "SELECT 1 FROM checkpoint_content WHERE content_id = ?1",
            [&id],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    {
        return Ok(id);
    }
    let compressed = if bytes.len() >= 1024 {
        Some(zstd::stream::encode_all(bytes.as_slice(), 3)?)
    } else {
        None
    };
    let (encoding, payload) = match compressed {
        Some(compressed) if compressed.len() + 32 < bytes.len() => ("zstd", compressed),
        _ => ("json", bytes.clone()),
    };
    conn.execute(
        "INSERT INTO checkpoint_content(content_id, encoding, byte_length, payload)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(content_id) DO NOTHING",
        params![id, encoding, bytes.len() as i64, payload],
    )?;
    Ok(id)
}

pub(super) fn load_content(conn: &Connection, id: &str) -> Result<Value> {
    let (encoding, byte_length, payload): (String, i64, Vec<u8>) = conn
        .query_row(
            "SELECT encoding, byte_length, payload FROM checkpoint_content WHERE content_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .with_context(|| format!("Missing checkpoint content {id}"))?;
    let byte_length = u64::try_from(byte_length).context("Invalid content byte length")?;
    let bytes = match encoding.as_str() {
        "json" => payload,
        "zstd" => {
            let mut bytes = Vec::new();
            zstd::stream::read::Decoder::new(payload.as_slice())?
                .take(byte_length.saturating_add(1))
                .read_to_end(&mut bytes)?;
            bytes
        }
        _ => bail!("Unsupported checkpoint content encoding"),
    };
    if bytes.len() as u64 != byte_length || identifier(&bytes) != id {
        bail!("Checkpoint content integrity check failed for {id}");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// The caller must share a transaction with the checkpoint insert/update.
/// Retain unknown fields in supported snapshots for diagnostic export.
pub(super) fn encode_checkpoint(
    conn: &Connection,
    checkpoint_id: &str,
    mut value: Value,
) -> Result<String> {
    externalize_checkpoint_images(conn, &mut value)?;
    let snapshot = value
        .as_object_mut()
        .context("Checkpoint must be an object")?;
    if snapshot.contains_key("storage_version") {
        bail!("Checkpoint already has a storage descriptor");
    }
    let _: CheckpointData = serde_json::from_value(Value::Object(snapshot.clone()))?;
    let messages = snapshot.remove("messages").unwrap_or_else(|| json!([]));
    let messages = messages
        .as_array()
        .context("Checkpoint messages must be an array")?;
    conn.execute(
        "DELETE FROM checkpoint_messages WHERE checkpoint_id = ?1",
        [checkpoint_id],
    )?;
    for (ordinal, message) in messages.iter().enumerate() {
        let mut header = message
            .as_object()
            .context("Checkpoint message must be an object")?
            .clone();
        let content = header
            .remove("content")
            .context("Checkpoint message content is missing")?;
        let references = content
            .as_array()
            .context("Checkpoint content must be an array")?
            .iter()
            .map(|part| store_content(conn, part))
            .collect::<Result<Vec<_>>>()?;
        let items = header
            .remove("items")
            .map(|items| store_content(conn, &items))
            .transpose()?;
        let message_id = header
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let descriptor_json = serde_json::to_string(
            &json!({"header": header, "content": references, "items": items}),
        )?;
        let version_id = identifier(descriptor_json.as_bytes());
        conn.execute(
            "INSERT INTO checkpoint_message_versions(version_id, message_id, descriptor)
             VALUES (?1, ?2, ?3) ON CONFLICT(version_id) DO NOTHING",
            params![version_id, message_id, descriptor_json],
        )?;
        conn.execute(
            "INSERT INTO checkpoint_messages(checkpoint_id, ordinal, version_id) VALUES (?1, ?2, ?3)",
            params![checkpoint_id, ordinal as i64, version_id],
        )?;
    }
    snapshot.insert("storage_version".into(), 1.into());
    snapshot.insert("message_count".into(), messages.len().into());
    Ok(serde_json::to_string(&value)?)
}

pub(super) fn decode_checkpoint_value(
    conn: &Connection,
    checkpoint_id: &str,
    stored: &str,
) -> Result<Value> {
    let mut value: Value = serde_json::from_str(stored)?;
    let Some(version) = value.get("storage_version") else {
        return Ok(value);
    };
    if version.as_u64() != Some(1) {
        bail!("Unsupported checkpoint storage version");
    }
    let count = value
        .get("message_count")
        .and_then(Value::as_u64)
        .context("Missing checkpoint message count")?;
    let mut statement = conn.prepare(
        "SELECT cm.ordinal, mv.version_id, mv.descriptor FROM checkpoint_messages cm
         JOIN checkpoint_message_versions mv ON mv.version_id = cm.version_id
         WHERE cm.checkpoint_id = ?1 ORDER BY cm.ordinal",
    )?;
    let mut rows = statement.query([checkpoint_id])?;
    let mut messages = Vec::new();
    let mut parts = HashMap::new();
    while let Some(row) = rows.next()? {
        let ordinal: i64 = row.get(0)?;
        let version_id: String = row.get(1)?;
        let descriptor_json: String = row.get(2)?;
        if ordinal != messages.len() as i64 || identifier(descriptor_json.as_bytes()) != version_id
        {
            bail!("Checkpoint message version integrity check failed");
        }
        let descriptor: Value = serde_json::from_str(&descriptor_json)?;
        let mut header = descriptor["header"]
            .as_object()
            .context("Invalid message header")?
            .clone();
        let mut content = Vec::new();
        for id in descriptor["content"]
            .as_array()
            .context("Invalid content references")?
        {
            let id = id.as_str().context("Invalid content reference")?;
            if !parts.contains_key(id) {
                parts.insert(id.to_owned(), load_content(conn, id)?);
            }
            content.push(parts[id].clone());
        }
        header.insert("content".into(), Value::Array(content));
        if let Some(id) = descriptor["items"].as_str() {
            header.insert("items".into(), load_content(conn, id)?);
        }
        messages.push(Value::Object(header));
    }
    if messages.len() as u64 != count {
        bail!("Checkpoint message references are incomplete");
    }
    let snapshot = value
        .as_object_mut()
        .context("Invalid checkpoint descriptor")?;
    snapshot.remove("storage_version");
    snapshot.remove("message_count");
    snapshot.insert("messages".into(), Value::Array(messages));
    Ok(value)
}

pub(super) fn decode_checkpoint(
    conn: &Connection,
    checkpoint_id: &str,
    stored: &str,
) -> Result<CheckpointData> {
    Ok(serde_json::from_value(decode_checkpoint_value(
        conn,
        checkpoint_id,
        stored,
    )?)?)
}

pub(super) fn migrate_checkpoint_content(conn: &Connection) -> Result<()> {
    create_content_schema(conn)?;
    // Never collect gigabytes of repeated snapshots before migrating them.
    let mut cursor = i64::MIN;
    loop {
        let row: Option<(i64, String, String)> = conn.query_row(
            "SELECT rowid, checkpoint_id, checkpoint FROM checkpoints WHERE rowid > ?1 ORDER BY rowid LIMIT 1",
            [cursor], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let Some((rowid, id, stored)) = row else {
            break;
        };
        cursor = rowid;
        let value: Value = serde_json::from_str(&stored)?;
        if value.get("storage_version").is_some() {
            decode_checkpoint(conn, &id, &stored)?;
            continue;
        }
        let encoded = encode_checkpoint(conn, &id, value)
            .with_context(|| format!("Failed to migrate checkpoint {id}"))?;
        conn.execute(
            "UPDATE checkpoints SET checkpoint = ?2 WHERE checkpoint_id = ?1",
            params![id, encoded],
        )?;
    }
    Ok(())
}
