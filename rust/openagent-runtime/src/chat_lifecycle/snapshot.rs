//! snapshot responsibilities for the shared chat lifecycle.

use super::*;

impl PromptCheckpointWriter {
    pub(crate) async fn append_authored_input(
        &self,
        id: String,
        message: SerializableMessage,
    ) -> Option<CheckpointMessage> {
        let _update = self.snapshot_update_lock.lock().await;
        let mut snapshots = self.conversation_snapshots.lock().await;
        let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
            return None;
        };
        if snapshot.messages.iter().any(|message| message.id == id) {
            return None;
        }
        let mut record = CheckpointMessage::from_provider(message);
        record.id = id;
        record.timestamp = Self::now_ms();
        snapshot.messages.push(record.clone());
        let history = checkpoint_agent_messages(&snapshot.messages);
        drop(snapshots);
        self.conversation_histories
            .lock()
            .await
            .insert(self.conv_id.clone(), history);
        Some(record)
    }

    /// Rig rejected this attempt. Keep hook messages and earlier committed
    /// rounds, and remove only assistant output since its dispatch boundary.
    pub(crate) async fn discard_model_response(&self) {
        let _update = self.snapshot_update_lock.lock().await;
        let start = self.state.lock().await.model_response_start;
        let messages = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            let mut index = 0;
            snapshot.messages.retain(|message| {
                let retain = index < start || message.role != "assistant";
                index += 1;
                retain
            });
            checkpoint_agent_messages(&snapshot.messages)
        };
        self.conversation_histories
            .lock()
            .await
            .insert(self.conv_id.clone(), messages);
    }

    pub(crate) async fn begin_model_response(&self) {
        let _update = self.snapshot_update_lock.lock().await;
        let start = self
            .conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .map_or(0, |snapshot| snapshot.messages.len());
        self.state.lock().await.model_response_start = start;
    }

    /// Replace only this attempt's provisional assistant record at the model
    /// outcome boundary. The decoded envelope preserves native item order and
    /// provenance; committed tool stream events then update presentation only.
    pub(crate) async fn attach_provider_response(
        &self,
        response: &rig::completion::CompletionResponse,
    ) {
        let Some(message) = response.message() else {
            return;
        };
        let serialized = to_serializable(&message);
        let incoming = CheckpointMessage::from_provider(serialized);
        let _update = self.snapshot_update_lock.lock().await;
        let start = self.state.lock().await.model_response_start;
        let mut snapshots = self.conversation_snapshots.lock().await;
        let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
            return;
        };
        if let Some(current) = snapshot
            .messages
            .iter_mut()
            .skip(start)
            .find(|message| message.role == "assistant")
        {
            current.content = incoming.content;
            current.provider_state = incoming.provider_state;
        } else {
            let mut incoming = incoming;
            incoming.timestamp = Self::now_ms();
            incoming.first_token_at = Some(incoming.timestamp);
            if let Some(id) = &self.assistant_message_id {
                if !snapshot.messages.iter().any(|message| &message.id == id) {
                    incoming.id = id.clone();
                }
            }
            snapshot.messages.push(incoming);
        }
        let messages = checkpoint_agent_messages(&snapshot.messages);
        drop(snapshots);
        self.conversation_histories
            .lock()
            .await
            .insert(self.conv_id.clone(), messages);
    }

    pub(crate) async fn prepare_tool_result_images(
        &self,
        content: &mut Vec<rig::message::ToolResultContent>,
        meta: &mut Option<crate::checkpoint::ToolResultMeta>,
    ) -> Result<(), String> {
        let memory = self.conversation_memory.lock().await.clone();
        if let Some(memory) = memory {
            memory
                .externalize_tool_result_images(content, meta)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
    pub(super) async fn snapshot_agent_messages(&self) -> Vec<SerializableMessage> {
        self.conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
            .unwrap_or_default()
    }

    pub(super) async fn replace_snapshot_agent_messages(
        &self,
        messages: Vec<SerializableMessage>,
        phase: Option<CheckpointPhase>,
    ) -> CheckpointData {
        let initial_display_messages = self.state.lock().await.initial_display_messages.clone();
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let previous = snapshots.get(&self.conv_id).cloned();
            let mut display_messages: Vec<CheckpointMessage> = previous
                .as_ref()
                .map(|snapshot| {
                    snapshot
                        .messages
                        .iter()
                        .filter(|message| message.timestamp > 0)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for display in initial_display_messages {
                if !display_messages
                    .iter()
                    .any(|existing| existing.id == display.id)
                {
                    display_messages.push(display);
                }
            }
            let snapshot = CheckpointData {
                messages: unify_checkpoint_messages(
                    messages.clone(),
                    display_messages,
                    previous
                        .as_ref()
                        .map(|snapshot| snapshot.messages.as_slice())
                        .unwrap_or(&[]),
                ),
                file_change_ids: previous
                    .as_ref()
                    .map(|snapshot| snapshot.file_change_ids.clone())
                    .unwrap_or_default(),
                phase: phase.or_else(|| previous.as_ref().and_then(|snapshot| snapshot.phase)),
                flow: previous.and_then(|snapshot| snapshot.flow),
            };
            snapshots.insert(self.conv_id.clone(), snapshot.clone());
            snapshot
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        snapshot
    }

    /// Record the assistant `ToolUse` for a call the turn could not dispatch.
    ///
    /// Rig rejects the call before its tool-call stream item exists, so the
    /// reducer replays it here when the synthetic result arrives. A result
    /// without its call is unprojectable, so the pair is written together
    /// through [`Self::append_unavailable_tool_call`] and the ordinary result
    /// append that follows it.
    pub(crate) async fn append_unavailable_tool_call(&self, call: &UnavailableToolCall) {
        self.append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::ToolUse {
                id: call.tool_use_id.clone(),
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                signature: call.signature.clone(),
                additional_params: call.additional_params.clone(),
            }],
            tag: None,
        })
        .await;
    }

    /// Reduce a streaming item into the active assistant/user message instead
    /// of turning each transport chunk into an application message.
    pub(crate) async fn append_stream_message(&self, message: SerializableMessage) {
        let _update = self.snapshot_update_lock.lock().await;
        let assistant_has_response = matches!(
            &message,
            SerializableMessage::Assistant { content, .. }
                if content.iter().any(is_observable_model_response)
        );
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot =
                snapshots
                    .entry(self.conv_id.clone())
                    .or_insert_with(|| CheckpointData {
                        messages: Vec::new(),
                        file_change_ids: Vec::new(),
                        phase: None,
                        flow: None,
                    });
            let is_assistant = matches!(&message, SerializableMessage::Assistant { .. });
            let previous_len = snapshot.messages.len();
            append_serializable_message(&mut snapshot.messages, message);
            if is_assistant && snapshot.messages.len() > previous_len {
                if let Some(assistant_message_id) = self.assistant_message_id.as_ref() {
                    if !snapshot
                        .messages
                        .iter()
                        .take(previous_len)
                        .any(|message| message.id == *assistant_message_id)
                    {
                        snapshot
                            .messages
                            .last_mut()
                            .expect("a newly appended assistant message")
                            .id = assistant_message_id.clone();
                    }
                }
            }
            if is_assistant {
                if let Some(assistant) = snapshot
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == "assistant")
                {
                    let now = Self::now_ms();
                    if assistant.timestamp == 0 {
                        assistant.timestamp = now;
                    }
                    if assistant_has_response && assistant.first_token_at.is_none() {
                        assistant.first_token_at = Some(now);
                    }
                }
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// Persist a policy-validated plugin lifecycle message in the canonical
    /// checkpoint stream. External plugin messages use the provider's user
    /// role so every host can project them through the common user-message
    /// surface while `plugin_tags` preserves ownership and audience policy.
    pub(crate) async fn append_plugin_message(
        &self,
        text: String,
        tag: String,
        user_visible: bool,
        model_visible: bool,
    ) {
        if !user_visible && !model_visible {
            return;
        }
        let _update = self.snapshot_update_lock.lock().await;
        let timestamp = Self::now_ms();
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot =
                snapshots
                    .entry(self.conv_id.clone())
                    .or_insert_with(|| CheckpointData {
                        messages: Vec::new(),
                        file_change_ids: Vec::new(),
                        phase: None,
                        flow: None,
                    });
            if user_visible && !model_visible {
                let plugin_id = tag.split(':').nth(1).unwrap_or_default().to_string();
                snapshot.messages.push(crate::conversation_ui::ui_message(
                    uuid::Uuid::new_v4().to_string(),
                    crate::conversation_ui::ConversationUi::notice(plugin_id, text),
                    timestamp,
                ));
            } else {
                snapshot.messages.push(CheckpointMessage {
                    provider_state: None,
                    id: uuid::Uuid::new_v4().to_string(),
                    role: "user".to_string(),
                    content: vec![SerializableContent::Text { text }],
                    items: None,
                    status: CheckpointMessageStatus::Completed,
                    timestamp,
                    first_token_at: None,
                    completed_at: Some(timestamp),
                    tags: Vec::new(),
                    plugin_tags: vec![tag],
                    plugin_user_visible: user_visible,
                    plugin_model_visible: model_visible,
                    metadata: None,
                });
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }
}

impl PromptCheckpointWriter {
    pub(crate) async fn set_conversation_ui(
        &self,
        branch_id: &str,
        id: String,
        ui: crate::conversation_ui::ConversationUi,
    ) -> Result<String, String> {
        if self.branch_id.as_deref() != Some(branch_id) {
            return Err("Conversation UI targets a different active branch".into());
        }
        let _update = self.snapshot_update_lock.lock().await;
        {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&self.conv_id)
                .ok_or_else(|| "Conversation snapshot is not ready".to_string())?;
            if snapshot.phase.is_some_and(|phase| {
                matches!(
                    phase,
                    CheckpointPhase::FinalCompleted
                        | CheckpointPhase::FinalCancelled
                        | CheckpointPhase::FinalFailed
                        | CheckpointPhase::Interrupted
                )
            }) {
                return Err("Conversation turn is finishing; retry the UI update".into());
            }
            crate::conversation_ui::set_ui_message(&mut snapshot.messages, id, ui, Self::now_ms())?;
        }
        self.persist_current_snapshot_and_select().await?;
        self.latest_checkpoint_id()
            .await
            .ok_or_else(|| "Conversation storage is unavailable".into())
    }
}
