use openagent_runtime::commands::QuickChatSubmission;

#[test]
fn quick_chat_preserves_the_launcher_model_and_role() {
    let request: QuickChatSubmission = serde_json::from_value(serde_json::json!({
        "workspace": "workspace",
        "text": "hello",
        "attachments": [],
        "modelBinding": { "providerId": "selected-provider", "model": "selected-model" },
        "roleId": "selected-role"
    }))
    .unwrap();
    let binding = request.model_binding.unwrap();
    assert_eq!(binding.provider_id, "selected-provider");
    assert_eq!(binding.model, "selected-model");
    assert_eq!(request.role_id.as_deref(), Some("selected-role"));
}
