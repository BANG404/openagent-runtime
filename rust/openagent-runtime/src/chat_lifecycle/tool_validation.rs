//! Rewind protocol-complete name and argument errors before tool dispatch.

use super::*;

impl ChatLifecycleHook {
    pub(crate) async fn take_tool_validation_failure(&self) -> Option<String> {
        self.tool_validation_failure.lock().await.take()
    }

    pub(super) async fn stop_for_tool_validation(&self, reason: String) -> Option<String> {
        // Without durable storage there is no checkpoint to rewind to.
        let writer = self.checkpoint_writer.as_ref()?;
        writer.latest_checkpoint_id().await?;
        let reason = format!("Tool validation failed before execution: {reason}");
        *self.tool_validation_failure.lock().await = Some(reason.clone());
        Some(reason)
    }

    pub(super) async fn validate_model_tool_calls(
        &self,
        content: &rig::OneOrMany<rig::message::AssistantContent>,
    ) -> Option<String> {
        if !content
            .iter()
            .any(|item| matches!(item, rig::message::AssistantContent::ToolCall(_)))
        {
            return None;
        }
        let server = self.tool_server_handle.as_ref()?;
        let definitions = server.get_tool_defs(None).await.ok()?;
        let reason =
            tool_turn_validation_error(content, &definitions, self.requires_provider_call_id)?;
        self.stop_for_tool_validation(reason).await
    }
}

/// Rig reports an unavailable streaming call before model-turn acceptance.
/// Its diagnostic tail includes the peers accumulated so far; require all of
/// them to be complete and require the rejected call to actually be recorded.
pub(super) fn rejected_tool_protocol_complete(
    history: &[rig::completion::Message],
    call: &rig::message::ToolCall,
    requires_provider_call_id: bool,
) -> bool {
    let Some(rig::completion::Message::Assistant { content, .. }) = history.last() else {
        return false;
    };
    content.iter().any(|item| matches!(item, rig::message::AssistantContent::ToolCall(recorded) if recorded.id == call.id))
        && content.iter().all(|item| match item {
            rig::message::AssistantContent::ToolCall(peer) => tool_call_protocol_complete(peer, requires_provider_call_id),
            _ => true,
        })
}

pub(super) fn tool_call_protocol_complete(
    call: &rig::message::ToolCall,
    requires_provider_call_id: bool,
) -> bool {
    !call.id.trim().is_empty()
        && !call.function.name.trim().is_empty()
        && (!requires_provider_call_id
            || call
                .call_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty()))
}

/// Check the entire batch before any member is dispatched. Protocol damage is
/// excluded from rewind, including a damaged peer of an otherwise invalid call.
pub(super) fn tool_turn_validation_error(
    content: &rig::OneOrMany<rig::message::AssistantContent>,
    definitions: &[rig::completion::ToolDefinition],
    requires_provider_call_id: bool,
) -> Option<String> {
    let calls = content
        .iter()
        .filter_map(|item| match item {
            rig::message::AssistantContent::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect::<Vec<_>>();
    if calls
        .iter()
        .any(|call| !tool_call_protocol_complete(call, requires_provider_call_id))
    {
        return None;
    }
    for call in calls {
        let Some(definition) = definitions
            .iter()
            .find(|tool| tool.name == call.function.name)
        else {
            // Unknown names use Rig's invalid-call hook so a tool excluded by
            // this turn's policy cannot be mistaken for a nonexistent tool.
            continue;
        };
        if let Err(error) =
            crate::mcp::validate_tool_arguments(&definition.parameters, &call.function.arguments)
        {
            return Some(format!(
                "Invalid arguments for `{}`: {}",
                call.function.name,
                error.message()
            ));
        }
    }
    None
}
