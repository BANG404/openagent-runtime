use super::*;

#[tokio::test]
async fn mcp_app_execution_requires_host_approval_and_preserves_exact_arguments() {
    use crate::commands::{call_mcp_ui_tool, resolve_mcp_tool_approval, McpAppToolResponse};
    use crate::config::ApprovalMode;

    struct AppTool {
        registry: Arc<Mutex<Vec<McpConnectionHandle>>>,
        calls: Arc<Mutex<Vec<serde_json::Value>>>,
    }
    impl ServerHandler for AppTool {
        fn get_info(&self) -> ServerInfo {
            SingleToolServer.get_info()
        }
        async fn call_tool(
            &self,
            request: rmcp::model::CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<rmcp::model::CallToolResult, ErrorData> {
            // The registry must remain available during MCP execution.
            let _registry = self.registry.lock().await;
            self.calls
                .lock()
                .await
                .push(serde_json::to_value(request.arguments).unwrap());
            Ok(rmcp::model::CallToolResult::success(vec![
                rmcp::model::ContentBlock::text("ok"),
            ]))
        }
    }
    let mut config = Config::default();
    config.approval_mode = ApprovalMode::Manual;
    let runtime = crate::OpenAgentRuntime::builder(config)
        .build()
        .unwrap()
        .runtime;
    let state = runtime.state();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (client_io, server_io) = tokio::io::duplex(8192);
    let handler = AppTool {
        registry: state.mcp_join_handles.clone(),
        calls: calls.clone(),
    };
    let server = tokio::spawn(async move {
        handler
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let client = ().serve(client_io).await.unwrap();
    let peer = Arc::new(Mutex::new(Some(client.peer().clone())));
    // External tools must not inherit built-in exemptions or missing-argument bypasses.
    let names = ["ask_user", "render_mermaid", "exec_command", "model_only"];
    let ui_tools = names
        .into_iter()
        .map(|name| {
            (
                name.to_string(),
                super::McpUiToolEntry {
                    descriptor: super::McpUiToolDescriptor {
                        server_id: "fixture".into(),
                        tool_name: name.into(),
                        resource_uri: "ui://fixture".into(),
                        visibility: vec![if name == "model_only" { "model" } else { "app" }.into()],
                        meta: None,
                    },
                    peer: peer.clone(),
                },
            )
        })
        .collect();
    state
        .mcp_join_handles
        .lock()
        .await
        .push(McpConnectionHandle {
            server_id: "fixture".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: ToolServer::new().run(),
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(ui_tools)),
            peer,
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        });
    for name in &names[..3] {
        let args = serde_json::json!({"nested":{"value":42}});
        let response = call_mcp_ui_tool(state, "fixture".into(), (*name).into(), args.clone())
            .await
            .unwrap();
        let McpAppToolResponse::ApprovalRequired {
            request_id,
            arguments,
            ..
        } = response
        else {
            panic!("manual approval required")
        };
        assert_eq!(arguments, args);
        assert!(calls.lock().await.is_empty());
        assert!(resolve_mcp_tool_approval(state, request_id.clone(), false)
            .await
            .is_err());
        assert!(resolve_mcp_tool_approval(state, request_id, true)
            .await
            .is_err());
        assert!(calls.lock().await.is_empty());
    }
    assert!(call_mcp_ui_tool(
        state,
        "fixture".into(),
        "model_only".into(),
        serde_json::json!({})
    )
    .await
    .is_err());
    assert!(call_mcp_ui_tool(
        state,
        "fixture".into(),
        "ask_user".into(),
        serde_json::json!([])
    )
    .await
    .is_err());
    let args = serde_json::json!({"approved":{"exact":"original"}});
    let response = call_mcp_ui_tool(state, "fixture".into(), "ask_user".into(), args.clone())
        .await
        .unwrap();
    let McpAppToolResponse::ApprovalRequired { request_id, .. } = response else {
        panic!()
    };
    tokio::time::timeout(
        Duration::from_secs(2),
        resolve_mcp_tool_approval(state, request_id.clone(), true),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(*calls.lock().await, vec![args]);
    assert!(resolve_mcp_tool_approval(state, request_id, true)
        .await
        .is_err());

    // Disabling a tool while review is pending must prevent execution.
    let response = call_mcp_ui_tool(
        state,
        "fixture".into(),
        "exec_command".into(),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let McpAppToolResponse::ApprovalRequired { request_id, .. } = response else {
        panic!()
    };
    state.mcp_join_handles.lock().await[0]
        .tool_source
        .disabled_tools
        .insert("exec_command".into());
    assert!(resolve_mcp_tool_approval(state, request_id, true)
        .await
        .is_err());
    assert_eq!(calls.lock().await.len(), 1);

    // A review cannot authorize a replacement connection with the same ID.
    let response = call_mcp_ui_tool(
        state,
        "fixture".into(),
        "ask_user".into(),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let McpAppToolResponse::ApprovalRequired { request_id, .. } = response else {
        panic!()
    };
    let original_peer = state.mcp_join_handles.lock().await[0].peer.clone();
    state.mcp_join_handles.lock().await[0].peer = Arc::new(Mutex::new(Some(client.peer().clone())));
    assert!(resolve_mcp_tool_approval(state, request_id, true)
        .await
        .unwrap_err()
        .contains("connection changed"));
    state.mcp_join_handles.lock().await[0].peer = original_peer;

    // Auto without a usable Flash model falls back to host review, never execution.
    state.config.lock().await.approval_mode = ApprovalMode::Auto;
    let response = call_mcp_ui_tool(
        state,
        "fixture".into(),
        "ask_user".into(),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    assert!(matches!(
        response,
        McpAppToolResponse::ApprovalRequired { .. }
    ));
    assert_eq!(calls.lock().await.len(), 1);
    state.config.lock().await.approval_mode = ApprovalMode::Off;
    let response = call_mcp_ui_tool(
        state,
        "fixture".into(),
        "ask_user".into(),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    assert!(matches!(response, McpAppToolResponse::Completed { .. }));
    assert_eq!(calls.lock().await.len(), 2);
    client.cancel().await.unwrap();
    server.await.unwrap();
}

#[test]
fn ui_metadata_accepts_standard_and_openai_resource_aliases() {
    let mut standard = rmcp::model::Meta::new();
    standard.insert(
        "ui".to_string(),
        serde_json::json!({"resourceUri": "ui://widget/standard.html"}),
    );
    assert_eq!(
        super::ui_resource_uri(&standard).as_deref(),
        Some("ui://widget/standard.html")
    );

    let mut openai = rmcp::model::Meta::new();
    openai.insert(
        "openai/outputTemplate".to_string(),
        serde_json::json!("ui://widget/legacy.html"),
    );
    assert_eq!(
        super::ui_resource_uri(&openai).as_deref(),
        Some("ui://widget/legacy.html")
    );
}

#[test]
fn mcp_apps_client_advertises_html_extension() {
    let json = serde_json::to_value(super::mcp_apps_client_info()).expect("client info JSON");
    assert_eq!(
        json["capabilities"]["extensions"]["io.modelcontextprotocol/ui"]["mimeTypes"],
        serde_json::json!(["text/html;profile=mcp-app"])
    );
}

#[test]
fn ui_resource_requires_mcp_apps_mime_type_and_size_limit() {
    let accepted = super::resource_to_ui(rmcp::model::ResourceContents::TextResourceContents {
        uri: "ui://widget/test.html".to_string(),
        mime_type: Some("text/html;profile=mcp-app".to_string()),
        text: "<p>ok</p>".to_string(),
        meta: None,
    })
    .expect("valid MCP Apps resource");
    assert_eq!(accepted.mime_type, "text/html;profile=mcp-app");

    let wrong_mime = super::resource_to_ui(rmcp::model::ResourceContents::TextResourceContents {
        uri: "ui://widget/test.html".to_string(),
        mime_type: Some("text/html".to_string()),
        text: "<p>no</p>".to_string(),
        meta: None,
    });
    assert!(wrong_mime.is_err());

    let oversized = super::resource_to_ui(rmcp::model::ResourceContents::TextResourceContents {
        uri: "ui://widget/test.html".to_string(),
        mime_type: Some("text/html;profile=mcp-app".to_string()),
        text: "x".repeat(super::MCP_UI_MAX_RESOURCE_BYTES + 1),
        meta: None,
    });
    assert!(oversized.is_err());
}

#[tokio::test]
async fn app_only_mcp_ui_tools_are_hidden_from_model_catalog() {
    let base = ToolServer::new().run();
    let mcp_tools = ToolServer::new()
        .dynamic_tool(DynamicTool::new(
            "render_widget",
            "Render widget",
            serde_json::json!({"type": "object"}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("rendered")) }),
        ))
        .run();
    let ui_tools = Arc::new(Mutex::new(HashMap::from([(
        "render_widget".to_string(),
        super::McpUiToolEntry {
            descriptor: super::McpUiToolDescriptor {
                server_id: "ui-server".to_string(),
                tool_name: "render_widget".to_string(),
                resource_uri: "ui://widget/render.html".to_string(),
                visibility: vec!["app".to_string()],
                meta: None,
            },
            peer: Arc::new(Mutex::new(None)),
        },
    )])));
    let connection = McpConnectionHandle {
        server_id: "ui-server".into(),
        plugin_owned: false,
        tool_mode: None,
        tool_source: McpToolSource {
            mount_gate: Default::default(),
            locale_config: None,
            tool_server: mcp_tools,
            disabled_tools: HashSet::new(),
        },
        ui_tools,
        peer: Arc::new(Mutex::new(None)),
        shutdown_tx: None,
        process_cleanup: StdioCleanup::default(),
        task: tokio::spawn(async {}),
    };

    let composed = compose_tool_server(base, &[connection]).await;
    let names = composed
        .get_tool_defs(None)
        .await
        .expect("tool definitions")
        .into_iter()
        .map(|definition| definition.name)
        .collect::<Vec<_>>();
    assert_eq!(names, vec![TOOL_LOAD_NAME]);
}

#[tokio::test]
async fn model_only_mcp_ui_tools_are_not_app_callable() {
    fn handle(tool_name: &str, visibility: &[&str]) -> McpConnectionHandle {
        let ui_tools = Arc::new(Mutex::new(HashMap::from([(
            tool_name.to_string(),
            super::McpUiToolEntry {
                descriptor: super::McpUiToolDescriptor {
                    server_id: "ui-server".to_string(),
                    tool_name: tool_name.to_string(),
                    resource_uri: "ui://widget/render.html".to_string(),
                    visibility: visibility.iter().map(|value| value.to_string()).collect(),
                    meta: None,
                },
                peer: Arc::new(Mutex::new(None)),
            },
        )])));
        McpConnectionHandle {
            server_id: "ui-server".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: ToolServer::new().run(),
                disabled_tools: HashSet::new(),
            },
            ui_tools,
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        }
    }

    let model_only = handle("model_only_tool", &["model"]);
    assert_eq!(
        super::call_ui_tool(
            &[model_only],
            "ui-server",
            "model_only_tool",
            serde_json::json!({})
        )
        .await
        .expect_err("a model-only app tool must not be app-callable"),
        "tool is not app-callable"
    );

    // An app-visible tool clears the visibility boundary and only then
    // reaches the connection check, so the fixture cannot mask a regression
    // in the guard above.
    let app_visible = handle("app_tool", &["app"]);
    assert_eq!(
        super::call_ui_tool(
            &[app_visible],
            "ui-server",
            "app_tool",
            serde_json::json!({})
        )
        .await
        .expect_err("an app tool without a live connection cannot be called"),
        "MCP server is not connected"
    );
}
