//! compaction responsibilities for the shared chat lifecycle.

use super::*;

impl PromptCheckpointWriter {
    /// A completed request needs no replay. Keep its original user input and
    /// answer in the durable transcript, with only the summary in future context.
    pub(crate) async fn persist_completed_compaction(
        &self,
        summary: &rig::completion::Message,
    ) -> Result<(), String> {
        let _update = self.snapshot_update_lock.lock().await;
        let mut boundary = to_serializable(summary);
        if !crate::checkpoint::is_context_compaction_boundary(&boundary) {
            return Err("Completed compaction did not contain a summary boundary".into());
        }
        boundary.set_tag(crate::checkpoint::AgentMessageTag::ContextCompaction);
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot compact an empty application snapshot".to_string())?;
            append_serializable_message(&mut snapshot.messages, boundary);
            snapshot.clone()
        };
        self.state.lock().await.unpersisted_compaction_message_id =
            snapshot.messages.last().map(|message| message.id.clone());
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        self.persist_current_snapshot().await
    }

    pub(crate) async fn stage_compaction(
        &self,
        prompt: &rig::completion::Message,
        history: &[Arc<rig::completion::Message>],
    ) {
        self.state.lock().await.pending_compaction = Some((
            history
                .iter()
                .map(|message| message.as_ref().clone())
                .collect(),
            prompt.clone(),
        ));
    }

    pub(crate) async fn take_staged_compaction(
        &self,
    ) -> Option<(Vec<rig::completion::Message>, rig::completion::Message)> {
        self.state.lock().await.pending_compaction.take()
    }

    /// Return the user-authored prompt to replay after an in-flight context
    /// compaction. Rig represents tool results with the user role, so the
    /// current provider prompt cannot be used for this purpose when a tool
    /// loop is being resumed.
    pub(crate) async fn latest_text_user_prompt(&self) -> Option<rig::completion::Message> {
        latest_text_user_prompt(&self.snapshot_agent_messages().await, &self.provider_roles)
    }

    pub(crate) async fn persist_compacted(
        &self,
        replayed_prompt: &rig::completion::Message,
        full_history_and_summary: &[rig::completion::Message],
    ) -> Result<(), String> {
        let _update = self.snapshot_update_lock.lock().await;
        let summary = full_history_and_summary
            .iter()
            .rev()
            .map(to_serializable)
            .find(crate::checkpoint::is_context_compaction_boundary)
            .ok_or_else(|| "Compacted history did not contain a user boundary".to_string())?;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Cannot compact an empty application snapshot".to_string())?;
            let replay_content = snapshot
                .messages
                .iter()
                .rev()
                .find(|message| {
                    message.role == "user"
                        && message.content.iter().any(|content| {
                            matches!(content, crate::checkpoint::SerializableContent::Text { .. })
                        })
                })
                .map(|message| message.content.clone())
                .ok_or_else(|| {
                    "Compaction snapshot did not contain a textual user prompt".to_string()
                })?;
            let boundary = crate::checkpoint::merge_context_compaction_with_prompt(
                summary,
                SerializableMessage::User {
                    content: replay_content,
                    tag: None,
                },
            )
            .ok_or_else(|| "Compaction boundary was not a user message".to_string())?;
            append_serializable_message(&mut snapshot.messages, boundary);
            snapshot.clone()
        };
        self.state.lock().await.unpersisted_compaction_message_id =
            snapshot.messages.last().map(|message| message.id.clone());
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        self.persist(replayed_prompt, full_history_and_summary)
            .await?;
        Ok(())
    }
}
