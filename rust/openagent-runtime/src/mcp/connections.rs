//! connections responsibilities for MCP connections and tool composition.

use super::*;

/// Product startup and diagnostic transports share the same registry ownership
/// as later refreshes; embedders may still use the standalone connector.
pub fn connect_mcp_servers_for_runtime(
    state: &crate::state::AppState,
    servers: &[McpServerConfig],
    launch: Option<&PluginProcessLaunch>,
) -> Vec<McpConnectionHandle> {
    connect_mcp_servers(servers, launch)
        .into_iter()
        .map(|connection| connection.with_runtime_registry(state))
        .collect()
}

/// Connect every enabled server, confining plugin-owned stdio processes.
///
/// `launch` carries the launch-time facts a plugin process policy needs; a
/// caller that has none passes `None` and plugin-owned entries fail closed.
pub fn connect_mcp_servers(
    servers: &[McpServerConfig],
    launch: Option<&PluginProcessLaunch>,
) -> Vec<McpConnectionHandle> {
    let launch = launch.cloned();
    servers
        .iter()
        .filter(|s| s.enabled)
        .map(|cfg| {
            let connection_id = uuid::Uuid::new_v4().to_string();
            let task_connection_id = connection_id.clone();
            let cfg = cfg.clone();
            let launch = launch.clone();
            let server_id = cfg.id.clone();
            let plugin_owned = cfg.plugin_owned;
            let tool_mode = cfg.tool_mode;
            let tool_server = ToolServer::new().run();
            let ui_tools = Arc::new(Mutex::new(HashMap::new()));
            let peer = Arc::new(Mutex::new(None));
            let tool_source = McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: tool_server.clone(),
                disabled_tools: cfg.disabled_tools.iter().cloned().collect(),
            };
            let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
            let task_ui_tools = ui_tools.clone();
            let task_peer = peer.clone();
            let process_cleanup = StdioCleanup::default();
            let task_cleanup = process_cleanup.clone();
            let specification = ConnectionSpecification::new(&cfg, launch.as_ref());
            let (lease, readiness) = ConnectionLease::new(shutdown_tx, process_cleanup);

            let task = tokio::spawn(async move {
                let readiness = ReadinessGuard(readiness);
                let connection_id = task_connection_id;
                let server_id = &cfg.id;
                let started = std::time::Instant::now();
                tracing::info!(
                    %connection_id, %server_id, plugin_owned = cfg.plugin_owned,
                    transport = ?cfg.transport, "MCP connection initializing"
                );
                let name = cfg.name.clone();
                // A confined plugin server that cannot start has to be as loud as
                // the missing tools are: the agent silently loses them otherwise.
                let plugin_server = is_plugin_owned_server(&cfg);
                let handler = McpClientHandler::new(mcp_apps_client_info(), tool_server);

                let connect = async {
                    match cfg.transport {
                        McpTransport::Http => {
                            if cfg.url.trim().is_empty() {
                                return Err("no URL configured".to_string());
                            }
                            let http_cfg = prepare_oauth_http_config(&cfg).await?;
                            let transport = StreamableHttpClientTransport::with_client(
                                build_same_origin_http_client()?,
                                build_http_transport_config(&http_cfg),
                            );
                            handler.connect(transport).await.map_err(|e| e.to_string())
                        }
                        McpTransport::Stdio => {
                            match build_stdio_transport(&cfg, launch.as_ref(), &task_cleanup).await
                            {
                                Ok(transport) => {
                                    handler.connect(transport).await.map_err(|e| e.to_string())
                                }
                                Err(e) => Err(e),
                            }
                        }
                    }
                };
                tokio::pin!(connect);
                let result = tokio::select! {
                    result = &mut connect => result,
                    _ = &mut shutdown_rx => {
                        tracing::info!(
                            %connection_id, %server_id,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            disconnect_reason = "shutdown_during_initialize",
                            "MCP connection initialization cancelled"
                        );
                        return;
                    },
                };

                match result {
                    Ok(service) => {
                        tracing::info!(
                            %connection_id, %server_id,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "[MCP] '{}' connected", name
                        );
                        *task_peer.lock().await = Some(service.peer().clone());
                        let tools_result = service.list_all_tools().await;
                        if tools_result.is_err() {
                            tracing::warn!(
                                %connection_id, %server_id, failure_stage = "list_tools",
                                "MCP connection tool catalog failed"
                            );
                        }
                        if let Ok(tools) = tools_result {
                            tracing::info!(
                                %connection_id, %server_id, tool_count = tools.len(),
                                "MCP connection tool catalog received"
                            );
                            let mut descriptors = task_ui_tools.lock().await;
                            for tool in tools {
                                if let Some(resource_uri) =
                                    tool.meta.as_ref().and_then(ui_resource_uri)
                                {
                                    let visibility = tool
                                        .meta
                                        .as_ref()
                                        .and_then(|meta| meta.get("ui"))
                                        .and_then(serde_json::Value::as_object)
                                        .and_then(|ui| ui.get("visibility"))
                                        .and_then(serde_json::Value::as_array)
                                        .map(|values| {
                                            values
                                                .iter()
                                                .filter_map(serde_json::Value::as_str)
                                                .map(ToOwned::to_owned)
                                                .collect::<Vec<_>>()
                                        })
                                        .unwrap_or_else(|| {
                                            vec!["model".to_string(), "app".to_string()]
                                        });
                                    descriptors.insert(
                                        tool.name.to_string(),
                                        McpUiToolEntry {
                                            descriptor: McpUiToolDescriptor {
                                                server_id: cfg.id.clone(),
                                                tool_name: tool.name.to_string(),
                                                resource_uri,
                                                visibility,
                                                meta: tool.meta.as_ref().map(|meta| {
                                                    serde_json::to_value(meta).unwrap_or_default()
                                                }),
                                            },
                                            peer: task_peer.clone(),
                                        },
                                    );
                                }
                            }
                            readiness.0.send_replace(Readiness::Ready);
                        } else {
                            service.cancellation_token().cancel();
                            let _ = service.waiting().await;
                            return;
                        }
                        let cancellation = service.cancellation_token();
                        let mut waiting = Box::pin(service.waiting());
                        let disconnect_reason = tokio::select! {
                            _ = &mut waiting => "transport_ended",
                            _ = &mut shutdown_rx => {
                                cancellation.cancel();
                                let _ = waiting.await;
                                "shutdown_requested"
                            }
                        };
                        tracing::info!(
                            %connection_id, %server_id, disconnect_reason,
                            lifetime_ms = started.elapsed().as_millis() as u64,
                            "[MCP] '{}' disconnected", name
                        );
                    }
                    Err(e) if plugin_server => {
                        tracing::error!(
                            %connection_id, %server_id,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            failure_stage = "initialize",
                            "[MCP] '{}' plugin server did not start, its tools are unavailable: {}",
                            name,
                            e
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            %connection_id, %server_id,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            failure_stage = "initialize",
                            "[MCP] '{}' connection failed: {}", name, e
                        );
                    }
                }
            });
            lease.attach(task);

            McpConnectionHandle {
                connection_id,
                server_id,
                plugin_owned,
                tool_mode,
                tool_source,
                ui_tools,
                peer,
                lease,
                specification: Some(specification),
                registry_context: None,
            }
        })
        .collect()
}
