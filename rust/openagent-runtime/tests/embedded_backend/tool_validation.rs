use super::*;

#[derive(Clone, Copy)]
enum ValidationFailure {
    UnknownTool,
    InvalidArguments,
    MissingCallId,
    UnknownToolMissingCallId,
    BlankCallId,
}

impl ValidationFailure {
    fn unknown_tool(self) -> bool {
        matches!(self, Self::UnknownTool | Self::UnknownToolMissingCallId)
    }

    fn requires_call_id(self) -> bool {
        matches!(
            self,
            Self::MissingCallId | Self::UnknownToolMissingCallId | Self::BlankCallId
        )
    }

    fn call_id(self, invalid: bool, round: usize) -> Option<String> {
        match (self, invalid) {
            (Self::MissingCallId | Self::UnknownToolMissingCallId, true) => None,
            (Self::BlankCallId, true) => Some(" \t".into()),
            _ if self.requires_call_id() => Some(format!("provider-call-{round}")),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct ToolValidationModel {
    requests: Arc<AtomicUsize>,
    failure: ValidationFailure,
    always_invalid: bool,
}

#[model_backend]
impl ModelBackend for ToolValidationModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<ModelCompletionResponse<ModelResponse>, ModelError> {
        unreachable!("chat streams")
    }

    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<ModelStreamResponse<ModelResponse>, ModelError> {
        let round = self.requests.fetch_add(1, Ordering::SeqCst);
        let invalid = round == 0 || self.always_invalid;
        // Replays must contain the original request, never the rejected tool
        // call/result or UI-only retry records.
        if round == 1 || self.always_invalid {
            let history = serde_json::to_string(&request.chat_history).unwrap();
            assert!(!history.contains("unknown_echo"));
            assert!(!history.contains("invalid-item"));
            assert!(!history.contains("Tool validation failed"));
        }
        let response = ModelResponse::without_usage(serde_json::json!({"fixture": true}));
        let mut choices = Vec::new();
        if invalid || round == 1 {
            // A valid peer precedes a bad call: neither peer may execute
            // before the whole model turn is accepted.
            if invalid && !self.failure.unknown_tool() {
                choices.push(Ok(ModelStreamChoice::ToolCall(ModelToolCall {
                    id: "valid-peer".into(),
                    internal_call_id: "valid-peer-internal".into(),
                    call_id: Some(format!("valid-peer-call-{round}")),
                    name: "host_echo".into(),
                    arguments: serde_json::json!({"value":"peer"}),
                    signature: None,
                    additional_params: None,
                })));
            }
            choices.push(Ok(ModelStreamChoice::ToolCall(ModelToolCall {
                id: if invalid {
                    "invalid-item"
                } else {
                    "repaired-item"
                }
                .into(),
                internal_call_id: format!("internal-{round}"),
                call_id: self.failure.call_id(invalid, round),
                name: if invalid && self.failure.unknown_tool() {
                    "unknown_echo"
                } else {
                    "host_echo"
                }
                .into(),
                arguments: if invalid && matches!(self.failure, ValidationFailure::InvalidArguments)
                {
                    serde_json::json!({})
                } else {
                    serde_json::json!({"value":"repaired"})
                },
                signature: None,
                additional_params: None,
            })));
        } else {
            choices.push(Ok(ModelStreamChoice::Message("recovered".into())));
        }
        choices.push(Ok(ModelStreamChoice::FinalResponse(response)));
        Ok(ModelStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

async fn run_validation_case(failure: ValidationFailure, always_invalid: bool) {
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut config = embedded_config();
    if failure.requires_call_id() {
        let provider = config
            .providers
            .iter_mut()
            .find(|provider| provider.id == "host-provider")
            .unwrap();
        provider.provider = "openai".into();
        provider.openai_api_mode = openagent_runtime::config::OpenAiApiMode::Responses;
    }
    config.model_retry.retry_count = 1;
    config.model_retry.retry_delay_ms = 0;
    let store = tempfile::tempdir().unwrap();
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend(
            "host-provider",
            ToolValidationModel {
                requests: requests.clone(),
                failure,
                always_invalid,
            },
        )
        .tool_servers(
            RuntimeToolRegistry::new()
                .tool(HostEchoTool {
                    calls: calls.clone(),
                })
                .run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(std::env::current_dir().unwrap().to_string_lossy())
        .sqlite_store(store.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "validation-rewind".into(),
            title: "Validation rewind".into(),
            workspace: std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    let mut events = runtime.subscribe();
    facade
        .submit_agent_input(AgentInputRequest {
            conv_id: "validation-rewind".into(),
            text: "use the echo tool".into(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: vec![],
            contexts: vec![],
            model_binding: None,
            user_message_id: Some("validation-user".into()),
            assistant_message_id: Some("validation-assistant".into()),
        })
        .await
        .unwrap();
    assert_eq!(
        requests.load(Ordering::SeqCst),
        if always_invalid { 2 } else { 3 }
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        if always_invalid { 0 } else { 1 }
    );
    let mut retries = 0;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        if event.name == "chat-retry" {
            retries += 1;
            assert_eq!(event.payload["restored_checkpoint"], true);
            if failure.requires_call_id() {
                assert!(event.payload["error"].as_str().unwrap().contains("call_id"));
            }
        }
        if event.name == "chat-done" {
            break;
        }
    }
    assert_eq!(retries, 1);
    let checkpoints = facade
        .renderable_checkpoints("validation-rewind".into())
        .await
        .unwrap();
    let tip = checkpoints.last().unwrap();
    assert_eq!(
        tip.data.phase,
        Some(if always_invalid {
            CheckpointPhase::FinalFailed
        } else {
            CheckpointPhase::FinalCompleted
        })
    );
    let provider_history =
        serde_json::to_string(&checkpoint_agent_messages(&tip.data.messages)).unwrap();
    assert!(!provider_history.contains("invalid-item"));
    assert!(!provider_history.contains("unknown_echo"));
    if failure.requires_call_id() {
        let messages = checkpoint_agent_messages(&tip.data.messages);
        for message in &messages {
            let openagent_runtime::checkpoint::SerializableMessage::Assistant { content, .. } =
                message
            else {
                continue;
            };
            for content in content {
                if let openagent_runtime::checkpoint::SerializableContent::ToolUse {
                    call_id, ..
                } = content
                {
                    assert!(call_id.as_deref().is_some_and(|id| !id.trim().is_empty()));
                }
            }
        }
    }
    assert!(tip.data.messages.iter().any(|message| message
        .items
        .as_ref()
        .is_some_and(|items| items.contains("Tool validation failed"))));
    if !failure.unknown_tool()
        && !always_invalid
        && std::env::var_os("OPENAGENT_KEEP_VALIDATION_FIXTURE").is_some()
    {
        println!("Validation fixture: {}", store.keep().display());
    }
}

#[tokio::test]
async fn complete_unknown_tool_rewinds_the_request_checkpoint() {
    run_validation_case(ValidationFailure::UnknownTool, false).await;
}

#[tokio::test]
async fn complete_invalid_arguments_rewind_before_any_batch_peer_executes() {
    run_validation_case(ValidationFailure::InvalidArguments, false).await;
}

#[tokio::test]
async fn validation_rewind_is_bounded_and_exhaustion_keeps_history_clean() {
    run_validation_case(ValidationFailure::InvalidArguments, true).await;
}

#[tokio::test]
async fn missing_responses_call_id_rewinds_before_any_tool_executes() {
    run_validation_case(ValidationFailure::MissingCallId, false).await;
}

#[tokio::test]
async fn unknown_tool_missing_responses_call_id_rewinds_before_synthetic_result() {
    run_validation_case(ValidationFailure::UnknownToolMissingCallId, false).await;
}

#[tokio::test]
async fn blank_responses_call_id_rewinds_the_request_checkpoint() {
    run_validation_case(ValidationFailure::BlankCallId, false).await;
}

#[tokio::test]
async fn missing_call_id_rewind_is_bounded_and_exhaustion_keeps_history_clean() {
    run_validation_case(ValidationFailure::MissingCallId, true).await;
}
