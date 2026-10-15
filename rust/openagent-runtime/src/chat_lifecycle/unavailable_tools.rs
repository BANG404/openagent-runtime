//! unavailable tools responsibilities for the shared chat lifecycle.

use super::*;

impl ChatLifecycleHook {
    /// Remove the rejected-call record the stream reducer needs for a
    /// synthetic result. Returns `None` for every ordinary tool result.
    pub(crate) async fn take_unavailable_tool_call(
        &self,
        internal_call_id: &str,
    ) -> Option<UnavailableToolCall> {
        self.unavailable_tool_calls
            .lock()
            .await
            .remove(internal_call_id)
    }

    /// The model named a tool this turn can dispatch, so it repaired itself
    /// and regains its full rejected-call budget.
    pub(super) fn note_dispatched_tool_call(&self) {
        self.unavailable_tool_call_recoveries
            .store(0, Ordering::SeqCst);
    }

    /// Decide how the run answers a model tool call it cannot dispatch.
    ///
    /// This is the body of [`AgentHook::on_invalid_tool_call`], kept off the
    /// hook event so the policy is testable without a Rig-owned context.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn recover_unavailable_tool_call(
        &self,
        tool_name: &str,
        tool_call_id: Option<&str>,
        internal_call_id: Option<&str>,
        args: Option<&str>,
        available_tools: &[String],
        allowed_tools: &[String],
        chat_history: &[rig::completion::Message],
    ) -> Option<rig::agent::InvalidToolCallAction> {
        let recoveries = self.unavailable_tool_call_recoveries.load(Ordering::SeqCst);
        if !may_recover_unavailable_tool_call(allowed_tools, recoveries) {
            return Some(rig::agent::InvalidToolCallAction::fail());
        }
        self.unavailable_tool_call_recoveries
            .fetch_add(1, Ordering::SeqCst);

        let call = rejected_tool_call(chat_history, tool_name, tool_call_id, args);
        if let Some(internal_call_id) = internal_call_id {
            self.unavailable_tool_calls.lock().await.insert(
                internal_call_id.to_string(),
                UnavailableToolCall {
                    tool_use_id: call.id.to_string(),
                    call_id: call.id.provider().map(|id| id.as_str().to_owned()),
                    name: tool_name.to_string(),
                    input: call.function.arguments_value(),
                    signature: None,
                    additional_params: None,
                },
            );
        }
        Some(rig::agent::InvalidToolCallAction::skip(
            unavailable_tool_call_reason(tool_name, available_tools, allowed_tools),
        ))
    }
}

/// Whether the run may answer one more rejected tool call instead of failing.
///
/// A turn with no allowed tool cannot be repaired into a valid call, and a
/// model that repeats unavailable names must not keep the run alive, so both
/// cases keep the fail-fast error.
pub(super) fn may_recover_unavailable_tool_call(
    allowed_tools: &[String],
    recoveries: usize,
) -> bool {
    !allowed_tools.is_empty() && recoveries < MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS
}

/// The model-facing text for a tool call this turn cannot dispatch.
///
/// The model reads this as the tool result, so it names the rejected tool and
/// the tools the turn does accept, which is what lets it repair the call
/// instead of repeating it.
pub(crate) fn unavailable_tool_call_reason(
    tool_name: &str,
    available_tools: &[String],
    allowed_tools: &[String],
) -> String {
    let mut reason = if available_tools.iter().any(|tool| tool == tool_name) {
        format!("The tool `{tool_name}` is not allowed in this turn, so it was not executed.")
    } else {
        format!("The tool `{tool_name}` does not exist, so it was not executed.")
    };
    if allowed_tools.is_empty() {
        reason.push_str("\nNo tools are available in this turn; answer without a tool call.");
        return reason;
    }
    let mut names = allowed_tools.to_vec();
    names.sort();
    reason.push_str(&format!(
        "\nTools available in this turn: {}",
        names
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    reason.push_str("\nCall one of those tools, or answer without a tool call.");
    reason
}

/// Recover the rejected call as the provider emitted it, so the durable
/// `ToolUse` keeps the call id, signature, and additional parameters that a
/// provider expects to see replayed beside the paired result.
///
/// Rig records the call in the diagnostic history. Name-delta providers may
/// instead leave only unparseable argument fragments, and a provider that
/// streamed no call at all leaves nothing, so fall back to the reported
/// arguments and to an empty input.
pub(super) fn rejected_tool_call(
    chat_history: &[rig::completion::Message],
    tool_name: &str,
    tool_call_id: Option<&str>,
    args: Option<&str>,
) -> rig::message::ToolCall {
    let recovered = chat_history.iter().rev().find_map(|message| {
        let rig::completion::Message::Assistant(rig::message::AssistantMessage { content, .. }) =
            message
        else {
            return None;
        };
        // The partial assistant turn carries the rejected call after every
        // validated peer, and the final matching call is authoritative.
        content
            .iter()
            .filter_map(|item| {
                let rig::message::AssistantContent::ToolCall(call) = item else {
                    return None;
                };
                let matches = match tool_call_id {
                    Some(tool_call_id) => call.id.to_string() == tool_call_id,
                    None => call.function.name == tool_name,
                };
                matches.then(|| call.clone())
            })
            .last()
    });
    recovered.unwrap_or_else(|| {
        rig::message::ToolCall::new(
            rig::message::CallId::from_wire(tool_call_id.unwrap_or_default()),
            rig::message::ToolFunction::parse(
                rig::message::ToolName::new(tool_name).expect("reported tool name is nonempty"),
                args.unwrap_or_default(),
            ),
        )
    })
}
