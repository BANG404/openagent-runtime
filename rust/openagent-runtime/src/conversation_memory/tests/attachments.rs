use super::*;

#[tokio::test]
async fn text_reference_restores_file_without_expanding_provider_context() {
    use crate::checkpoint::{AttachmentKind, SerializableMessage};
    let dir = tempfile::tempdir().unwrap();
    let memory = ConversationMemory::try_new(dir.path().to_path_buf()).unwrap();
    let body = format!("private pasted reference {}", uuid::Uuid::new_v4());
    let blob_id = memory
        .store_attachment_blob(body.as_bytes().to_vec(), "text/plain")
        .await
        .unwrap();
    let path = crate::checkpoint::text_reference_path(&blob_id).unwrap();
    let data = CheckpointData {
        messages: vec![CheckpointMessage::from_provider(
            SerializableMessage::User {
                content: vec![SerializableContent::Attachment {
                    blob_id: blob_id.clone(),
                    name: "paste.txt".into(),
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextReference,
                    data: body.as_bytes().to_vec(),
                }],
                tag: None,
            },
        )],
        file_change_ids: Vec::new(),
        phase: Some(CheckpointPhase::FinalCompleted),
        flow: None,
    };
    memory
        .create_checkpoint(
            "conversation".into(),
            "reference".into(),
            None,
            "{}".into(),
            &data,
        )
        .await
        .unwrap();
    let encoded = serde_json::to_string(&data).unwrap();
    assert!(encoded.contains("text_reference"));
    assert!(!encoded.contains(&body));
    let (_, restored) = memory
        .get_checkpoint("reference".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    std::fs::remove_file(&path).unwrap();
    let (_, regenerated) = memory
        .get_checkpoint("reference".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    for checkpoint in [&restored, &regenerated] {
        let request =
            crate::checkpoint::messages_for_provider_from_checkpoint(&checkpoint.messages);
        let wire = serde_json::to_string(&request).unwrap();
        assert!(!wire.contains(&body));
        assert!(wire.contains("Read this UTF-8 file"));
        assert!(wire.contains(path.file_name().unwrap().to_str().unwrap()));
    }
    std::fs::remove_file(path).unwrap();
    assert!(crate::checkpoint::text_reference_path("sha256:../../escape").is_err());
}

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
