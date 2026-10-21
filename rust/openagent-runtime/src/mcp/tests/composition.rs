use super::*;

#[test]
fn a_disabled_session_profile_records_the_exemption_instead_of_confining() {
    let temp = tempfile::tempdir().unwrap();
    let mut cfg = stdio_entry("plugin:example:tools", true);
    cfg.plugin_process = Some(plugin_identity(temp.path()));
    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::disabled(),
        None,
        None,
    );

    assert!(resolve_stdio_confinement(&cfg, Some(&launch))
        .expect("a disabled session profile is a recorded exemption")
        .is_none());
}

#[tokio::test]
async fn one_mcp_connection_registers_tools_in_both_tool_servers() {
    let normal = ToolServer::new().run();
    let (client_to_server, server_from_client) = tokio::io::duplex(8192);
    let (server_to_client, client_from_server) = tokio::io::duplex(8192);

    tokio::spawn(async move {
        let service = SingleToolServer
            .serve((server_from_client, server_to_client))
            .await
            .expect("server failed to start");
        service.waiting().await.expect("server failed");
    });

    let handler = McpClientHandler::new(ClientConfig::default(), normal.clone());
    let _service = handler
        .connect((client_from_server, client_to_server))
        .await
        .expect("client failed to connect");

    let definitions = normal
        .tool_defs(None)
        .await
        .expect("failed to read tool definitions");
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name, "mirrored_tool");
}

#[tokio::test]
async fn plugin_tool_can_reenter_the_connection_registry() {
    struct ReentrantTool(Arc<Mutex<Vec<McpConnectionHandle>>>);
    impl ServerHandler for ReentrantTool {
        fn get_info(&self) -> ServerConfig {
            SingleToolServer.get_info()
        }

        async fn call_tool(
            &self,
            _request: rmcp::model::CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
            let registry = self.0.lock().await;
            Ok(
                rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    registry.len().to_string(),
                )])
                .into(),
            )
        }
    }
    let registry = Arc::new(Mutex::new(Vec::new()));
    let (client_io, server_io) = tokio::io::duplex(8192);
    let server_registry = registry.clone();
    let server = tokio::spawn(async move {
        ReentrantTool(server_registry)
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let client = ().serve(client_io).await.unwrap();
    registry.lock().await.push(McpConnectionHandle {
        connection_id: uuid::Uuid::new_v4().to_string(),
        server_id: "plugin:fixture:fixture".into(),
        plugin_owned: true,
        tool_mode: None,
        tool_source: McpToolSource {
            mount_gate: Default::default(),
            locale_config: None,
            tool_server: ToolServer::new().run(),
            disabled_tools: HashSet::new(),
        },
        ui_tools: Arc::new(Mutex::new(HashMap::new())),
        peer: Arc::new(Mutex::new(Some(client.peer().clone()))),
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        super::call_tool_for_server(
            &registry,
            "plugin:fixture:fixture",
            "reenter",
            serde_json::json!({}),
        ),
    )
    .await
    .expect("plugin callbacks must not deadlock tool assembly or uninstall")
    .unwrap();
    assert_eq!(result["content"][0]["text"], "1");
    client.cancel().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn composed_tool_server_excludes_disabled_mcp_tools_from_definition_and_dispatch() {
    let mut annotations = rig::completion::ToolAnnotations::default();
    annotations.read_only_hint = Some(true);
    annotations.idempotent_hint = Some(true);
    let base = ToolServer::new()
        .dynamic_tool(
            DynamicTool::new_with_context(
                rig::message::ToolName::new("built_in").unwrap(),
                "Built in",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("base")) }),
            )
            .with_annotations(annotations.clone()),
        )
        .run();
    let mcp_tools = ToolServer::new()
        .dynamic_tool(
            DynamicTool::new_with_context(
                rig::message::ToolName::new("allowed_tool").unwrap(),
                "Allowed",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("allowed")) }),
            )
            .with_annotations(annotations.clone()),
        )
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("blocked_tool").unwrap(),
            "Blocked",
            serde_json::json!({"type": "object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("blocked")) }),
        ))
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("other_tool").unwrap(),
            "Separate operation",
            serde_json::json!({"type": "object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("other")) }),
        ))
        .run();
    let connection = McpConnectionHandle {
        connection_id: uuid::Uuid::new_v4().to_string(),
        server_id: "test-server".into(),
        plugin_owned: false,
        tool_mode: None,
        tool_source: McpToolSource {
            mount_gate: Default::default(),
            locale_config: None,
            tool_server: mcp_tools,
            disabled_tools: HashSet::from(["blocked_tool".to_string()]),
        },
        ui_tools: Arc::new(Mutex::new(HashMap::new())),
        peer: Arc::new(Mutex::new(None)),
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    };

    let filtered = compose_tool_server_for_role(
        base.clone(),
        std::slice::from_ref(&connection),
        Some(&["other-server".into()]),
    )
    .await;
    assert_eq!(
        filtered
            .tool_defs(None)
            .await
            .expect("filtered definitions")
            .iter()
            .map(|definition| definition.name.as_str())
            .collect::<Vec<_>>(),
        vec!["built_in", "load_tool"]
    );

    let composed = compose_tool_server(base, std::slice::from_ref(&connection)).await;
    let definitions = composed
        .tool_defs(None)
        .await
        .expect("composed definitions");
    assert_eq!(
        definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect::<Vec<_>>(),
        vec!["built_in", "load_tool"]
    );
    let loaded = composed
        .toolset()
        .execute(
            TOOL_LOAD_NAME,
            r#"{"query":"allowed"}"#,
            &mut tool_context(&composed),
        )
        .await;
    assert!(loaded.is_success());
    let loaded_payload: serde_json::Value =
        serde_json::from_str(&loaded.output().render()).expect("load result JSON");
    assert_eq!(loaded_payload["loaded_server_count"], 1);
    assert_eq!(loaded_payload["loaded_tool_count"], 2);
    assert_eq!(loaded_payload["servers"][0]["server_id"], "test-server");
    assert_eq!(loaded_payload["servers"][0]["tool_count"], 2);
    assert!(loaded_payload.get("query").is_none());
    assert!(loaded_payload.get("mounted_tools").is_none());
    assert_eq!(
        loaded_payload["servers"][0]["tools"],
        serde_json::json!(["allowed_tool", "other_tool"])
    );
    let load_meta =
        load_tool_metadata_from_result(&loaded_payload.to_string()).expect("load result metadata");
    assert_eq!(
        load_meta.load_tool.expect("load metadata").servers[0].tools,
        vec!["allowed_tool", "other_tool"]
    );
    let definitions = composed.tool_defs(None).await.expect("loaded definitions");
    for name in ["built_in", "allowed_tool"] {
        let definition = definitions
            .iter()
            .find(|definition| definition.name == name)
            .unwrap();
        assert_eq!(
            definition.annotations, annotations,
            "proxy changed {name} hints"
        );
    }
    assert!(definitions
        .iter()
        .any(|definition| definition.name == "allowed_tool"));
    assert!(definitions
        .iter()
        .any(|definition| definition.name == "other_tool"));
    assert!(!definitions
        .iter()
        .any(|definition| definition.name == "blocked_tool"));
    let allowed = composed
        .toolset()
        .execute("allowed_tool", "{}", &mut ToolContext::new())
        .await;
    assert!(allowed.is_success());
    assert_eq!(allowed.output().render(), "allowed");
    let blocked = composed
        .toolset()
        .execute("blocked_tool", "{}", &mut ToolContext::new())
        .await;
    assert!(blocked.is_error());

    let restored = compose_tool_server_for_role_with_embedding_and_mounts(
        ToolServer::new()
            .dynamic_tool(DynamicTool::new_with_context(
                rig::message::ToolName::new("built_in").unwrap(),
                "Built in",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("base")) }),
            ))
            .run(),
        std::slice::from_ref(&connection),
        None,
        Arc::new(Mutex::new(None)),
        &[crate::checkpoint::ToolLoadServerMetadata {
            server_id: "test-server".into(),
            tools: vec!["allowed_tool".into(), "other_tool".into()],
        }],
    )
    .await;
    let restored_names = restored
        .tool_defs(None)
        .await
        .expect("restored definitions")
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect::<HashSet<_>>();
    assert!(restored_names.contains("allowed_tool"));
    assert!(restored_names.contains("other_tool"));
    assert!(!restored_names.contains("blocked_tool"));

    let plugin_tools = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("plugin_tool").unwrap(),
            "Plugin tool",
            serde_json::json!({"type": "object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("plugin")) }),
        ))
        .run();
    let plugin_connection = McpConnectionHandle {
        connection_id: uuid::Uuid::new_v4().to_string(),
        server_id: "plugin:example:tools".into(),
        plugin_owned: false,
        tool_mode: None,
        tool_source: McpToolSource {
            mount_gate: Default::default(),
            locale_config: None,
            tool_server: plugin_tools,
            disabled_tools: HashSet::new(),
        },
        ui_tools: Arc::new(Mutex::new(HashMap::new())),
        peer: Arc::new(Mutex::new(None)),
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    };
    let role_tools = compose_tool_server_for_role(
        ToolServer::new().run(),
        &[plugin_connection],
        Some(&["unrelated-server".into()]),
    )
    .await;
    let role_definitions = role_tools
        .tool_defs(None)
        .await
        .expect("role tool definitions");
    assert_eq!(
        role_definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect::<Vec<_>>(),
        vec!["plugin_tool", "load_tool"]
    );
    let plugin = role_tools
        .toolset()
        .execute("plugin_tool", "{}", &mut ToolContext::new())
        .await;
    assert!(plugin.is_success());
    assert_eq!(plugin.output().render(), "plugin");
}

#[tokio::test]
async fn plugin_owned_tool_replaces_a_legacy_builtin_with_the_same_name() {
    let base = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("legacy_tool").unwrap(),
            "Legacy plugin tool",
            serde_json::json!({"type": "object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("legacy")) }),
        ))
        .run();
    let plugin_tools = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("legacy_tool").unwrap(),
            "Package plugin tool",
            serde_json::json!({"type": "object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("package")) }),
        ))
        .run();
    let plugin_connection = McpConnectionHandle {
        connection_id: uuid::Uuid::new_v4().to_string(),
        server_id: "plugin:goal:goal".into(),
        plugin_owned: false,
        tool_mode: None,
        tool_source: McpToolSource {
            mount_gate: Default::default(),
            locale_config: None,
            tool_server: plugin_tools,
            disabled_tools: HashSet::new(),
        },
        ui_tools: Arc::new(Mutex::new(HashMap::new())),
        peer: Arc::new(Mutex::new(None)),
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    };

    let composed = compose_tool_server(base, &[plugin_connection]).await;
    let definitions = composed
        .tool_defs(None)
        .await
        .expect("composed definitions");
    assert_eq!(
        definitions
            .iter()
            .filter(|definition| definition.name == "legacy_tool")
            .count(),
        1,
        "the package owns the name without a disambiguated legacy copy"
    );
    let result = composed
        .toolset()
        .execute("legacy_tool", "{}", &mut ToolContext::new())
        .await;
    assert!(result.is_success());
    assert_eq!(result.output().render(), "package");
}

#[tokio::test]
async fn dynamic_leases_control_composition_and_existing_proxies() {
    let config = Arc::new(Mutex::new(crate::config::Config::default()));
    let mounts = crate::plugin_mcp_lifecycle::PluginMcpMounts::default();
    let gate = mounts.gate("plugin:lease:separate-server");
    let source = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("leased_tool").unwrap(),
            "Lease probe",
            serde_json::json!({"type":"object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("called")) }),
        ))
        .run();
    let connection = McpConnectionHandle {
        connection_id: uuid::Uuid::new_v4().to_string(),
        server_id: "plugin:lease:separate-server".into(),
        plugin_owned: true,
        tool_mode: Some(crate::config::McpToolMode::Direct),
        tool_source: McpToolSource {
            mount_gate: gate.clone(),
            locale_config: Some(config.clone()),
            tool_server: source,
            disabled_tools: HashSet::new(),
        },
        ui_tools: Arc::new(Mutex::new(HashMap::new())),
        peer: Arc::new(Mutex::new(None)),
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    };
    let connections = vec![connection];
    let base = ToolServer::new().run();
    let direct = compose_tool_server(base.clone(), &connections).await;
    assert!(direct
        .toolset()
        .execute("leased_tool", "{}", &mut ToolContext::new())
        .await
        .is_success());
    gate.unmount();
    assert!(!direct
        .toolset()
        .execute("leased_tool", "null", &mut ToolContext::new())
        .await
        .is_success());
    let inactive = compose_tool_server(base.clone(), &connections).await;
    assert!(!inactive
        .tool_defs(None)
        .await
        .unwrap()
        .iter()
        .any(|definition| definition.name == "leased_tool"));
    gate.mount(crate::config::McpToolMode::Relay, 60).unwrap();
    let relay = compose_tool_server(base.clone(), &connections).await;
    assert!(!relay
        .tool_defs(None)
        .await
        .unwrap()
        .iter()
        .any(|definition| definition.name == "leased_tool"));
    assert!(relay
        .toolset()
        .execute(
            "load_tool",
            r#"{"server_id":"plugin:lease:separate-server"}"#,
            &mut tool_context(&relay)
        )
        .await
        .is_success());
    assert!(relay
        .toolset()
        .execute("leased_tool", "{}", &mut ToolContext::new())
        .await
        .is_success());
    config
        .lock()
        .await
        .agent_plugins_mcp_tool_modes
        .insert("lease".into(), crate::config::McpToolMode::Direct);
    let overridden = compose_tool_server(base, &connections).await;
    assert!(overridden
        .tool_defs(None)
        .await
        .unwrap()
        .iter()
        .any(|definition| definition.name == "leased_tool"));
    config
        .lock()
        .await
        .agent_plugins_enabled
        .insert("lease".into(), false);
    assert!(!overridden
        .toolset()
        .execute("leased_tool", "{}", &mut ToolContext::new())
        .await
        .is_success());
    let registry = Mutex::new(connections);
    assert_eq!(
        super::server_for_plugin_tool(&registry, "lease", "leased_tool")
            .await
            .unwrap(),
        "plugin:lease:separate-server"
    );
    assert!(
        super::server_for_plugin_tool(&registry, "foreign", "leased_tool")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn role_allowlist_is_exhaustive_for_ordinary_mcp_servers() {
    async fn connection(server_id: &str, plugin_owned: bool, tool: &str) -> McpConnectionHandle {
        let tools = ToolServer::new()
            .dynamic_tool(DynamicTool::new_with_context(
                rig::message::ToolName::new(tool).unwrap(),
                "Fixture tool",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("fixture")) }),
            ))
            .run();
        McpConnectionHandle {
            connection_id: uuid::Uuid::new_v4().to_string(),
            server_id: server_id.into(),
            plugin_owned,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: tools,
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            lease: ConnectionLease::fixture(),
            specification: None,
            registry_context: None,
        }
    }

    async fn composed_names(allowed: Option<&[String]>) -> Vec<String> {
        let base = ToolServer::new()
            .dynamic_tool(DynamicTool::new_with_context(
                rig::message::ToolName::new("built_in").unwrap(),
                "Built in",
                serde_json::json!({"type": "object"}),
                |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("base")) }),
            ))
            .run();
        let connections = vec![
            connection("user-server", false, "user_tool").await,
            // A product host marks a reserved built-in capability without
            // namespacing its id.
            connection("cua-driver", true, "cua_tool").await,
            connection("plugin:example:tools", false, "plugin_tool").await,
        ];
        compose_tool_server_for_role(base, &connections, allowed)
            .await
            .tool_defs(None)
            .await
            .expect("composed definitions")
            .iter()
            .map(|definition| definition.name.to_string())
            .collect()
    }

    // No active role keeps plugin-owned tools mounted and ordinary MCP tools deferred.
    assert_eq!(
        composed_names(None).await,
        vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
    );
    // An empty association list means the role has no MCP servers of its
    // own; built-ins and plugin-owned capabilities stay.
    assert_eq!(
        composed_names(Some(&[])).await,
        vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
    );
    assert_eq!(
        composed_names(Some(&["user-server".to_string()])).await,
        vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
    );
    assert_eq!(
        composed_names(Some(&["unrelated-server".to_string()])).await,
        vec!["built_in", "cua_tool", "plugin_tool", "load_tool"]
    );
}

#[tokio::test]
async fn all_built_in_tools_convert_through_rig_provider_schema_families() {
    let server = build_base_tool_server(
        Arc::new(Mutex::new(Config::default())),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        SharedRuntimeHandle::default(),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashSet::new())),
        None,
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(None)),
        true,
        Arc::new(Mutex::new(HashMap::new())),
    );
    let definitions = server
        .tool_defs(None)
        .await
        .expect("built-in tool definitions should be available");

    let mut names = HashSet::new();
    for definition in &definitions {
        assert!(
            names.insert(definition.name.as_str()),
            "duplicate built-in tool"
        );
        assert_portable_schema(&definition.parameters, &definition.name);
    }
    assert!(names.contains("search_conversation_messages"));
    assert!(!names.contains("get_skill_descriptions"));
    for name in [
        "apply_patch",
        "read_file",
        "write_file",
        "ls",
        "glob",
        "grep",
        "terminal_exec",
        "terminal_start",
        "terminal_read",
        "terminal_write",
        "terminal_kill",
        "terminal_list",
    ] {
        assert!(!names.contains(name), "legacy tool remains exposed: {name}");
    }
    for name in [
        "create_file",
        "edit_file",
        "exec_command",
        "write_stdin",
        "view_image",
        "manage_chat_hooks",
    ] {
        assert!(names.contains(name), "new tool is not exposed: {name}");
    }
    assert!(
        !names.contains("chat_group_start"),
        "Chat Groups tools must come from the plugin MCP server"
    );
    assert!(
        !names.contains("chat_group_create"),
        "Chat Groups tools must not be registered by Runtime"
    );

    let request = rig::completion::CompletionRequest::new("inspect").tools(definitions);
    let gemini = rig::providers::gemini::GeminiConfig::new("test-key")
        .client()
        .completion("gemini-2.5-flash");
    let gemini = crate::model_fixture::encoded_body(&gemini.wire, request.clone());
    assert_no_empty_provider_types(&gemini, "gemini.tools[0]");
    let openai = rig::providers::openai::OpenAIConfig::new("test-key").client();
    crate::model_fixture::encoded_body(&openai.chat("gpt-4.1").wire, request.clone());
    crate::model_fixture::encoded_body(&openai.responses("gpt-4.1").wire, request.clone());
    let mut cohere = rig::providers::cohere::CohereConfig::new("test-key")
        .client()
        .completion("command-a-03-2025");
    cohere.wire = cohere
        .wire
        .with_route(rig::providers::cohere::ChatRoute::Native);
    crate::model_fixture::encoded_body(&cohere.wire, request.clone());
    let ollama = rig::providers::ollama::OllamaConfig::new()
        .client()
        .native_completion("qwen3");
    crate::model_fixture::encoded_body(&ollama.wire, request);
}
