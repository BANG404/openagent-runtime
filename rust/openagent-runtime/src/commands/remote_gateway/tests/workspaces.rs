use super::*;

#[test]
fn workspace_ids_do_not_expose_paths() {
    let id = workspace_id("C:/private/project");
    assert_eq!(id.len(), 24);
    assert!(!id.contains("private"));
}

#[tokio::test]
async fn desktop_workspace_authorization_follows_the_runtime_selection() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let runtime = OpenAgentRuntime::builder(Config::default())
        .workspace(first.to_string_lossy())
        .build()
        .unwrap()
        .runtime;
    let state = gateway_state(
        runtime.clone(),
        None,
        WorkspaceAuthorization::RuntimeSelected,
        false,
        false,
        Some(false),
    );

    assert_eq!(
        allowed_workspace_paths(&state).await.unwrap(),
        vec![first.to_string_lossy().into_owned()]
    );
    *runtime.state().current_workspace.lock().await = Some(second.to_string_lossy().into_owned());
    assert_eq!(
        allowed_workspace_paths(&state).await.unwrap(),
        vec![second.to_string_lossy().into_owned()]
    );
}

#[test]
fn remote_conversation_metadata_does_not_expose_workspace_paths() {
    let remote = RemoteConversationMeta::from(ConversationMeta {
        id: "conv-1".into(),
        title: "Conversation".into(),
        workspace: "C:/private/project".into(),
        created_at: 1,
        updated_at: 2,
        pinned: false,
        is_last_active: false,
        parent_conv_id: None,
        compacted_from_conv_id: None,
        flow_kind: None,
        flow_status: None,
        role_id: None,
    });
    let json = serde_json::to_value(remote).unwrap();
    assert!(json.get("workspace").is_none());
    assert_eq!(json["id"], "conv-1");
}

#[tokio::test]
async fn remote_workspace_paths_cannot_escape_the_authorized_root() {
    let root = std::env::temp_dir().join(format!(
        "openagent-remote-workspace-path-{}",
        uuid::Uuid::new_v4()
    ));
    let nested = root.join("nested");
    tokio::fs::create_dir_all(&nested).await.unwrap();
    tokio::fs::write(nested.join("inside.txt"), b"inside")
        .await
        .unwrap();
    let outside = root.with_extension("outside.txt");
    tokio::fs::write(&outside, b"outside").await.unwrap();

    assert!(resolve_remote_workspace_path(
        root.to_str().unwrap(),
        "nested/inside.txt",
        "test",
        true,
    )
    .await
    .is_ok());
    assert!(resolve_remote_workspace_path(
        root.to_str().unwrap(),
        outside.to_str().unwrap(),
        "test",
        true,
    )
    .await
    .is_err());

    tokio::fs::remove_file(outside).await.unwrap();
    tokio::fs::remove_dir_all(root).await.unwrap();
}
