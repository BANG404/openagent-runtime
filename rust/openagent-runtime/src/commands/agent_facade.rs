use super::*;
use openagent_protocol::{
    submission_requires_synchronous_outcome, AgentInputRequest, CreateConversationRequest,
    ResumeInterruptRequest, SubmissionOutcome, SubmitInterruptResponseRequest,
};

/// Transport-neutral application facade for agent execution.
///
/// Tauri IPC, the authenticated HTTP gateway, the development API, and future
/// embedders enter the same methods. The facade owns adapter access to
/// `AppState`; conversation snapshots and checkpoints remain the runtime's
/// canonical state.
#[derive(Clone)]
pub struct OpenAgentFacade {
    runtime: Arc<OpenAgentRuntime>,
}

impl OpenAgentFacade {
    pub fn new(runtime: Arc<OpenAgentRuntime>) -> Self {
        Self { runtime }
    }

    /// Whether a transport must wait for the canonical submission result.
    /// Chat, Goal, and Graph are long-running and can be acknowledged after
    /// dispatch. Compact and client-only commands must report their immediate
    /// outcome (or validation error) to avoid leaving remote callers pending.
    pub fn submission_requires_synchronous_outcome(text: &str) -> Result<bool, String> {
        submission_requires_synchronous_outcome(text).map_err(|error| error.to_string())
    }

    pub async fn submit_agent_input(
        &self,
        request: AgentInputRequest,
    ) -> Result<SubmissionOutcome, String> {
        submit_agent_input_impl(self.runtime.clone(), self.runtime.state(), request).await
    }

    pub async fn resume_interrupt(&self, request: ResumeInterruptRequest) -> Result<(), String> {
        resume_interrupted_chat_impl(self.runtime.clone(), self.runtime.state(), request).await
    }

    pub async fn submit_interrupt_response(
        &self,
        request: SubmitInterruptResponseRequest,
    ) -> Result<(), String> {
        submit_interrupt_response_impl(self.runtime.state(), request).await
    }

    pub async fn create_conversation(
        &self,
        request: CreateConversationRequest,
    ) -> Result<(), String> {
        super::create_conversation(
            self.runtime.state(),
            request.id,
            request.title,
            request.workspace,
            request.parent_conv_id,
            request.role_id,
        )
        .await
    }

    pub async fn delete_conversation(&self, conv_id: String) -> Result<(), String> {
        super::delete_conversation(self.runtime.state(), conv_id).await
    }

    pub async fn cancel_conversation(&self, conv_id: String) -> Result<(), String> {
        super::cancel_chat_message(self.runtime.state(), conv_id).await
    }

    pub async fn renderable_checkpoints(
        &self,
        conv_id: String,
    ) -> Result<Vec<crate::checkpoint::RenderableCheckpoint>, String> {
        super::get_renderable_checkpoints(self.runtime.state(), conv_id).await
    }
}
