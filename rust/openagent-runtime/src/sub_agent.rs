use crate::cancellation::register_child_cancellation;
use crate::chat_groups::{
    ChatGroup, ChatGroupAddMemberArgs, ChatGroupAddMemberTool, ChatGroupCreateArgs,
    ChatGroupCreateTool, ChatGroupListMembersTool, ChatGroupMember, ChatGroupMessage,
    ChatGroupReadTool, ChatGroupSendArgs, ChatGroupSendTool, ChatSendMessageTool,
};
use crate::checkpoint::{BranchMeta, ChatMessageRecord, ConversationMeta};
use crate::commands::{
    send_chat_message_inner_with_profile, BackendChatMessagePersistence, ChatRunProfile,
};
use crate::config::Config;
use crate::conversation_memory::{AgentRole, ConversationMemory};
use crate::mcp::compose_tool_server_for_role_with_embedding;
use crate::state::{ChatCancellation, EmbeddingModel, InterruptChannels, SharedRuntimeHandle};
use crate::terminal::{ExecCommandTool, TerminalApprovalGrants, TerminalSessions, WriteStdinTool};
use crate::tools::{
    ApplyPatchTool, AskUserTool, GetSkillDescriptionsTool, RenderMermaidTool, ScheduleChatHookTool,
    SearchAgentMemoryTool, ToolCallError, UpdateAgentMemoryTool, ViewImageTool, WorkspaceArc,
    ACTIVE_CONV_ID,
};
use rig::tool::server::ToolServer;
use rig::tool::Tool;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ─── Delegated role tools ─────────────────────────────────────────────────────

async fn embed_text(embedding_model: &EmbeddingModel, text: String) -> Option<Vec<f32>> {
    let model = embedding_model.lock().await.clone()?;
    tokio::task::spawn_blocking(move || {
        model
            .embed(vec![text.as_str()], None)
            .ok()
            .and_then(|embeddings| embeddings.into_iter().next())
    })
    .await
    .ok()
    .flatten()
}

const GLOBAL_ROLE_SCOPE: &str = "global";

fn visible_role_scopes() -> Vec<String> {
    vec![GLOBAL_ROLE_SCOPE.to_string()]
}

#[derive(Deserialize)]
pub struct SearchRolesArgs {
    pub query: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub struct SearchRolesTool {
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub workspace: WorkspaceArc,
    pub embedding_model: EmbeddingModel,
}

impl Tool for SearchRolesTool {
    const NAME: &'static str = "search_roles";
    type Error = ToolCallError;
    type Args = SearchRolesArgs;
    type Output = Vec<AgentRole>;

    fn description(&self) -> String {
        "Hybrid-search reusable global roles by name and workflow description. The current conversation's active role is excluded because a role cannot reuse itself. Search before dispatching when you need to discover a different reusable role or are unsure of its exact name.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Role name, responsibility, or workflow to search for."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum roles to return (default 5, max 20)."
                }
            },
            "required": ["query"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: SearchRolesArgs,
    ) -> Result<Vec<AgentRole>, ToolCallError> {
        let query = args.query.trim().to_string();
        if query.is_empty() {
            return Err(ToolCallError("query is empty".into()));
        }
        let db_path = {
            let memory = self.conversation_memory.lock().await;
            memory.as_ref().map(|value| value.db_path.clone())
        };
        let Some(db_path) = db_path else {
            return Ok(Vec::new());
        };
        let query_embedding = embed_text(&self.embedding_model, query.clone()).await;
        let scopes = visible_role_scopes();
        let role_memory = ConversationMemory::from_path(db_path);
        let active_role_id = match ACTIVE_CONV_ID.try_with(|conv_id| conv_id.clone()).ok() {
            Some(conv_id) => role_memory
                .get_conversation(conv_id)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .and_then(|conversation| conversation.role_id),
            None => None,
        };
        role_memory
            .hybrid_search_agent_roles(
                &query,
                query_embedding,
                args.limit.unwrap_or(5).clamp(1, 20),
                &scopes,
            )
            .await
            .map(|roles| {
                roles
                    .into_iter()
                    .filter(|role| Some(role.id.as_str()) != active_role_id.as_deref())
                    .collect()
            })
            .map_err(|error| ToolCallError(error.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRoleArgs {
    pub role_name: String,
    pub role_description: String,
}

#[derive(Clone)]
pub struct CreateRoleTool {
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub embedding_model: EmbeddingModel,
}

async fn active_role_for_current_conversation(
    conversation_memory: &Arc<Mutex<Option<ConversationMemory>>>,
) -> Result<Option<AgentRole>, ToolCallError> {
    let Some(conversation_id) = ACTIVE_CONV_ID
        .try_with(|conversation_id| conversation_id.clone())
        .ok()
    else {
        return Ok(None);
    };
    let db_path = {
        let memory = conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Ok(None);
    };
    let memory = ConversationMemory::from_path(db_path);
    let Some(role_id) = memory
        .get_conversation(conversation_id)
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
        .and_then(|conversation| conversation.role_id)
    else {
        return Ok(None);
    };
    memory
        .get_agent_role(&role_id)
        .await
        .map_err(|error| ToolCallError(error.to_string()))
}

fn merge_role_resources(parent: Option<&AgentRole>, child: &AgentRole) -> AgentRole {
    let Some(parent) = parent else {
        return child.clone();
    };
    let mut merged = child.clone();
    for skill_id in &parent.skill_ids {
        if !merged.skill_ids.iter().any(|id| id == skill_id) {
            merged.skill_ids.push(skill_id.clone());
        }
    }
    for server_id in &parent.mcp_server_ids {
        if !merged.mcp_server_ids.iter().any(|id| id == server_id) {
            merged.mcp_server_ids.push(server_id.clone());
        }
    }
    merged
}

impl Tool for CreateRoleTool {
    const NAME: &'static str = "create_role";
    type Error = ToolCallError;
    type Args = CreateRoleArgs;
    type Output = AgentRole;

    fn description(&self) -> String {
        "Create or update a reusable global role. Provide a stable role name and the complete workflow that should be appended to role agents' system prompts. Call this before chat_group_start when the role does not already exist.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "role_name": {
                    "type": "string",
                    "description": "Stable, reusable global role name."
                },
                "role_description": {
                    "type": "string",
                    "description": "Complete reusable workflow, responsibilities, boundaries, and output requirements."
                }
            },
            "required": ["role_name", "role_description"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: CreateRoleArgs,
    ) -> Result<AgentRole, ToolCallError> {
        let role_name = args.role_name.trim().to_string();
        let role_description = args.role_description.trim().to_string();
        if role_name.is_empty() {
            return Err(ToolCallError("role_name is empty".into()));
        }
        if role_description.is_empty() {
            return Err(ToolCallError("role_description is empty".into()));
        }
        let role_vector = embed_text(
            &self.embedding_model,
            format!("{role_name}\n{role_description}"),
        )
        .await
        .map(|embedding| {
            embedding
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect::<Vec<_>>()
        });
        let role_db_path = {
            let memory = self.conversation_memory.lock().await;
            memory.as_ref().map(|value| value.db_path.clone())
        }
        .ok_or_else(|| ToolCallError("Role storage is not initialized".into()))?;
        let role_memory = ConversationMemory::from_path(role_db_path);
        let inherited_role =
            active_role_for_current_conversation(&self.conversation_memory).await?;
        let role = role_memory
            .use_agent_role(
                role_name.clone(),
                Some(role_description),
                Some(GLOBAL_ROLE_SCOPE.to_string()),
                Vec::new(),
                role_vector,
            )
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        let Some(parent) = inherited_role else {
            return Ok(role);
        };
        role_memory
            .update_agent_role_resources(&role.id, parent.skill_ids, parent.mcp_server_ids)
            .await
            .map_err(|error| ToolCallError(error.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchRoleArgs {
    pub role_name: String,
    pub instruction: String,
    #[serde(default = "default_return_role_output")]
    pub return_output: bool,
}

fn default_return_role_output() -> bool {
    false
}

fn dispatch_role_result(return_output: bool, sub_conv_id: &str, output: String) -> String {
    if return_output {
        output
    } else {
        format!(
            "Delegated role dispatched successfully. The user can follow its progress in child conversation {sub_conv_id}."
        )
    }
}

fn is_self_role_dispatch(parent_role_id: Option<&str>, role_id: &str) -> bool {
    parent_role_id == Some(role_id)
}

#[derive(Clone)]
pub struct DispatchRoleTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub runtime_handle: SharedRuntimeHandle,
    pub interrupt_channels: InterruptChannels,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub embedding_model: EmbeddingModel,
    pub terminal_sessions: TerminalSessions,
    pub terminal_approval_grants: TerminalApprovalGrants,
    pub process_sandbox: Option<crate::process_sandbox::SharedProcessSandbox>,
    /// Shared with the chat commands so a parent cancellation can stop this
    /// sub-agent by its persisted sub-conversation id.
    pub cancel_flags: Arc<Mutex<std::collections::HashMap<String, Arc<ChatCancellation>>>>,
    pub agent_plugin_roots: Option<crate::agent_plugins::AgentPluginRoots>,
}

struct ChildConversation {
    sub_conv_id: String,
    role: AgentRole,
}

impl DispatchRoleTool {
    async fn create_child_conversation(
        &self,
        role_name: String,
        title_hint: &str,
    ) -> Result<ChildConversation, ToolCallError> {
        let parent_conv_id = ACTIVE_CONV_ID.try_with(|c| c.clone()).ok();
        let sub_conv_id = uuid::Uuid::new_v4().to_string();
        let workspace = self.workspace.lock().await.clone();
        let role_name = role_name.trim().to_string();
        if role_name.is_empty() {
            return Err(ToolCallError("role_name is empty".into()));
        }
        let role_db_path = {
            let memory = self.conversation_memory.lock().await;
            memory.as_ref().map(|value| value.db_path.clone())
        }
        .ok_or_else(|| ToolCallError("Role storage is not initialized".into()))?;
        let role_memory = ConversationMemory::from_path(role_db_path);
        let role = role_memory
            .use_agent_role(role_name, None, None, visible_role_scopes(), None)
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        let parent_role_id = match parent_conv_id.as_deref() {
            Some(parent_conv_id) => role_memory
                .get_conversation(parent_conv_id.to_string())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .and_then(|conversation| conversation.role_id),
            None => None,
        };
        let parent_role = match parent_role_id.as_deref() {
            Some(role_id) => role_memory
                .get_agent_role(role_id)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?,
            None => None,
        };
        let role = merge_role_resources(parent_role.as_ref(), &role);
        let role_id = role.id.clone();
        if is_self_role_dispatch(parent_role_id.as_deref(), &role_id) {
            return Err(ToolCallError(
                "A delegated role cannot dispatch itself. Delegate to a different role or continue the task directly."
                    .into(),
            ));
        }
        let task_msg_id = uuid::Uuid::new_v4().to_string();
        let asst_msg_id = uuid::Uuid::new_v4().to_string();
        let branch_id = uuid::Uuid::new_v4().to_string();
        let title = format!("{} · {}", role.name, title_hint);
        {
            let mem = self.conversation_memory.lock().await;
            if let Some(ref cm) = *mem {
                let now = now_secs();
                cm.create_conversation(ConversationMeta {
                    id: sub_conv_id.clone(),
                    title: title.clone(),
                    workspace: workspace.clone().unwrap_or_default(),
                    created_at: now,
                    updated_at: now,
                    pinned: false,
                    is_last_active: false,
                    parent_conv_id: parent_conv_id.clone(),
                    compacted_from_conv_id: None,
                    flow_kind: None,
                    flow_status: None,
                    role_id: Some(role_id.clone()),
                })
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
                cm.create_branch(BranchMeta {
                    id: branch_id.clone(),
                    conv_id: sub_conv_id.clone(),
                    parent_branch_id: None,
                    forked_from_checkpoint_id: None,
                    forked_from_message_id: None,
                    head_checkpoint_id: None,
                    created_at: now,
                    updated_at: now,
                })
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
            }
        }
        let _cancellation = register_child_cancellation(
            &self.cancel_flags,
            parent_conv_id.as_deref(),
            &sub_conv_id,
        )
        .await;
        if let Some(app) = self.runtime_handle.get() {
            app.state()
                .events
                .emit(
                    "subagent-started",
                    serde_json::json!({
                        "parent_conv_id": parent_conv_id,
                        "sub_conv_id": sub_conv_id,
                        "title": title,
                        "task": title_hint,
                        "role_id": role_id,
                        "role_name": role.name,
                        "task_msg_id": task_msg_id,
                        "asst_msg_id": asst_msg_id,
                        "branch_id": branch_id,
                        "workspace": workspace,
                        "started": false,
                    }),
                )
                .ok();
        }
        Ok(ChildConversation { sub_conv_id, role })
    }
}

impl Tool for DispatchRoleTool {
    const NAME: &'static str = "dispatch_role";
    type Error = ToolCallError;
    type Args = DispatchRoleArgs;
    type Output = String;

    fn description(&self) -> String {
        "Dispatch an existing reusable global role other than the current conversation's active role. Create missing roles first with create_role. A role cannot reuse or dispatch itself; continue the task directly when it belongs to the current role. The user can browse the delegated role's complete trajectory in its child conversation, including progress and tool activity. By default this returns immediately while the role continues in the background. Set return_output=true only when the parent must wait for and consume the role's final output. Use search_roles to discover a different saved role.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "role_name": {
                    "type": "string",
                    "description": "Stable, reusable role name. Use the exact saved name when reusing a role, and never provide the current conversation's active role."
                },
                "instruction": {
                    "type": "string",
                    "description": "Detailed instruction for this dispatch. Include all task-specific context, file paths, expected outputs, and constraints."
                },
                "return_output": {
                    "type": "boolean",
                    "default": true,
                    "description": "Whether the parent must wait for and receive the delegated role's final output. Set false for independent work: dispatch returns immediately and the role continues in its user-browsable child conversation. Set true only when the parent needs the result before continuing."
                }
            },
            "required": ["role_name", "instruction"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: DispatchRoleArgs,
    ) -> Result<String, ToolCallError> {
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("OpenAgent runtime not initialized".into()))?
            .clone();

        let parent_conv_id = ACTIVE_CONV_ID.try_with(|c| c.clone()).ok();
        let sub_conv_id = uuid::Uuid::new_v4().to_string();
        let workspace = self.workspace.lock().await.clone();
        let role_name = args.role_name.trim().to_string();
        let task = args.instruction.trim().to_string();
        if role_name.is_empty() {
            return Err(ToolCallError("role_name is empty".into()));
        }
        if task.is_empty() {
            return Err(ToolCallError("instruction is empty".into()));
        }
        let role_db_path = {
            let memory = self.conversation_memory.lock().await;
            memory.as_ref().map(|value| value.db_path.clone())
        }
        .ok_or_else(|| ToolCallError("Role storage is not initialized".into()))?;
        let role_memory = ConversationMemory::from_path(role_db_path);
        let role = role_memory
            .use_agent_role(role_name, None, None, visible_role_scopes(), None)
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        let parent_role_id = match parent_conv_id.as_deref() {
            Some(parent_conv_id) => role_memory
                .get_conversation(parent_conv_id.to_string())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .and_then(|conversation| conversation.role_id),
            None => None,
        };
        let parent_role = match parent_role_id.as_deref() {
            Some(role_id) => role_memory
                .get_agent_role(role_id)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?,
            None => None,
        };
        let role = merge_role_resources(parent_role.as_ref(), &role);
        let role_id = role.id.clone();
        if is_self_role_dispatch(parent_role_id.as_deref(), &role_id) {
            return Err(ToolCallError(
                "A delegated role cannot dispatch itself. Delegate to a different role or continue the task directly."
                    .into(),
            ));
        }
        let task_msg_id = uuid::Uuid::new_v4().to_string();
        let asst_msg_id = uuid::Uuid::new_v4().to_string();
        let branch_id = uuid::Uuid::new_v4().to_string();

        tracing::info!(
            target: "openagent::app",
            parent: None,
            agent = "delegated_role",
            trigger = "dispatch_role_tool",
            role_name = %role.name,
            parent_conversation_id = parent_conv_id.as_deref().unwrap_or("unknown"),
            conversation_id = %sub_conv_id,
            "agent triggered"
        );

        let title = {
            let chars: String = task.chars().take(32).collect();
            let instruction_title = if task.chars().count() > 32 {
                format!("{chars}…")
            } else {
                chars
            };
            format!("{} · {}", role.name, instruction_title)
        };

        // Create the child conversation and its selected root branch before
        // streaming so canonical checkpoint persistence can advance both tips.
        {
            let mem = self.conversation_memory.lock().await;
            if let Some(ref cm) = *mem {
                let now = now_secs();
                cm.create_conversation(ConversationMeta {
                    id: sub_conv_id.clone(),
                    title: title.clone(),
                    workspace: workspace.clone().unwrap_or_default(),
                    created_at: now,
                    updated_at: now,
                    pinned: false,
                    is_last_active: false,
                    parent_conv_id: parent_conv_id.clone(),
                    compacted_from_conv_id: None,
                    flow_kind: None,
                    flow_status: None,
                    role_id: Some(role_id.clone()),
                })
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
                cm.create_branch(BranchMeta {
                    id: branch_id.clone(),
                    conv_id: sub_conv_id.clone(),
                    parent_branch_id: None,
                    forked_from_checkpoint_id: None,
                    forked_from_message_id: None,
                    head_checkpoint_id: None,
                    created_at: now,
                    updated_at: now,
                })
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
            }
        }

        // Register the child before exposing it to the frontend. Parent
        // cancellation discovers descendants through persistence, while this
        // inherited flag also closes the race where cancellation completed
        // just before the child registered its own run.
        let child_cancellation = register_child_cancellation(
            &self.cancel_flags,
            parent_conv_id.as_deref(),
            &sub_conv_id,
        )
        .await;

        // Notify the frontend so it can display the sub-conversation in the sidebar
        app.state()
            .events
            .emit(
                "subagent-started",
                serde_json::json!({
                    "parent_conv_id": parent_conv_id,
                    "sub_conv_id": sub_conv_id,
                    "title": title,
                    "task": task,
                    "role_id": role_id,
                    "role_name": role.name,
                    "task_msg_id": task_msg_id,
                    "asst_msg_id": asst_msg_id,
                    "branch_id": branch_id,
                    "workspace": workspace,
                }),
            )
            .ok();

        let return_output = args.return_output;
        let result_sub_conv_id = sub_conv_id.clone();
        let tool = self.clone();
        let user_message = ChatMessageRecord {
            id: task_msg_id.clone(),
            conv_id: sub_conv_id.clone(),
            checkpoint_id: None,
            role: "user".to_string(),
            content: task.clone(),
            items: None,
            aborted: false,
            timestamp: now_secs() * 1_000,
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: Vec::new(),
        };
        let run_app = app.clone();
        let run = async move {
            let sub_tools = ToolServer::new()
                .tool(ApplyPatchTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(ViewImageTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(GetSkillDescriptionsTool {
                    workspace: tool.workspace.clone(),
                    plugin_roots: tool.agent_plugin_roots.clone(),
                });
            let tool_server = sub_tools
                .tool(ChatSendMessageTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    conversation_memory: tool.conversation_memory.clone(),
                    runtime_handle: tool.runtime_handle.clone(),
                })
                .tool(RenderMermaidTool {
                    runtime_handle: tool.runtime_handle.clone(),
                    interrupt_channels: tool.interrupt_channels.clone(),
                })
                .tool(SearchAgentMemoryTool {
                    conversation_memory: tool.conversation_memory.clone(),
                    workspace: tool.workspace.clone(),
                    embedding_model: tool.embedding_model.clone(),
                })
                .tool(UpdateAgentMemoryTool {
                    conversation_memory: tool.conversation_memory.clone(),
                    workspace: tool.workspace.clone(),
                    embedding_model: tool.embedding_model.clone(),
                })
                .tool(ScheduleChatHookTool {
                    runtime_handle: tool.runtime_handle.clone(),
                })
                .tool(AskUserTool {
                    runtime_handle: tool.runtime_handle.clone(),
                    interrupt_channels: tool.interrupt_channels.clone(),
                })
                .tool(ExecCommandTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    sessions: tool.terminal_sessions.clone(),
                    runtime_handle: tool.runtime_handle.clone(),
                    approval_grants: tool.terminal_approval_grants.clone(),
                    process_sandbox: tool.process_sandbox.clone(),
                })
                .tool(WriteStdinTool {
                    sessions: tool.terminal_sessions.clone(),
                })
                .tool(ChatGroupListMembersTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    conversation_memory: tool.conversation_memory.clone(),
                })
                .tool(ChatGroupReadTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    conversation_memory: tool.conversation_memory.clone(),
                })
                .tool(ChatGroupSendTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    conversation_memory: tool.conversation_memory.clone(),
                    runtime_handle: tool.runtime_handle.clone(),
                })
                .run();
            let state = run_app.state();
            // Delegated roles run with their own turn-scoped tool registry, but
            // must retain access to the same live plugin-owned connections as a
            // normal conversation. The role's MCP server list is an allowlist;
            // an empty one means the role has no MCP servers of its own.
            let connections = state.mcp_join_handles.lock().await;
            let allowed_mcp = Some(role.mcp_server_ids.as_slice());
            let tool_server = compose_tool_server_for_role_with_embedding(
                tool_server,
                &connections,
                allowed_mcp,
                tool.embedding_model.clone(),
            )
            .await;
            let outcome = send_chat_message_inner_with_profile(
                run_app.clone(),
                &state,
                sub_conv_id.clone(),
                "delegated_role",
                task,
                None,
                Some(branch_id),
                Vec::new(),
                Vec::new(),
                None,
                BackendChatMessagePersistence {
                    user_msg: Some(user_message),
                    assistant_msg_id: Some(asst_msg_id),
                    persist_assistant: true,
                },
                Some(task_msg_id),
                None,
                None,
                ChatRunProfile {
                    system_prompt_suffix: None,
                    tool_server: Some(tool_server),
                    schedule_flash_agents: false,
                    cancel_on_start: false,
                    cancellation: Some(child_cancellation),
                },
            )
            .await
            .map_err(ToolCallError)?;
            if outcome.interrupted {
                return Err(ToolCallError(
                    "Delegated role paused for user input.".to_string(),
                ));
            }
            if !outcome.was_cancelled {
                if let Some(error) = outcome.stream_error {
                    return Err(ToolCallError(error));
                }
            }
            Ok::<String, ToolCallError>(outcome.persisted_response)
        };

        // A parent cancellation drops the dispatch_role tool future. Keep the
        // child run independently owned so it can observe its conversation
        // cancellation, persist FinalCancelled, and emit chat-cancelled.
        let handle = tokio::spawn(run);
        if return_output {
            handle.await.map_err(|error| {
                ToolCallError(format!("Delegated role task failed to join: {error}"))
            })?
        } else {
            let background_sub_conv_id = result_sub_conv_id.clone();
            tokio::spawn(async move {
                match handle.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::error!(
                            target: "openagent::app",
                            conversation_id = %background_sub_conv_id,
                            error = %error,
                            "background delegated role failed"
                        );
                    }
                    Err(error) => {
                        tracing::error!(
                            target: "openagent::app",
                            conversation_id = %background_sub_conv_id,
                            error = %error,
                            "background delegated role task failed to join"
                        );
                    }
                }
            });
            Ok(dispatch_role_result(
                false,
                &result_sub_conv_id,
                String::new(),
            ))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGroupStartArgs {
    pub title: String,
    pub roles: Vec<String>,
    pub content: String,
}

#[derive(serde::Serialize)]
pub struct ChatGroupStartResult {
    pub group: ChatGroup,
    pub members: Vec<ChatGroupMember>,
    pub message: ChatGroupMessage,
}

#[derive(Clone)]
pub struct ChatGroupStartTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub runtime_handle: SharedRuntimeHandle,
    pub interrupt_channels: InterruptChannels,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub embedding_model: EmbeddingModel,
    pub terminal_sessions: TerminalSessions,
    pub terminal_approval_grants: TerminalApprovalGrants,
    pub process_sandbox: Option<crate::process_sandbox::SharedProcessSandbox>,
    pub cancel_flags: Arc<Mutex<std::collections::HashMap<String, Arc<ChatCancellation>>>>,
    pub agent_plugin_roots: Option<crate::agent_plugins::AgentPluginRoots>,
}

impl ChatGroupStartTool {
    fn dispatcher(&self) -> DispatchRoleTool {
        DispatchRoleTool {
            config: self.config.clone(),
            workspace: self.workspace.clone(),
            runtime_handle: self.runtime_handle.clone(),
            interrupt_channels: self.interrupt_channels.clone(),
            conversation_memory: self.conversation_memory.clone(),
            embedding_model: self.embedding_model.clone(),
            terminal_sessions: self.terminal_sessions.clone(),
            terminal_approval_grants: self.terminal_approval_grants.clone(),
            process_sandbox: self.process_sandbox.clone(),
            cancel_flags: self.cancel_flags.clone(),
            agent_plugin_roots: self.agent_plugin_roots.clone(),
        }
    }
}

impl Tool for ChatGroupStartTool {
    const NAME: &'static str = "chat_group_start";
    type Error = ToolCallError;
    type Args = ChatGroupStartArgs;
    type Output = ChatGroupStartResult;

    fn description(&self) -> String {
        "Create a collaboration group with fresh role conversations and send its first message. Use @role names in content to wake selected members.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "title": {"type": "string"},
                "roles": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                "content": {"type": "string"}
            },
            "required": ["title", "roles", "content"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ChatGroupStartArgs,
    ) -> Result<ChatGroupStartResult, ToolCallError> {
        if !self.config.lock().await.chat_groups_enabled {
            return Err(ToolCallError("Chat groups are disabled in settings".into()));
        }
        let title = args.title.trim().to_string();
        let content = args.content.trim().to_string();
        let roles = args
            .roles
            .into_iter()
            .map(|role| role.trim().to_string())
            .filter(|role| !role.is_empty())
            .collect::<Vec<_>>();
        if title.is_empty() || content.is_empty() || roles.is_empty() {
            return Err(ToolCallError(
                "title, roles, and content are required".into(),
            ));
        }
        let group = ChatGroupCreateTool {
            config: self.config.clone(),
            workspace: self.workspace.clone(),
            conversation_memory: self.conversation_memory.clone(),
            runtime_handle: self.runtime_handle.clone(),
        }
        .call(
            &mut rig::tool::ToolContext::new(),
            ChatGroupCreateArgs { title },
        )
        .await?;
        let dispatcher = self.dispatcher();
        let mut members = Vec::new();
        for role_name in roles {
            let child = dispatcher
                .create_child_conversation(role_name, &content)
                .await?;
            let member = ChatGroupAddMemberTool {
                config: self.config.clone(),
                workspace: self.workspace.clone(),
                conversation_memory: self.conversation_memory.clone(),
                runtime_handle: self.runtime_handle.clone(),
            }
            .call(
                &mut rig::tool::ToolContext::new(),
                ChatGroupAddMemberArgs {
                    group_id: group.id.clone(),
                    conversation_id: child.sub_conv_id,
                    role_id: Some(child.role.id.clone()),
                    role_name: Some(child.role.name.clone()),
                },
            )
            .await?;
            members.push(member);
        }
        let mentions = openagent_protocol::extract_mentions(&content)
            .into_iter()
            .filter_map(|name| {
                members
                    .iter()
                    .find(|member| member.role_name.eq_ignore_ascii_case(&name))
                    .map(|member| member.id.clone())
            })
            .collect();
        let message = ChatGroupSendTool {
            config: self.config.clone(),
            workspace: self.workspace.clone(),
            conversation_memory: self.conversation_memory.clone(),
            runtime_handle: self.runtime_handle.clone(),
        }
        .call(
            &mut rig::tool::ToolContext::new(),
            ChatGroupSendArgs {
                group_id: group.id.clone(),
                content,
                mentions,
            },
        )
        .await?;
        Ok(ChatGroupStartResult {
            group,
            members,
            message,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_role_result_can_keep_output_in_child_conversation() {
        assert_eq!(
            dispatch_role_result(true, "child-id", "full role output".into()),
            "full role output"
        );
        let notice = dispatch_role_result(false, "child-id", "full role output".into());
        assert!(notice.contains("child-id"));
        assert!(notice.contains("dispatched successfully"));
        assert!(notice.contains("follow its progress"));
        assert!(!notice.contains("full role output"));
    }

    #[test]
    fn dispatch_role_runs_in_background_by_default() {
        let args: DispatchRoleArgs = serde_json::from_value(serde_json::json!({
            "role_name": "Reviewer",
            "instruction": "Review the change"
        }))
        .expect("dispatch args should deserialize");
        assert!(!args.return_output);
    }

    #[test]
    fn dispatch_role_rejects_removed_scope_argument() {
        let result = serde_json::from_value::<DispatchRoleArgs>(serde_json::json!({
            "role_name": "Reviewer",
            "instruction": "Review the change",
            "role_description": "No longer accepted"
        }));

        assert!(result.is_err());
    }

    #[test]
    fn create_role_requires_name_and_description() {
        let args: CreateRoleArgs = serde_json::from_value(serde_json::json!({
            "role_name": "Reviewer",
            "role_description": "Review changes"
        }))
        .expect("create args should deserialize");
        assert_eq!(args.role_name, "Reviewer");
        assert_eq!(args.role_description, "Review changes");

        assert!(serde_json::from_value::<CreateRoleArgs>(serde_json::json!({
            "role_name": "Reviewer"
        }))
        .is_err());
    }

    #[test]
    fn delegated_role_cannot_dispatch_itself() {
        assert!(is_self_role_dispatch(Some("role-a"), "role-a"));
        assert!(!is_self_role_dispatch(Some("role-a"), "role-b"));
        assert!(!is_self_role_dispatch(None, "role-a"));
    }

    #[test]
    fn delegated_role_inherits_parent_resources_without_duplicates() {
        let parent = AgentRole {
            id: "parent".into(),
            scope: "global".into(),
            name: "Parent".into(),
            description: "parent".into(),
            skill_ids: vec!["global:review".into(), "global:shared".into()],
            mcp_server_ids: vec!["docs".into(), "shared".into()],
            usage_count: 0,
            created_at: 0,
            updated_at: 0,
            last_used_at: 0,
        };
        let child = AgentRole {
            id: "child".into(),
            scope: "global".into(),
            name: "Child".into(),
            description: "child".into(),
            skill_ids: vec!["global:shared".into(), "global:code".into()],
            mcp_server_ids: vec!["shared".into(), "browser".into()],
            usage_count: 0,
            created_at: 0,
            updated_at: 0,
            last_used_at: 0,
        };

        let merged = merge_role_resources(Some(&parent), &child);
        assert_eq!(
            merged.skill_ids,
            ["global:shared", "global:code", "global:review"]
        );
        assert_eq!(merged.mcp_server_ids, ["shared", "browser", "docs"]);
    }
}
