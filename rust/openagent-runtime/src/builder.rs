use crate::agent_plugins::AgentPluginRoots;
use crate::config::Config;
use crate::conversation_memory::ConversationMemory;
use crate::model::{ModelBackend, SharedModelBackend};
use crate::process_sandbox::{ProcessSandbox, SharedProcessSandbox};
use crate::state::{
    AppState, ChatCancellation, InterruptChannels, OpenAgentRuntime, SharedRuntimeHandle,
};
use crate::RuntimeEventBus;
use crate::{mcp, terminal, tools};
use rig::tool::server::ToolServerHandle;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Dependencies used to construct an embeddable execution engine.
///
/// The builder has no environment-variable, application-directory, default
/// skill installation, transport, or window lifecycle behavior. Product hosts
/// resolve those policies before constructing the runtime.
pub struct RuntimeBuilder {
    config: Config,
    conversation_memory: Option<ConversationMemory>,
    workspace: tools::WorkspaceArc,
    event_bus: RuntimeEventBus,
    model_backends: HashMap<String, SharedModelBackend>,
    process_sandbox: Option<SharedProcessSandbox>,
    tool_servers: Option<(ToolServerHandle, ToolServerHandle)>,
    agent_plugin_roots: Option<AgentPluginRoots>,
}

impl RuntimeBuilder {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            conversation_memory: None,
            workspace: Arc::new(Mutex::new(None)),
            event_bus: RuntimeEventBus::default(),
            model_backends: HashMap::new(),
            process_sandbox: None,
            tool_servers: None,
            agent_plugin_roots: None,
        }
    }

    pub fn conversation_memory(mut self, conversation_memory: ConversationMemory) -> Self {
        self.conversation_memory = Some(conversation_memory);
        self
    }

    /// Open OpenAgent's SQLite store under an explicit application-data root.
    /// Unlike `openagent-app` bootstrap this never discovers a global directory.
    pub fn sqlite_store(
        mut self,
        application_data_root: impl Into<PathBuf>,
    ) -> Result<Self, RuntimeBuilderError> {
        self.conversation_memory = Some(
            ConversationMemory::try_new(application_data_root.into())
                .map_err(|error| RuntimeBuilderError::Storage(error.to_string()))?,
        );
        Ok(self)
    }

    /// Configure the workspace owned by this runtime instance.
    pub fn workspace(mut self, workspace: impl Into<String>) -> Self {
        let workspace = workspace.into();
        self.workspace = Arc::new(Mutex::new((!workspace.is_empty()).then_some(workspace)));
        self
    }

    /// Use a host-owned workspace cell. Updates made by either side are visible
    /// to subsequent runtime turns and built-in tools.
    pub fn workspace_handle(mut self, workspace: tools::WorkspaceArc) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn event_bus(mut self, event_bus: RuntimeEventBus) -> Self {
        self.event_bus = event_bus;
        self
    }

    /// Register a completion backend for one configured provider ID.
    ///
    /// The corresponding `Config.providers` entry still owns the available
    /// model names and default/retry bindings. The provider's API key and type
    /// are ignored whenever this backend is selected.
    pub fn model_backend<B>(mut self, provider_id: impl Into<String>, backend: B) -> Self
    where
        B: ModelBackend,
    {
        self.model_backends
            .insert(provider_id.into(), Arc::new(backend));
        self
    }

    pub fn shared_model_backend(
        mut self,
        provider_id: impl Into<String>,
        backend: SharedModelBackend,
    ) -> Self {
        self.model_backends.insert(provider_id.into(), backend);
        self
    }

    /// Register the process sandbox used by managed terminal commands.
    ///
    /// The backend is trusted to enforce its advertised capabilities. Without
    /// a registered backend terminal commands retain the legacy launch path;
    /// in-process filesystem tools are still governed by `permission_profile`.
    pub fn process_sandbox<S>(mut self, sandbox: S) -> Self
    where
        S: ProcessSandbox,
    {
        self.process_sandbox = Some(Arc::new(sandbox));
        self
    }

    pub fn shared_process_sandbox(mut self, sandbox: SharedProcessSandbox) -> Self {
        self.process_sandbox = Some(sandbox);
        self
    }

    /// Replace the default OpenAgent tool registries. Both ordinary and recall
    /// handles participate in the same canonical Agent loop.
    pub fn tool_servers(mut self, primary: ToolServerHandle, recall: ToolServerHandle) -> Self {
        self.tool_servers = Some((primary, recall));
        self
    }

    /// Configure the product-owned roots for portable Agent Plugins.
    pub fn agent_plugin_roots(mut self, roots: AgentPluginRoots) -> Self {
        self.agent_plugin_roots = Some(roots);
        self
    }

    pub fn build(self) -> Result<RuntimeBootstrap, RuntimeBuilderError> {
        let mut config_value = self.config;
        if let Some(roots) = self.agent_plugin_roots.as_ref() {
            let enabled_plugins = crate::agent_plugins::enabled_plugin_map(&config_value);
            config_value.automation_hooks.extend(
                crate::agent_plugins::automation_hooks_from_installed_plugins(
                    &roots.packages,
                    &roots.data,
                )
                .into_iter()
                .filter(|hook| {
                    hook.id
                        .split(':')
                        .nth(1)
                        .and_then(|id| enabled_plugins.get(id).copied())
                        .unwrap_or(true)
                }),
            );
        }
        for provider_id in self.model_backends.keys() {
            if !config_value
                .providers
                .iter()
                .any(|provider| provider.enabled && provider.id == *provider_id)
            {
                return Err(RuntimeBuilderError::UnconfiguredModelBackend(
                    provider_id.clone(),
                ));
            }
        }
        let initial_locale = config_value.language.clone();
        let config = Arc::new(Mutex::new(config_value));
        let workspace = self.workspace;
        let interrupt_channels: InterruptChannels = Arc::new(Mutex::new(HashMap::new()));
        let runtime_handle = SharedRuntimeHandle::default();
        let terminal_sessions: terminal::TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
        let terminal_approval_grants: terminal::TerminalApprovalGrants =
            Arc::new(Mutex::new(HashSet::new()));
        let conversation_memory = Arc::new(Mutex::new(self.conversation_memory));
        let embedding_model: crate::state::EmbeddingModel = Arc::new(Mutex::new(None));
        let cancel_flags = Arc::new(Mutex::new(HashMap::<String, Arc<ChatCancellation>>::new()));

        let (tool_server, recall_tool_server) = self.tool_servers.unwrap_or_else(|| {
            (
                mcp::build_base_tool_server(
                    config.clone(),
                    workspace.clone(),
                    interrupt_channels.clone(),
                    runtime_handle.clone(),
                    terminal_sessions.clone(),
                    terminal_approval_grants.clone(),
                    self.process_sandbox.clone(),
                    conversation_memory.clone(),
                    embedding_model.clone(),
                    false,
                    cancel_flags.clone(),
                ),
                mcp::build_base_tool_server(
                    config.clone(),
                    workspace.clone(),
                    interrupt_channels.clone(),
                    runtime_handle.clone(),
                    terminal_sessions.clone(),
                    terminal_approval_grants.clone(),
                    self.process_sandbox.clone(),
                    conversation_memory.clone(),
                    embedding_model.clone(),
                    true,
                    cancel_flags.clone(),
                ),
            )
        });
        let state = AppState::new(
            self.event_bus,
            config,
            Arc::new(self.model_backends),
            conversation_memory,
            embedding_model,
            tool_server,
            recall_tool_server,
            workspace,
            interrupt_channels,
            cancel_flags,
            runtime_handle.clone(),
            terminal_sessions,
            terminal_approval_grants,
            self.process_sandbox,
            self.agent_plugin_roots,
        );
        let runtime = Arc::new(OpenAgentRuntime::new(state.clone()));
        if !runtime_handle.set(&runtime) {
            return Err(RuntimeBuilderError::RuntimeHandleAlreadyInitialized);
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            crate::commands::input_queue::start_service(&runtime);
        }

        Ok(RuntimeBootstrap {
            initial_locale,
            runtime,
        })
    }
}

/// Fully constructed, transport-independent execution engine.
pub struct RuntimeBootstrap {
    pub initial_locale: String,
    pub runtime: Arc<OpenAgentRuntime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeBuilderError {
    RuntimeHandleAlreadyInitialized,
    Storage(String),
    UnconfiguredModelBackend(String),
}

impl fmt::Display for RuntimeBuilderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeHandleAlreadyInitialized => {
                formatter.write_str("runtime handle was already initialized")
            }
            Self::Storage(error) => {
                write!(formatter, "failed to initialize runtime storage: {error}")
            }
            Self::UnconfiguredModelBackend(provider_id) => write!(
                formatter,
                "model backend provider ID is not enabled in runtime config: {provider_id}"
            ),
        }
    }
}

impl std::error::Error for RuntimeBuilderError {}

#[cfg(test)]
mod tests {
    use super::RuntimeBuilder;
    use crate::config::Config;
    use crate::CreateConversationRequest;
    use rig::tool::server::ToolServer;
    use std::sync::Arc;
    use tokio::sync::Mutex;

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

    #[tokio::test]
    async fn uses_host_owned_workspace_and_tool_registries() {
        let workspace = Arc::new(Mutex::new(Some("C:/initial".to_string())));
        let primary = ToolServer::new().run();
        let recall = ToolServer::new().run();
        let runtime = RuntimeBuilder::new(Config::default())
            .workspace_handle(workspace.clone())
            .tool_servers(primary, recall)
            .build()
            .expect("embedded runtime");

        *workspace.lock().await = Some("C:/updated".to_string());
        assert_eq!(
            runtime
                .runtime
                .state()
                .current_workspace
                .lock()
                .await
                .as_deref(),
            Some("C:/updated")
        );
        assert!(runtime
            .runtime
            .state()
            .tool_server
            .lock()
            .await
            .tool_defs(None)
            .await
            .expect("tool definitions")
            .is_empty());
    }
}
