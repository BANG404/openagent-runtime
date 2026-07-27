use crate::config::{Config, McpServerConfig, McpTransport};
use crate::conversation_memory::ConversationMemory;
use crate::state::{ChatCancellation, EmbeddingModel, InterruptChannels, SharedRuntimeHandle};
use crate::sub_agent::{DispatchRoleTool, SearchRolesTool};
use crate::terminal::{
    TerminalApprovalGrants, TerminalExecTool, TerminalKillTool, TerminalListTool, TerminalReadTool,
    TerminalSessions, TerminalStartTool, TerminalWriteTool,
};
use crate::tools::{
    AskUserTool, CreateGoalGraphTool, CreateGoalTool, EditFileTool, FetchTool,
    GetSkillDescriptionsTool, GlobTool, GrepTool, LsTool, ReadFileTool, RenderHtmlTool,
    RenderMermaidTool, ScheduleChatHookTool, SearchAgentMemoryTool, SearchConversationMessagesTool,
    UpdateAgentMemoryTool, UpdateGoalTool, WebSearchTool, WorkspaceArc, WriteFileTool,
};
use http::{HeaderName, HeaderValue};
use rig::tool::rmcp::{McpClientError, McpTool, DEFAULT_MCP_TOOL_TIMEOUT};
use rig::tool::server::{ToolServer, ToolServerHandle};
use rmcp::handler::client::ClientHandler;
use rmcp::model::{ClientInfo, Tool};
use rmcp::service::{NotificationContext, RoleClient, RunningService, ServerSink};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::ServiceExt;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex, RwLock};

#[derive(serde::Serialize)]
pub struct McpProbeResult {
    pub tools: Vec<String>,
    pub resources: Vec<String>,
}

pub fn build_base_tool_server(
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    interrupt_channels: InterruptChannels,
    runtime_handle: SharedRuntimeHandle,
    terminal_sessions: TerminalSessions,
    terminal_approval_grants: TerminalApprovalGrants,
    conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    embedding_model: EmbeddingModel,
    conversation_recall_enabled: bool,
    web_search_enabled: bool,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
) -> ToolServerHandle {
    let mut server = ToolServer::new()
        .tool(ReadFileTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(WriteFileTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(EditFileTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(LsTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(GlobTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(GrepTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
        .tool(GetSkillDescriptionsTool {
            workspace: workspace.clone(),
        });
    server = server.tool(FetchTool {
        config: config.clone(),
    });
    if web_search_enabled {
        server = server.tool(WebSearchTool {
            config: config.clone(),
        });
    }
    let server = server
        .tool(RenderHtmlTool {
            workspace: workspace.clone(),
            config: config.clone(),
        })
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
        .tool(CreateGoalTool {
            runtime_handle: runtime_handle.clone(),
        })
        .tool(UpdateGoalTool {
            runtime_handle: runtime_handle.clone(),
        })
        .tool(CreateGoalGraphTool {
            runtime_handle: runtime_handle.clone(),
        })
        .tool(AskUserTool {
            runtime_handle: runtime_handle.clone(),
            interrupt_channels: interrupt_channels.clone(),
        })
        .tool(TerminalExecTool {
            config: config.clone(),
            workspace: workspace.clone(),
            sessions: terminal_sessions.clone(),
            runtime_handle: runtime_handle.clone(),
            approval_grants: terminal_approval_grants.clone(),
        })
        .tool(TerminalStartTool {
            config: config.clone(),
            workspace: workspace.clone(),
            sessions: terminal_sessions.clone(),
            runtime_handle: runtime_handle.clone(),
            approval_grants: terminal_approval_grants.clone(),
        })
        .tool(TerminalReadTool {
            sessions: terminal_sessions.clone(),
        })
        .tool(TerminalWriteTool {
            sessions: terminal_sessions.clone(),
        })
        .tool(TerminalKillTool {
            sessions: terminal_sessions.clone(),
        })
        .tool(TerminalListTool {
            sessions: terminal_sessions.clone(),
        })
        .tool(DispatchRoleTool {
            config,
            workspace,
            runtime_handle,
            interrupt_channels,
            conversation_memory: conversation_memory.clone(),
            embedding_model,
            terminal_sessions,
            terminal_approval_grants,
            cancel_flags,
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

fn build_http_transport_config(cfg: &McpServerConfig) -> StreamableHttpClientTransportConfig {
    let mut custom_headers = HashMap::new();
    for (k, v) in &cfg.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::from_str(k), HeaderValue::from_str(v)) {
            custom_headers.insert(name, value);
        }
    }
    let mut transport_cfg = StreamableHttpClientTransportConfig::with_uri(cfg.url.as_str())
        .custom_headers(custom_headers);
    if !cfg.bearer_token.is_empty() {
        transport_cfg = transport_cfg.auth_header(&cfg.bearer_token);
    }
    transport_cfg
}

fn build_stdio_transport(cfg: &McpServerConfig) -> Result<TokioChildProcess, String> {
    if cfg.command.trim().is_empty() {
        return Err("command is empty".to_string());
    }

    // Resolve the executable via PATH so Windows .cmd shims work correctly.
    let mut cmd = rmcp::transport::which_command(&cfg.command)
        .map_err(|e| format!("command '{}' not found: {e}", cfg.command))?;

    cmd.args(&cfg.args);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    TokioChildProcess::new(cmd).map_err(|e| format!("Failed to spawn '{}': {e}", cfg.command))
}

struct MirroredMcpClientHandler {
    client_info: ClientInfo,
    tool_server_handles: Vec<ToolServerHandle>,
    managed_tool_names: Arc<RwLock<Vec<String>>>,
}

impl MirroredMcpClientHandler {
    fn new(client_info: ClientInfo, tool_server_handles: Vec<ToolServerHandle>) -> Self {
        Self {
            client_info,
            tool_server_handles,
            managed_tool_names: Arc::new(RwLock::new(Vec::new())),
        }
    }

    fn build_tool(&self, tool: Tool, client: ServerSink) -> McpTool {
        McpTool::from_mcp_server(tool, client).with_timeout(DEFAULT_MCP_TOOL_TIMEOUT)
    }

    async fn register_tools(
        &self,
        tools: Vec<Tool>,
        client: ServerSink,
    ) -> Result<(), McpClientError> {
        let mut managed = self.managed_tool_names.write().await;
        for tool in tools {
            let tool_name = tool.name.to_string();
            let mcp_tool = self.build_tool(tool, client.clone());
            for handle in &self.tool_server_handles {
                handle.add_tool(mcp_tool.clone()).await?;
            }
            managed.push(tool_name);
        }
        Ok(())
    }

    async fn connect<T, E, A>(
        self,
        transport: T,
    ) -> Result<RunningService<RoleClient, Self>, McpClientError>
    where
        T: rmcp::transport::IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let service = ServiceExt::serve(self, transport)
            .await
            .map_err(|e| McpClientError::ConnectionError(e.to_string()))?;
        let tools = service.peer().list_all_tools().await?;
        service
            .service()
            .register_tools(tools, service.peer().clone())
            .await?;
        Ok(service)
    }
}

impl ClientHandler for MirroredMcpClientHandler {
    fn get_info(&self) -> ClientInfo {
        self.client_info.clone()
    }

    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        let tools = match context.peer.list_all_tools().await {
            Ok(tools) => tools,
            Err(error) => {
                tracing::error!("Failed to re-fetch MCP tool list: {error}");
                return;
            }
        };

        let old_names = {
            let mut managed = self.managed_tool_names.write().await;
            std::mem::take(&mut *managed)
        };
        for name in old_names {
            for handle in &self.tool_server_handles {
                if let Err(error) = handle.remove_tool(&name).await {
                    tracing::warn!("Failed to remove MCP tool '{name}' during refresh: {error}");
                }
            }
        }

        if let Err(error) = self.register_tools(tools, context.peer.clone()).await {
            tracing::error!("Failed to register refreshed MCP tools: {error}");
            return;
        }

        let tool_count = self.managed_tool_names.read().await.len();
        tracing::info!(tool_count, "MCP tool list refreshed successfully");
    }
}

pub struct McpConnectionHandle {
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl McpConnectionHandle {
    pub async fn shutdown(mut self) {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }

        let mut task = self.task;
        if tokio::time::timeout(std::time::Duration::from_secs(10), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

pub fn connect_mcp_servers(
    servers: &[McpServerConfig],
    handles: &[ToolServerHandle],
) -> Vec<McpConnectionHandle> {
    servers
        .iter()
        .filter(|s| s.enabled)
        .map(|cfg| {
            let cfg = cfg.clone();
            let handle_clones = handles.to_vec();
            let (shutdown_tx, mut shutdown_rx) = oneshot::channel();

            let task = tokio::spawn(async move {
                let name = cfg.name.clone();
                let handler = MirroredMcpClientHandler::new(ClientInfo::default(), handle_clones);

                let connect = async {
                    match cfg.transport {
                        McpTransport::Http => {
                            if cfg.url.trim().is_empty() {
                                return Err("no URL configured".to_string());
                            }
                            let transport = StreamableHttpClientTransport::from_config(
                                build_http_transport_config(&cfg),
                            );
                            handler.connect(transport).await.map_err(|e| e.to_string())
                        }
                        McpTransport::Stdio => match build_stdio_transport(&cfg) {
                            Ok(transport) => {
                                handler.connect(transport).await.map_err(|e| e.to_string())
                            }
                            Err(e) => Err(e),
                        },
                    }
                };
                tokio::pin!(connect);
                let result = tokio::select! {
                    result = &mut connect => result,
                    _ = &mut shutdown_rx => return,
                };

                match result {
                    Ok(service) => {
                        tracing::info!("[MCP] '{}' connected", name);
                        let cancellation = service.cancellation_token();
                        let mut waiting = Box::pin(service.waiting());
                        tokio::select! {
                            _ = &mut waiting => {}
                            _ = &mut shutdown_rx => {
                                cancellation.cancel();
                                let _ = waiting.await;
                            }
                        }
                        tracing::info!("[MCP] '{}' disconnected", name);
                    }
                    Err(e) => {
                        tracing::warn!("[MCP] '{}' connection failed: {}", name, e);
                    }
                }
            });

            McpConnectionHandle {
                shutdown_tx: Some(shutdown_tx),
                task,
            }
        })
        .collect()
}

pub async fn probe_mcp_server(cfg: &McpServerConfig) -> Result<McpProbeResult, String> {
    let service = match cfg.transport {
        McpTransport::Http => {
            if cfg.url.trim().is_empty() {
                return Err("URL is empty".to_string());
            }
            let transport =
                StreamableHttpClientTransport::from_config(build_http_transport_config(cfg));
            ClientInfo::default()
                .serve(transport)
                .await
                .map_err(|e| format!("Connection failed: {e}"))?
        }
        McpTransport::Stdio => {
            let transport = build_stdio_transport(cfg)?;
            ClientInfo::default()
                .serve(transport)
                .await
                .map_err(|e| format!("Connection failed: {e}"))?
        }
    };

    let capabilities = &service
        .peer_info()
        .ok_or_else(|| "MCP server did not return initialization information".to_string())?
        .capabilities;
    let tools = if capabilities.tools.is_some() {
        service
            .list_all_tools()
            .await
            .map_err(|e| format!("Failed to list tools: {e}"))?
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let resources = if capabilities.resources.is_some() {
        service
            .list_all_resources()
            .await
            .map_err(|e| format!("Failed to list resources: {e}"))?
            .into_iter()
            .map(|resource| resource.uri.clone())
            .collect()
    } else {
        Vec::new()
    };
    let _ = service.cancel().await;
    Ok(McpProbeResult { tools, resources })
}

#[cfg(test)]
mod tests {
    use super::MirroredMcpClientHandler;
    use rig::tool::server::ToolServer;
    use rmcp::model::{
        ClientInfo, Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerInfo, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::{ErrorData, ServerHandler, ServiceExt};
    use std::sync::Arc;

    #[derive(Clone)]
    struct SingleToolServer;

    impl ServerHandler for SingleToolServer {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
                .with_protocol_version(ProtocolVersion::LATEST)
                .with_server_info(Implementation::new("mirror-test", "0.1.0"))
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            Ok(ListToolsResult::with_all_items(vec![Tool::new(
                "mirrored_tool".to_string(),
                "Available through both tool servers".to_string(),
                Arc::new(serde_json::Map::new()),
            )]))
        }
    }

    #[tokio::test]
    async fn one_mcp_connection_registers_tools_in_both_tool_servers() {
        let normal = ToolServer::new().run();
        let recall = ToolServer::new().run();
        let (client_to_server, server_from_client) = tokio::io::duplex(8192);
        let (server_to_client, client_from_server) = tokio::io::duplex(8192);

        tokio::spawn(async move {
            let service = SingleToolServer
                .serve((server_from_client, server_to_client))
                .await
                .expect("server failed to start");
            service.waiting().await.expect("server failed");
        });

        let handler = MirroredMcpClientHandler::new(
            ClientInfo::default(),
            vec![normal.clone(), recall.clone()],
        );
        let _service = handler
            .connect((client_from_server, client_to_server))
            .await
            .expect("client failed to connect");

        for handle in [normal, recall] {
            let definitions = handle
                .get_tool_defs(None)
                .await
                .expect("failed to read tool definitions");
            assert_eq!(definitions.len(), 1);
            assert_eq!(definitions[0].name, "mirrored_tool");
        }
    }
}
