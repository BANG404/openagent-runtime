use super::*;

impl ConversationMemory {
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
        let crate::checkpoint::SerializableContent::Attachment { blob_id, data, .. } = content
        else {
            continue;
        };
        let bytes = conn.query_row(
            "SELECT data FROM attachment_blobs WHERE blob_id = ?1",
            params![blob_id.as_str()],
            |row| row.get::<_, Vec<u8>>(0),
        )?;
        *data = bytes;
    }
    Ok(())
}
