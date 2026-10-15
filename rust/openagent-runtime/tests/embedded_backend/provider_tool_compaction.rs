use super::*;

#[derive(Clone, Default)]
struct ProviderToolModel {
    inner: ContextRecoveryModel,
    tools: Arc<AtomicUsize>,
}

fixture_model_backend!(ProviderToolModel);
#[fixture_backend]
impl FixtureBackend for ProviderToolModel {
    async fn completion(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        assert_eq!(
            self.tools.load(Ordering::SeqCst),
            1,
            "finish the accepted tool before summarizing"
        );
        assert!(serde_json::to_string(&request.chat_history)
            .unwrap()
            .contains("tool-output-preserved"));
        self.inner.completion(model, request).await
    }

    async fn stream(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        if self.inner.stream_requests.load(Ordering::SeqCst) > 0 {
            assert_eq!(
                self.inner.compaction_requests.load(Ordering::SeqCst),
                1,
                "compact before the next provider request"
            );
            return self.inner.stream(model, request).await;
        }
        self.inner.stream_requests.fetch_add(1, Ordering::SeqCst);
        let mut usage = openagent_runtime::model::ModelUsage::new();
        usage.input_tokens = Some(100_000);
        usage.output_tokens = Some(10);
        usage.total_tokens = Some(100_010);
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter([
                Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                    id: "provider-compaction-tool".into(),
                    internal_call_id: "internal-compaction-tool".into(),
                    call_id: None,
                    name: "host_echo".into(),
                    arguments: serde_json::json!({"value":"tool-output-preserved"}),
                    signature: None,
                    additional_params: None,
                })),
                Ok(FixtureStreamChoice::FinalResponse(FixtureResponse::new(
                    serde_json::json!({}),
                    usage,
                ))),
            ]),
        )))
    }
}

#[tokio::test]
async fn provider_compaction_waits_for_durable_tool_results() {
    let backend = ProviderToolModel::default();
    let calls = backend.tools.clone();
    let streams = backend.inner.stream_requests.clone();
    let summaries = backend.inner.compaction_requests.clone();
    let storage = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = embedded_config();
    config.context_compaction_enabled = true;
    config.context_compaction_threshold = 100_000;
    config.providers[0].models.push("host-flash".into());
    config.defaults.flash_model.model = "host-flash".into();
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new()
                .tool(HostEchoTool {
                    calls: calls.clone(),
                })
                .run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(workspace.path().to_string_lossy())
        .sqlite_store(storage.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "provider-tool-compaction".into(),
            title: "Tool compaction".into(),
            workspace: workspace.path().to_string_lossy().into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    let outcome = facade
        .submit_agent_input(AgentInputRequest {
            conv_id: "provider-tool-compaction".into(),
            text: "Call the echo tool and finish".into(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: vec![],
            contexts: vec![],
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        })
        .await
        .unwrap();
    assert_eq!(outcome, SubmissionOutcome::RunCompleted);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(streams.load(Ordering::SeqCst), 2);
    assert_eq!(summaries.load(Ordering::SeqCst), 1);
    let checkpoints = facade
        .renderable_checkpoints("provider-tool-compaction".into())
        .await
        .unwrap();
    let durable = serde_json::to_string(&checkpoints.last().unwrap().data).unwrap();
    assert!(durable.contains("provider-compaction-tool"));
    assert!(durable.contains("tool-output-preserved"));
    assert!(durable.contains("completed after context recovery"));
}
