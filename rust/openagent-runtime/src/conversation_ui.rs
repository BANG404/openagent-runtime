//! Versioned, provider-independent conversation components.

use crate::chat_lifecycle::PromptCheckpointWriter;
use crate::checkpoint::{CheckpointMessage, CheckpointMessageStatus, SerializableContent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const CONVERSATION_UI_VERSION: u32 = 1;
const MAX_UI_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConversationUiComponent {
    pub id: String,
    pub version: u32,
    pub title: String,
    pub entry: String,
}

pub(crate) fn parse_components(
    value: Option<&Value>,
    plugin: &str,
    warnings: &mut Vec<String>,
) -> Vec<ConversationUiComponent> {
    let Some(value) = value else {
        return Vec::new();
    };
    let Some(entries) = value.as_array() else {
        warnings.push("Disabled conversation UI: ui_components must be an array".into());
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    entries.iter().enumerate().filter_map(|(index, entry)| {
        let Ok(mut component) = serde_json::from_value::<ConversationUiComponent>(entry.clone()) else {
            warnings.push(format!("Skipped conversation UI component {index}: invalid fields"));
            return None;
        };
        if !crate::agent_plugins::is_plugin_name(&component.id)
            || component.version != CONVERSATION_UI_VERSION
            || component.title.trim().is_empty()
            || !crate::agent_plugins::component_path(&component.entry)
            || !matches!(std::path::Path::new(&component.entry).extension().and_then(|value| value.to_str()), Some("html" | "htm"))
            || !seen.insert(component.id.clone())
        {
            warnings.push(format!("Skipped conversation UI component {index}: invalid id, version, title or entry"));
            return None;
        }
        component.id = format!("plugin:{plugin}:{}", component.id);
        Some(component)
    }).collect()
}

/// A component's durable state. Executable code and bridge credentials are
/// never checkpoint data. Unknown versions/components retain their fallback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationUi {
    pub version: u32,
    pub component: String,
    pub props: Value,
    pub fallback: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    /// Validated package-relative document, absent for built-in components.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

impl ConversationUi {
    pub(crate) fn compaction() -> Self {
        Self {
            version: CONVERSATION_UI_VERSION,
            component: "builtin.divider".into(),
            props: json!({ "label_key": "compactionCompleted", "tone": "neutral" }),
            fallback: "Context compacted".into(),
            plugin_id: None,
            entry: None,
        }
    }

    pub(crate) fn notice(plugin_id: String, text: String) -> Self {
        Self {
            version: CONVERSATION_UI_VERSION,
            component: "builtin.notice".into(),
            props: json!({ "text": text }),
            fallback: text,
            plugin_id: Some(plugin_id),
            entry: None,
        }
    }

    pub(crate) fn validate_shape(&self) -> Result<(), String> {
        if self.version != CONVERSATION_UI_VERSION {
            return Err("Unsupported conversation UI version".into());
        }
        if !self.props.is_object() || self.fallback.trim().is_empty() {
            return Err("Conversation UI requires object props and a text fallback".into());
        }
        if self.fallback.len() > 4096
            || serde_json::to_vec(self)
                .map_err(|error| error.to_string())?
                .len()
                > MAX_UI_BYTES
        {
            return Err("Conversation UI exceeds its size limit".into());
        }
        if matches!(
            self.component.as_str(),
            "builtin.divider" | "builtin.notice"
        ) {
            let allowed: &[&str] = if self.component == "builtin.divider" {
                &["title", "detail", "tone"]
            } else {
                &["title", "text", "tone"]
            };
            let props = self.props.as_object().unwrap();
            if props
                .iter()
                .any(|(key, value)| !allowed.contains(&key.as_str()) || !value.is_string())
                || props
                    .get("tone")
                    .is_some_and(|tone| !matches!(tone.as_str(), Some("neutral" | "danger")))
                || self.entry.is_some()
            {
                return Err("Invalid built-in conversation UI props".into());
            }
        }
        Ok(())
    }
}

pub(crate) fn ui_message(id: String, ui: ConversationUi, timestamp: i64) -> CheckpointMessage {
    CheckpointMessage {
        provider_state: None,
        id,
        role: "ui".into(),
        content: vec![SerializableContent::Ui { ui }],
        items: None,
        status: CheckpointMessageStatus::Completed,
        timestamp,
        first_token_at: None,
        completed_at: Some(timestamp),
        tags: Vec::new(),
        plugin_tags: Vec::new(),
        plugin_user_visible: true,
        plugin_model_visible: false,
        metadata: None,
    }
}

/// Update only a UI record owned by the caller, preserving its timeline slot.
pub(crate) fn set_ui_message(
    messages: &mut Vec<CheckpointMessage>,
    id: String,
    ui: ConversationUi,
    timestamp: i64,
) -> Result<(), String> {
    if let Some(message) = messages.iter_mut().find(|message| message.id == id) {
        if message.role != "ui"
            || !matches!(message.content.as_slice(), [SerializableContent::Ui { ui: previous }]
                if previous.plugin_id == ui.plugin_id && previous.component == ui.component && previous.version == ui.version)
        {
            return Err("Conversation UI record belongs to another owner".into());
        }
        message.content = vec![SerializableContent::Ui { ui }];
        message.completed_at = Some(timestamp);
    } else {
        messages.push(ui_message(id, ui, timestamp));
    }
    Ok(())
}

/// Normalize supported older records once at the durable boundary. IDs and
/// model context remain stable; loading never rewrites the database in place.
pub(crate) fn normalize_legacy_ui(messages: &mut Vec<CheckpointMessage>) {
    let mut normalized: Vec<CheckpointMessage> = Vec::with_capacity(messages.len());
    for mut message in messages.drain(..) {
        if message.role == "user"
            && message.plugin_user_visible
            && !message.plugin_model_visible
            && !message.plugin_tags.is_empty()
        {
            let plugin = message.plugin_tags[0].split(':').nth(1).unwrap_or_default();
            let text = crate::checkpoint::checkpoint_message_text(&message.content);
            message.role = "ui".into();
            message.content = vec![SerializableContent::Ui {
                ui: ConversationUi::notice(plugin.to_string(), text),
            }];
        }
        let tagged = message
            .tags
            .contains(&crate::checkpoint::AgentMessageTag::ContextCompaction);
        let legacy_replay = message.role == "user"
            && normalized.last().is_some_and(|previous| {
                previous.role == "system"
                    && previous
                        .tags
                        .contains(&crate::checkpoint::AgentMessageTag::ContextCompaction)
            });
        if tagged && matches!(message.role.as_str(), "system" | "user") && !legacy_replay
            && !normalized.last().is_some_and(|previous| matches!(previous.content.as_slice(),
                [SerializableContent::Ui { ui }] if ui.component == "builtin.divider"
                    && ui.props.get("label_key").and_then(Value::as_str) == Some("compactionCompleted"))) {
            normalized.push(ui_message(format!("ui:compaction:{}", message.id), ConversationUi::compaction(), message.timestamp));
        }
        normalized.push(message);
    }
    *messages = normalized;
}

pub(crate) type ActiveUiWriters = Arc<Mutex<HashMap<String, (String, PromptCheckpointWriter)>>>;

/// Keep external UI writes on the active turn's ordinary checkpoint writer.
pub(crate) struct ActiveUiWriter {
    writers: ActiveUiWriters,
    conv_id: String,
    token: String,
}

impl ActiveUiWriter {
    pub(crate) fn register(
        writers: ActiveUiWriters,
        conv_id: String,
        writer: PromptCheckpointWriter,
    ) -> Self {
        let token = uuid::Uuid::new_v4().to_string();
        writers
            .lock()
            .unwrap()
            .insert(conv_id.clone(), (token.clone(), writer));
        Self {
            writers,
            conv_id,
            token,
        }
    }
}

impl Drop for ActiveUiWriter {
    fn drop(&mut self) {
        let mut writers = self.writers.lock().unwrap();
        if writers
            .get(&self.conv_id)
            .is_some_and(|(token, _)| token == &self.token)
        {
            writers.remove(&self.conv_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::{checkpoint_agent_messages, CheckpointData};

    #[test]
    fn ui_round_trip_and_updates_do_not_enter_provider_history() {
        let mut messages = Vec::new();
        let ui = ConversationUi::notice("demo".into(), "Ready".into());
        set_ui_message(&mut messages, "stable".into(), ui.clone(), 1).unwrap();
        set_ui_message(
            &mut messages,
            "stable".into(),
            ConversationUi::notice("demo".into(), "Done".into()),
            2,
        )
        .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, 1);
        assert!(set_ui_message(
            &mut messages,
            "stable".into(),
            ConversationUi::notice("other".into(), "Forged".into()),
            3
        )
        .is_err());
        let data = CheckpointData {
            messages,
            file_change_ids: vec![],
            phase: None,
            flow: None,
        };
        let restored: CheckpointData =
            serde_json::from_value(serde_json::to_value(data).unwrap()).unwrap();
        assert!(checkpoint_agent_messages(&restored.messages).is_empty());
        assert!(
            matches!(&restored.messages[0].content[0], SerializableContent::Ui { ui } if ui.fallback == "Done")
        );
    }

    #[test]
    fn ui_validation_bounds_payload_and_preserves_unknown_restore_versions() {
        let mut ui = ConversationUi::notice("demo".into(), "Ready".into());
        ui.props = json!({ "text": false });
        assert!(ui.validate_shape().is_err());
        ui.props = json!({ "text": "Ready" });
        ui.version = 2;
        assert!(ui.validate_shape().is_err());
        assert_eq!(
            serde_json::from_value::<ConversationUi>(serde_json::to_value(&ui).unwrap()).unwrap(),
            ui
        );
    }
}
