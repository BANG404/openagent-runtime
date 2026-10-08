//! Return argument errors as tool feedback; rewind missing required call IDs.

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
        let reason = tool_turn_protocol_error(content, self.requires_provider_call_id)?;
        self.stop_for_tool_validation(reason).await
    }

    pub(super) async fn tool_argument_error(&self, tool_name: &str, args: &str) -> Option<String> {
        let server = self.tool_server_handle.as_ref()?;
        let definitions = server.get_tool_defs(None).await.ok()?;
        tool_argument_validation_error(&definitions, tool_name, args)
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

/// Validate against the current composed registry before approval or execution.
/// The caller returns this diagnostic as a paired tool result, never a rewind.
pub(super) fn tool_argument_validation_error(
    definitions: &[rig::completion::ToolDefinition],
    tool_name: &str,
    args: &str,
) -> Option<String> {
    // Unknown and restricted tools use Rig's unavailable-tool feedback path.
    let definition = definitions.iter().find(|tool| tool.name == tool_name)?;
    let error = match serde_json::from_str(args) {
        Ok(arguments) => crate::mcp::validate_tool_arguments(&definition.parameters, &arguments)
            .err()?
            .message()
            .to_string(),
        Err(error) => error.to_string(),
    };
    Some(format!("Invalid arguments for `{tool_name}`: {error}"))
}
