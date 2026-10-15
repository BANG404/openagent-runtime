use super::*;

#[tokio::test]
async fn composed_tool_server_strips_execution_timeout_before_dispatch() {
    let observed = Arc::new(Mutex::new(None));
    let tool_observed = observed.clone();
    let base = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("bounded_tool").unwrap(),
            "Bounded",
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": { "value": { "type": "string" } }
            }),
            move |_context, arguments| {
                let observed = tool_observed.clone();
                Box::pin(async move {
                    *observed.lock().await = Some(arguments);
                    Ok(ToolOutput::text("done"))
                })
            },
        ))
        .run();

    let composed = compose_tool_server(base, &[]).await;
    let definitions = composed.tool_defs(None).await.expect("definitions");
    assert!(definitions[0]
        .parameters
        .get("properties")
        .and_then(|value| value.get(EXECUTION_TIMEOUT_PARAMETER))
        .is_some());

    let result = composed
        .execute(
            "bounded_tool",
            r#"{"value":"kept","execution_timeout_secs":1}"#,
            &mut ToolContext::new(),
        )
        .await;
    assert!(result.is_success());
    assert_eq!(
        observed.lock().await.as_ref(),
        Some(&serde_json::json!({ "value": "kept" }))
    );
}

#[tokio::test(start_paused = true)]
async fn composed_tool_server_stops_a_tool_at_its_selected_timeout() {
    let base = ToolServer::new()
        .dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new("slow_tool").unwrap(),
            "Slow",
            serde_json::json!({"type": "object", "properties": {}}),
            |_context, _arguments| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(ToolOutput::text("too late"))
                })
            },
        ))
        .run();
    let composed = compose_tool_server(base, &[]).await;

    let result = composed
        .execute(
            "slow_tool",
            r#"{"execution_timeout_secs":1}"#,
            &mut ToolContext::new(),
        )
        .await;

    assert!(result.is_error());
    assert!(result
        .error()
        .is_some_and(|error| error.to_string().contains("timed out after 1 seconds")));
}

#[tokio::test]
async fn interrupt_and_terminal_tools_keep_their_own_waiting_contracts() {
    let mut server = ToolServer::new();
    for name in [
        "ask_user",
        "render_mermaid",
        "exec_command",
        "write_stdin",
        "terminal_read",
    ] {
        server = server.dynamic_tool(DynamicTool::new_with_context(
            rig::message::ToolName::new(name).unwrap(),
            name,
            serde_json::json!({"type": "object", "properties": {}}),
            |_context, _arguments| Box::pin(async { Ok(ToolOutput::text("done")) }),
        ));
    }
    let composed = compose_tool_server(server.run(), &[]).await;

    for definition in composed.tool_defs(None).await.expect("definitions") {
        assert!(definition
            .parameters
            .get("properties")
            .and_then(|value| value.get(EXECUTION_TIMEOUT_PARAMETER))
            .is_none());
    }
}
