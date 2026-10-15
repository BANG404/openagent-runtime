//! persistence responsibilities for the shared chat lifecycle.

use super::*;

impl PromptCheckpointWriter {
    pub(crate) async fn latest_checkpoint_id(&self) -> Option<String> {
        self.state.lock().await.parent_checkpoint_id.clone()
    }
}

impl PromptCheckpointWriter {
    pub(crate) async fn persist(
        &self,
        _prompt: &rig::completion::Message,
        _history: &[rig::completion::Message],
    ) -> Result<(), String> {
        self.persist_current_snapshot().await
    }

    /// Persist the current canonical snapshot without reconstructing provider
    /// messages. Long-running checkpoint-owned tools use this after updating
    /// Flow state so recovery does not depend on the tool eventually returning.
    pub(crate) async fn persist_current_snapshot(&self) -> Result<(), String> {
        let snapshot = self
            .conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .cloned()
            .ok_or_else(|| "Cannot persist an empty conversation snapshot".to_string())?;
        let request_fingerprint = serde_json::to_string(&(
            checkpoint_agent_messages(&snapshot.messages),
            &snapshot.file_change_ids,
            &snapshot.flow,
        ))
        .map_err(|error| error.to_string())?;
        let checkpoint_fingerprint = serde_json::to_string(&(
            &snapshot.messages,
            &snapshot.file_change_ids,
            &snapshot.flow,
        ))
        .map_err(|error| error.to_string())?;

        {
            let mut state = self.state.lock().await;
            if state.retry_request_fingerprint.as_deref() != Some(request_fingerprint.as_str()) {
                state.retry_request_sequence += 1;
                state.retry_request_fingerprint = Some(request_fingerprint);
            }
        }

        let (checkpoint_id, parent_checkpoint_id) = {
            let state = self.state.lock().await;
            // Retries can re-enter with the same request state. It is already
            // durable, so do not add duplicate internal checkpoints.
            if state.last_fingerprint.as_deref() == Some(checkpoint_fingerprint.as_str()) {
                return Ok(());
            }
            (
                uuid::Uuid::new_v4().to_string(),
                state.parent_checkpoint_id.clone(),
            )
        };

        let step = snapshot
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count() as i64;
        let metadata_json = serde_json::to_string(&CheckpointMetadataFields {
            step,
            tools_used: Vec::new(),
            turn: checkpoint_turn_metadata(
                &snapshot.messages,
                self.turn_response_message_id
                    .as_deref()
                    .or(self.assistant_message_id.as_deref()),
                CheckpointPhase::BeforeCompletion,
                Self::now_ms(),
            ),
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
        let data = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot persist an empty conversation snapshot".to_string())?;
            snapshot.phase = Some(CheckpointPhase::BeforeCompletion);
            snapshot.clone()
        };

        let memory = self.conversation_memory.lock().await;
        // Conversation persistence is optional during application setup. Keep
        // the existing no-memory behaviour rather than blocking chat startup.
        let Some(cm) = memory.as_ref() else {
            return Ok(());
        };
        cm.create_checkpoint(
            self.conv_id.clone(),
            checkpoint_id.clone(),
            parent_checkpoint_id,
            metadata_json,
            &data,
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut state = self.state.lock().await;
        state.unpersisted_compaction_message_id = None;
        state.parent_checkpoint_id = Some(checkpoint_id);
        state.last_fingerprint = Some(checkpoint_fingerprint);
        Ok(())
    }

    /// Persist long-running tool progress and make that recovery point the
    /// selected branch tip immediately. This is intentionally separate from
    /// ordinary before-completion checkpoints, which are selected by the
    /// terminal chat path.
    pub(crate) async fn persist_current_snapshot_and_select(&self) -> Result<(), String> {
        self.persist_current_snapshot().await?;
        let Some(checkpoint_id) = self.latest_checkpoint_id().await else {
            return Ok(());
        };
        let memory = self.conversation_memory.lock().await;
        let Some(memory) = memory.as_ref() else {
            return Ok(());
        };
        if let Some(branch_id) = self.branch_id.as_ref() {
            memory
                .set_branch_head(branch_id.clone(), checkpoint_id.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        if self.select_active_tip {
            memory
                .set_active_branch_tip(self.conv_id.clone(), checkpoint_id)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Persist the canonical application snapshot for every terminal phase.
    /// Stream completion, cancellation, failure, and interruption all use this
    /// path; provider-returned histories are never merged into the snapshot.
    pub(crate) async fn persist_terminal_snapshot(
        &self,
        phase: CheckpointPhase,
        failure_reason: Option<String>,
        file_change_ids: Vec<String>,
        tools_used: Vec<String>,
    ) -> Result<(String, CheckpointData, i64), String> {
        let _update = self.snapshot_update_lock.lock().await;
        let completed_at = Self::now_ms();
        let data = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot persist an empty conversation snapshot".to_string())?;
            snapshot.file_change_ids.extend(file_change_ids);
            if phase == CheckpointPhase::FinalCancelled {
                finalize_cancelled_checkpoint(snapshot, completed_at);
            } else {
                snapshot.phase = Some(phase);
            }
            let runtime_content = match phase {
                CheckpointPhase::FinalFailed => {
                    Some(crate::checkpoint::SerializableContent::RuntimeError {
                        reason: failure_reason
                            .unwrap_or_else(|| "The agent run failed.".to_string()),
                    })
                }
                CheckpointPhase::FinalCancelled => None,
                _ => None,
            };
            if let Some(content) = runtime_content {
                snapshot.messages.push(CheckpointMessage {
                    provider_state: None,
                    id: uuid::Uuid::new_v4().to_string(),
                    role: "assistant".to_string(),
                    content: vec![content],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp: completed_at,
                    first_token_at: None,
                    completed_at: None,
                    tags: Vec::new(),
                    plugin_tags: Vec::new(),
                    plugin_user_visible: true,
                    plugin_model_visible: true,
                    metadata: None,
                });
            }
            if phase != CheckpointPhase::Interrupted {
                if let Some(assistant) = snapshot
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == "assistant")
                {
                    assistant.completed_at = Some(completed_at);
                }
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&data.messages),
        );
        let step = data
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count() as i64;
        let parent_checkpoint_id = self.state.lock().await.parent_checkpoint_id.clone();
        if data.messages.is_empty() {
            tracing::warn!(
                target: "openagent::app",
                conversation_id = %self.conv_id,
                branch_id = self.branch_id.as_deref().unwrap_or(""),
                parent_checkpoint_id = parent_checkpoint_id.as_deref().unwrap_or(""),
                phase = ?phase,
                tool_count = tools_used.len(),
                reason = "empty_terminal_snapshot",
                "chat terminal snapshot has no messages"
            );
        }
        let metadata_json = serde_json::to_string(&CheckpointMetadataFields {
            step,
            tools_used,
            turn: checkpoint_turn_metadata(
                &data.messages,
                self.turn_response_message_id
                    .as_deref()
                    .or(self.assistant_message_id.as_deref()),
                phase,
                completed_at,
            ),
            ..Default::default()
        })
        .map_err(|error| error.to_string())?;
        let checkpoint_id = uuid::Uuid::new_v4().to_string();
        let memory = self.conversation_memory.lock().await;
        if let Some(cm) = memory.as_ref() {
            cm.create_checkpoint(
                self.conv_id.clone(),
                checkpoint_id.clone(),
                parent_checkpoint_id,
                metadata_json,
                &data,
            )
            .await
            .map_err(|error| error.to_string())?;
            self.state.lock().await.unpersisted_compaction_message_id = None;
        }
        let mut state = self.state.lock().await;
        state.parent_checkpoint_id = Some(checkpoint_id.clone());
        tracing::info!(
            target: "openagent::app",
            conversation_id = %self.conv_id,
            branch_id = self.branch_id.as_deref().unwrap_or(""),
            checkpoint_id = %checkpoint_id,
            phase = ?phase,
            message_count = data.messages.len(),
            user_message_count = step,
            assistant_message_count = data.messages.iter().filter(|message| message.role == "assistant").count(),
            "chat terminal snapshot persisted"
        );
        Ok((checkpoint_id, data, step))
    }
}
