pub mod agent_plugins;
pub mod automation_hooks;
pub mod benchmark;
pub mod channels;
pub mod chat_lifecycle;
pub mod checkpoint;
mod checkpoint_file_projection;
pub mod commands;
pub mod config;
pub mod context;
pub mod context_compaction;
pub mod conversation_hooks;
pub mod conversation_memory;
pub mod conversation_ui;
pub mod embedding;
pub mod file_change_projection;
pub mod file_tools;
pub mod mcp;
pub mod mcp_oauth;
pub mod model;
#[cfg(test)]
#[path = "../tests/support/model.rs"]
mod model_fixture;
pub mod multi_agent_v2;
pub mod permissions;
pub(crate) mod plugin_bridge;
pub mod plugin_compatibility;
mod plugin_embedding;
pub mod plugin_flow;
pub mod plugin_i18n;
pub(crate) mod plugin_mcp_lifecycle;
pub mod plugin_process_policy;
pub mod process_sandbox;
pub mod skills;
pub mod state;
pub mod structured_output;
pub mod sub_agent;
pub mod terminal;
pub mod tool_approval;
pub mod tools;
pub mod tracing_setup;
pub mod wsl;

mod builder;
mod cancellation;
mod events;
mod openai_compat;
mod patch_text;
mod secret_store;
mod workspace_fs;

pub use builder::{RuntimeBootstrap, RuntimeBuilder, RuntimeBuilderError};
pub use cancellation::{ActiveModelRequestGuard, ChatCancellation};
pub use checkpoint::{BranchMeta, ConvPatch, ConversationMeta, RenderableCheckpoint};
pub use conversation_memory::{
    ConversationMemory as SqliteConversationStore, ConversationPage, ConversationPageCursor,
};
pub use events::{
    EventSink, EventSinkError, RuntimeEvent, RuntimeEventBus, RuntimeEventEmitter,
    RuntimeEventReceiver,
};
pub use openagent_protocol::{
    AgentInputRequest, ChatModelBinding, CommandSpec, CreateConversationRequest, InputError,
    ResolvedInput, ResumeInterruptRequest, SubmissionOutcome, SubmitInterruptResponseRequest,
    UserMessageContext,
};
pub use rig::tool::server::{
    ToolServer as RuntimeToolRegistry, ToolServerHandle as RuntimeToolServer,
};
pub use rig::tool::{
    DynamicTool as RuntimeDynamicTool, Tool as RuntimeTool, ToolContext as RuntimeToolContext,
    ToolExecutionError as RuntimeToolExecutionError,
};
pub use state::{OpenAgentRuntime, RuntimeAsset, RuntimeHost};
pub use tools::WorkspaceArc as RuntimeWorkspace;
