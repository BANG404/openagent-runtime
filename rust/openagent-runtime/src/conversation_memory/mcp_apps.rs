use super::*;

impl ConversationMemory {
    pub async fn get_mcp_app_widget_state(
        &self,
        state_key: String,
    ) -> Result<Option<serde_json::Value>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let value = conn
                .query_row(
                    "SELECT widget_state FROM mcp_app_state WHERE state_key = ?1",
                    params![state_key],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(|value| serde_json::from_str(&value))
                .transpose()?;
            Ok::<_, anyhow::Error>(value)
        })
        .await?
    }

    pub async fn set_mcp_app_widget_state(
        &self,
        state_key: String,
        conversation_id: Option<String>,
        widget_state: serde_json::Value,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        let widget_state = serde_json::to_string(&widget_state)?;
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            conn.execute(
                "INSERT INTO mcp_app_state
                 (state_key, conversation_id, widget_state, model_context, updated_at)
                 VALUES (?1, ?2, ?3, NULL, ?4)
                 ON CONFLICT(state_key) DO UPDATE SET
                   conversation_id = excluded.conversation_id,
                   widget_state = excluded.widget_state,
                   updated_at = excluded.updated_at",
                params![state_key, conversation_id, widget_state, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn set_mcp_app_model_context(
        &self,
        conversation_id: String,
        model_context: serde_json::Value,
    ) -> Result<()> {
        let db_path = self.db_path.clone();
        let model_context = serde_json::to_string(&model_context)?;
        let state_key = format!("model-context:{conversation_id}");
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            conn.execute(
                "INSERT INTO mcp_app_state
                 (state_key, conversation_id, widget_state, model_context, updated_at)
                 VALUES (?1, ?2, NULL, ?3, ?4)
                 ON CONFLICT(state_key) DO UPDATE SET
                   conversation_id = excluded.conversation_id,
                   model_context = excluded.model_context,
                   updated_at = excluded.updated_at",
                params![state_key, conversation_id, model_context, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn take_mcp_app_model_context(
        &self,
        conversation_id: String,
    ) -> Result<Option<serde_json::Value>> {
        let db_path = self.db_path.clone();
        let state_key = format!("model-context:{conversation_id}");
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open(db_path)?;
            let transaction = conn.transaction()?;
            let value = transaction
                .query_row(
                    "SELECT model_context FROM mcp_app_state WHERE state_key = ?1",
                    params![state_key],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(|value| serde_json::from_str(&value))
                .transpose()?;
            transaction.execute(
                "DELETE FROM mcp_app_state WHERE state_key = ?1",
                params![state_key],
            )?;
            transaction.commit()?;
            Ok::<_, anyhow::Error>(value)
        })
        .await?
    }
}
