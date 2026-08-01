use openagent_runtime::config::{Config, DefaultModelBinding, ProviderConfig};
use openagent_runtime::model::{
    model_backend, ModelAssistantContent, ModelBackend, ModelCompletionResponse, ModelContent,
    ModelError, ModelRequest, ModelResponse, ModelStreamChoice, ModelStreamResponse, ModelToolCall,
};
use openagent_runtime::{
    AgentInputRequest, CreateConversationRequest, OpenAgentRuntime, RuntimeTool,
    RuntimeToolContext, RuntimeToolRegistry, SubmissionOutcome,
};
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[derive(Clone, Default)]
struct HostModel {
    requests: Arc<AtomicUsize>,
}

#[derive(Deserialize)]
struct HostEchoArgs {
    value: String,
}

struct HostEchoTool {
    calls: Arc<AtomicUsize>,
}

impl RuntimeTool for HostEchoTool {
    const NAME: &'static str = "host_echo";
    type Args = HostEchoArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Echo a value through a tool owned by the embedding host".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["value"],
            "properties": {
                "value": { "type": "string" }
            }
        })
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: HostEchoArgs,
    ) -> Result<String, Infallible> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(format!("host echoed: {}", args.value))
    }
}

#[model_backend]
impl ModelBackend for HostModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<ModelCompletionResponse<ModelResponse>, ModelError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Ok(ModelCompletionResponse {
            choice: ModelContent::one(ModelAssistantContent::text("embedded completion")),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: ModelResponse::without_usage(serde_json::json!({"host": true})),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<ModelStreamResponse<ModelResponse>, ModelError> {
        let request_number = self.requests.fetch_add(1, Ordering::SeqCst);
        assert_eq!(model, "host-model");
        assert_eq!(request.model.as_deref(), Some("host-model"));
        assert!(
            request.tools.iter().any(|tool| tool.name == "host_echo"),
            "host tool registry should be projected to the model"
        );
        let response = ModelResponse::without_usage(serde_json::json!({"host": true}));
        let choices = if request_number == 0 {
            vec![
                Ok(ModelStreamChoice::ToolCall(ModelToolCall {
                    id: "provider-call-1".to_string(),
                    internal_call_id: "runtime-call-1".to_string(),
                    call_id: None,
                    name: "host_echo".to_string(),
                    arguments: serde_json::json!({"value": "hello"}),
                    signature: None,
                    additional_params: None,
                })),
                Ok(ModelStreamChoice::FinalResponse(response)),
            ]
        } else {
            vec![
                Ok(ModelStreamChoice::Message(
                    "response from host backend".to_string(),
                )),
                Ok(ModelStreamChoice::FinalResponse(response)),
            ]
        };
        let stream = futures::stream::iter(choices);
        Ok(ModelStreamResponse::stream(Box::pin(stream)))
    }
}

fn embedded_config() -> Config {
    let mut config = Config::default();
    config.providers = vec![ProviderConfig {
        id: "host-provider".to_string(),
        name: "Host provider".to_string(),
        provider: "host".to_string(),
        api_key: String::new(),
        base_url: String::new(),
        enabled: true,
        models: vec!["host-model".to_string()],
        model_context_compaction_thresholds: Default::default(),
    }];
    let binding = DefaultModelBinding {
        provider_id: "host-provider".to_string(),
        model: "host-model".to_string(),
    };
    config.defaults.chat_model = binding.clone();
    config.defaults.flash_model = binding;
    config.context_compaction_enabled = false;
    config.memory_retrieval_enabled = false;
    config.flash_agents.title.enabled = false;
    config.flash_agents.memory.enabled = false;
    config.flash_agents.skill_category.enabled = false;
    config.flash_agents.new_conversation_summary.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;
    config
}

#[tokio::test]
async fn host_backend_runs_through_the_canonical_agent_loop() {
    let backend = HostModel::default();
    let requests = backend.requests.clone();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let primary_tools = RuntimeToolRegistry::new()
        .tool(HostEchoTool {
            calls: tool_calls.clone(),
        })
        .run();
    let recall_tools = RuntimeToolRegistry::new().run();
    let storage_root = tempfile::tempdir().expect("storage root");
    let bootstrap = OpenAgentRuntime::builder(embedded_config())
        .model_backend("host-provider", backend)
        .tool_servers(primary_tools, recall_tools)
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime");
    let runtime = bootstrap.runtime;
    let mut events = runtime.subscribe();
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "embedded-backend".to_string(),
            title: "Embedded backend".to_string(),
            workspace: std::env::current_dir()
                .expect("cwd")
                .to_string_lossy()
                .into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .expect("conversation");

    let outcome = facade
        .submit_agent_input(AgentInputRequest {
            conv_id: "embedded-backend".to_string(),
            text: "hello".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            model_binding: None,
            user_message_id: Some("user-message".to_string()),
            assistant_message_id: Some("assistant-message".to_string()),
        })
        .await
        .expect("embedded model turn");

    assert_eq!(outcome, SubmissionOutcome::RunCompleted);
    assert!(requests.load(Ordering::SeqCst) >= 2);

    let mut streamed_text = String::new();
    let mut observed_events = Vec::new();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("runtime event timeout")
            .expect("runtime event");
        observed_events.push((event.name.clone(), event.payload.clone()));
        if event.name == "chat-chunk" {
            if let Some(text) = event.payload.get("text").and_then(|value| value.as_str()) {
                streamed_text.push_str(text);
            }
        }
        if event.name == "chat-done" {
            break;
        }
    }
    assert_eq!(
        tool_calls.load(Ordering::SeqCst),
        1,
        "events: {observed_events:#?}"
    );
    assert!(streamed_text.contains("response from host backend"));
    assert_eq!(
        facade
            .conversations(None)
            .await
            .expect("conversations")
            .len(),
        1
    );
    assert_eq!(
        facade
            .renderable_checkpoints("embedded-backend".to_string())
            .await
            .expect("durable checkpoints")
            .len(),
        1
    );
}
