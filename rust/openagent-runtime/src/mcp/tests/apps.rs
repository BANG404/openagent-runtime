use super::*;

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
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("render_widget").unwrap(),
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
        connection_id: uuid::Uuid::new_v4().to_string(),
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
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    };

    let composed = compose_tool_server(base, &[connection]).await;
    let names = composed
        .tool_defs(None)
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
            connection_id: uuid::Uuid::new_v4().to_string(),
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
            lease: ConnectionLease::fixture(),
            specification: None,
            registry_context: None,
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
