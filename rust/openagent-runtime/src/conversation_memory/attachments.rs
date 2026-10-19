use super::*;
use crate::checkpoint::{
    validate_tool_image_positions, SerializableContent, ToolImageAttachment, ToolImageSourceKind,
    ToolResultMeta,
};
use base64::Engine;
use rig::message::{DocumentSourceKind, MimeType, ToolResultContent};

fn image_mime(image: &rig::message::Image, bytes: &[u8]) -> String {
    if let Some(media) = &image.media_type {
        return media.to_mime_type().into();
    }
    // Legacy images without media metadata must be identified from their bytes,
    // never relabelled as PNG because that happens to be the UI's old fallback.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "application/octet-stream"
    }
    .into()
}

fn store_blob(conn: &Connection, bytes: &[u8], mime: &str) -> Result<String> {
    use sha2::Digest;
    let id = format!("sha256:{:x}", sha2::Sha256::digest(bytes));
    conn.execute(
        "INSERT INTO attachment_blobs(blob_id, mime_type, data, byte_length, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(blob_id) DO NOTHING",
        params![id, mime, bytes, bytes.len() as i64, now_secs()],
    )?;
    Ok(id)
}

// Older Rig images flattened provider fields into the image object. Keep
// those fields in the durable attachment even though native Image is typed.
fn legacy_image_parameters(image: &serde_json::Value) -> Option<serde_json::Value> {
    let mut parameters = image.as_object()?.clone();
    for key in ["type", "data", "media_type", "detail", "native"] {
        parameters.remove(key);
    }
    (!parameters.is_empty()).then_some(serde_json::Value::Object(parameters))
}

fn externalize_tool_images(
    conn: &Connection,
    content: &mut Vec<ToolResultContent>,
    meta: &mut Option<ToolResultMeta>,
) -> Result<()> {
    if let Some(meta) = meta.as_ref() {
        validate_tool_image_positions(content.len(), &meta.image_attachments)?;
    }
    if !content.iter().any(|part| {
        matches!(part, ToolResultContent::Image(image)
        if matches!(image.data, DocumentSourceKind::Base64(_) | DocumentSourceKind::Raw(_)))
    }) {
        return Ok(());
    }
    if meta
        .as_ref()
        .is_some_and(|meta| !meta.image_attachments.is_empty())
    {
        bail!("Tool result mixes inline images and existing attachment positions");
    }
    let mut ordinary = Vec::new();
    let mut attachments = Vec::new();
    for (position, part) in content.iter().enumerate() {
        let ToolResultContent::Image(image) = part else {
            ordinary.push(part.clone());
            continue;
        };
        let (bytes, source_kind) = match &image.data {
            DocumentSourceKind::Base64(encoded) => (
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .context("Invalid inline tool image encoding")?,
                ToolImageSourceKind::Base64,
            ),
            DocumentSourceKind::Raw(bytes) => (bytes.clone(), ToolImageSourceKind::Raw),
            _ => {
                ordinary.push(part.clone());
                continue;
            }
        };
        let mime_type = image_mime(image, &bytes);
        let blob_id = store_blob(conn, &bytes, &mime_type)?;
        attachments.push(ToolImageAttachment {
            native: image.native.clone(),
            position,
            blob_id,
            mime_type,
            byte_length: bytes.len() as u64,
            source_kind,
            media_type: image.media_type.clone(),
            detail: image.detail.clone(),
            additional_params: None,
            data: bytes,
        });
    }
    *content = ordinary;
    meta.get_or_insert_with(ToolResultMeta::default)
        .image_attachments = attachments;
    Ok(())
}

pub(super) fn externalize_checkpoint_images(
    conn: &Connection,
    value: &mut serde_json::Value,
) -> Result<()> {
    let messages = value
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
        .context("Checkpoint messages are missing")?;
    for message in messages {
        let Some(parts) = message
            .get_mut("content")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(serde_json::Value::as_str) == Some("multimodal") {
                if let SerializableContent::Multimodal {
                    content: rig::message::UserContent::Image(image),
                } = serde_json::from_value(part.clone())?
                {
                    let mut images = vec![ToolResultContent::Image(image)];
                    let mut meta = None;
                    externalize_tool_images(conn, &mut images, &mut meta)?;
                    if let Some(mut image) =
                        meta.and_then(|meta| meta.image_attachments.into_iter().next())
                    {
                        image.additional_params =
                            part.get("content").and_then(legacy_image_parameters);
                        let object = part.as_object_mut().context("Invalid user image")?;
                        object.insert("type".into(), "image_attachment".into());
                        object.insert("image".into(), serde_json::to_value(image)?);
                        object.remove("content");
                    }
                }
                continue;
            }
            if part.get("type").and_then(serde_json::Value::as_str) != Some("tool_result") {
                continue;
            }
            let SerializableContent::ToolResult {
                mut content,
                mut meta,
                ..
            } = serde_json::from_value(part.clone())?
            else {
                unreachable!()
            };
            externalize_tool_images(conn, &mut content, &mut meta)?;
            if let Some(meta) = meta.as_mut() {
                for attachment in &mut meta.image_attachments {
                    if let Some(parameters) = part
                        .get("content")
                        .and_then(serde_json::Value::as_array)
                        .and_then(|parts| parts.get(attachment.position))
                        .and_then(legacy_image_parameters)
                    {
                        attachment.additional_params = Some(parameters);
                    }
                }
            }
            let Some(meta) = meta.filter(|meta| !meta.image_attachments.is_empty()) else {
                continue;
            };
            part["content"] = serde_json::to_value(content)?;
            let object = part.as_object_mut().context("Invalid tool result")?;
            let stored_meta = object
                .entry("meta")
                .or_insert_with(|| serde_json::json!({}));
            if stored_meta.is_null() {
                *stored_meta = serde_json::json!({});
            }
            stored_meta
                .as_object_mut()
                .context("Invalid tool result metadata")?
                .insert(
                    "image_attachments".into(),
                    serde_json::to_value(meta.image_attachments)?,
                );
        }
    }
    Ok(())
}

impl ConversationMemory {
    /// Store before emitting a reference or reducing a live tool result. Rig
    /// retains its original output; only the application snapshot is externalized.
    pub(crate) async fn externalize_tool_result_images(
        &self,
        content: &mut Vec<ToolResultContent>,
        meta: &mut Option<ToolResultMeta>,
    ) -> Result<()> {
        let mut owned_content = content.clone();
        let mut owned_meta = meta.clone();
        let db_path = self.db_path.clone();
        let (stored_content, stored_meta) = tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            conn.busy_timeout(SQLITE_MIGRATION_LOCK_TIMEOUT)?;
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            externalize_tool_images(&transaction, &mut owned_content, &mut owned_meta)?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>((owned_content, owned_meta))
        })
        .await??;
        *content = stored_content;
        *meta = stored_meta;
        Ok(())
    }
    // ─── Checkpoints ──────────────────────────────────────────────────────────

    pub async fn store_attachment_blob(&self, data: Vec<u8>, mime_type: &str) -> Result<String> {
        use sha2::Digest;

        let blob_id = format!("sha256:{:x}", sha2::Sha256::digest(&data));
        let stored_blob_id = blob_id.clone();
        let mime_type = mime_type.to_string();
        let byte_length = data.len() as i64;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO attachment_blobs
                 (blob_id, mime_type, data, byte_length, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(blob_id) DO NOTHING",
                params![stored_blob_id, mime_type, data, byte_length, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(blob_id)
    }

    pub async fn get_attachment_blob(&self, blob_id: String) -> Result<Option<Vec<u8>>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let data = conn
                .query_row(
                    "SELECT data FROM attachment_blobs WHERE blob_id = ?1",
                    params![blob_id],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?;
            if let Some(bytes) = &data {
                if load_checked_blob(&conn, &blob_id)? != *bytes {
                    bail!("Attachment preview integrity check failed");
                }
            }
            Ok::<_, anyhow::Error>(data)
        })
        .await?
    }

    pub async fn get_attachment_blob_with_mime(
        &self,
        blob_id: String,
    ) -> Result<Option<(Vec<u8>, String)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let data = conn
                .query_row(
                    "SELECT data, mime_type FROM attachment_blobs WHERE blob_id = ?1",
                    params![blob_id],
                    |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((bytes, _)) = &data {
                if load_checked_blob(&conn, &blob_id)? != *bytes {
                    bail!("Attachment preview integrity check failed");
                }
            }
            Ok::<_, anyhow::Error>(data)
        })
        .await?
    }
}
pub(super) fn hydrate_attachment_blobs(conn: &Connection, data: &mut CheckpointData) -> Result<()> {
    for content in data
        .messages
        .iter_mut()
        .flat_map(|message| message.content.iter_mut())
    {
        if let SerializableContent::ImageAttachment { image } = content {
            image.data = load_checked_blob(conn, &image.blob_id)?;
            if image.data.len() as u64 != image.byte_length {
                bail!("User image attachment length mismatch");
            }
            continue;
        }
        if let SerializableContent::ToolResult {
            content,
            meta: Some(meta),
            ..
        } = content
        {
            validate_tool_image_positions(content.len(), &meta.image_attachments)?;
            for attachment in &mut meta.image_attachments {
                let bytes = load_checked_blob(conn, &attachment.blob_id)?;
                if bytes.len() as u64 != attachment.byte_length {
                    bail!("Tool image attachment length mismatch");
                }
                attachment.data = bytes;
            }
            continue;
        }
        let crate::checkpoint::SerializableContent::Attachment {
            blob_id,
            data,
            kind,
            ..
        } = content
        else {
            continue;
        };
        let bytes = load_checked_blob(conn, blob_id)?;
        if *kind == crate::checkpoint::AttachmentKind::TextReference {
            let path =
                crate::checkpoint::text_reference_path(blob_id).map_err(anyhow::Error::msg)?;
            // Checkpoint hydration already runs on the storage blocking worker.
            std::fs::create_dir_all(
                path.parent()
                    .ok_or_else(|| anyhow::anyhow!("Invalid attachment path"))?,
            )?;
            std::fs::write(path, &bytes)?;
        }
        *data = bytes;
    }
    Ok(())
}

pub(super) fn load_checked_blob(conn: &Connection, id: &str) -> Result<Vec<u8>> {
    use sha2::Digest;
    let (bytes, length): (Vec<u8>, i64) = conn.query_row(
        "SELECT data, byte_length FROM attachment_blobs WHERE blob_id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if bytes.len() as i64 != length || format!("sha256:{:x}", sha2::Sha256::digest(&bytes)) != id {
        bail!("Attachment blob integrity check failed");
    }
    Ok(bytes)
}
