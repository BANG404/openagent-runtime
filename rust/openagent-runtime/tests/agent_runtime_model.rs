use openagent_runtime::checkpoint::CheckpointPhase;
use openagent_runtime::config::{Config, DefaultModelBinding, ProviderConfig};
use openagent_runtime::conversation_memory::ConversationMemory;
use openagent_runtime::{
    AgentInputRequest, CreateConversationRequest, OpenAgentRuntime, RuntimeToolRegistry,
    SubmissionOutcome,
};

fn required_env(name: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("{name} must be set"))
}

fn local_test_model_config() -> Config {
    let provider = std::env::var("OPENAGENT_TEST_PROVIDER")
        .unwrap_or_else(|_| "openai".to_string())
        .trim()
        .to_ascii_lowercase();
    let model = required_env("OPENAGENT_TEST_MODEL");
    let api_key = std::env::var("OPENAGENT_TEST_API_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| match provider.as_str() {
            "openai" => std::env::var("OPENAI_API_KEY").ok(),
            "anthropic" => std::env::var("ANTHROPIC_API_KEY").ok(),
            _ => None,
        })
        .unwrap_or_else(|| panic!("OPENAGENT_TEST_API_KEY must be set"));
    let base_url = std::env::var("OPENAGENT_TEST_BASE_URL")
        .or_else(|_| std::env::var("OPENAI_BASE_URL"))
        .unwrap_or_default();
    let provider_id = "local-test-provider".to_string();
    let binding = DefaultModelBinding {
        provider_id: provider_id.clone(),
        model: model.clone(),
    };
    let mut config = Config::default();
    config.providers = vec![ProviderConfig {
        id: provider_id,
        name: "OpenAgent test model".to_string(),
        provider,
        api_key,
        base_url,
        openai_api_mode: openagent_runtime::config::OpenAiApiMode::default(),
        enabled: true,
        models: vec![model],
        model_context_compaction_thresholds: Default::default(),
        model_context_windows: Default::default(),
        model_reasoning_efforts: Default::default(),
        model_reasoning_effort_enabled: Default::default(),
        model_vision_enabled: Default::default(),
    }];
    config.defaults.chat_model = binding.clone();
    config.defaults.flash_model = binding;
    config.context_compaction_enabled = false;
    config.memory_retrieval_enabled = false;
    config.flash_agents.title.enabled = false;
    config.flash_agents.memory.enabled = false;
    config.flash_agents.suggestions.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;
    config
}

#[tokio::test]
#[ignore = "requires OPENAGENT_TEST_MODEL and provider credentials"]
async fn local_test_model_runs_the_canonical_agent_runtime() {
    let storage = tempfile::tempdir().expect("runtime model storage");
    let workspace = tempfile::tempdir().expect("runtime model workspace");
    let runtime = OpenAgentRuntime::builder(local_test_model_config())
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(workspace.path().to_string_lossy())
        .sqlite_store(storage.path())
        .expect("runtime model SQLite store")
        .build()
        .expect("runtime model bootstrap")
        .runtime;
    let mut events = runtime.subscribe();
    let facade = runtime.facade();
    let conv_id = "local-test-model-agent-runtime".to_string();
    facade
        .create_conversation(CreateConversationRequest {
            id: conv_id.clone(),
            title: "Agent runtime model test".to_string(),
            workspace: workspace.path().to_string_lossy().into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .expect("runtime model conversation");

    let outcome = facade
        .submit_agent_input(AgentInputRequest {
            conv_id: conv_id.clone(),
            text: "Reply with exactly OPENAGENT_RUNTIME_OK. Do not call tools.".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: Some("runtime-model-user".to_string()),
            assistant_message_id: Some("runtime-model-assistant".to_string()),
        })
        .await
        .expect("real model agent turn");
    assert_eq!(outcome, SubmissionOutcome::RunCompleted);

    let mut text = String::new();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("runtime model event timeout")
            .expect("runtime model event");
        if event.name == "chat-chunk" {
            if let Some(chunk) = event
                .payload
                .get("text")
                .and_then(serde_json::Value::as_str)
            {
                text.push_str(chunk);
            }
        }
        if event.name == "chat-done" {
            break;
        }
    }
    assert!(
        text.contains("OPENAGENT_RUNTIME_OK"),
        "response was: {text}"
    );

    let checkpoints = facade
        .renderable_checkpoints(conv_id.clone())
        .await
        .expect("runtime model checkpoints");
    assert_eq!(
        checkpoints
            .last()
            .and_then(|checkpoint| checkpoint.data.phase.clone()),
        Some(CheckpointPhase::FinalCompleted)
    );
    let traces = ConversationMemory::try_new(storage.path().to_path_buf())
        .expect("runtime model trace store")
        .get_conversation_task_traces(conv_id.clone(), 200)
        .await
        .expect("runtime model traces");
    assert!(traces.iter().any(|trace| {
        trace.conv_id.as_deref() == Some(conv_id.as_str())
            && trace.task_kind == "chat_request"
            && trace.status == "completed"
    }));
}
