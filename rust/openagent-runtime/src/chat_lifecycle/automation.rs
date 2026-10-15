//! automation responsibilities for the shared chat lifecycle.

use super::*;

impl ChatLifecycleHook {
    pub(crate) async fn run_automation_event(
        &self,
        event: AutomationHookEvent,
        run_id: &str,
        turn: usize,
    ) -> Vec<String> {
        self.run_terminal_automation_event(event, run_id, turn, None)
            .await
    }

    pub(crate) async fn run_terminal_automation_event(
        &self,
        event: AutomationHookEvent,
        run_id: &str,
        turn: usize,
        phase: Option<CheckpointPhase>,
    ) -> Vec<String> {
        self.run_automation_invocation(
            event,
            crate::automation_hooks::AutomationHookInvocation {
                conversation_id: &self.conv_id,
                execution_id: &self.execution_id,
                branch_id: self.branch_id(),
                context_session: None,
                parent_conv_id: self.parent_conv_id.as_deref(),
                role_id: self.role_id.as_deref(),
                run_id,
                turn,
                phase,
                tool_name: None,
                tool_use_id: None,
                tool_input: None,
                tool_response: None,
                model_observation: None,
                model_request_id: None,
            },
        )
        .await
        .into_all()
    }

    pub(super) async fn run_automation_invocation<'a>(
        &self,
        event: AutomationHookEvent,
        mut invocation: crate::automation_hooks::AutomationHookInvocation<'a>,
    ) -> AutomationHookContext {
        if let Some(writer) = self.checkpoint_writer.as_ref() {
            invocation.context_session = Some(writer.context_session().await);
        }
        let messages = Box::pin(crate::automation_hooks::run_automation_hook_messages(
            self.config.clone(),
            self.workspace.clone(),
            self.process_sandbox.clone(),
            event,
            invocation,
            if event == AutomationHookEvent::Stop {
                match self.checkpoint_writer.as_ref() {
                    Some(writer) => Some(writer.conversation_observation().await),
                    None => None,
                }
            } else {
                None
            },
            self.plugin_roots.as_ref(),
            Some(&self.runtime_handle),
        ))
        .await;
        let mut context = AutomationHookContext::default();
        for message in messages {
            if let Some(tag) = message.tag.clone() {
                if let Some(writer) = self.checkpoint_writer.as_ref() {
                    writer
                        .append_plugin_message(
                            message.text.clone(),
                            tag,
                            message.user_visible,
                            message.model_visible,
                        )
                        .await;
                }
                // A tagged message is already durable with the audience the
                // plugin declared. Re-delivering it as request context keeps
                // the persisted tool result exactly what the tool returned.
                if message.model_visible {
                    context.deferred.push(message.text);
                }
            } else if message.model_visible {
                context.inline.push(message.text);
            }
        }
        context
    }

    /// Deliver durable plugin messages as request-patch context and return the
    /// inline context that belongs to the current hook site.
    pub(super) async fn split_automation_context(
        &self,
        context: AutomationHookContext,
    ) -> Vec<String> {
        if !context.deferred.is_empty() {
            self.pending_model_context
                .lock()
                .await
                .extend(context.deferred);
        }
        context.inline
    }
}
