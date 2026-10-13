use super::{estimate_text_tokens, estimate_tokens};
use crate::checkpoint::SerializableMessage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A provider measurement is usable only for the same model and exact request
/// prefix. Compaction, rollback, branch edits and model switches invalidate it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextCalibration {
    pub model_key: [u8; 32],
    pub message_count: usize,
    pub prefix_hash: [u8; 32],
    pub message_tokens: usize,
    pub overhead_tokens: usize,
    pub input_tokens: usize,
}

fn prefix_hash(messages: &[SerializableMessage]) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(messages).unwrap_or_default()).into()
}

impl ContextCalibration {
    pub fn request(
        model_key: String,
        messages: &[SerializableMessage],
        overhead_tokens: usize,
    ) -> Self {
        Self {
            model_key: Sha256::digest(model_key.as_bytes()).into(),
            message_count: messages.len(),
            prefix_hash: prefix_hash(messages),
            message_tokens: estimate_tokens(messages, ""),
            overhead_tokens,
            input_tokens: 0,
        }
    }

    pub fn estimate(
        &self,
        model_key: &str,
        messages: &[SerializableMessage],
        overhead: usize,
    ) -> Option<usize> {
        let key: [u8; 32] = Sha256::digest(model_key.as_bytes()).into();
        if self.input_tokens == 0
            || self.model_key != key
            || self.message_count > messages.len()
            || self.prefix_hash != prefix_hash(&messages[..self.message_count])
        {
            return None;
        }
        Some(
            self.input_tokens
                .saturating_add(estimate_tokens(messages, "").saturating_sub(self.message_tokens))
                .saturating_add(overhead.saturating_sub(self.overhead_tokens))
                .saturating_sub(self.overhead_tokens.saturating_sub(overhead)),
        )
    }
}

#[derive(Default)]
pub(crate) struct ContextUsageTracker {
    pub measurements: Vec<ContextCalibration>,
    pub pending: Option<ContextCalibration>,
}

impl ContextUsageTracker {
    pub fn estimate(
        &self,
        model_key: &str,
        messages: &[SerializableMessage],
        overhead: usize,
    ) -> usize {
        self.measurements
            .iter()
            .rev()
            .find_map(|measurement| measurement.estimate(model_key, messages, overhead))
            .unwrap_or_else(|| estimate_tokens(messages, "").saturating_add(overhead))
    }

    pub fn observe(&mut self, input_tokens: usize) {
        if let Some(mut measurement) = self.pending.take() {
            if input_tokens > 0 {
                measurement.input_tokens = input_tokens;
                self.measurements.clear();
                self.measurements.push(measurement);
            }
        }
    }
}

pub(crate) fn request_overhead_tokens(
    system_prompt: &str,
    tools: &[rig::completion::ToolDefinition],
) -> usize {
    estimate_text_tokens(system_prompt).saturating_add(estimate_text_tokens(
        &serde_json::to_string(tools).unwrap_or_default(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(text: &str) -> SerializableMessage {
        SerializableMessage::User {
            content: vec![crate::checkpoint::SerializableContent::Text { text: text.into() }],
            tag: None,
        }
    }

    #[test]
    fn provider_measurement_counts_growth_and_rejects_foreign_prefixes() {
        let prefix = vec![message("original")];
        let mut measurement = ContextCalibration::request("model-a".into(), &prefix, 50);
        measurement.input_tokens = 10_000;
        let mut grown = prefix.clone();
        grown.push(message("tool result"));
        assert_eq!(
            measurement.estimate("model-a", &grown, 50),
            Some(10_000 + estimate_tokens(&grown, "") - estimate_tokens(&prefix, ""))
        );
        assert_eq!(measurement.estimate("model-b", &grown, 50), None);
        assert_eq!(
            measurement.estimate("model-a", &[message("edited branch")], 50),
            None
        );
        assert_eq!(measurement.estimate("model-a", &[], 50), None);
        assert_eq!(measurement.estimate("model-a", &prefix, 25), Some(9_975));
    }

    #[test]
    fn missing_usage_keeps_the_last_valid_measurement() {
        let messages = vec![message("history")];
        let mut tracker = ContextUsageTracker::default();
        tracker.pending = Some(ContextCalibration::request("model".into(), &messages, 0));
        tracker.observe(10_000);
        tracker.pending = Some(ContextCalibration::request("model".into(), &messages, 0));
        tracker.observe(0);
        assert_eq!(tracker.estimate("model", &messages, 0), 10_000);
        assert_eq!(
            tracker.estimate("other", &messages, 50),
            estimate_tokens(&messages, "") + 50
        );
    }
}
