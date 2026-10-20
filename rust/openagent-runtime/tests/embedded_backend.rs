use openagent_runtime::checkpoint::{checkpoint_agent_messages, CheckpointPhase};
use openagent_runtime::config::{ApprovalMode, Config, DefaultModelBinding, ProviderConfig};
use openagent_runtime::conversation_memory::ConversationMemory;
#[path = "support/model.rs"]
mod model_fixture;
use model_fixture::*;
use openagent_runtime::model::{ModelAssistantContent, ModelBackend, ModelError, ModelRequest};
use openagent_runtime::{
    AgentInputRequest, CreateConversationRequest, OpenAgentRuntime, ResumeInterruptRequest,
    RuntimeTool, RuntimeToolContext, RuntimeToolRegistry, SubmissionOutcome,
};
use rig::message::{ToolCall, ToolFunction};
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

#[path = "embedded_backend/compaction_multimodal.rs"]
mod compaction_multimodal;
#[path = "embedded_backend/conversation_conditions.rs"]
mod conversation_conditions;
#[path = "embedded_backend/input_queue.rs"]
mod input_queue;
#[path = "embedded_backend/performance.rs"]
mod performance;
#[path = "embedded_backend/provider_compaction.rs"]
mod provider_compaction;
#[path = "embedded_backend/provider_tool_compaction.rs"]
mod provider_tool_compaction;
#[path = "embedded_backend/scheduled_hooks.rs"]
mod scheduled_hooks;
#[path = "embedded_backend/terminal_environment.rs"]
mod terminal_environment;
#[path = "embedded_backend/tool_validation.rs"]
mod tool_validation;

#[derive(Clone, Default)]
struct TerminalWakeModel {
    requests: Arc<tokio::sync::Mutex<Vec<String>>>,
}

fixture_model_backend!(TerminalWakeModel);
#[fixture_backend]
impl FixtureBackend for TerminalWakeModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::text("wake completed")),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: FixtureResponse::without_usage(serde_json::json!({})),
            message_id: None,
        })
    }
    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        self.requests
            .lock()
            .await
            .push(serde_json::to_string(&request.chat_history).unwrap());
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter([
                Ok(FixtureStreamChoice::Message("wake completed".into())),
                Ok(FixtureStreamChoice::FinalResponse(
                    FixtureResponse::without_usage(serde_json::json!({})),
                )),
            ]),
        )))
    }
}

#[tokio::test]
async fn condition_hooks_queue_real_terminal_events_and_persist_provider_only_user_input() {
    use openagent_runtime::terminal::{ExecCommandArgs, ExecCommandOutput, ExecCommandTool};
    use openagent_runtime::tools::{ScheduleChatHookArgs, ScheduleChatHookTool};
    use openagent_runtime::tools::{ACTIVE_BRANCH_ID, ACTIVE_CONV_ID};
    use rig::tool::Tool;
    for (event, yield_time) in [
        ("exit", 0),
        ("output", 0),
        ("exit", 10000),
        ("output", 10000),
    ] {
        let backend = TerminalWakeModel::default();
        let requests = backend.requests.clone();
        let storage = tempfile::tempdir().unwrap();
        let workspace = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let runtime = OpenAgentRuntime::builder(embedded_config())
            .model_backend("host-provider", backend)
            .workspace(&workspace)
            .sqlite_store(storage.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        let conv_id = format!("terminal-hook-{event}-{yield_time}");
        runtime
            .facade()
            .create_conversation(CreateConversationRequest {
                id: conv_id.clone(),
                title: "Terminal hook".into(),
                workspace,
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .unwrap();
        runtime
            .facade()
            .submit_agent_input(AgentInputRequest {
                conv_id: conv_id.clone(),
                text: "seed".into(),
                parent_checkpoint_id: None,
                branch_id: None,
                attachments: Vec::new(),
                contexts: Vec::new(),
                model_binding: None,
                user_message_id: None,
                assistant_message_id: None,
            })
            .await
            .unwrap();
        let state = runtime.state();
        let guard = state.conversation_run_locks.acquire(&conv_id).await;
        let mut events = runtime.subscribe();
        let command = if cfg!(windows) {
            "Write-Output 'rea'; Start-Sleep -Milliseconds 200; Write-Output 'dy'; Start-Sleep -Milliseconds 200"
        } else {
            "printf 'rea\\n'; sleep 0.2; printf 'dy\\n'; sleep 0.2"
        };
        let args: ExecCommandArgs = serde_json::from_value(serde_json::json!({
            "cmd": command, "yield_time_ms": yield_time
        }))
        .unwrap();
        let tool = ExecCommandTool {
            config: state.config.clone(),
            workspace: state.current_workspace.clone(),
            sessions: state.terminal_sessions.clone(),
            runtime_handle: state.runtime_handle.clone(),
            approval_grants: state.terminal_approval_grants.clone(),
            process_sandbox: None,
        };
        let result = ACTIVE_CONV_ID
            .scope(
                conv_id.clone(),
                ACTIVE_BRANCH_ID.scope(None, tool.call(&mut rig::tool::ToolContext::new(), args)),
            )
            .await
            .unwrap();
        let result: ExecCommandOutput = serde_json::from_str(&result).unwrap();
        if yield_time == 0 {
            assert!(
                result.temporary,
                "running commands initially require polling"
            );
            assert!(result.session_id.is_some());
        } else {
            assert!(
                result.session_id.is_none(),
                "fixture must have exited before registration"
            );
        }
        let args: ScheduleChatHookArgs = serde_json::from_value(serde_json::json!({
            "message": "INTERNAL_TERMINAL_WAKE",
            "condition": {"kind": "terminal", "session_id": result.metadata.session_id, "event": event, "pattern": "rea\\s+dy"}
        })).unwrap();
        ACTIVE_CONV_ID
            .scope(
                conv_id.clone(),
                ACTIVE_BRANCH_ID.scope(
                    None,
                    ScheduleChatHookTool {
                        runtime_handle: state.runtime_handle.clone(),
                    }
                    .call(&mut rig::tool::ToolContext::new(), args),
                ),
            )
            .await
            .unwrap();
        assert!(
            state.scheduled_chat_hooks.lock().await.is_empty(),
            "runtime conditions are not durable time schedules"
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(
            requests.lock().await.len(),
            1,
            "wake must queue behind the current turn"
        );
        drop(guard);
        let mut announced = false;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.name == "chat-run-started" {
                    assert_eq!(event.payload["user_visible"], false);
                    assert_eq!(event.payload["message"], "");
                    announced = true;
                }
                if event.name == "chat-done" {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(announced);
        let requests = requests.lock().await;
        assert_eq!(
            requests.len(),
            2,
            "one-shot hook must make exactly one wake request"
        );
        assert!(requests[1].contains("INTERNAL_TERMINAL_WAKE"));
        assert!(requests[1].contains("rea"));
        let snapshot = state
            .conversation_snapshots
            .lock()
            .await
            .get(&conv_id)
            .cloned()
            .unwrap();
        let hidden = snapshot
            .messages
            .iter()
            .find(|message| {
                message
                    .tags
                    .contains(&openagent_runtime::checkpoint::AgentMessageTag::HookWake)
            })
            .unwrap();
        assert_eq!(hidden.role, "user");
        assert!(!hidden.tags[0].visibility().user_visible);
        assert!(hidden.tags[0].visibility().model_visible);
        assert_eq!(
            openagent_runtime::checkpoint::checkpoint_user_authored_texts(&snapshot.messages),
            vec!["seed"]
        );
        assert_eq!(
            runtime
                .facade()
                .renderable_checkpoints(conv_id)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}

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

fixture_model_backend!(HostModel);
#[fixture_backend]
impl FixtureBackend for HostModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::text("embedded completion")),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: FixtureResponse::without_usage(serde_json::json!({"host": true})),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let request_number = self.requests.fetch_add(1, Ordering::SeqCst);
        assert_eq!(model, "host-model");
        assert_eq!(request.model.as_deref(), Some("host-model"));
        assert!(
            request.tools.iter().any(|tool| tool.name == "host_echo"),
            "host tool registry should be projected to the model"
        );
        let response = FixtureResponse::without_usage(serde_json::json!({"host": true}));
        let choices = if request_number == 0 {
            vec![
                Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                    id: "provider-call-1".to_string(),
                    internal_call_id: "runtime-call-1".to_string(),
                    call_id: None,
                    name: "host_echo".to_string(),
                    arguments: serde_json::json!({"value": "hello"}),
                    signature: None,
                    additional_params: None,
                })),
                Ok(FixtureStreamChoice::FinalResponse(response)),
            ]
        } else {
            vec![
                Ok(FixtureStreamChoice::Message(
                    "response from host backend".to_string(),
                )),
                Ok(FixtureStreamChoice::FinalResponse(response)),
            ]
        };
        let stream = futures::stream::iter(choices);
        Ok(FixtureStreamResponse::stream(Box::pin(stream)))
    }
}

#[derive(Clone, Default)]
struct PerRequestRetryModel {
    requests: Arc<AtomicUsize>,
}

fixture_model_backend!(PerRequestRetryModel);
#[fixture_backend]
impl FixtureBackend for PerRequestRetryModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        unreachable!("chat uses the streaming model path")
    }

    async fn stream(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let request_number = self.requests.fetch_add(1, Ordering::SeqCst);
        if matches!(request_number, 0 | 2) {
            return Err(ModelError::Provider(format!(
                "synthetic failure for request {request_number}"
            )));
        }

        let response = FixtureResponse::without_usage(serde_json::json!({"host": true}));
        let choices = if request_number == 1 {
            vec![
                Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                    id: "provider-retry-call".to_string(),
                    internal_call_id: "runtime-retry-call".to_string(),
                    call_id: None,
                    name: "host_echo".to_string(),
                    arguments: serde_json::json!({"value": "retry"}),
                    signature: None,
                    additional_params: None,
                })),
                Ok(FixtureStreamChoice::FinalResponse(response)),
            ]
        } else {
            vec![
                Ok(FixtureStreamChoice::Message(
                    "completed after per-request retries".to_string(),
                )),
                Ok(FixtureStreamChoice::FinalResponse(response)),
            ]
        };
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

#[derive(Clone, Default)]
struct ContextRecoveryModel {
    stream_requests: Arc<AtomicUsize>,
    compaction_requests: Arc<AtomicUsize>,
    fail_first: bool,
    large_first_usage: bool,
    first_usage: Option<(u64, u64)>,
    reject_first_summary: bool,
}

fixture_model_backend!(ContextRecoveryModel);
#[fixture_backend]
impl FixtureBackend for ContextRecoveryModel {
    async fn completion(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        assert_eq!(model, "host-flash");
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "submit");
        let attempt = self.compaction_requests.fetch_add(1, Ordering::SeqCst);
        let summary = if self.reject_first_summary && attempt == 0 {
            "oversized summary ".repeat(20_000)
        } else {
            "## Current progress\n- Recover the request.\n\n## Key decisions\n- Compact once.\n\n## Constraints and user preferences\n- Preserve the prompt.\n\n## Next steps\n- Finish.".to_string()
        };
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::ToolCall(ToolCall::from_wire(
                "context-recovery-summary".to_string(),
                ToolFunction::new(
                    rig::message::ToolName::new("submit").unwrap(),
                    serde_json::json!({
                        "summary": summary
                    }),
                ),
            ))),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: FixtureResponse::without_usage(serde_json::json!({"host": true})),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        assert!(request.tools.iter().all(|tool| tool.name != "submit"));
        let request_number = self.stream_requests.fetch_add(1, Ordering::SeqCst);
        if self.fail_first && request_number == 0 {
            return Err(ModelError::Provider(
                "Context size has been exceeded.".to_string(),
            ));
        }
        let mut usage = openagent_runtime::model::ModelUsage::new();
        if self.large_first_usage && request_number == 0 {
            usage.input_tokens = Some(120_000);
            usage.output_tokens = Some(100);
            usage.total_tokens = Some(120_100);
        }
        if request_number == 0 {
            assert_eq!(
                self.compaction_requests.load(Ordering::SeqCst),
                0,
                "a user submission must reach the provider before automatic compaction"
            );
            if let Some((input, output)) = self.first_usage {
                usage.input_tokens = Some(input);
                usage.output_tokens = Some(output);
                usage.total_tokens = Some(input + output);
            }
        }
        let response = FixtureResponse::new(serde_json::json!({"host": true}), usage);
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(vec![
                Ok(FixtureStreamChoice::Message(
                    "completed after context recovery".to_string(),
                )),
                Ok(FixtureStreamChoice::FinalResponse(response)),
            ]),
        )))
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
        openai_api_mode: openagent_runtime::config::OpenAiApiMode::default(),
        enabled: true,
        models: vec!["host-model".to_string()],
        model_context_compaction_thresholds: Default::default(),
        model_context_windows: Default::default(),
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
    config.flash_agents.suggestions.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;
    config
}

fn built_in_provider_config(base_url: String) -> Config {
    let mut config = embedded_config();
    config.providers = vec![ProviderConfig {
        id: "built-in-provider".to_string(),
        name: "Built-in provider".to_string(),
        provider: "openai".to_string(),
        api_key: "test-key".to_string(),
        base_url,
        openai_api_mode: openagent_runtime::config::OpenAiApiMode::default(),
        enabled: true,
        models: vec!["test-model".to_string()],
        model_context_compaction_thresholds: Default::default(),
        model_context_windows: Default::default(),
        model_reasoning_efforts: Default::default(),
        model_reasoning_effort_enabled: Default::default(),
        model_vision_enabled: Default::default(),
    }];
    let binding = DefaultModelBinding {
        provider_id: "built-in-provider".to_string(),
        model: "test-model".to_string(),
    };
    config.defaults.chat_model = binding.clone();
    config.defaults.flash_model = binding;
    config.model_retry.retry_count = 0;
    config.model_retry.chat_queue.clear();
    config.memory_retrieval_enabled = true;
    config
}

#[test]
fn built_in_provider_dispatch_fits_the_default_worker_stack() {
    std::thread::Builder::new()
        .name("runtime-stack-regression".to_string())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let tokio = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Tokio runtime");
            tokio.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("mock provider listener");
                let provider_address = listener.local_addr().expect("mock provider address");
                let provider = tokio::spawn(async move {
                    axum::serve(
                        listener,
                        axum::Router::new().fallback(|| async {
                            (
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                r#"{"error":"synthetic provider failure"}"#,
                            )
                        }),
                    )
                    .await
                });
                let primary_tools = RuntimeToolRegistry::new().run();
                let recall_tools = RuntimeToolRegistry::new().run();
                let runtime = OpenAgentRuntime::builder(built_in_provider_config(format!(
                    "http://{provider_address}/v1"
                )))
                .tool_servers(primary_tools, recall_tools)
                .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
                .build()
                .expect("runtime")
                .runtime;

                let _ = runtime
                    .facade()
                    .submit_agent_input(AgentInputRequest {
                        conv_id: "built-in-stack-regression".to_string(),
                        text: "hello".to_string(),
                        parent_checkpoint_id: None,
                        branch_id: None,
                        attachments: Vec::new(),
                        contexts: Vec::new(),
                        model_binding: None,
                        user_message_id: None,
                        assistant_message_id: None,
                    })
                    .await;
                provider.abort();
            });
        })
        .expect("worker thread")
        .join()
        .expect("provider dispatch overflowed its worker stack");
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
            contexts: Vec::new(),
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
    let call_index = observed_events
        .iter()
        .position(|(name, _)| name == "chat-tool-call")
        .expect("tool call must reach live subscribers before completion");
    let result_index = observed_events
        .iter()
        .position(|(name, _)| name == "chat-tool-result")
        .expect("tool result must reach live subscribers before completion");
    assert!(call_index < result_index);
    let call = &observed_events[call_index].1;
    assert_eq!(call["name"], "host_echo");
    assert_eq!(call["tool_use_id"], "provider-call-1");
    assert_eq!(
        call["tool_use_id"],
        observed_events[result_index].1["tool_use_id"]
    );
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
    let traces = ConversationMemory::try_new(storage_root.path().to_path_buf())
        .expect("isolated trace store")
        .get_conversation_task_traces("embedded-backend".into(), 200)
        .await
        .expect("isolated task traces");
    assert!(traces.iter().any(|trace| {
        trace.conv_id.as_deref() == Some("embedded-backend")
            && trace.task_kind == "chat_request"
            && trace.status == "completed"
    }));
}

#[tokio::test]
async fn retry_budget_resets_for_each_provider_request() {
    let backend = PerRequestRetryModel::default();
    let requests = backend.requests.clone();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let primary_tools = RuntimeToolRegistry::new()
        .tool(HostEchoTool {
            calls: tool_calls.clone(),
        })
        .run();
    let storage_root = tempfile::tempdir().expect("storage root");
    let mut config = embedded_config();
    config.model_retry.retry_count = 1;
    config.model_retry.retry_delay_ms = 0;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(primary_tools, RuntimeToolRegistry::new().run())
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime")
        .runtime;
    let mut events = runtime.subscribe();
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "per-request-retry".to_string(),
            title: "Per-request retry".to_string(),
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
            conv_id: "per-request-retry".to_string(),
            text: "use the tool and finish".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: Some("retry-user-message".to_string()),
            assistant_message_id: Some("retry-assistant-message".to_string()),
        })
        .await
        .expect("model turn");

    assert_eq!(outcome, SubmissionOutcome::RunCompleted);
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);

    let mut retry_attempts = Vec::new();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("runtime event timeout")
            .expect("runtime event");
        if event.name == "chat-retry" {
            retry_attempts.push(event.payload["attempt"].as_u64());
        }
        if event.name == "chat-done" {
            break;
        }
    }
    assert_eq!(retry_attempts, vec![Some(2), Some(2)]);
}

#[tokio::test]
async fn cancellation_during_retry_delay_preserves_the_failed_attempt() {
    let backend = PerRequestRetryModel::default();
    let storage_root = tempfile::tempdir().expect("storage root");
    let mut config = embedded_config();
    config.model_retry.retry_count = 1;
    config.model_retry.retry_delay_ms = 60_000;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime")
        .runtime;
    let facade = runtime.facade();
    let mut events = runtime.subscribe();
    facade
        .create_conversation(CreateConversationRequest {
            id: "cancel-retry-delay".to_string(),
            title: "Cancel retry delay".to_string(),
            workspace: std::env::current_dir()
                .expect("cwd")
                .to_string_lossy()
                .into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .expect("conversation");

    let run = tokio::spawn({
        let facade = runtime.facade();
        async move {
            facade
                .submit_agent_input(AgentInputRequest {
                    conv_id: "cancel-retry-delay".to_string(),
                    text: "retry this request".to_string(),
                    parent_checkpoint_id: None,
                    branch_id: None,
                    attachments: Vec::new(),
                    contexts: Vec::new(),
                    model_binding: None,
                    user_message_id: Some("cancel-retry-user".to_string()),
                    assistant_message_id: Some("cancel-retry-assistant".to_string()),
                })
                .await
        }
    });
    // Prompt preparation can include a bounded three-second terminal probe.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("runtime event");
            if event.name == "chat-retry" {
                break;
            }
        }
    })
    .await
    .expect("retry start timeout");
    facade
        .cancel_conversation("cancel-retry-delay".to_string())
        .await
        .expect("cancel request");
    tokio::time::timeout(std::time::Duration::from_secs(1), run)
        .await
        .expect("cancelled retry timeout")
        .expect("cancelled retry join")
        .expect("cancelled retry result");
    let terminal_event = loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("cancelled terminal event timeout")
            .expect("cancelled terminal event");
        if event.name == "chat-cancelled" {
            break event;
        }
    };
    assert_eq!(
        terminal_event.payload["asst_msg_id"],
        "cancel-retry-assistant"
    );
    assert_eq!(terminal_event.payload["turn_id"], "cancel-retry-assistant");

    let checkpoints = facade
        .renderable_checkpoints("cancel-retry-delay".to_string())
        .await
        .expect("cancelled retry checkpoints");
    let checkpoint = checkpoints.last().expect("terminal checkpoint");
    assert_eq!(checkpoint.data.phase, Some(CheckpointPhase::FinalCancelled));
    let retry_items = checkpoint
        .data
        .messages
        .iter()
        .filter_map(|message| message.items.as_deref())
        .map(|items| serde_json::from_str::<serde_json::Value>(items).expect("retry items"))
        .collect::<Vec<_>>();
    assert_eq!(retry_items.len(), 1);
    assert_eq!(retry_items[0][0]["type"], "retry");
    assert_eq!(retry_items[0][0]["attempt"], 1);
    assert_eq!(retry_items[0][0]["maxAttempts"], 2);
    assert_eq!(retry_items[0][0]["model"], "host-model");
    assert!(retry_items[0][0]["error"]
        .as_str()
        .is_some_and(|error| error.contains("synthetic failure for request 0")));
    assert_eq!(
        checkpoint_agent_messages(&checkpoint.data.messages).len(),
        1,
        "retry and cancellation notices must remain UI-only"
    );
}

#[tokio::test]
async fn context_limit_failure_compacts_and_replays_without_delayed_retry() {
    let backend = ContextRecoveryModel {
        fail_first: true,
        ..Default::default()
    };
    let stream_requests = backend.stream_requests.clone();
    let compaction_requests = backend.compaction_requests.clone();
    let storage_root = tempfile::tempdir().expect("storage root");
    let mut config = embedded_config();
    config.context_compaction_enabled = true;
    config.providers[0].models.push("host-flash".to_string());
    config.defaults.flash_model.model = "host-flash".to_string();
    config.context_compaction_threshold = 100_000;
    config.model_retry.retry_count = 0;
    config.model_retry.retry_delay_ms = 60_000;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime")
        .runtime;
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "context-limit-recovery".to_string(),
            title: "Context limit recovery".to_string(),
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
            conv_id: "context-limit-recovery".to_string(),
            text: "finish after compacting".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: Some("context-user-message".to_string()),
            assistant_message_id: Some("context-assistant-message".to_string()),
        })
        .await
        .expect("model turn");

    assert_eq!(outcome, SubmissionOutcome::RunCompleted);
    assert_eq!(stream_requests.load(Ordering::SeqCst), 2);
    assert_eq!(compaction_requests.load(Ordering::SeqCst), 1);

    let conversation = facade
        .renderable_checkpoints("context-limit-recovery".to_string())
        .await
        .expect("checkpoints");
    assert!(conversation.iter().any(|checkpoint| {
        checkpoint.data.messages.iter().any(|message| {
            message
                .tags
                .contains(&openagent_runtime::checkpoint::AgentMessageTag::ContextCompaction)
        })
    }));
}

#[tokio::test]
async fn provider_usage_triggers_flash_compaction_and_retries_oversized_summary() {
    let backend = ContextRecoveryModel {
        large_first_usage: true,
        reject_first_summary: true,
        ..Default::default()
    };
    let streams = backend.stream_requests.clone();
    let summaries = backend.compaction_requests.clone();
    let storage = tempfile::tempdir().unwrap();
    let mut config = embedded_config();
    config.context_compaction_enabled = true;
    config.context_compaction_threshold = 100_000;
    config.providers[0].models.push("host-flash".into());
    config.defaults.flash_model.model = "host-flash".into();
    config.model_retry.retry_count = 1;
    config.model_retry.retry_delay_ms = 0;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(std::env::current_dir().unwrap().to_string_lossy())
        .sqlite_store(storage.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "usage-compaction".into(),
            title: "Usage compaction".into(),
            workspace: std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    let mut parent_checkpoint_id = None;
    for text in [
        "seed a short conversation",
        "continue the short conversation",
    ] {
        assert_eq!(
            facade
                .submit_agent_input(AgentInputRequest {
                    conv_id: "usage-compaction".into(),
                    text: text.into(),
                    parent_checkpoint_id: parent_checkpoint_id.clone(),
                    branch_id: None,
                    attachments: vec![],
                    contexts: vec![],
                    model_binding: None,
                    user_message_id: None,
                    assistant_message_id: None,
                })
                .await
                .unwrap(),
            SubmissionOutcome::RunCompleted
        );
        if text.starts_with("seed") {
            assert_eq!(
                streams.load(Ordering::SeqCst),
                1,
                "final compaction must not generate another Chat reply"
            );
            assert_eq!(
                summaries.load(Ordering::SeqCst),
                2,
                "compact immediately after the completed provider response"
            );
            let memory = runtime
                .state()
                .conversation_memory
                .lock()
                .await
                .clone()
                .unwrap();
            let traces = memory
                .get_conversation_task_traces("usage-compaction".into(), 200)
                .await
                .unwrap();
            let usage = traces
                .iter()
                .find(|trace| trace.task_kind == "chat_request")
                .unwrap()
                .usage
                .unwrap();
            assert_eq!(usage.context_tokens, Some(120_000));
            assert!(
                usage.context_calibration.is_some(),
                "a successful provider request must persist calibration"
            );
        }
        parent_checkpoint_id = facade
            .renderable_checkpoints("usage-compaction".into())
            .await
            .unwrap()
            .last()
            .map(|checkpoint| checkpoint.meta.checkpoint_id.clone());
    }
    assert_eq!(streams.load(Ordering::SeqCst), 2);
    assert_eq!(
        summaries.load(Ordering::SeqCst),
        2,
        "measured usage must trigger Flash, and an oversized output must retry before persistence"
    );
    let checkpoints = facade
        .renderable_checkpoints("usage-compaction".into())
        .await
        .unwrap();
    assert!(checkpoints
        .iter()
        .any(
            |checkpoint| checkpoint.data.messages.iter().any(|message| message
                .tags
                .contains(&openagent_runtime::checkpoint::AgentMessageTag::ContextCompaction))
        ));
    let durable = serde_json::to_string(&checkpoints).unwrap();
    assert!(!durable.contains("oversized summary"));
    assert!(durable.contains("seed a short conversation"));
    println!(
        "Compaction checkpoint fixture: {}",
        storage.keep().display()
    );
}

#[derive(Clone, Default)]
struct BatchApprovalModel {
    stream_requests: Arc<AtomicUsize>,
    approval_requests: Arc<AtomicUsize>,
}

fixture_model_backend!(BatchApprovalModel);
#[fixture_backend]
impl FixtureBackend for BatchApprovalModel {
    async fn completion(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "submit");
        self.approval_requests.fetch_add(1, Ordering::SeqCst);
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::ToolCall(ToolCall::from_wire(
                "batch-approval-response".to_string(),
                ToolFunction::new(
                    rig::message::ToolName::new("submit").unwrap(),
                    serde_json::json!({
                        "decisions": [
                            {"tool_call_id": "provider-call-1", "decision": "allow", "reason": "routine host operation"},
                            {"tool_call_id": "provider-call-2", "decision": "allow", "reason": "routine host operation"},
                            {"tool_call_id": "provider-call-3", "decision": "allow", "reason": "routine host operation"}
                        ]
                    }),
                ),
            ))),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: FixtureResponse::without_usage(serde_json::json!({"host": true})),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let request_number = self.stream_requests.fetch_add(1, Ordering::SeqCst);
        let response = FixtureResponse::without_usage(serde_json::json!({"host": true}));
        let choices = if request_number == 0 {
            let mut choices = (1..=3)
                .map(|index| {
                    Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                        id: format!("provider-call-{index}"),
                        internal_call_id: format!("runtime-call-{index}"),
                        call_id: None,
                        name: "host_echo".to_string(),
                        arguments: serde_json::json!({"value": format!("value-{index}")}),
                        signature: None,
                        additional_params: None,
                    }))
                })
                .collect::<Vec<_>>();
            choices.push(Ok(FixtureStreamChoice::FinalResponse(response)));
            choices
        } else {
            vec![
                Ok(FixtureStreamChoice::Message("batch completed".to_string())),
                Ok(FixtureStreamChoice::FinalResponse(response)),
            ]
        };
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

#[tokio::test]
async fn automatic_approval_classifies_one_model_turn_in_one_batch() {
    let backend = BatchApprovalModel::default();
    let approval_requests = backend.approval_requests.clone();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let primary_tools = RuntimeToolRegistry::new()
        .tool(HostEchoTool {
            calls: tool_calls.clone(),
        })
        .run();
    let storage_root = tempfile::tempdir().expect("storage root");
    let mut config = embedded_config();
    config.approval_mode = ApprovalMode::Auto;
    config.flash_agents.tool_approval.enabled = true;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(primary_tools, RuntimeToolRegistry::new().run())
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime")
        .runtime;
    let mut events = runtime.subscribe();
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "batch-auto-approval".to_string(),
            title: "Batch auto approval".to_string(),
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
            conv_id: "batch-auto-approval".to_string(),
            text: "echo three values".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: Some("batch-user".to_string()),
            assistant_message_id: Some("batch-assistant".to_string()),
        })
        .await
        .expect("automatic approval turn");

    assert_eq!(outcome, SubmissionOutcome::RunCompleted);
    assert_eq!(approval_requests.load(Ordering::SeqCst), 1);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 3);

    let mut saw_done = false;
    while let Ok(Ok(event)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), events.recv()).await
    {
        assert_ne!(event.name, "chat-user-input-request");
        if event.name == "chat-done" {
            saw_done = true;
            break;
        }
    }
    assert!(saw_done);
}

struct RegistryEchoTool {
    echo: HostEchoTool,
    registry: Arc<tokio::sync::Mutex<Vec<openagent_runtime::mcp::McpConnectionHandle>>>,
}

impl RuntimeTool for RegistryEchoTool {
    const NAME: &'static str = HostEchoTool::NAME;
    type Args = HostEchoArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        self.echo.description()
    }

    fn parameters(&self) -> serde_json::Value {
        self.echo.parameters()
    }

    async fn call(
        &self,
        context: &mut RuntimeToolContext,
        args: HostEchoArgs,
    ) -> Result<String, Infallible> {
        let _registry =
            tokio::time::timeout(std::time::Duration::from_secs(3), self.registry.lock())
                .await
                .expect("approved tool callbacks must not deadlock the MCP registry");
        self.echo.call(context, args).await
    }
}

async fn run_manual_approval(
    approved: bool,
    reenter_registry: bool,
) -> (usize, Vec<CheckpointPhase>) {
    let backend = HostModel::default();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let primary_tools = RuntimeToolRegistry::new()
        .tool(HostEchoTool {
            calls: tool_calls.clone(),
        })
        .run();
    let storage_root = tempfile::tempdir().expect("storage root");
    let mut config = embedded_config();
    config.approval_mode = ApprovalMode::Manual;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(primary_tools, RuntimeToolRegistry::new().run())
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime")
        .runtime;
    if reenter_registry {
        *runtime.state().tool_server.lock().await = RuntimeToolRegistry::new()
            .tool(RegistryEchoTool {
                echo: HostEchoTool {
                    calls: tool_calls.clone(),
                },
                registry: runtime.state().mcp_join_handles.clone(),
            })
            .run();
    }
    let mut events = runtime.subscribe();
    let facade = runtime.facade();
    let conv_id = format!("manual-approval-{approved}");
    facade
        .create_conversation(CreateConversationRequest {
            id: conv_id.clone(),
            title: "Manual approval".to_string(),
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
            conv_id: conv_id.clone(),
            text: "echo hello".to_string(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: Some("approval-user".to_string()),
            assistant_message_id: Some("approval-assistant".to_string()),
        })
        .await
        .expect("initial approval turn");
    assert_eq!(outcome, SubmissionOutcome::RunCompleted);

    let interrupt_id = loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("approval interrupt timeout")
            .expect("approval runtime event");
        if event.name == "chat-interrupted" {
            break event
                .payload
                .get("request_id")
                .and_then(|value| value.as_str())
                .expect("interrupt request id")
                .to_string();
        }
    };
    facade
        .resume_interrupt(ResumeInterruptRequest {
            conv_id: conv_id.clone(),
            interrupt_id,
            response: serde_json::json!({"values": {"approved": approved}}).to_string(),
            branch_id: None,
            assistant_message_id: "approval-resumed-assistant".to_string(),
            model_binding: None,
        })
        .await
        .expect("approval resume");

    let checkpoints = facade
        .renderable_checkpoints(conv_id)
        .await
        .expect("approval checkpoints");
    let phases = checkpoints
        .iter()
        .filter_map(|checkpoint| checkpoint.data.phase.clone())
        .collect();
    (tool_calls.load(Ordering::SeqCst), phases)
}

#[tokio::test]
async fn manual_approval_allow_executes_the_tool_once() {
    let (tool_calls, phases) = run_manual_approval(true, false).await;
    assert_eq!(tool_calls, 1);
    assert!(phases.contains(&CheckpointPhase::FinalCompleted));
}

#[tokio::test]
async fn manual_approval_deny_never_executes_the_tool() {
    let (tool_calls, phases) = run_manual_approval(false, false).await;
    assert_eq!(tool_calls, 0);
    assert!(phases.contains(&CheckpointPhase::FinalCompleted));
}

#[tokio::test]
async fn manual_approval_tool_can_reenter_the_connection_registry() {
    let (tool_calls, phases) = run_manual_approval(true, true).await;
    assert_eq!(tool_calls, 1);
    assert!(phases.contains(&CheckpointPhase::FinalCompleted));
}

#[derive(Clone, Default)]
struct ApprovalContinuationModel {
    requests: Arc<AtomicUsize>,
    continuation_started: Arc<Notify>,
    release_continuation: Option<Arc<Notify>>,
}

fixture_model_backend!(ApprovalContinuationModel);
#[fixture_backend]
impl FixtureBackend for ApprovalContinuationModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        unreachable!("approval continuation uses streaming")
    }

    async fn stream(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let request_number = self.requests.fetch_add(1, Ordering::SeqCst);
        if request_number == 1 {
            self.continuation_started.notify_one();
            if let Some(release) = &self.release_continuation {
                release.notified().await;
            }
        }
        let choice = if request_number < 2 {
            FixtureStreamChoice::ToolCall(FixtureToolCall::new(
                format!("approval-call-{request_number}"),
                "host_echo".to_string(),
                serde_json::json!({"value": format!("round-{request_number}")}),
            ))
        } else {
            FixtureStreamChoice::Message("approval continuation completed".to_string())
        };
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(vec![
                Ok(choice),
                Ok(FixtureStreamChoice::FinalResponse(
                    FixtureResponse::without_usage(serde_json::json!({"host": true})),
                )),
            ]),
        )))
    }
}

async fn run_approval_continuation(approved: bool, probe_other_conversation: bool) {
    let backend = ApprovalContinuationModel {
        release_continuation: probe_other_conversation.then(|| Arc::new(Notify::new())),
        ..Default::default()
    };
    let started = backend.continuation_started.clone();
    let release = backend.release_continuation.clone();
    let requests = backend.requests.clone();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let storage = tempfile::tempdir().expect("approval storage");
    let workspace = tempfile::tempdir().expect("approval workspace");
    let mut config = embedded_config();
    config.approval_mode = ApprovalMode::Manual;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new()
                .tool(HostEchoTool {
                    calls: tool_calls.clone(),
                })
                .run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(workspace.path().to_string_lossy())
        .sqlite_store(storage.path())
        .expect("approval SQLite store")
        .build()
        .expect("approval runtime")
        .runtime;
    let facade = runtime.facade();
    for id in ["approval-continuation", "other-conversation"] {
        facade
            .create_conversation(CreateConversationRequest {
                id: id.to_string(),
                title: id.to_string(),
                workspace: workspace.path().to_string_lossy().into_owned(),
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .expect("conversation");
    }
    let input = |conv_id: &str| AgentInputRequest {
        conv_id: conv_id.to_string(),
        text: "continue the approval workflow".to_string(),
        parent_checkpoint_id: None,
        branch_id: None,
        attachments: Vec::new(),
        contexts: Vec::new(),
        model_binding: None,
        user_message_id: None,
        assistant_message_id: None,
    };
    let submission = facade.submit_agent_input(input("approval-continuation"));
    assert!(
        std::mem::size_of_val(&submission) <= 1024,
        "public execution futures must stay small on a default worker stack"
    );
    submission.await.expect("initial approval turn");
    let resume = |call_number: usize, approved: bool| ResumeInterruptRequest {
        conv_id: "approval-continuation".to_string(),
        interrupt_id: format!("approval-call-{call_number}"),
        response: serde_json::json!({"values": {"approved": approved}}).to_string(),
        branch_id: None,
        assistant_message_id: format!("approval-resume-{call_number}"),
        model_binding: None,
    };
    let first_resume = tokio::spawn({
        let facade = runtime.facade();
        let request = resume(0, approved);
        async move {
            let continuation = facade.resume_interrupt(request);
            assert!(
                std::mem::size_of_val(&continuation) <= 1024,
                "approval futures must stay small on a default worker stack"
            );
            continuation.await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
        .await
        .expect("approval continuation started");
    if let Some(release) = release {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            facade.submit_agent_input(input("other-conversation")),
        )
        .await
        .expect("another conversation must run while approval continuation waits")
        .expect("other conversation turn");
        release.notify_one();
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), first_resume)
        .await
        .expect("a tool emitted after approval must not deadlock")
        .expect("approval continuation join")
        .expect("first approval resume");
    let interrupted = facade
        .renderable_checkpoints("approval-continuation".to_string())
        .await
        .expect("continued approval checkpoints");
    assert_eq!(
        interrupted
            .last()
            .and_then(|checkpoint| checkpoint.data.phase.clone()),
        Some(CheckpointPhase::Interrupted)
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        facade.resume_interrupt(resume(1, true)),
    )
    .await
    .expect("second approval must complete")
    .expect("second approval resume");
    assert_eq!(tool_calls.load(Ordering::SeqCst), usize::from(approved) + 1);
    let completed = facade
        .renderable_checkpoints("approval-continuation".to_string())
        .await
        .expect("completed approval checkpoints");
    assert_eq!(
        completed
            .last()
            .and_then(|checkpoint| checkpoint.data.phase.clone()),
        Some(CheckpointPhase::FinalCompleted)
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        facade.submit_agent_input(input("approval-continuation")),
    )
    .await
    .expect("follow-up turn must acquire the released run guard")
    .expect("follow-up turn");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        if probe_other_conversation { 5 } else { 4 }
    );
}

#[tokio::test]
async fn manual_approval_resume_can_request_another_tool_and_finish() {
    run_approval_continuation(true, false).await;
}

#[tokio::test]
async fn manual_approval_deny_resume_does_not_block_other_conversations() {
    run_approval_continuation(false, true).await;
}

#[derive(Clone)]
struct PendingModel {
    streaming: Arc<Notify>,
}

fixture_model_backend!(PendingModel);
#[fixture_backend]
impl FixtureBackend for PendingModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        unreachable!("cancellation test uses streaming")
    }

    async fn stream(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        self.streaming.notify_one();
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::pending(),
        )))
    }
}

#[tokio::test]
async fn cancellation_interrupts_an_active_model_stream() {
    let streaming = Arc::new(Notify::new());
    let storage_root = tempfile::tempdir().expect("storage root");
    let runtime = OpenAgentRuntime::builder(embedded_config())
        .model_backend(
            "host-provider",
            PendingModel {
                streaming: streaming.clone(),
            },
        )
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(std::env::current_dir().expect("cwd").to_string_lossy())
        .sqlite_store(storage_root.path())
        .expect("SQLite store")
        .build()
        .expect("runtime")
        .runtime;
    let facade = runtime.facade();
    facade
        .create_conversation(CreateConversationRequest {
            id: "cancellation".to_string(),
            title: "Cancellation".to_string(),
            workspace: std::env::current_dir()
                .expect("cwd")
                .to_string_lossy()
                .into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .expect("conversation");
    let run = tokio::spawn({
        let facade = runtime.facade();
        async move {
            facade
                .submit_agent_input(AgentInputRequest {
                    conv_id: "cancellation".to_string(),
                    text: "keep streaming".to_string(),
                    parent_checkpoint_id: None,
                    branch_id: None,
                    attachments: Vec::new(),
                    contexts: Vec::new(),
                    model_binding: None,
                    user_message_id: None,
                    assistant_message_id: None,
                })
                .await
        }
    });
    // Budget prompt preparation separately from the one-second cancellation deadline.
    tokio::time::timeout(std::time::Duration::from_secs(5), streaming.notified())
        .await
        .expect("model stream start");
    facade
        .cancel_conversation("cancellation".to_string())
        .await
        .expect("cancel request");
    tokio::time::timeout(std::time::Duration::from_secs(1), run)
        .await
        .expect("cancelled run timeout")
        .expect("cancelled run join")
        .expect("cancelled run result");
    let checkpoints = facade
        .renderable_checkpoints("cancellation".to_string())
        .await
        .expect("cancel checkpoints");
    assert_eq!(
        checkpoints
            .last()
            .and_then(|checkpoint| checkpoint.data.phase.clone()),
        Some(CheckpointPhase::FinalCancelled)
    );
}
