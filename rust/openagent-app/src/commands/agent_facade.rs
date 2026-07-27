use super::*;
use openagent_runtime::{
    submission_requires_synchronous_outcome, AgentInputRequest, ResumeInterruptRequest,
    SubmissionOutcome, SubmitInterruptResponseRequest,
};

/// Transport-neutral application facade for agent execution.
///
/// Tauri IPC, the authenticated HTTP gateway, the development API, and future
/// embedders enter the same methods. The facade owns adapter access to
/// `AppState`; conversation snapshots and checkpoints remain the runtime's
/// canonical state.
#[derive(Clone)]
pub struct OpenAgentFacade {
    app: AppHandle,
}

impl OpenAgentFacade {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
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
        let state = self.app.state::<AppState>();
        submit_agent_input_impl(self.app.clone(), state.inner(), request).await
    }

    pub async fn resume_interrupt(&self, request: ResumeInterruptRequest) -> Result<(), String> {
        let state = self.app.state::<AppState>();
        resume_interrupted_chat_impl(self.app.clone(), state.inner(), request).await
    }

    pub async fn submit_interrupt_response(
        &self,
        request: SubmitInterruptResponseRequest,
    ) -> Result<(), String> {
        let state = self.app.state::<AppState>();
        submit_interrupt_response_impl(state.inner(), request).await
    }
}
