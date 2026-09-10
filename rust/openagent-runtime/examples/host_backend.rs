//! Minimal source-based embedding example.
//!
//! Run with:
//! `cargo run -p openagent-runtime --example host_backend`

use openagent_runtime::config::{Config, DefaultModelBinding, ProviderConfig};
use openagent_runtime::model::{
    model_backend, ModelAssistantContent, ModelBackend, ModelCompletionResponse, ModelContent,
    ModelError, ModelRequest, ModelResponse, ModelStreamChoice, ModelStreamResponse,
};
use openagent_runtime::{
    AgentInputRequest, OpenAgentRuntime, RuntimeToolRegistry, SubmissionOutcome,
};

struct HostBackend;

#[model_backend]
impl ModelBackend for HostBackend {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<ModelCompletionResponse<ModelResponse>, ModelError> {
        Ok(ModelCompletionResponse {
            choice: ModelContent::one(ModelAssistantContent::text("hello from the host model")),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: ModelResponse::without_usage(serde_json::Value::Null),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<ModelStreamResponse<ModelResponse>, ModelError> {
        let response = ModelResponse::without_usage(serde_json::Value::Null);
        let chunks = futures::stream::iter(vec![
            Ok(ModelStreamChoice::Message(
                "hello from the host model".to_string(),
            )),
            Ok(ModelStreamChoice::FinalResponse(response)),
        ]);
        Ok(ModelStreamResponse::stream(Box::pin(chunks)))
    }
}

fn config() -> Config {
    let mut config = Config::default();
    config.providers = vec![ProviderConfig {
        id: "host-provider".to_string(),
        name: "Host provider".to_string(),
        provider: "host".to_string(),
        api_key: String::new(),
        base_url: String::new(),
        openai_api_mode: openagent_runtime::config::OpenAiApiMode::default(),
        enabled: true,
        models: vec!["host-model".to_string()],
        model_context_compaction_thresholds: Default::default(),
        model_reasoning_efforts: Default::default(),
        model_reasoning_effort_enabled: Default::default(),
        model_vision_enabled: Default::default(),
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
    config.flash_agents.suggestions.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;
    config
}

#[tokio::main]
async fn main() {
    // Dispatch agent work instead of polling its large future on Windows'
    // smaller executable entry-thread stack.
    tokio::spawn(run()).await.expect("agent worker");
}

async fn run() {
    let primary_tools = RuntimeToolRegistry::new().run();
    let recall_tools = RuntimeToolRegistry::new().run();
    let runtime = OpenAgentRuntime::builder(config())
        .model_backend("host-provider", HostBackend)
        .tool_servers(primary_tools, recall_tools)
        .workspace(
            std::env::current_dir()
                .expect("current directory")
                .to_string_lossy(),
        )
        .build()
        .expect("embedded runtime")
        .runtime;
    let mut events = runtime.subscribe();

    let outcome = runtime
        .facade()
        .submit_agent_input(AgentInputRequest {
            conv_id: "example".to_string(),
            text: "hello".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        })
        .await
        .expect("agent turn");
    assert_eq!(outcome, SubmissionOutcome::RunCompleted);

    while let Ok(event) = events.try_recv() {
        if event.name == "chat-chunk" {
            if let Some(text) = event
                .payload
                .get("text")
                .and_then(serde_json::Value::as_str)
            {
                print!("{text}");
            }
        }
    }
    println!();
}
