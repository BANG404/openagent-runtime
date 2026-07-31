pub mod chat_lifecycle;
pub mod checkpoint;
pub mod commands;
pub mod config;
pub mod context;
pub mod context_compaction;
pub mod conversation_memory;
pub mod embedding;
pub mod goal;
pub mod html_preview_protocol;
pub mod mcp;
pub mod skills;
pub mod state;
pub mod structured_output;
pub mod sub_agent;
pub mod terminal;
pub mod tool_approval;
pub mod tools;
pub mod tracing_setup;
pub mod wsl;

use commands::get_workspace_launch_context;
use config::{ensure_global_memory, load_config};
use conversation_memory::ConversationMemory;
use openagent_runtime::RuntimeEventBus;
use state::{
    AppState, ChatCancellation, HtmlPreviewRoots, InterruptChannels, OpenAgentRuntime,
    SharedRuntimeHandle,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

pub use openagent_runtime::{
    AgentInputRequest, ChatModelBinding, CommandSpec, InputError, ResolvedInput,
    ResumeInterruptRequest, SubmissionOutcome, SubmitInterruptResponseRequest,
};

/// Fully constructed, transport-independent application runtime.
///
/// Hosts own their process lifecycle and transport adapters. They manage the
/// returned state in Tauri, expose it through HTTP, or embed the runtime
/// directly without the SDK selecting a transport.
pub struct RuntimeBootstrap {
    pub initial_locale: String,
    pub runtime: Arc<OpenAgentRuntime>,
    pub state: AppState,
    pub html_preview_roots: HtmlPreviewRoots,
}

pub fn bootstrap_runtime(agent_server: bool) -> RuntimeBootstrap {
    if let Err(error) = config::ensure_config_dir() {
        eprintln!("[openagent] Failed to prepare application data directory: {error}");
    }
    let mut config = load_config().unwrap_or_else(|error| {
        eprintln!("[openagent] Failed to load config, using defaults: {error}");
        Default::default()
    });
    if !config::config_path().exists() {
        match config::update_config(config.clone(), |_| Ok(())) {
            Ok((saved, ())) => config = saved,
            Err(error) => {
                eprintln!("[openagent] Failed to create default config: {error}");
            }
        }
    }
    let _ = ensure_global_memory();
    if let Err(error) = skills::ensure_default_skills() {
        eprintln!("[openagent] Failed to install default skills: {error}");
    }

    let conversation_memory = ConversationMemory::try_new(config::config_dir())
        .map_err(|error| eprintln!("[openagent] ConversationMemory init failed: {error}"))
        .ok();
    let initial_locale = config.language.clone();
    let web_search_enabled = config.web_search.is_configured();
    let config = Arc::new(Mutex::new(config));
    let initial_workspace = agent_server
        .then(get_workspace_launch_context)
        .and_then(|context| context.workspace)
        .filter(|workspace| !workspace.is_empty());
    let workspace: tools::WorkspaceArc = Arc::new(Mutex::new(initial_workspace));
    let interrupt_channels: InterruptChannels = Arc::new(Mutex::new(HashMap::new()));
    let runtime_handle = SharedRuntimeHandle::default();
    let terminal_sessions: terminal::TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
    let terminal_approval_grants: terminal::TerminalApprovalGrants =
        Arc::new(Mutex::new(std::collections::HashSet::new()));
    let html_preview_roots: HtmlPreviewRoots = Arc::new(std::sync::RwLock::new(HashMap::new()));
    let conversation_memory = Arc::new(Mutex::new(conversation_memory));
    let embedding_model: state::EmbeddingModel = Arc::new(Mutex::new(None));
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
        RuntimeEventBus::default(),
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
    assert!(
        runtime_handle.set(&runtime),
        "runtime handle must only be initialized once"
    );

    RuntimeBootstrap {
        initial_locale,
        runtime,
        state,
        html_preview_roots,
    }
}
