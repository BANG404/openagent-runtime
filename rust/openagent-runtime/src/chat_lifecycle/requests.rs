//! requests responsibilities for the shared chat lifecycle.

use super::*;

impl PromptCheckpointWriter {
    /// Resume from a snapshot that the command boundary has already
    /// materialized and persisted. The first provider request must extend that
    /// application stream instead of reseeding it from the narrowed Rig
    /// `(history, prompt)` projection.
    pub(crate) async fn adopt_existing_snapshot(&self) {
        self.state.lock().await.request_initialized = true;
    }

    /// Return the complete application-owned stream cache. This is the
    /// recovery base for cancellation and transport-failure terminal
    /// checkpoints; `latest_request` is intentionally only a provider
    /// projection beginning at the newest compaction boundary.
    pub(crate) async fn live_history(&self) -> Vec<rig::completion::Message> {
        let snapshot = self
            .conversation_snapshots
            .lock()
            .await
            .get(&self.conv_id)
            .cloned();
        snapshot
            .map(|snapshot| {
                messages_from_serializable(&checkpoint_agent_messages(&snapshot.messages))
            })
            .unwrap_or_default()
    }

    /// Seed the canonical in-memory checkpoint stream before Rig starts the
    /// first completion request. Stream items subsequently reduce directly
    /// into this snapshot; there is no private message stream to reconcile.
    pub(crate) async fn begin_request(
        &self,
        history: &[rig::completion::Message],
        prompt: &rig::completion::Message,
    ) {
        let should_initialize = {
            let mut state = self.state.lock().await;
            if state.request_initialized {
                false
            } else {
                state.request_initialized = true;
                true
            }
        };
        if !should_initialize {
            return;
        }

        let mut messages = history.to_vec();
        messages.push(prompt.clone());
        self.replace_snapshot_agent_messages(
            messages
                .into_iter()
                .map(|message| to_serializable(&message))
                .collect(),
            None,
        )
        .await;
    }

    /// Seed the application-owned prompt before its provider-only projection is
    /// created. This keeps slash-command source text and attachments durable
    /// even when the model receives a host-expanded instruction instead.
    pub(crate) async fn seed_initial_prompt(&self, prompt: SerializableMessage) {
        let should_initialize = {
            let mut state = self.state.lock().await;
            if state.request_initialized {
                false
            } else {
                state.request_initialized = true;
                true
            }
        };
        if !should_initialize {
            return;
        }
        let initial_display_messages = self.state.lock().await.initial_display_messages.clone();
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
            let mut prompt_record = Some(CheckpointMessage::from_provider(prompt));
            for display in initial_display_messages {
                if let Some(existing) = snapshot
                    .messages
                    .iter_mut()
                    .find(|message| message.id == display.id)
                {
                    if let Some(prompt) = prompt_record.take() {
                        existing.content = prompt.content;
                    }
                    continue;
                }
                let display_text = display.content.iter().find_map(|content| match content {
                    crate::checkpoint::SerializableContent::Text { text } => Some(text.as_str()),
                    _ => None,
                });
                if let Some(prompt) = prompt_record.as_mut().filter(|prompt| {
                    prompt.role == display.role
                        && prompt.content.iter().find_map(|content| match content {
                            crate::checkpoint::SerializableContent::Text { text } => {
                                Some(text.as_str())
                            }
                            _ => None,
                        }) == display_text
                }) {
                    prompt.apply_display(display);
                } else {
                    snapshot.messages.push(display);
                }
            }
            if let Some(prompt) = prompt_record {
                snapshot.messages.push(prompt);
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    pub(crate) async fn tag_latest_text_user(&self, tag: crate::checkpoint::AgentMessageTag) {
        let _update = self.snapshot_update_lock.lock().await;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            if let Some(message) = snapshot.messages.iter_mut().rev().find(|message| {
                message.role == "user"
                    && message.content.iter().any(|content| {
                        matches!(content, crate::checkpoint::SerializableContent::Text { .. })
                    })
            }) {
                if !message.tags.contains(&tag) {
                    message.tags.push(tag);
                }
                message.apply_builtin_plugin_policy();
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// Attach a package-owned control tag to the prompt that was just seeded.
    /// The tag has already been authenticated and namespaced by the host
    /// bridge. Keeping this operation generic lets every plugin hide its own
    /// continuation messages without adding a package-specific branch here.
    pub(crate) async fn tag_latest_text_user_with_plugin(
        &self,
        tag: String,
        user_visible: bool,
        model_visible: bool,
    ) {
        if tag.trim().is_empty() || (!user_visible && !model_visible) {
            return;
        }
        let _update = self.snapshot_update_lock.lock().await;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            if let Some(message) = snapshot.messages.iter_mut().rev().find(|message| {
                message.role == "user"
                    && message.content.iter().any(|content| {
                        matches!(content, crate::checkpoint::SerializableContent::Text { .. })
                    })
            }) {
                if !message.plugin_tags.contains(&tag) {
                    message.plugin_tags.push(tag);
                }
                message.plugin_user_visible &= user_visible;
                message.plugin_model_visible &= model_visible;
            }
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// An `ask_user` or approval interrupt is delivered to the stream as a
    /// synthetic tool result. It exists only to stop the current request: the
    /// resume command supplies the real tool result after the user responds.
    /// Keep that implementation detail out of the durable checkpoint while
    /// retaining the assistant tool call that precedes it.
    pub(crate) async fn discard_interrupt_tool_result(&self) {
        let _update = self.snapshot_update_lock.lock().await;
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let Some(snapshot) = snapshots.get_mut(&self.conv_id) else {
                return;
            };
            snapshot.messages.retain(|message| {
                !(message.role == "user" && message.content.iter().any(is_interrupt_tool_result))
            });
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
    }

    /// Materialize the reducer state as the canonical checkpoint payload
    /// before an outer chat path consumes it. This keeps interrupted turns on
    /// the same `CheckpointData` cache path as persisted recovery and terminal
    /// snapshots; provider messages are always derived from this payload.
    pub(crate) async fn snapshot_live_messages(&self, phase: CheckpointPhase) -> CheckpointData {
        let snapshot = {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots.entry(self.conv_id.clone()).or_insert_with(|| {
                tracing::warn!(
                    target: "openagent::app",
                    conversation_id = %self.conv_id,
                    branch_id = self.branch_id.as_deref().unwrap_or(""),
                    phase = ?phase,
                    reason = "missing_live_snapshot",
                    "chat snapshot recreated during terminal handoff"
                );
                CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: None,
                    flow: None,
                }
            });
            snapshot.phase = Some(phase);
            snapshot.clone()
        };
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&snapshot.messages),
        );
        snapshot
    }

    /// Restore the exact request most recently persisted by the prompt hook.
    /// Automatic retries use this instead of rebuilding the turn from the
    /// original user message, which would discard completed in-flight tool
    /// rounds.
    pub(crate) async fn latest_request(
        &self,
    ) -> Result<Option<(Vec<rig::completion::Message>, rig::completion::Message)>, String> {
        let Some(checkpoint_id) = self.latest_checkpoint_id().await else {
            return Ok(None);
        };
        let memory = self.conversation_memory.lock().await;
        let Some(cm) = memory.as_ref() else {
            return Ok(None);
        };
        let Some((_, checkpoint)) = cm
            .get_checkpoint(checkpoint_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        Ok(
            crate::checkpoint::request_for_provider_from_checkpoint_with_roles(
                &checkpoint.messages,
                &self.provider_roles,
            ),
        )
    }
}
