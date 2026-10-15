//! retry responsibilities for the shared chat lifecycle.

use super::*;

impl PromptCheckpointWriter {
    /// Identify the distinct provider request most recently persisted by the
    /// completion hook. Automatic retries reuse the same sequence, while a
    /// completed tool round advances it before the next provider request.
    pub(crate) async fn retry_request_sequence(&self) -> i64 {
        self.state.lock().await.retry_request_sequence
    }

    /// Discard an unsuccessful attempt's in-memory StreamItems before an
    /// automatic retry. The latest before-completion checkpoint is the exact
    /// event boundary from which the retry starts; no payload alignment is
    /// involved.
    pub(crate) async fn restore_latest_checkpoint_snapshot(&self) -> Result<(), String> {
        let Some(checkpoint_id) = self.latest_checkpoint_id().await else {
            return Err("Cannot restore a retry without a recovery checkpoint".to_string());
        };
        let memory = self.conversation_memory.lock().await;
        let Some(cm) = memory.as_ref() else {
            return Err("Conversation memory is not initialised".to_string());
        };
        let Some((_, checkpoint)) = cm
            .get_checkpoint(checkpoint_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Err("Retry recovery checkpoint no longer exists".to_string());
        };
        drop(memory);
        self.conversation_snapshots
            .lock()
            .await
            .insert(self.conv_id.clone(), checkpoint.clone());
        self.conversation_histories.lock().await.insert(
            self.conv_id.clone(),
            checkpoint_agent_messages(&checkpoint.messages),
        );
        Ok(())
    }

    /// Retain one failed provider attempt as durable, UI-only transcript data.
    /// Call this after restoring the request checkpoint so the failed attempt's
    /// provider-facing messages do not leak into the next request.
    ///
    /// The record repeats only the attempt output the restored snapshot does
    /// not already render: an attempt can fail after an earlier round of the
    /// same turn became durable, and repeating that output here would display
    /// it twice in the transcript and duplicate its payload.
    pub(crate) async fn append_retry_attempt(
        &self,
        items: Vec<serde_json::Value>,
        attempt: usize,
        max_attempts: usize,
        model: &str,
        error: &str,
    ) -> Result<(), String> {
        let timestamp = Self::now_ms();
        {
            let mut snapshots = self.conversation_snapshots.lock().await;
            let snapshot = snapshots.get_mut(&self.conv_id).ok_or_else(|| {
                "Cannot append a retry to an empty conversation snapshot".to_string()
            })?;
            let items = DurableTurnOutput::from_messages(&snapshot.messages).retain_absent(items);
            let persisted_items = serde_json::to_string(&vec![serde_json::json!({
                "type": "retry",
                "items": items,
                "attempt": attempt,
                "maxAttempts": max_attempts,
                "model": model,
                "error": error,
            })])
            .map_err(|error| error.to_string())?;
            snapshot.messages.push(CheckpointMessage {
                provider_state: None,
                id: uuid::Uuid::new_v4().to_string(),
                role: "assistant".to_string(),
                content: Vec::new(),
                items: Some(persisted_items),
                status: CheckpointMessageStatus::Completed,
                timestamp,
                first_token_at: None,
                completed_at: Some(timestamp),
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            });
        }
        self.persist_current_snapshot().await
    }
}

pub(super) fn take_durable_text(durable: &mut Vec<String>, item: &serde_json::Value) -> bool {
    let Some(content) = item.get("content").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(index) = durable.iter().position(|text| text == content) else {
        return false;
    };
    durable.remove(index);
    true
}

impl DurableTurnOutput {
    pub(super) fn from_messages(messages: &[CheckpointMessage]) -> Self {
        let turn_start = messages
            .iter()
            .rposition(|message| {
                message.role == "user"
                    && message
                        .content
                        .iter()
                        .any(|content| matches!(content, SerializableContent::Text { .. }))
            })
            .map_or(0, |index| index + 1);
        let mut durable = Self::default();
        for message in messages[turn_start..]
            .iter()
            .filter(|message| message.role == "assistant")
        {
            for content in &message.content {
                match content {
                    // The durable part keeps every chunk verbatim while a
                    // stream item trims the leading whitespace of the chunk
                    // that opens it.
                    SerializableContent::Text { text } => {
                        durable.texts.push(text.trim_start().to_string())
                    }
                    SerializableContent::Reasoning { text, .. } => {
                        durable.reasonings.push(text.trim_start().to_string())
                    }
                    SerializableContent::ToolUse { name, input, .. } => {
                        durable.tool_calls.push((name.clone(), input.clone()))
                    }
                    _ => {}
                }
            }
        }
        durable
    }

    /// Reduce one failed attempt's stream items to the output the turn has not
    /// persisted yet.
    pub(super) fn retain_absent(mut self, items: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        items
            .into_iter()
            .filter(|item| !self.take_covering(item))
            .collect()
    }

    /// Consume the durable entry that renders `item`, if the turn has one. One
    /// durable part covers one stream item, so the second of two identical
    /// calls still survives when the turn persisted only the first.
    fn take_covering(&mut self, item: &serde_json::Value) -> bool {
        match item.get("type").and_then(serde_json::Value::as_str) {
            Some("text") => take_durable_text(&mut self.texts, item),
            Some("thinking") => take_durable_text(&mut self.reasonings, item),
            Some("tool_call") => self.take_tool_call(item),
            _ => false,
        }
    }

    fn take_tool_call(&mut self, item: &serde_json::Value) -> bool {
        let (Some(name), Some(args)) = (
            item.get("name").and_then(serde_json::Value::as_str),
            item.get("args").and_then(serde_json::Value::as_str),
        ) else {
            return false;
        };
        // An item renders the payload the transport delivered: an object was
        // pretty-printed for display, an already-encoded string was kept as
        // it arrived. Both forms describe the provider payload the durable
        // call stored.
        let arguments = serde_json::from_str::<serde_json::Value>(args)
            .unwrap_or_else(|_| serde_json::Value::String(args.to_string()));
        let Some(index) = self.tool_calls.iter().position(|(durable_name, input)| {
            durable_name == name
                && (*input == arguments
                    || matches!(input, serde_json::Value::String(encoded) if encoded == args))
        }) else {
            return false;
        };
        self.tool_calls.remove(index);
        true
    }
}
