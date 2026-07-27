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
    state: AppState,
}

impl OpenAgentFacade {
    pub fn new(app: AppHandle, state: AppState) -> Self {
        Self { app, state }
    }

    /// Temporary adapter constructor for transports that still receive only a
    /// Tauri handle. Core callers should inject shared runtime state explicitly
    /// through `new`; this method disappears with the outer Tauri adapter.
    pub fn from_app(app: AppHandle) -> Self {
        let state = app.state::<AppState>().inner().clone();
        Self::new(app, state)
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
        submit_agent_input_impl(self.app.clone(), &self.state, request).await
    }

    pub async fn resume_interrupt(&self, request: ResumeInterruptRequest) -> Result<(), String> {
        resume_interrupted_chat_impl(self.app.clone(), &self.state, request).await
    }

    pub async fn submit_interrupt_response(
        &self,
        request: SubmitInterruptResponseRequest,
    ) -> Result<(), String> {
        submit_interrupt_response_impl(&self.state, request).await
    }
}
