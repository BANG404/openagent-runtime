use super::*;

#[derive(Clone, Copy)]
enum ValidationFailure {
    UnknownTool,
    InvalidArguments,
    WrongArgumentType,
    UnknownArgument,
    MissingNestedField,
    MissingCallId,
    UnknownToolMissingCallId,
    BlankCallId,
}

impl ValidationFailure {
    fn argument_error(self) -> Option<&'static str> {
        match self {
            Self::InvalidArguments => Some("arguments.value is required"),
            Self::WrongArgumentType => Some("arguments.value must be"),
            Self::UnknownArgument => Some("arguments.typo is not a recognized argument"),
            Self::MissingNestedField => Some("arguments.requests[0].label is required"),
            _ => None,
        }
    }

    fn unknown_tool(self) -> bool {
        matches!(self, Self::UnknownTool | Self::UnknownToolMissingCallId)
    }

    fn protocol_failure(self) -> bool {
        matches!(
            self,
            Self::MissingCallId | Self::UnknownToolMissingCallId | Self::BlankCallId
        )
    }

    fn call_id(self, invalid: bool, round: usize) -> Option<String> {
        match (self, invalid) {
            (Self::MissingCallId | Self::UnknownToolMissingCallId, true) => None,
            (Self::BlankCallId, true) => Some(" \t".into()),
            _ => Some(format!("provider-call-{round}")),
        }
    }
}

#[derive(Clone)]
struct ToolValidationModel {
    requests: Arc<AtomicUsize>,
    failure: ValidationFailure,
    always_invalid: bool,
}

fixture_model_backend!(ToolValidationModel);
#[fixture_backend]
impl FixtureBackend for ToolValidationModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        unreachable!("chat streams")
    }

    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let round = self.requests.fetch_add(1, Ordering::SeqCst);
        let invalid = round == 0 || self.always_invalid;
        // Protocol repair replays the clean request. Ordinary tool failures
        // continue with the original call and actionable feedback instead.
        if round == 1 || self.always_invalid {
            let history = serde_json::to_string(&request.chat_history).unwrap();
            if self.failure.protocol_failure() {
                assert!(!history.contains("unknown_echo"));
                assert!(!history.contains("provider-call-0"));
            } else {
                assert!(history.contains("provider-call-0"));
                if let Some(error) = self.failure.argument_error() {
                    assert!(history.contains(error), "missing tool feedback: {history}");
                    assert!(history.contains("host echoed: peer"));
                } else {
                    assert!(history.contains("unknown_echo"));
                    assert!(history.contains("does not exist"));
                }
            }
            assert!(!history.contains("Tool validation failed"));
        }
        let response = FixtureResponse::without_usage(serde_json::json!({"fixture": true}));
        let mut choices = Vec::new();
        if invalid || round == 1 {
            // Schema failures do not discard a valid peer. Protocol damage
            // still prevents every member of the batch from executing.
            if invalid && !self.failure.unknown_tool() {
                choices.push(Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                    id: "valid-peer".into(),
                    internal_call_id: "valid-peer-internal".into(),
                    call_id: Some(format!("valid-peer-call-{round}")),
                    name: "host_echo".into(),
                    arguments: serde_json::json!({"value":"peer"}),
                    signature: None,
                    additional_params: None,
                })));
            }
            choices.push(Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                id: if invalid && self.failure.protocol_failure() {
                    ""
                } else if invalid {
                    "invalid-item"
                } else {
                    "repaired-item"
                }
                .into(),
                internal_call_id: format!("internal-{round}"),
                call_id: self.failure.call_id(invalid, round),
                name: if invalid && self.failure.unknown_tool() {
                    "unknown_echo"
                } else if invalid && matches!(self.failure, ValidationFailure::MissingNestedField) {
                    "host_nested"
                } else {
                    "host_echo"
                }
                .into(),
                arguments: if invalid {
                    match self.failure {
                        ValidationFailure::InvalidArguments => serde_json::json!({}),
                        ValidationFailure::WrongArgumentType => serde_json::json!({"value": 1}),
                        ValidationFailure::UnknownArgument => {
                            serde_json::json!({"value":"bad", "typo": true})
                        }
                        ValidationFailure::MissingNestedField => {
                            serde_json::json!({"requests":[{}]})
                        }
                        _ => serde_json::json!({"value":"repaired"}),
                    }
                } else {
                    serde_json::json!({"value":"repaired"})
                },
                signature: None,
                additional_params: None,
            })));
        } else {
            choices.push(Ok(FixtureStreamChoice::Message("recovered".into())));
        }
        choices.push(Ok(FixtureStreamChoice::FinalResponse(response)));
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

async fn run_validation_case(failure: ValidationFailure, always_invalid: bool) {
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut config = embedded_config();
    {
        let provider = config
            .providers
            .iter_mut()
            .find(|provider| provider.id == "host-provider")
            .unwrap();
        provider.provider = "openai".into();
        provider.openai_api_mode = openagent_runtime::config::OpenAiApiMode::Responses;
    }
    // Ordinary failures must remain recoverable even with request retries off.
    config.model_retry.retry_count = usize::from(failure.protocol_failure());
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
                .tool(HostNestedTool)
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
        if always_invalid {
            0
        } else if failure.argument_error().is_some() {
            2
        } else {
            1
        }
    );
    let mut retries = 0;
    let mut live_calls = Vec::new();
    let mut live_results = 0;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        if event.name == "chat-retry" {
            retries += 1;
            assert_eq!(event.payload["restored_checkpoint"], true);
            if failure.protocol_failure() {
                assert!(event.payload["error"].as_str().unwrap().contains("call_id"));
            }
        }
        if event.name == "chat-tool-call" {
            live_calls.push(
                event.payload["tool_use_id"]
                    .as_str()
                    .expect("live tool identity is a string")
                    .to_owned(),
            );
        }
        if event.name == "chat-tool-result" {
            let id = event.payload["tool_use_id"].as_str().unwrap();
            assert!(
                live_calls.iter().any(|call| call == id),
                "tool feedback must have a preceding live call: {id}"
            );
            live_results += 1;
        }
        if event.name == "chat-done" {
            break;
        }
    }
    assert_eq!(retries, usize::from(failure.protocol_failure()));
    if !always_invalid {
        assert!(live_results > 0, "recovery must retain live tool feedback");
    }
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
    assert_eq!(
        provider_history.contains("provider-call-0"),
        !failure.protocol_failure()
    );
    if let Some(error) = failure.argument_error() {
        assert!(provider_history.contains(error));
    }
    if failure.protocol_failure() {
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
    assert_eq!(
        tip.data.messages.iter().any(|message| message
            .items
            .as_ref()
            .is_some_and(|items| items.contains("Tool validation failed"))),
        failure.protocol_failure()
    );
    if !failure.unknown_tool()
        && !always_invalid
        && std::env::var_os("OPENAGENT_KEEP_VALIDATION_FIXTURE").is_some()
    {
        println!("Validation fixture: {}", store.keep().display());
    }
}

#[tokio::test]
async fn complete_unknown_tool_returns_paired_feedback_without_rewind() {
    run_validation_case(ValidationFailure::UnknownTool, false).await;
}

#[tokio::test]
async fn invalid_arguments_return_feedback_and_execute_valid_batch_peers() {
    run_validation_case(ValidationFailure::InvalidArguments, false).await;
}

#[tokio::test]
async fn wrong_argument_types_return_feedback_without_rewind() {
    run_validation_case(ValidationFailure::WrongArgumentType, false).await;
}

#[tokio::test]
async fn unknown_arguments_return_feedback_without_executing_the_invalid_call() {
    run_validation_case(ValidationFailure::UnknownArgument, false).await;
}

#[tokio::test]
async fn missing_nested_field_returns_the_nested_field_error_without_rewind() {
    run_validation_case(ValidationFailure::MissingNestedField, false).await;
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

#[derive(Clone)]
struct InvalidApprovalModel {
    requests: Arc<AtomicUsize>,
}

fixture_model_backend!(InvalidApprovalModel);
#[fixture_backend]
impl FixtureBackend for InvalidApprovalModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        panic!("invalid arguments must never invoke the approval model")
    }

    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let round = self.requests.fetch_add(1, Ordering::SeqCst);
        let mut choices = Vec::new();
        if round == 0 {
            for id in ["invalid-first", "invalid-second"] {
                choices.push(Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                    id: id.into(),
                    internal_call_id: format!("internal-{id}"),
                    call_id: Some(format!("provider-{id}")),
                    name: "host_echo".into(),
                    arguments: serde_json::json!({}),
                    signature: None,
                    additional_params: None,
                })));
            }
        } else {
            assert_eq!(round, 1, "unexpected retry or approval request");
            let history = serde_json::to_string(&request.chat_history).unwrap();
            assert!(history.contains("invalid-first"));
            assert!(history.contains("invalid-second"));
            assert_eq!(history.matches("arguments.value is required").count(), 2);
            choices.push(Ok(FixtureStreamChoice::Message(
                "understood the errors".into(),
            )));
        }
        choices.push(Ok(FixtureStreamChoice::FinalResponse(
            FixtureResponse::without_usage(serde_json::json!({"fixture": true})),
        )));
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

#[tokio::test]
async fn invalid_arguments_bypass_manual_and_batch_approval() {
    for mode in [ApprovalMode::Manual, ApprovalMode::Auto] {
        let requests = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut config = embedded_config();
        config.approval_mode = mode;
        config.flash_agents.tool_approval.enabled = true;
        config.model_retry.retry_count = 0;
        let store = tempfile::tempdir().unwrap();
        let workspace = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let runtime = OpenAgentRuntime::builder(config)
            .model_backend(
                "host-provider",
                InvalidApprovalModel {
                    requests: requests.clone(),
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
            .workspace(&workspace)
            .sqlite_store(store.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        let facade = runtime.facade();
        facade
            .create_conversation(CreateConversationRequest {
                id: "invalid-approval".into(),
                title: "Invalid approval".into(),
                workspace,
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .unwrap();
        let mut events = runtime.subscribe();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            facade.submit_agent_input(AgentInputRequest {
                conv_id: "invalid-approval".into(),
                text: "call echo".into(),
                parent_checkpoint_id: None,
                branch_id: None,
                attachments: vec![],
                contexts: vec![],
                model_binding: None,
                user_message_id: None,
                assistant_message_id: None,
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
                .await
                .unwrap()
                .unwrap();
            assert_ne!(event.name, "chat-retry");
            assert_ne!(event.name, "chat-user-input-request");
            if event.name == "chat-done" {
                break;
            }
        }
        let checkpoints = facade
            .renderable_checkpoints("invalid-approval".into())
            .await
            .unwrap();
        assert_eq!(
            checkpoints.last().unwrap().data.phase,
            Some(CheckpointPhase::FinalCompleted)
        );
    }
}

#[derive(Deserialize)]
struct HostNestedArgs {
    requests: Vec<HostNestedEntry>,
}
#[derive(Deserialize)]
struct HostNestedEntry {
    label: String,
}
struct HostNestedTool;
impl RuntimeTool for HostNestedTool {
    const NAME: &'static str = "host_nested";
    type Error = Infallible;
    type Args = HostNestedArgs;
    type Output = String;
    fn description(&self) -> String {
        "A nested-schema validation fixture".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"requests":{"type":"array","items":{"type":"object","properties":{"label":{"type":"string"}},"required":["label"]}}},"required":["requests"]})
    }
    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: Self::Args,
    ) -> Result<String, Self::Error> {
        Ok(args
            .requests
            .into_iter()
            .map(|entry| entry.label)
            .collect::<Vec<_>>()
            .join(","))
    }
}
