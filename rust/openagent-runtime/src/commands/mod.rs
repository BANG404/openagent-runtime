use crate::checkpoint::{
    append_serializable_message, checkpoint_agent_messages, checkpoint_has_tag,
    checkpoint_turn_metadata, checkpoint_user_authored_texts,
    messages_for_provider_from_serializable, messages_from_checkpoint, messages_from_serializable,
    persisted_tool_loads, request_for_provider_from_checkpoint_with_roles,
    serializable_request_for_provider_with_roles, to_serializable, AgentMessageTag, AttachmentKind,
    BranchMeta, ChatMessageRecord, ChatTaskUsage, CheckpointData, CheckpointMessage,
    CheckpointMetadataFields, CheckpointPhase, ConvPatch, ConversationMeta, FileChange,
    ProviderRoleReference, SerializableContent, SerializableMessage, TaskTrace,
};
use crate::config::{
    self, normalize_config, AgentConfig, Config, DefaultModelBinding, FlashAgentConfig,
    McpServerConfig, ProviderConfig, ReasoningEffort, RecentWorkspace,
};
use crate::context::{
    build_follow_up_suggestions_task, build_hook_agent_preamble, build_hook_agent_task,
    build_memory_agent_preamble, build_memory_agent_task, build_memory_search_query_preamble,
    build_memory_search_query_task, build_new_conversation_suggestions_task,
    build_suggestions_agent_preamble, build_system_prompt, build_title_agent_preamble,
    build_title_agent_task, get_git_branch,
};
use crate::context_compaction::{
    build_compacted_history, parse_summary_response, plan_compaction, plan_forced_compaction,
};
use crate::conversation_memory::{
    normalize_agent_memory_content, AgentMemoryEntry, AgentMemoryImportEntry,
    AgentMemorySaveOutcome, AgentRole, ConversationMemory, ConversationPage,
    ConversationPageCursor,
};
use crate::mcp;
use crate::plugin_flow::FlowState;
use crate::skills::{self, SkillMetadata};
use crate::state::{
    AppState, EmbeddingModel, OpenAgentRuntime, PendingFlashAgentRun, ScheduledChatHookDefinition,
};
use crate::tools::{
    AskUserArgs, AskUserInterruptEnvelope, AskUserRequestPayload, ScheduleChatHookArgs,
    ScheduleChatHookTool,
};
use base64::Engine;
use futures::StreamExt;
pub use openagent_protocol::{ChatModelBinding, UserMessageContext};
use rig::agent::MultiTurnStreamItem;
use rig::completion::Message;
use rig::message::ToolResultContent;
use rig::message::{
    AssistantContent, DocumentMediaType, ImageMediaType, Text, ToolChoice, UserContent,
};
use rig::providers::{anthropic, openai};
use rig::streaming::{StreamedAssistantContent, StreamedUserContent, StreamingChat};
use rig::tool::server::ToolServerHandle;
use rig::tool::Tool;
use rig::OneOrMany;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc};
use std::time::{SystemTime, UNIX_EPOCH};
mod system;
pub use system::*;
#[macro_use]
mod chat_common;
pub(crate) use chat_common::*;
#[macro_use]
mod providers;
pub use providers::*;
mod settings;
pub use settings::*;
mod diagnostics;
mod problem_reports;
pub use diagnostics::*;
pub use problem_reports::*;
mod workspace;
pub use workspace::*;
mod remote_gateway;
pub use remote_gateway::*;
mod conversation_store;
pub use conversation_store::*;
mod inspector_database;
pub use inspector_database::*;
mod chat_interrupt;
use chat_interrupt::*;
mod chat_entry;
pub use chat_entry::*;
mod agent_facade;
pub use agent_facade::*;
mod agent_plugins;
mod local_plugin_refresh;
pub use agent_plugins::*;
pub use local_plugin_refresh::{
    complete_local_plugin_refresh_preparation, refresh_local_agent_plugins,
    start_local_plugin_source_watcher,
};
mod chat_run;
pub use chat_run::*;
mod scheduled_chat;
pub use scheduled_chat::*;
mod memory_drafts_agents;
pub use memory_drafts_agents::*;
mod roles;
pub use roles::*;
mod terminal_sessions;
pub use terminal_sessions::*;
mod skills_files_mcp;
pub use skills_files_mcp::*;
#[cfg(debug_assertions)]
mod dev_api;
#[cfg(debug_assertions)]
pub use dev_api::*;
