use super::*;

pub(super) fn follow_up_suggestions_for_conversation(
    conn: &Connection,
    conv_id: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT response_message_id, suggestions
         FROM follow_up_suggestions
         WHERE conv_id = ?1",
    )?;
    let rows = stmt.query_map(params![conv_id], |row| {
        let suggestions_json: String = row.get(1)?;
        let suggestions =
            serde_json::from_str::<Vec<String>>(&suggestions_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        Ok((row.get::<_, String>(0)?, suggestions))
    })?;
    rows.collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(Into::into)
}

impl ConversationMemory {
    pub async fn save_follow_up_suggestions(
        &self,
        conv_id: String,
        response_message_id: String,
        suggestions: Vec<String>,
    ) -> Result<()> {
        if suggestions.len() != 3 {
            bail!("Follow-up suggestions must contain exactly three items");
        }
        let mut unique = HashSet::new();
        for suggestion in &suggestions {
            if suggestion.is_empty()
                || suggestion.chars().count() > 120
                || suggestion.contains(['\n', '\r'])
                || !unique.insert(suggestion.to_lowercase())
            {
                bail!("Follow-up suggestions contain an invalid item");
            }
        }
        let suggestions_json = serde_json::to_string(&suggestions)?;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let changed = conn.execute(
                "INSERT INTO follow_up_suggestions
                     (conv_id, response_message_id, suggestions, created_at)
                 SELECT ?1, ?2, ?3, ?4
                 WHERE EXISTS (SELECT 1 FROM conversations WHERE id = ?1)
                 ON CONFLICT(response_message_id) DO UPDATE SET
                     conv_id = excluded.conv_id,
                     suggestions = excluded.suggestions,
                     created_at = excluded.created_at",
                params![conv_id, response_message_id, suggestions_json, now_secs()],
            )?;
            if changed == 0 {
                bail!("Conversation no longer exists");
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn get_new_conversation_suggestions(
        &self,
        workspace: String,
        language: String,
    ) -> Result<Vec<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let suggestions = conn
                .query_row(
                    "SELECT suggestions FROM new_conversation_suggestions
                     WHERE workspace = ?1 AND language = ?2",
                    params![workspace, language],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(|value| serde_json::from_str::<Vec<String>>(&value))
                .transpose()?;
            Ok::<_, anyhow::Error>(suggestions.unwrap_or_default())
        })
        .await?
    }

    pub async fn save_new_conversation_suggestions(
        &self,
        workspace: String,
        language: String,
        suggestions: Vec<String>,
    ) -> Result<()> {
        if suggestions.len() != 3 {
            bail!("New-conversation suggestions must contain exactly three items");
        }
        let mut unique = HashSet::new();
        for suggestion in &suggestions {
            if suggestion.is_empty()
                || suggestion.chars().count() > 120
                || suggestion.contains(['\n', '\r'])
                || !unique.insert(suggestion.to_lowercase())
            {
                bail!("New-conversation suggestions contain an invalid item");
            }
        }
        let suggestions_json = serde_json::to_string(&suggestions)?;
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO new_conversation_suggestions
                     (workspace, language, suggestions, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(workspace, language) DO UPDATE SET
                     suggestions = excluded.suggestions,
                     updated_at = excluded.updated_at",
                params![workspace, language, suggestions_json, now_secs()],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
