use super::*;
use crate::checkpoint::{checkpoint_agent_messages, messages_from_checkpoint, CheckpointPhase};
use crate::config::{ApprovalMode, DefaultModelBinding, ProviderConfig};
use crate::model::{
    model_backend, ModelBackend, ModelCompletionResponse, ModelError, ModelRequest, ModelResponse,
    ModelStreamChoice, ModelStreamResponse, ModelToolCall,
};
use crate::{
    AgentInputRequest, CreateConversationRequest, OpenAgentRuntime, ResumeInterruptRequest,
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
struct LoadApprovalModel {
    requests: Arc<AtomicUsize>,
    load_first: bool,
    approve_load: bool,
    load_server: &'static str,
}

#[model_backend]
impl ModelBackend for LoadApprovalModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<ModelCompletionResponse<ModelResponse>, ModelError> {
        unreachable!("approval fixture uses streaming")
    }

    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<ModelStreamResponse<ModelResponse>, ModelError> {
        let round = self.requests.fetch_add(1, Ordering::SeqCst);
        // Exercise the actual Responses conversion, which rejects a missing
        // call_id on either a call or its result. Runtime metadata stays private.
        for message in request.chat_history.iter() {
            let items: Vec<rig::providers::openai::responses_api::InputItem> =
                message.clone().try_into().expect("valid Responses history");
            assert!(!serde_json::to_string(&items)
                .unwrap()
                .contains("\"load_tool\":{"));
        }
        let loaded = request
            .tools
            .iter()
            .any(|tool| tool.name == "deferred_echo");
        assert_eq!(loaded, round > 0 && self.approve_load);
        let call = |id: &str, name: &str, arguments| {
            ModelStreamChoice::ToolCall(ModelToolCall {
                id: format!("item-{id}"),
                internal_call_id: format!("internal-{id}"),
                call_id: Some(format!("call-{id}")),
                name: name.to_string(),
                arguments,
                signature: None,
                additional_params: None,
            })
        };
        let choices = if round == 0 {
            let load = call(
                "load",
                "load_tool",
                serde_json::json!({"server_id":self.load_server}),
            );
            let peer = call("peer", "base_echo", serde_json::json!({}));
            if self.load_first {
                vec![load, peer]
            } else {
                vec![peer, load]
            }
        } else if round == 1 && self.approve_load {
            vec![call("echo", "deferred_echo", serde_json::json!({}))]
        } else {
            vec![ModelStreamChoice::Message("approval load completed".into())]
        };
        Ok(ModelStreamResponse::stream(Box::pin(
            futures::stream::iter(choices.into_iter().map(Ok).chain(std::iter::once(Ok(
                ModelStreamChoice::FinalResponse(ModelResponse::without_usage(serde_json::json!(
                    {}
                ))),
            )))),
        )))
    }
}

async fn approved_load_continuation(load_first: bool, approve_load: bool, missing_server: bool) {
    let expect_mount = approve_load && !missing_server;
    let requests = Arc::new(AtomicUsize::new(0));
    let executions = Arc::new(AtomicUsize::new(0));
    let deferred_executions = executions.clone();
    let source = ToolServer::new()
        .dynamic_tool(DynamicTool::new(
            "deferred_echo",
            "Deferred echo",
            serde_json::json!({"type":"object"}),
            move |_, _| {
                let calls = deferred_executions.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(ToolOutput::text("deferred result"))
                })
            },
        ))
        .run();
    let base = ToolServer::new()
        .dynamic_tool(DynamicTool::new(
            "base_echo",
            "Base echo",
            serde_json::json!({"type":"object"}),
            |_, _| Box::pin(async { Ok(ToolOutput::text("base result")) }),
        ))
        .run();
    let storage = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.providers = vec![ProviderConfig {
        id: "fixture".into(),
        name: "Fixture".into(),
        provider: "host".into(),
        api_key: String::new(),
        base_url: String::new(),
        openai_api_mode: Default::default(),
        enabled: true,
        models: vec!["fixture".into()],
        model_context_compaction_thresholds: Default::default(),
        model_context_windows: Default::default(),
        model_reasoning_efforts: Default::default(),
        model_reasoning_effort_enabled: Default::default(),
        model_vision_enabled: Default::default(),
    }];
    config.defaults.chat_model = DefaultModelBinding {
        provider_id: "fixture".into(),
        model: "fixture".into(),
    };
    config.defaults.flash_model = config.defaults.chat_model.clone();
    config.approval_mode = ApprovalMode::Manual;
    config.context_compaction_enabled = false;
    config.memory_retrieval_enabled = false;
    config.flash_agents.title.enabled = false;
    config.flash_agents.memory.enabled = false;
    config.flash_agents.suggestions.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend(
            "fixture",
            LoadApprovalModel {
                requests: requests.clone(),
                load_first,
                approve_load: expect_mount,
                load_server: if missing_server { "missing" } else { "fixture" },
            },
        )
        .tool_servers(base, ToolServer::new().run())
        .workspace(workspace.path().to_string_lossy())
        .sqlite_store(storage.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    runtime
        .state()
        .mcp_join_handles
        .lock()
        .await
        .push(McpConnectionHandle {
            connection_id: uuid::Uuid::new_v4().to_string(),
            server_id: "fixture".into(),
            plugin_owned: false,
            tool_mode: None,
            tool_source: McpToolSource {
                mount_gate: Default::default(),
                locale_config: None,
                tool_server: source,
                disabled_tools: HashSet::new(),
            },
            ui_tools: Arc::new(Mutex::new(HashMap::new())),
            peer: Arc::new(Mutex::new(None)),
            shutdown_tx: None,
            process_cleanup: StdioCleanup::default(),
            task: tokio::spawn(async {}),
        });
    let facade = runtime.facade();
    let conv_id = "approval-load";
    facade
        .create_conversation(CreateConversationRequest {
            id: conv_id.into(),
            title: "Approval load".into(),
            workspace: workspace.path().to_string_lossy().into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    facade
        .submit_agent_input(AgentInputRequest {
            conv_id: conv_id.into(),
            text: "Load then execute the deferred echo".into(),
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
    let approvals = if load_first {
        ["load", "peer"]
    } else {
        ["peer", "load"]
    };
    for id in approvals.into_iter().chain(expect_mount.then_some("echo")) {
        tokio::time::timeout(
            Duration::from_secs(5),
            facade.resume_interrupt(ResumeInterruptRequest {
                conv_id: conv_id.into(),
                interrupt_id: format!("item-{id}"),
                response: serde_json::json!({"values":{"approved": id != "load" || approve_load}})
                    .to_string(),
                branch_id: None,
                assistant_message_id: format!("resume-{id}"),
                model_binding: None,
            }),
        )
        .await
        .expect("approval continuation must not deadlock")
        .unwrap();
        let checkpoints = facade.renderable_checkpoints(conv_id.into()).await.unwrap();
        let snapshot = &checkpoints.last().unwrap().data;
        let mounts =
            crate::checkpoint::persisted_tool_loads(&checkpoint_agent_messages(&snapshot.messages));
        if id == "load" {
            assert_eq!(mounts.len(), usize::from(expect_mount));
            if expect_mount {
                assert_eq!(mounts[0].server_id, "fixture");
                assert_eq!(mounts[0].tools, ["deferred_echo"]);
            }
        }
        for message in messages_from_checkpoint(&snapshot.messages) {
            let _: Vec<rig::providers::openai::responses_api::InputItem> = message
                .try_into()
                .expect("checkpoint retains Responses call identities");
        }
    }
    let checkpoints = facade.renderable_checkpoints(conv_id.into()).await.unwrap();
    assert_eq!(
        checkpoints.last().unwrap().data.phase,
        Some(CheckpointPhase::FinalCompleted)
    );
    assert_eq!(executions.load(Ordering::SeqCst), usize::from(expect_mount));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        if expect_mount { 3 } else { 2 }
    );
}

#[tokio::test]
async fn approved_load_first_in_batch_survives_both_approval_resumes() {
    approved_load_continuation(true, true, false).await;
}

#[tokio::test]
async fn approved_load_last_in_batch_mounts_before_provider_continuation() {
    approved_load_continuation(false, true, false).await;
}

#[tokio::test]
async fn denied_load_does_not_mount_deferred_tools() {
    approved_load_continuation(true, false, false).await;
}

#[tokio::test]
async fn failed_approved_load_does_not_mount_deferred_tools() {
    approved_load_continuation(true, true, true).await;
}
