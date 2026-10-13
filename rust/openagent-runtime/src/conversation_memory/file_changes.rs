use super::*;

impl ConversationMemory {
    /// Estimates are derived solely from checkpoint tools; legacy snapshot rows are inert.
    pub async fn get_file_changes(&self, conv_id: String) -> Result<Vec<FileChange>> {
        self.project_file_changes(conv_id, None).await
    }

    pub(crate) async fn get_live_file_changes(
        &self,
        conv_id: String,
        checkpoint_id: String,
    ) -> Result<Vec<FileChange>> {
        self.project_file_changes(conv_id, Some(checkpoint_id))
            .await
    }

    async fn project_file_changes(
        &self,
        conv_id: String,
        live_checkpoint_id: Option<String>,
    ) -> Result<Vec<FileChange>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(db_path)?;
            let workspace: Option<String> = conn
                .query_row(
                    "SELECT workspace FROM conversations WHERE id=?1",
                    params![conv_id],
                    |row| row.get(0),
                )
                .optional()?;
            let rows = checkpoint_headers_for_conversation(&conn, &conv_id)?;
            let parents = rows
                .iter()
                .map(|(meta, _)| {
                    (
                        meta.checkpoint_id.clone(),
                        meta.parent_checkpoint_id.clone(),
                    )
                })
                .collect::<HashMap<_, _>>();
            // Live recovery checkpoints remain hidden from the conversation
            // tree, but their successful tool pairs can already update Files.
            let tips = if let Some(id) = live_checkpoint_id {
                rows.iter()
                    .filter(|(meta, _)| meta.checkpoint_id == id)
                    .map(|(meta, _)| meta.clone())
                    .collect::<Vec<_>>()
            } else {
                super::checkpoints::renderable_checkpoints_from_rows(rows.clone(), &HashMap::new())
                    .into_iter()
                    .map(|checkpoint| checkpoint.meta)
                    .collect()
            };
            let mut changes = Vec::new();
            for checkpoint in tips {
                let tip = &checkpoint.checkpoint_id;
                let Some(ancestry) = crate::file_change_projection::checkpoint_path(tip, &parents)
                else {
                    continue;
                };
                let mut messages: Vec<crate::checkpoint::CheckpointMessage> = Vec::new();
                let mut positions = HashMap::new();
                for id in &ancestry {
                    if parents.contains_key(id) {
                        let data = checkpoint_body(&conn, id)?;
                        for mut message in data.messages {
                            message.content.retain(|part| {
                                matches!(
                                    part,
                                    crate::checkpoint::SerializableContent::ToolUse { .. }
                                        | crate::checkpoint::SerializableContent::ToolResult { .. }
                                )
                            });
                            if message.content.is_empty() {
                                continue;
                            }
                            message.items = None;
                            if let Some(index) = positions.get(&message.id).copied() {
                                messages[index] = message;
                            } else {
                                positions.insert(message.id.clone(), messages.len());
                                messages.push(message);
                            }
                        }
                    }
                }
                changes.extend(crate::checkpoint_file_projection::project_messages(
                    &messages,
                    &conv_id,
                    tip,
                    &ancestry,
                    checkpoint.created_at,
                    workspace.as_deref(),
                ));
            }
            Ok::<_, anyhow::Error>(changes)
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint_file_projection::tests::operation;
    #[tokio::test]
    async fn checkpoint_inference_preserves_compacted_ancestry_and_separates_siblings() {
        let root = tempfile::tempdir().unwrap();
        let memory = ConversationMemory::try_new(root.path().to_path_buf()).unwrap();
        let base = operation(
            "create",
            "create_file",
            serde_json::json!({"path":"absent.txt","content":"base"}),
            r#"{"status":"applied"}"#,
        );
        let data = |messages| CheckpointData {
            messages,
            file_change_ids: vec![],
            phase: Some(CheckpointPhase::FinalCompleted),
            flow: None,
        };
        memory
            .create_checkpoint(
                "conv".into(),
                "root".into(),
                None,
                "{}".into(),
                &data(base.clone()),
            )
            .await
            .unwrap();
        for (id, text) in [("left", "left"), ("right", "right")] {
            let mut messages = operation(
                id,
                "edit_file",
                serde_json::json!({"path":"absent.txt","edits":[{"old_text":"base","new_text":text}]}),
                r#"{"status":"applied"}"#,
            );
            if id == "left" {
                messages.splice(0..0, base.clone());
            } // full snapshot vs compacted child
            memory
                .create_checkpoint(
                    "conv".into(),
                    id.into(),
                    Some("root".into()),
                    "{}".into(),
                    &data(messages),
                )
                .await
                .unwrap();
        }
        let changes = memory.get_file_changes("conv".into()).await.unwrap();
        assert_eq!(changes.len(), 3);
        for (id, text) in [("left", "left"), ("right", "right")] {
            let change = changes
                .iter()
                .find(|change| change.checkpoint_id == id)
                .unwrap();
            assert_eq!(
                change.projection.as_ref().unwrap().content.as_deref(),
                Some(text)
            );
            assert_eq!(
                change.projection.as_ref().unwrap().change_ids,
                vec!["root:absent.txt", &format!("{id}:absent.txt")]
            );
        }
        assert!(!root.path().join("absent.txt").exists());
    }
}
