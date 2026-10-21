use super::*;
use base64::Engine;
use rig::message::{DocumentSourceKind, Message, UserContent};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jL1kAAAAASUVORK5CYII=";
const SUMMARY: &str = "## Current progress\n- Inspected the supplied image.\n\n## Key decisions\n- Preserve the image observation.\n\n## Constraints and user preferences\n- Keep the original attachment.\n\n## Next steps\n- Continue.";

#[derive(Clone, Default)]
struct MultimodalCompactionModel {
    flash: Arc<tokio::sync::Mutex<Vec<(String, ModelRequest)>>>,
    chat: Arc<tokio::sync::Mutex<Vec<ModelRequest>>>,
    started: Arc<Notify>,
    fail_primary: bool,
    block_flash: bool,
}

fixture_model_backend!(MultimodalCompactionModel);
#[fixture_backend]
impl FixtureBackend for MultimodalCompactionModel {
    async fn completion(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "submit");
        self.flash.lock().await.push((model.into(), request));
        self.started.notify_one();
        if self.block_flash {
            futures::future::pending::<()>().await;
        }
        if self.fail_primary && model == "vision-flash" {
            return Err(ModelError::Provider(
                "temporary vision provider failure".into(),
            ));
        }
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::ToolCall(ToolCall::from_wire(
                "summary".to_string(),
                ToolFunction::new(
                    rig::message::ToolName::new("submit").unwrap(),
                    serde_json::json!({"summary": SUMMARY}),
                ),
            ))),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: FixtureResponse::without_usage(serde_json::json!({})),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        assert_eq!(model, "host-model");
        assert!(request.tools.iter().all(|tool| tool.name != "submit"));
        let mut requests = self.chat.lock().await;
        let measured = requests.len() == 1;
        requests.push(request);
        drop(requests);
        let mut usage = openagent_runtime::model::ModelUsage::new();
        if measured {
            usage.input_tokens = Some(120_000);
            usage.output_tokens = Some(100);
            usage.total_tokens = Some(120_100);
        }
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter([
                Ok(FixtureStreamChoice::Message(
                    "image inspection completed".into(),
                )),
                Ok(FixtureStreamChoice::FinalResponse(FixtureResponse::new(
                    serde_json::json!({}),
                    usage,
                ))),
            ]),
        )))
    }
}

fn input(text: &str, parent: Option<String>, attachments: Vec<String>) -> AgentInputRequest {
    AgentInputRequest {
        conv_id: "multimodal-compaction".into(),
        text: text.into(),
        parent_checkpoint_id: parent,
        branch_id: None,
        attachments,
        contexts: vec![],
        model_binding: None,
        user_message_id: None,
        assistant_message_id: None,
    }
}

async fn fixture(
    backend: MultimodalCompactionModel,
    automatic: bool,
    workspace: &std::path::Path,
    storage: &std::path::Path,
) -> Arc<OpenAgentRuntime> {
    let mut config = embedded_config();
    config.context_compaction_enabled = automatic;
    config.context_compaction_threshold = 100_000;
    config.providers[0]
        .models
        .extend(["vision-flash".into(), "text-flash".into()]);
    config.providers[0]
        .model_vision_enabled
        .insert("host-model".into(), true);
    config.providers[0]
        .model_vision_enabled
        .insert("vision-flash".into(), true);
    config.defaults.flash_model.model = "vision-flash".into();
    config.model_retry.retry_count = 0;
    config.model_retry.retry_delay_ms = 0;
    config.model_retry.flash_queue = vec![DefaultModelBinding {
        provider_id: "host-provider".into(),
        model: "text-flash".into(),
    }];
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(workspace.to_string_lossy())
        .sqlite_store(storage)
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: "multimodal-compaction".into(),
            title: "Multimodal compaction".into(),
            workspace: workspace.to_string_lossy().into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    let path = workspace.join("original.png");
    std::fs::write(
        &path,
        base64::engine::general_purpose::STANDARD
            .decode(PNG)
            .unwrap(),
    )
    .unwrap();
    runtime
        .facade()
        .submit_agent_input(input(
            "Inspect this image",
            None,
            vec![path.to_string_lossy().into_owned()],
        ))
        .await
        .unwrap();
    runtime
}

fn images(request: &ModelRequest) -> Vec<&str> {
    request
        .chat_history
        .iter()
        .flat_map(|message| match message.as_ref() {
            Message::User { content } => content
                .iter()
                .filter_map(|part| match part {
                    UserContent::Image(image) => match &image.data {
                        DocumentSourceKind::Base64(value) => Some(value.as_str()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => vec![],
        })
        .collect()
}

async fn exercise(automatic: bool) {
    let backend = MultimodalCompactionModel {
        fail_primary: automatic,
        ..Default::default()
    };
    let flash = backend.flash.clone();
    let chat = backend.chat.clone();
    let storage = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let runtime = Box::pin(fixture(
        backend,
        automatic,
        workspace.path(),
        storage.path(),
    ))
    .await;
    let facade = runtime.facade();
    let parent = facade
        .renderable_checkpoints("multimodal-compaction".into())
        .await
        .unwrap()
        .last()
        .unwrap()
        .meta
        .checkpoint_id
        .clone();
    // Exercise attachment hydration from SQLite rather than an in-memory-only history.
    runtime.state().conversation_histories.lock().await.clear();
    facade
        .submit_agent_input(input(
            if automatic { "Continue" } else { "/compact" },
            Some(parent),
            vec![],
        ))
        .await
        .unwrap();
    let requests = flash.lock().await;
    assert_eq!(requests.len(), if automatic { 2 } else { 1 });
    assert_eq!(requests[0].0, "vision-flash");
    assert_eq!(images(&requests[0].1), vec![PNG]);
    if automatic {
        assert_eq!(requests[1].0, "text-flash");
        assert!(images(&requests[1].1).is_empty());
        assert!(serde_json::to_string(&requests[1].1.chat_history)
            .unwrap()
            .contains("unsupported by this Flash binding"));
    }
    drop(requests);
    let checkpoints = facade
        .renderable_checkpoints("multimodal-compaction".into())
        .await
        .unwrap();
    let durable = serde_json::to_string(&checkpoints).unwrap();
    assert!(durable.contains("original.png"));
    assert!(!durable.contains(PNG));
    assert!(checkpoints
        .iter()
        .any(
            |checkpoint| checkpoint.data.messages.iter().any(|message| message
                .tags
                .contains(&openagent_runtime::checkpoint::AgentMessageTag::ContextCompaction))
        ));
    let parent = checkpoints.last().unwrap().meta.checkpoint_id.clone();
    facade
        .submit_agent_input(input("Continue after compaction", Some(parent), vec![]))
        .await
        .unwrap();
    let chats = chat.lock().await;
    assert_eq!(images(&chats[0]), vec![PNG]);
    assert!(images(chats.last().unwrap()).is_empty());
    assert!(serde_json::to_string(&chats.last().unwrap().chat_history)
        .unwrap()
        .contains("Preserve the image observation"));
    drop(chats);
    println!(
        "Multimodal compaction checkpoint fixture: {}",
        storage.keep().display()
    );
}

#[tokio::test]
async fn automatic_compaction_rebuilds_multimodal_input_for_flash_fallback() {
    Box::pin(exercise(true)).await;
}

#[tokio::test]
async fn manual_compaction_hydrates_images_and_preserves_durable_attachments() {
    Box::pin(exercise(false)).await;
}

#[tokio::test]
async fn cancelling_multimodal_flash_keeps_original_history() {
    let backend = MultimodalCompactionModel {
        block_flash: true,
        ..Default::default()
    };
    let started = backend.started.clone();
    let storage = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let runtime = Box::pin(fixture(backend, false, workspace.path(), storage.path())).await;
    let task = tokio::spawn({
        let facade = runtime.facade();
        async move {
            facade
                .submit_agent_input(input("/compact", None, vec![]))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(8), started.notified())
        .await
        .unwrap();
    runtime
        .facade()
        .cancel_conversation("multimodal-compaction".into())
        .await
        .unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome,
        SubmissionOutcome::ImmediateCommand { changed: false, .. }
    ));
    let checkpoints = runtime
        .facade()
        .renderable_checkpoints("multimodal-compaction".into())
        .await
        .unwrap();
    assert!(!checkpoints
        .iter()
        .any(
            |checkpoint| checkpoint.data.messages.iter().any(|message| message
                .tags
                .contains(&openagent_runtime::checkpoint::AgentMessageTag::ContextCompaction))
        ));
    assert!(serde_json::to_string(&checkpoints)
        .unwrap()
        .contains("original.png"));
    let history = runtime.state().conversation_histories.lock().await.clone();
    assert!(history["multimodal-compaction"].iter().any(|message| matches!(message,
        openagent_runtime::checkpoint::SerializableMessage::User { content, .. } if content.iter().any(|part| matches!(part,
            openagent_runtime::checkpoint::SerializableContent::Attachment { data, .. } if !data.is_empty())))));
}
