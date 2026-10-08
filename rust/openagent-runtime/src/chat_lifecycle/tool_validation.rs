//! Rewind invalid names, arguments and required call IDs before tool dispatch.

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
        if let Some(reason) = tool_turn_protocol_error(content, self.requires_provider_call_id) {
            return self.stop_for_tool_validation(reason).await;
        }
        let server = self.tool_server_handle.as_ref()?;
        let definitions = server.get_tool_defs(None).await.ok()?;
        let reason =
            tool_turn_validation_error(content, &definitions, self.requires_provider_call_id)?;
        self.stop_for_tool_validation(reason).await
    }
}

pub(super) fn rejected_tool_protocol_error(
    history: &[rig::completion::Message],
    call: &rig::message::ToolCall,
    requires_provider_call_id: bool,
) -> Option<String> {
    let content = recorded_rejected_tool_content(history, call)?;
    tool_turn_protocol_error(content, requires_provider_call_id)
}

fn recorded_rejected_tool_content<'a>(
    history: &'a [rig::completion::Message],
    call: &rig::message::ToolCall,
) -> Option<&'a rig::OneOrMany<rig::message::AssistantContent>> {
    let rig::completion::Message::Assistant { content, .. } = history.last()? else {
        return None;
    };
    content.iter().any(|item| matches!(item, rig::message::AssistantContent::ToolCall(recorded) if recorded.id == call.id))
        .then_some(content)
}

/// Rig reports an unavailable streaming call before model-turn acceptance.
/// Its diagnostic tail includes the peers accumulated so far; require all of
/// them to be complete and require the rejected call to actually be recorded.
pub(super) fn rejected_tool_protocol_complete(
    history: &[rig::completion::Message],
    call: &rig::message::ToolCall,
    requires_provider_call_id: bool,
) -> bool {
    let Some(content) = recorded_rejected_tool_content(history, call) else {
        return false;
    };
    content.iter().all(|item| match item {
        rig::message::AssistantContent::ToolCall(peer) => {
            tool_call_protocol_complete(peer, requires_provider_call_id)
        }
        _ => true,
    })
}

/// A missing Responses call ID is recoverable by regenerating the batch, never
/// by inventing an ID. Other identity damage remains outside validation rewind.
pub(super) fn tool_turn_protocol_error(
    content: &rig::OneOrMany<rig::message::AssistantContent>,
    requires_provider_call_id: bool,
) -> Option<String> {
    let calls = content
        .iter()
        .filter_map(|item| match item {
            rig::message::AssistantContent::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !requires_provider_call_id
        || calls
            .iter()
            .any(|call| call.id.trim().is_empty() || call.function.name.trim().is_empty())
    {
        return None;
    }
    calls
        .into_iter()
        .find(|call| !tool_call_protocol_complete(call, true))
        .map(|call| {
            format!(
                "Missing required provider call_id for `{}`",
                call.function.name
            )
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

/// Check the entire batch before any member is dispatched. Required call IDs
/// are recoverable; other identity damage excludes the batch from rewind.
pub(super) fn tool_turn_validation_error(
    content: &rig::OneOrMany<rig::message::AssistantContent>,
    definitions: &[rig::completion::ToolDefinition],
    requires_provider_call_id: bool,
) -> Option<String> {
    if let Some(reason) = tool_turn_protocol_error(content, requires_provider_call_id) {
        return Some(reason);
    }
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
