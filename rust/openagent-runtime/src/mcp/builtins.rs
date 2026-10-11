//! builtins responsibilities for MCP connections and tool composition.

use super::*;

pub fn build_base_tool_server(
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    interrupt_channels: InterruptChannels,
    runtime_handle: SharedRuntimeHandle,
    terminal_sessions: TerminalSessions,
    terminal_approval_grants: TerminalApprovalGrants,
    process_sandbox: Option<SharedProcessSandbox>,
    conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    embedding_model: EmbeddingModel,
    conversation_recall_enabled: bool,
    _cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
) -> ToolServerHandle {
    let server = ToolServer::new()
        .tool(CreateTextFileTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(EditTextFileTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(ApplyPatchTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(ViewImageTool {
            workspace: workspace.clone(),
            config: config.clone(),
        });
    let multi_agent_context = MultiAgentV2ToolContext {
        config: config.clone(),
        workspace: workspace.clone(),
        runtime_handle: runtime_handle.clone(),
        conversation_memory: conversation_memory.clone(),
        cancel_flags: _cancel_flags.clone(),
    };
    let server = server
        .tool(RenderMermaidTool {
            runtime_handle: runtime_handle.clone(),
            interrupt_channels: interrupt_channels.clone(),
        })
        .tool(SearchAgentMemoryTool {
            conversation_memory: conversation_memory.clone(),
            workspace: workspace.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(ScheduleChatHookTool {
            runtime_handle: runtime_handle.clone(),
        })
        .tool(ManageChatHooksTool {
            runtime_handle: runtime_handle.clone(),
        })
        .tool(UpdateAgentMemoryTool {
            conversation_memory: conversation_memory.clone(),
            workspace: workspace.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(SearchRolesTool {
            conversation_memory: conversation_memory.clone(),
            workspace: workspace.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(CreateRoleTool {
            conversation_memory: conversation_memory.clone(),
            embedding_model: embedding_model.clone(),
        })
        .tool(SpawnAgentTool(multi_agent_context.clone()))
        .tool(ListAgentsTool(multi_agent_context.clone()))
        .tool(WaitAgentTool(multi_agent_context.clone()))
        .tool(InterruptAgentTool(multi_agent_context.clone()))
        .tool(SendMessageTool(multi_agent_context.clone()))
        .tool(FollowupTaskTool(multi_agent_context))
        .tool(AskUserTool {
            runtime_handle: runtime_handle.clone(),
            interrupt_channels: interrupt_channels.clone(),
        })
        .tool(ExecCommandTool {
            config: config.clone(),
            workspace: workspace.clone(),
            sessions: terminal_sessions.clone(),
            runtime_handle: runtime_handle.clone(),
            approval_grants: terminal_approval_grants.clone(),
            process_sandbox: process_sandbox.clone(),
        })
        .tool(WriteStdinTool {
            sessions: terminal_sessions.clone(),
        });
    if conversation_recall_enabled {
        server
            .tool(SearchConversationMessagesTool {
                conversation_memory,
            })
            .run()
    } else {
        server.run()
    }
}
