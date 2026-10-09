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
    /// Chat and package-owned turns are long-running and can be acknowledged
    /// after dispatch. Compact and client-only commands must report their
    /// immediate outcome (or validation error) to avoid leaving remote callers
    /// pending.
    pub fn submission_requires_synchronous_outcome(text: &str) -> Result<bool, String> {
        submission_requires_synchronous_outcome(text).map_err(|error| error.to_string())
    }

    pub async fn submit_agent_input(
        &self,
        request: AgentInputRequest,
    ) -> Result<SubmissionOutcome, String> {
        let capture = self.runtime.state().fault_captures.get(&request.conv_id);
        let mut observation = capture
            .as_ref()
            .and_then(|capture| capture.submit(&request));
        // The canonical Rig submission future is large. Keep optional capture
        // scoping from duplicating it inside this facade's branch state.
        let turn = Box::pin(crate::model::scope_model_backends(
            self.runtime.state().model_backends.clone(),
            submit_agent_input_impl(self.runtime.clone(), self.runtime.state(), request),
        ));
        let result = match capture {
            Some(capture) if observation.is_some() => {
                crate::replay::scope_model_io(capture.session(), turn).await
            }
            _ => turn.await,
        };
        if let Some(observation) = &mut observation {
            observation.finish();
        }
        result
    }

    /// Execute one package-owned wake. Package state and scheduling stay in
    /// the package process; this method only supplies the generic hidden
    /// message and checkpoint projection boundary.
    pub(crate) async fn submit_plugin_agent_input(
        &self,
        request: AgentInputRequest,
        options: crate::commands::PluginAgentOptions,
    ) -> Result<SubmissionOutcome, String> {
        crate::model::scope_model_backends(
            self.runtime.state().model_backends.clone(),
            submit_plugin_agent_input_impl(
                self.runtime.clone(),
                self.runtime.state(),
                request,
                options,
            ),
        )
        .await
    }

    pub async fn resume_interrupt(&self, request: ResumeInterruptRequest) -> Result<(), String> {
        let capture = self.runtime.state().fault_captures.get(&request.conv_id);
        let mut observation = capture
            .as_ref()
            .and_then(|capture| capture.resume(&request));
        let action = request.clone();
        let turn = Box::pin(crate::model::scope_model_backends(
            self.runtime.state().model_backends.clone(),
            crate::replay::control::observe_resume(
                &action,
                resume_interrupted_chat_impl(self.runtime.clone(), self.runtime.state(), request),
            ),
        ));
        let result = match capture {
            Some(capture) if observation.is_some() => {
                crate::replay::scope_model_io(capture.session(), turn).await
            }
            _ => turn.await,
        };
        if let Some(observation) = &mut observation {
            observation.finish();
        }
        result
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

    pub async fn conversations(
        &self,
        workspace: Option<String>,
    ) -> Result<Vec<crate::ConversationMeta>, String> {
        super::get_conversations(self.runtime.state(), workspace).await
    }

    pub async fn conversation_page(
        &self,
        workspace: Option<String>,
        cursor: Option<crate::ConversationPageCursor>,
        limit: usize,
        search_query: Option<String>,
        filter_by_role: bool,
        role_id: Option<String>,
    ) -> Result<crate::ConversationPage, String> {
        super::get_conversation_page(
            self.runtime.state(),
            workspace,
            cursor,
            limit,
            search_query,
            Some(filter_by_role),
            role_id,
        )
        .await
    }

    pub async fn conversation(
        &self,
        conv_id: String,
    ) -> Result<Option<crate::ConversationMeta>, String> {
        super::get_conversation_meta(self.runtime.state(), conv_id).await
    }

    pub async fn child_conversations(
        &self,
        parent_conv_id: String,
        workspace: Option<String>,
    ) -> Result<Vec<crate::ConversationMeta>, String> {
        super::get_child_conversations(self.runtime.state(), parent_conv_id, workspace).await
    }

    pub async fn update_conversation(
        &self,
        conv_id: String,
        patch: crate::ConvPatch,
    ) -> Result<(), String> {
        super::update_conversation(self.runtime.state(), conv_id, patch).await
    }

    pub async fn create_branch(
        &self,
        id: String,
        conv_id: String,
        parent_branch_id: Option<String>,
        forked_from_checkpoint_id: Option<String>,
        forked_from_message_id: Option<String>,
    ) -> Result<(), String> {
        super::create_branch(
            self.runtime.state(),
            id,
            conv_id,
            parent_branch_id,
            forked_from_checkpoint_id,
            forked_from_message_id,
        )
        .await
    }

    pub async fn branches(&self, conv_id: String) -> Result<Vec<crate::BranchMeta>, String> {
        super::get_branches(self.runtime.state(), conv_id).await
    }

    pub async fn set_branch_head(
        &self,
        branch_id: String,
        checkpoint_id: String,
    ) -> Result<(), String> {
        super::set_branch_head(self.runtime.state(), branch_id, checkpoint_id).await
    }

    pub async fn set_active_branch_tip(
        &self,
        conv_id: String,
        checkpoint_id: String,
    ) -> Result<(), String> {
        super::set_active_branch_tip(self.runtime.state(), conv_id, checkpoint_id).await
    }

    pub async fn active_branch_tip(&self, conv_id: String) -> Result<Option<String>, String> {
        super::get_active_branch_tip(self.runtime.state(), conv_id).await
    }

    pub async fn delete_conversation(&self, conv_id: String) -> Result<(), String> {
        super::delete_conversation(self.runtime.state(), conv_id).await
    }

    pub async fn cancel_conversation(&self, conv_id: String) -> Result<(), String> {
        super::cancel_chat_message(self.runtime.state(), conv_id).await
    }

    pub async fn set_conversation_stream_paused(
        &self,
        conv_id: String,
        paused: bool,
    ) -> Result<(), String> {
        super::set_chat_stream_paused(self.runtime.state(), conv_id, paused).await
    }

    pub async fn renderable_checkpoints(
        &self,
        conv_id: String,
    ) -> Result<Vec<crate::RenderableCheckpoint>, String> {
        super::get_renderable_checkpoints(self.runtime.state(), conv_id).await
    }
}
