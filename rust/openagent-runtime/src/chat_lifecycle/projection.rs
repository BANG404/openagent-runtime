//! projection responsibilities for the shared chat lifecycle.

use super::*;

/// Select the newest user message that contains actual text, excluding
/// protocol `ToolResult`s which Rig also exposes with the user role.
pub(super) fn latest_text_user_prompt(
    messages: &[SerializableMessage],
    roles: &[ProviderRoleReference],
) -> Option<rig::completion::Message> {
    let message = messages
        .iter()
        .rev()
        .find(|message| crate::checkpoint::is_text_user_message(message))?
        .clone();
    let message =
        crate::checkpoint::replay_from_inline_compaction_boundary(&message).unwrap_or(message);
    crate::checkpoint::request_for_provider_from_serializable_with_roles(&[message], roles)
        .map(|(_, prompt)| prompt)
}

/// Rig messages do not carry application-owned checkpoint tags. Recognize the
/// durable summary marker as well so an in-flight request that resumes from a
/// compaction boundary does not compact that boundary again before new tool
/// context has accumulated.
pub(super) fn latest_context_compaction_boundary(
    messages: &[SerializableMessage],
) -> Option<usize> {
    messages
        .iter()
        .rposition(crate::checkpoint::is_context_compaction_boundary)
}

pub(super) fn is_interrupt_tool_result(item: &crate::checkpoint::SerializableContent) -> bool {
    let crate::checkpoint::SerializableContent::ToolResult { content, .. } = item else {
        return false;
    };
    serde_json::from_str::<AskUserInterruptEnvelope>(&crate::checkpoint::tool_result_text(content))
        .map(|envelope| {
            envelope.marker && matches!(envelope.kind.as_str(), "ask_user" | "tool_approval")
        })
        .unwrap_or(false)
}

#[cfg(test)]
pub(super) fn request_from_checkpoint(
    checkpoint: CheckpointData,
) -> Option<(Vec<rig::completion::Message>, rig::completion::Message)> {
    crate::checkpoint::request_for_provider_from_checkpoint(&checkpoint.messages)
}
