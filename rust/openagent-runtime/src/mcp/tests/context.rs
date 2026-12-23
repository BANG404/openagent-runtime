use super::*;

#[tokio::test]
async fn builtin_proxy_preserves_strict_spawn_arguments_with_active_context() {
    let source = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("spawn_agent").unwrap(),
            "Strict spawn argument probe",
            serde_json::json!({"type":"object"}),
            |_context, arguments| {
                Box::pin(async move {
                    let args =
                        serde_json::from_value::<crate::multi_agent_v2::SpawnAgentArgs>(arguments)
                            .map_err(|error| {
                                rig::tool::ToolExecutionError::invalid_args(error.to_string())
                            })?;
                    Ok(ToolOutput::text(args.task_name))
                })
            },
        ))
        .run();
    let server = compose_tool_server(source, &[]).await;
    crate::tools::ACTIVE_CONV_ID
        .scope(
            "parent-conversation".into(),
            crate::tools::ACTIVE_BRANCH_ID.scope(
                Some("parent-branch".into()),
                crate::tools::ACTIVE_WORKSPACE.scope(Some("workspace".into()), async {
                    let result = server
                        .toolset().execute(
                            "spawn_agent",
                            r#"{"message":"Inspect the workspace","task_name":"research","execution_timeout_secs":5}"#,
                            &mut ToolContext::new(),
                        )
                        .await;
                    assert!(result.is_success(), "{result:?}");
                    assert_eq!(result.output().render(), "research");
                    let rejected = server
                        .toolset().execute(
                            "spawn_agent",
                            r#"{"message":"Inspect the workspace","task_name":"research","unexpected":true}"#,
                            &mut ToolContext::new(),
                        )
                        .await;
                    assert!(!rejected.is_success());
                    assert!(rejected.error().unwrap().to_string().contains("unexpected"));
                }),
            ),
        )
        .await;
}

#[tokio::test]
async fn relay_plugin_loads_and_restores_with_live_locale_and_role_exemption() {
    let config = Arc::new(Mutex::new(Config::default()));
    config.lock().await.language = "en".into();
    let source = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("relay_probe").unwrap(),
            "Probe plugin relay context",
            serde_json::json!({"type":"object"}),
            |_context, args| Box::pin(async move { Ok(ToolOutput::text(args.to_string())) }),
        ))
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("blocked_probe").unwrap(),
            "Disabled fixture tool",
            serde_json::json!({"type":"object"}),
            |_context, _args| Box::pin(async { Ok(ToolOutput::text("blocked")) }),
        ))
        .run();
    let mut connection = McpConnectionHandle {
        connection_id: uuid::Uuid::new_v4().to_string(),
        server_id: "plugin:relay:tools".into(),
        plugin_owned: true,
        tool_mode: Some(McpToolMode::Relay),
        tool_source: McpToolSource {
            mount_gate: Default::default(),
            locale_config: Some(config.clone()),
            tool_server: source,
            disabled_tools: HashSet::from(["blocked_probe".into()]),
        },
        ui_tools: Arc::new(Mutex::new(HashMap::new())),
        peer: Arc::new(Mutex::new(None)),
        lease: ConnectionLease::fixture(),
        specification: None,
        registry_context: None,
    };
    let allowed = Vec::<String>::new();
    let composed = compose_tool_server_for_role(
        ToolServer::new().run(),
        std::slice::from_ref(&connection),
        Some(&allowed),
    )
    .await;
    assert_eq!(composed.tool_defs(None).await.unwrap().len(), 1);
    let loaded = composed
        .toolset()
        .execute(
            "load_tool",
            r#"{"server_id":"plugin:relay:tools"}"#,
            &mut tool_context(&composed),
        )
        .await;
    assert!(loaded.is_success(), "{loaded:?}");
    let mounts = load_tool_metadata_from_result(&loaded.output().render())
        .unwrap()
        .load_tool
        .unwrap()
        .servers;
    assert_eq!(mounts[0].tools, vec!["relay_probe"]);
    let restored = compose_tool_server_for_role_with_embedding_and_mounts(
        ToolServer::new().run(),
        std::slice::from_ref(&connection),
        Some(&allowed),
        Arc::new(Mutex::new(None)),
        &mounts,
    )
    .await;
    let defs = restored.tool_defs(None).await.unwrap();
    assert!(defs.iter().any(|tool| tool.name == "relay_probe"));
    assert!(!defs.iter().any(|tool| tool.name == "blocked_probe"));
    for language in ["en", "zh"] {
        config.lock().await.language = language.into();
        let result = restored
            .toolset()
            .execute("relay_probe", "{}", &mut ToolContext::new())
            .await;
        assert!(result.is_success(), "{result:?}");
        let args: serde_json::Value = serde_json::from_str(&result.output().render()).unwrap();
        assert_eq!(args["_openagent"]["locale"], language);
    }
    connection.tool_mode = Some(McpToolMode::Direct);
    let direct = compose_tool_server_for_role_with_embedding_and_mounts(
        ToolServer::new().run(),
        std::slice::from_ref(&connection),
        Some(&allowed),
        Arc::new(Mutex::new(None)),
        &mounts,
    )
    .await;
    let defs = direct.tool_defs(None).await.unwrap();
    assert_eq!(
        defs.iter()
            .filter(|tool| tool.name == "relay_probe")
            .count(),
        1
    );
    assert_eq!(defs.len(), 2);
    assert!(direct
        .toolset()
        .execute("relay_probe", "{}", &mut ToolContext::new())
        .await
        .is_success());
}

#[tokio::test]
async fn mcp_proxy_preserves_active_context_and_live_locale_for_direct_and_deferred_tools() {
    let config = Arc::new(Mutex::new(Config::default()));
    config.lock().await.language = "zh".into();
    let source = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("locale_probe").unwrap(),
            "Locale probe",
            serde_json::json!({
                "type":"object", "additionalProperties": false,
                "properties": {"value": {"type":"string"}}, "required": ["value"]
            }),
            |_context, arguments| {
                Box::pin(async move { Ok(ToolOutput::text(arguments.to_string())) })
            },
        ))
        .run();
    for (plugin_owned, locale_config) in [
        (true, Some(config.clone())),
        (false, Some(config.clone())),
        (true, None),
        (false, None),
    ] {
        let connection = McpConnectionHandle {
            connection_id: uuid::Uuid::new_v4().to_string(),
            server_id: "context-fixture".into(),
            plugin_owned,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: locale_config.clone(),
                tool_server: source.clone(),
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            lease: ConnectionLease::fixture(),
            specification: None,
            registry_context: None,
        };
        let server = compose_tool_server_for_role_with_embedding_and_mounts(
            ToolServer::new().run(),
            &[connection],
            None,
            Arc::new(Mutex::new(None)),
            &[crate::checkpoint::ToolLoadServerMetadata {
                server_id: "context-fixture".into(),
                tools: vec!["locale_probe".into()],
            }],
        )
        .await;
        crate::tools::ACTIVE_CONV_ID
            .scope(
                "parent-conversation".into(),
                crate::tools::ACTIVE_BRANCH_ID.scope(
                    Some("parent-branch".into()),
                    crate::tools::ACTIVE_WORKSPACE.scope(Some("workspace".into()), async {
                        for language in ["zh", "en", "zh"] {
                            config.lock().await.language = language.into();
                            let result = server
                                .toolset()
                                .execute(
                                    "locale_probe",
                                    r#"{"value":"payload","execution_timeout_secs":5}"#,
                                    &mut ToolContext::new(),
                                )
                                .await;
                            assert!(result.is_success(), "{result:?}");
                            let arguments: serde_json::Value =
                                serde_json::from_str(&result.output().render()).unwrap();
                            assert_eq!(
                                arguments,
                                serde_json::json!({
                                    "value": "payload",
                                    "_openagent": {
                                        "conversation_id": "parent-conversation",
                                        "branch_id": "parent-branch",
                                        "workspace": "workspace",
                                        "locale": locale_config.as_ref().map(|_| language),
                                    }
                                })
                            );
                        }
                    }),
                ),
            )
            .await;
    }
}
