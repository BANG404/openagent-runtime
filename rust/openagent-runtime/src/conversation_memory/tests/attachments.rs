use super::*;

#[tokio::test]
async fn mcp_app_state_and_model_context_survive_reload() {
    let dir =
        std::env::temp_dir().join(format!("openagent-mcp-app-state-{}", uuid::Uuid::new_v4()));
    let memory = ConversationMemory::try_new(dir.clone()).unwrap();
    memory
        .set_mcp_app_widget_state(
            "conv\u{1f}server\u{1f}ui://widget/app".into(),
            Some("conv".into()),
            serde_json::json!({"selected": 2}),
        )
        .await
        .unwrap();
    memory
        .set_mcp_app_model_context(
            "conv".into(),
            serde_json::json!({"structuredContent": {"ready": true}}),
        )
        .await
        .unwrap();
    drop(memory);

    let reloaded = ConversationMemory::try_new(dir.clone()).unwrap();
    assert_eq!(
        reloaded
            .get_mcp_app_widget_state("conv\u{1f}server\u{1f}ui://widget/app".into())
            .await
            .unwrap(),
        Some(serde_json::json!({"selected": 2}))
    );
    assert_eq!(
        reloaded
            .take_mcp_app_model_context("conv".into())
            .await
            .unwrap(),
        Some(serde_json::json!({"structuredContent": {"ready": true}}))
    );
    assert_eq!(
        reloaded
            .take_mcp_app_model_context("conv".into())
            .await
            .unwrap(),
        None
    );
    drop(reloaded);
    let _ = std::fs::remove_dir_all(dir);
}
