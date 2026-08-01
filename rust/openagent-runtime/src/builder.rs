use crate::config::Config;
use crate::conversation_memory::ConversationMemory;
use crate::state::{
    AppState, ChatCancellation, HtmlPreviewRoots, InterruptChannels, OpenAgentRuntime,
    SharedRuntimeHandle,
};
use crate::RuntimeEventBus;
use crate::{mcp, terminal, tools};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;

/// Dependencies used to construct an embeddable execution engine.
///
/// The builder has no environment-variable, application-directory, default
/// skill installation, transport, or window lifecycle behavior. Product hosts
/// resolve those policies before constructing the runtime.
pub struct RuntimeBuilder {
    config: Config,
    conversation_memory: Option<ConversationMemory>,
    workspace: Option<String>,
    event_bus: RuntimeEventBus,
}

impl RuntimeBuilder {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            conversation_memory: None,
            workspace: None,
            event_bus: RuntimeEventBus::default(),
        }
    }

    pub fn conversation_memory(mut self, conversation_memory: ConversationMemory) -> Self {
        self.conversation_memory = Some(conversation_memory);
        self
    }

    /// Configure the workspace owned by this runtime instance.
    pub fn workspace(mut self, workspace: impl Into<String>) -> Self {
        let workspace = workspace.into();
        self.workspace = (!workspace.is_empty()).then_some(workspace);
        self
    }

    pub fn event_bus(mut self, event_bus: RuntimeEventBus) -> Self {
        self.event_bus = event_bus;
        self
    }

    pub fn build(self) -> Result<RuntimeBootstrap, RuntimeBuilderError> {
        let initial_locale = self.config.language.clone();
        let web_search_enabled = self.config.web_search.is_configured();
        let config = Arc::new(Mutex::new(self.config));
        let workspace: tools::WorkspaceArc = Arc::new(Mutex::new(self.workspace));
        let interrupt_channels: InterruptChannels = Arc::new(Mutex::new(HashMap::new()));
        let runtime_handle = SharedRuntimeHandle::default();
        let terminal_sessions: terminal::TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
        let terminal_approval_grants: terminal::TerminalApprovalGrants =
            Arc::new(Mutex::new(HashSet::new()));
        let html_preview_roots: HtmlPreviewRoots = Arc::new(RwLock::new(HashMap::new()));
        let conversation_memory = Arc::new(Mutex::new(self.conversation_memory));
        let embedding_model: crate::state::EmbeddingModel = Arc::new(Mutex::new(None));
        let cancel_flags = Arc::new(Mutex::new(HashMap::<String, Arc<ChatCancellation>>::new()));

        let tool_server = mcp::build_base_tool_server(
            config.clone(),
            workspace.clone(),
            interrupt_channels.clone(),
            runtime_handle.clone(),
            terminal_sessions.clone(),
            terminal_approval_grants.clone(),
            conversation_memory.clone(),
            embedding_model.clone(),
            false,
            web_search_enabled,
            cancel_flags.clone(),
        );
        let recall_tool_server = mcp::build_base_tool_server(
            config.clone(),
            workspace.clone(),
            interrupt_channels.clone(),
            runtime_handle.clone(),
            terminal_sessions.clone(),
            terminal_approval_grants.clone(),
            conversation_memory.clone(),
            embedding_model.clone(),
            true,
            web_search_enabled,
            cancel_flags.clone(),
        );
        let state = AppState::new(
            self.event_bus,
            config,
            conversation_memory,
            embedding_model,
            tool_server,
            recall_tool_server,
            workspace,
            html_preview_roots.clone(),
            interrupt_channels,
            cancel_flags,
            runtime_handle.clone(),
            terminal_sessions,
            terminal_approval_grants,
        );
        let runtime = Arc::new(OpenAgentRuntime::new(state.clone()));
        if !runtime_handle.set(&runtime) {
            return Err(RuntimeBuilderError::RuntimeHandleAlreadyInitialized);
        }

        Ok(RuntimeBootstrap {
            initial_locale,
            runtime,
            html_preview_roots,
        })
    }
}

/// Fully constructed, transport-independent execution engine.
pub struct RuntimeBootstrap {
    pub initial_locale: String,
    pub runtime: Arc<OpenAgentRuntime>,
    pub html_preview_roots: HtmlPreviewRoots,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeBuilderError {
    RuntimeHandleAlreadyInitialized,
}

impl fmt::Display for RuntimeBuilderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeHandleAlreadyInitialized => {
                formatter.write_str("runtime handle was already initialized")
            }
        }
    }
}

impl std::error::Error for RuntimeBuilderError {}

#[cfg(test)]
mod tests {
    use super::RuntimeBuilder;
    use crate::config::Config;
    use crate::CreateConversationRequest;

    #[tokio::test]
    async fn builds_without_process_environment_or_persistent_storage() {
        let runtime = RuntimeBuilder::new(Config::default())
            .workspace("C:/workspace")
            .build()
            .expect("embedded runtime");

        assert_eq!(runtime.initial_locale, Config::default().language);
        assert!(runtime
            .runtime
            .state()
            .conversation_memory
            .lock()
            .await
            .is_none());
        runtime
            .runtime
            .facade()
            .create_conversation(CreateConversationRequest {
                id: "embedded-conversation".to_string(),
                title: "Embedded".to_string(),
                workspace: "C:/workspace".to_string(),
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .expect("ephemeral conversation creation");
        assert!(runtime
            .runtime
            .facade()
            .renderable_checkpoints("embedded-conversation".to_string())
            .await
            .expect("ephemeral checkpoint projection")
            .is_empty());
    }
}
