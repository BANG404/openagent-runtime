use crate::checkpoint::{BranchMeta, ChatMessageRecord, ConversationMeta};
use crate::commands::{
    send_chat_message_inner_with_profile, BackendChatMessagePersistence, ChatRunProfile,
};
use crate::config::Config;
use crate::conversation_memory::{AgentRole, ConversationMemory};
use crate::state::{ChatCancellation, EmbeddingModel, InterruptChannels, SharedRuntimeHandle};
use crate::terminal::{
    TerminalApprovalGrants, TerminalExecTool, TerminalKillTool, TerminalListTool, TerminalReadTool,
    TerminalSessions, TerminalStartTool, TerminalWriteTool,
};
use crate::tools::{
    AskUserTool, EditFileTool, FetchTool, GetSkillDescriptionsTool, GlobTool, GrepTool, LsTool,
    ReadFileTool, RenderHtmlTool, RenderMermaidTool, ScheduleChatHookTool, SearchAgentMemoryTool,
    ToolCallError, UpdateAgentMemoryTool, WebSearchTool, WorkspaceArc, WriteFileTool,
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

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleScopeArg {
    Global,
    Project,
}

fn role_scope_value(scope: RoleScopeArg, workspace: Option<&str>) -> Result<String, ToolCallError> {
    match scope {
        RoleScopeArg::Global => Ok(GLOBAL_ROLE_SCOPE.to_string()),
        RoleScopeArg::Project => workspace
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| ToolCallError("Project role scope requires an active workspace".into())),
    }
}

fn visible_role_scopes(workspace: Option<&str>) -> Vec<String> {
    workspace
        .filter(|value| !value.is_empty())
        .map(|value| vec![value.to_string(), GLOBAL_ROLE_SCOPE.to_string()])
        .unwrap_or_else(|| vec![GLOBAL_ROLE_SCOPE.to_string()])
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
        "Hybrid-search reusable global roles and roles from the active project by name and workflow description. The current conversation's active role is excluded because a role cannot reuse itself. Project roles are available only inside their project. Search before dispatching when you need to discover a different reusable role or are unsure of its exact name.".to_string()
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
        let workspace = self.workspace.lock().await.clone();
        let scopes = visible_role_scopes(workspace.as_deref());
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
pub struct DispatchRoleArgs {
    pub role_name: String,
    pub instruction: String,
    #[serde(default)]
    pub role_description: Option<String>,
    #[serde(default)]
    pub scope: Option<RoleScopeArg>,
    #[serde(default = "default_return_role_output")]
    pub return_output: bool,
}

fn default_return_role_output() -> bool {
    true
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

async fn register_delegated_cancellation(
    cancel_flags: &Arc<Mutex<std::collections::HashMap<String, Arc<ChatCancellation>>>>,
    parent_conv_id: Option<&str>,
    sub_conv_id: &str,
) -> Arc<ChatCancellation> {
    let cancellation = Arc::new(ChatCancellation::new());
    let mut flags = cancel_flags.lock().await;
    if parent_conv_id
        .and_then(|parent_id| flags.get(parent_id))
        .is_some_and(|parent| parent.is_cancelled())
    {
        cancellation.cancel();
    }
    flags.insert(sub_conv_id.to_string(), cancellation.clone());
    cancellation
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

impl Tool for DispatchRoleTool {
    const NAME: &'static str = "dispatch_role";
    type Error = ToolCallError;
    type Args = DispatchRoleArgs;
    type Output = String;

    fn description(&self) -> String {
        "Dispatch a reusable global or project role other than the current conversation's active role. A role cannot reuse or dispatch itself; continue the task directly when it belongs to the current role. The user can browse the delegated role's complete trajectory in its child conversation, including progress and tool activity. Use return_output=false for independent work that the parent does not need to block on: the tool returns immediately after dispatch succeeds while the role continues in the background. Use return_output=true only when the parent must wait for and consume the role's final output. For a new role, provide role_name, role_description, scope, and instruction; the role is saved automatically. For an existing role, provide role_name and instruction, with an optional scope to disambiguate. Without a scope, the active project's role is preferred over a global role with the same name. The saved role description is appended to the delegated agent's system prompt as its workflow. Use search_roles to discover a different saved role.".to_string()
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
                "role_description": {
                    "type": "string",
                    "description": "Reusable role workflow appended to the delegated agent's system prompt. Required only when creating a role; omit it when reusing a saved role."
                },
                "scope": {
                    "type": "string",
                    "enum": ["global", "project"],
                    "description": "Storage scope. Required when role_description creates a role. Project roles are available only in the active workspace."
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
        let role_description = args
            .role_description
            .map(|description| description.trim().to_string())
            .filter(|description| !description.is_empty());
        let create_scope = match (role_description.is_some(), args.scope) {
            (true, Some(scope)) => Some(role_scope_value(scope, workspace.as_deref())?),
            (true, None) => {
                return Err(ToolCallError(
                    "scope is required when role_description creates a role".into(),
                ));
            }
            (false, _) => None,
        };
        let visible_scopes = if role_description.is_none() {
            match args.scope {
                Some(scope) => vec![role_scope_value(scope, workspace.as_deref())?],
                None => visible_role_scopes(workspace.as_deref()),
            }
        } else {
            Vec::new()
        };
        let role_vector = if let Some(description) = role_description.as_ref() {
            embed_text(&self.embedding_model, format!("{role_name}\n{description}"))
                .await
                .map(|embedding| {
                    embedding
                        .iter()
                        .flat_map(|value| value.to_le_bytes())
                        .collect::<Vec<_>>()
                })
        } else {
            None
        };
        let role_db_path = {
            let memory = self.conversation_memory.lock().await;
            memory.as_ref().map(|value| value.db_path.clone())
        }
        .ok_or_else(|| ToolCallError("Role storage is not initialized".into()))?;
        let role_memory = ConversationMemory::from_path(role_db_path);
        let role = role_memory
            .use_agent_role(
                role_name,
                role_description,
                create_scope,
                visible_scopes,
                role_vector,
            )
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        let role_id = role.id.clone();
        let parent_role_id = match parent_conv_id.as_deref() {
            Some(parent_conv_id) => role_memory
                .get_conversation(parent_conv_id.to_string())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .and_then(|conversation| conversation.role_id),
            None => None,
        };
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

        let config = self.config.lock().await.clone();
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
        let child_cancellation = register_delegated_cancellation(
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
        };
        let run_app = app.clone();
        let run = async move {
            let mut sub_tools = ToolServer::new()
                .tool(ReadFileTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(WriteFileTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(EditFileTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(LsTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(GlobTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(GrepTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
                })
                .tool(GetSkillDescriptionsTool {
                    workspace: tool.workspace.clone(),
                    plugin_roots: tool.agent_plugin_roots.clone(),
                });
            sub_tools = sub_tools.tool(FetchTool {
                config: tool.config.clone(),
            });
            if config.web_search.is_configured() {
                sub_tools = sub_tools.tool(WebSearchTool {
                    config: tool.config.clone(),
                });
            }
            let tool_server = sub_tools
                .tool(RenderHtmlTool {
                    workspace: tool.workspace.clone(),
                    config: tool.config.clone(),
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
                .tool(TerminalExecTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    sessions: tool.terminal_sessions.clone(),
                    runtime_handle: tool.runtime_handle.clone(),
                    approval_grants: tool.terminal_approval_grants.clone(),
                    process_sandbox: tool.process_sandbox.clone(),
                })
                .tool(TerminalStartTool {
                    config: tool.config.clone(),
                    workspace: tool.workspace.clone(),
                    sessions: tool.terminal_sessions.clone(),
                    runtime_handle: tool.runtime_handle.clone(),
                    approval_grants: tool.terminal_approval_grants.clone(),
                    process_sandbox: tool.process_sandbox.clone(),
                })
                .tool(TerminalReadTool {
                    sessions: tool.terminal_sessions.clone(),
                })
                .tool(TerminalWriteTool {
                    sessions: tool.terminal_sessions.clone(),
                })
                .tool(TerminalKillTool {
                    sessions: tool.terminal_sessions.clone(),
                })
                .tool(TerminalListTool {
                    sessions: tool.terminal_sessions.clone(),
                })
                .run();
            let state = run_app.state();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delegated_cancellation_inherits_an_already_cancelled_parent() {
        let parent = Arc::new(ChatCancellation::new());
        parent.cancel();
        let flags = Arc::new(Mutex::new(std::collections::HashMap::from([(
            "parent".to_string(),
            parent,
        )])));

        let child = register_delegated_cancellation(&flags, Some("parent"), "child").await;

        assert!(child.is_cancelled());
        assert!(Arc::ptr_eq(
            &child,
            flags.lock().await.get("child").expect("registered child")
        ));
    }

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
    fn dispatch_role_returns_output_by_default() {
        let args: DispatchRoleArgs = serde_json::from_value(serde_json::json!({
            "role_name": "Reviewer",
            "instruction": "Review the change"
        }))
        .expect("dispatch args should deserialize");
        assert!(args.return_output);
    }

    #[test]
    fn delegated_role_cannot_dispatch_itself() {
        assert!(is_self_role_dispatch(Some("role-a"), "role-a"));
        assert!(!is_self_role_dispatch(Some("role-a"), "role-b"));
        assert!(!is_self_role_dispatch(None, "role-a"));
    }
}
