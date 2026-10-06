use super::*;

#[tokio::test]
async fn paired_ui_asset_enforces_csrf_snapshot_membership_and_workspace_scope() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = crate::agent_plugins::AgentPluginRoots::under(root.path());
    let package = roots.packages.join("ui-demo");
    std::fs::create_dir_all(package.join("ui")).unwrap();
    std::fs::write(package.join("ui/card.html"), "<p>Saved card</p>").unwrap();
    std::fs::write(package.join("plugin.json"), serde_json::json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"ui-demo","version":"1.0.0","extensions":{"openagent":{"ui_components":[{"id":"card","version":1,"title":"Card","entry":"ui/card.html"}]}}}).to_string()).unwrap();
    let runtime = OpenAgentRuntime::builder(Config::default())
        .workspace(workspace.to_string_lossy())
        .agent_plugin_roots(roots)
        .sqlite_store(root.path().join("db"))
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    crate::commands::create_conversation(
        runtime.state(),
        "ui-conv".into(),
        "UI".into(),
        workspace.to_string_lossy().into_owned(),
        None,
        None,
    )
    .await
    .unwrap();
    crate::commands::create_branch(
        runtime.state(),
        "ui-branch".into(),
        "ui-conv".into(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let write = crate::plugin_bridge::conversation_ui_set(&runtime, &serde_json::json!({"conv_id":"ui-conv","branch_id":"ui-branch","id":"card","ui":{"version":1,"component":"plugin:ui-demo:card","props":{"count":0},"fallback":"Saved card"}}), "ui-demo").await.unwrap();
    let state = gateway_state(
        runtime.clone(),
        None,
        WorkspaceAuthorization::RuntimeSelected,
        true,
        false,
        Some(false),
    );
    state.sessions.lock().await.insert(
        hash_secret("browser"),
        GatewaySession {
            csrf: "csrf".into(),
            expires_at: Instant::now() + SESSION_LIFETIME,
        },
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("openagent_remote_session=browser"),
    );
    headers.insert(header::HOST, HeaderValue::from_static("agent.test"));
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("https://agent.test"),
    );
    let asset_request = || {
        Json(ConversationUiAssetRequest {
            plugin_id: "ui-demo".into(),
            entry: "ui/card.html".into(),
        })
    };
    assert!(conversation_ui_asset(
        AxumState(state.clone()),
        headers.clone(),
        AxumPath("ui-conv".into()),
        asset_request()
    )
    .await
    .is_err());
    headers.insert("x-openagent-csrf", HeaderValue::from_static("csrf"));
    let asset = conversation_ui_asset(
        AxumState(state.clone()),
        headers.clone(),
        AxumPath("ui-conv".into()),
        asset_request(),
    )
    .await
    .unwrap();
    assert_eq!(asset.0["content"], "<p>Saved card</p>");
    let frame = conversation_ui_frame(
        AxumState(state.clone()),
        headers.clone(),
        AxumPath("ui-conv".into()),
        axum::extract::Query(ConversationUiAssetRequest {
            plugin_id: "ui-demo".into(),
            entry: "ui/card.html".into(),
        }),
    )
    .await
    .unwrap();
    let frame = with_security_headers(frame);
    assert_eq!(frame.headers()["x-frame-options"], "SAMEORIGIN");
    assert!(frame.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("connect-src 'none'"));
    assert!(
        authorize_bearer(&state, &headers).is_err(),
        "paired sessions never gain desktop operations"
    );
    let saved = conversation_ui_state(
        AxumState(state.clone()),
        headers.clone(),
        AxumPath("ui-conv".into()),
        Json(ConversationUiStateRequest {
            branch_id: "ui-branch".into(),
            message_id: write["id"].as_str().unwrap().into(),
            props: serde_json::json!({"count":2}),
        }),
    )
    .await
    .unwrap();
    assert_ne!(saved.0["checkpoint_id"], write["checkpoint_id"]);
    assert!(conversation_ui_asset(
        AxumState(state.clone()),
        headers.clone(),
        AxumPath("ui-conv".into()),
        Json(ConversationUiAssetRequest {
            plugin_id: "ui-demo".into(),
            entry: "ui/other.html".into()
        })
    )
    .await
    .is_err());
    *runtime.state().current_workspace.lock().await =
        Some(root.path().to_string_lossy().into_owned());
    assert!(conversation_ui_asset(
        AxumState(state),
        headers,
        AxumPath("ui-conv".into()),
        asset_request()
    )
    .await
    .is_err());
}
