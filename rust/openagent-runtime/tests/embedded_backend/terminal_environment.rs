use super::*;

#[derive(Clone)]
struct TerminalEnvironmentModel {
    requests: Arc<AtomicUsize>,
    approved: bool,
}

fixture_model_backend!(TerminalEnvironmentModel);
#[fixture_backend]
impl FixtureBackend for TerminalEnvironmentModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        unreachable!("terminal fixture streams")
    }

    async fn stream(
        &self,
        _model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let round = self.requests.fetch_add(1, Ordering::SeqCst);
        let choice = if round == 0 {
            let command = if cfg!(windows) {
                "Set-Content -LiteralPath approval-ran.txt -Value ready; [Console]::Out.Write($env:OPENAGENT_TERMINAL_FLOW_FIXTURE)"
            } else {
                "printf ready > approval-ran.txt; printf '%s' \"$OPENAGENT_TERMINAL_FLOW_FIXTURE\""
            };
            FixtureStreamChoice::ToolCall(FixtureToolCall::new(
                "terminal-environment-call".into(),
                "exec_command".into(),
                serde_json::json!({
                    "cmd": command,
                    "login": false,
                    "refresh_environment": true,
                    "env": {"OPENAGENT_TERMINAL_FLOW_FIXTURE": "terminal-flow-value"}
                }),
            ))
        } else {
            let history = serde_json::to_string(&request.chat_history).unwrap();
            assert!(
                history.contains(if self.approved {
                    "terminal-flow-value"
                } else {
                    "denied"
                }),
                "terminal result must reach the continuation"
            );
            FixtureStreamChoice::Message("terminal environment verified".into())
        };
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter([
                Ok(choice),
                Ok(FixtureStreamChoice::FinalResponse(
                    FixtureResponse::without_usage(serde_json::json!({"fixture": true})),
                )),
            ]),
        )))
    }
}

#[tokio::test]
async fn terminal_environment_options_survive_approval_and_persist_linked_results() {
    for approved in [true, false] {
        let storage = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = embedded_config();
        config.approval_mode = ApprovalMode::Manual;
        let requests = Arc::new(AtomicUsize::new(0));
        let runtime = OpenAgentRuntime::builder(config)
            .model_backend(
                "host-provider",
                TerminalEnvironmentModel {
                    requests: requests.clone(),
                    approved,
                },
            )
            .workspace(workspace.path().to_string_lossy())
            .sqlite_store(storage.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        let facade = runtime.facade();
        let conv_id = "terminal-environment-approval";
        facade
            .create_conversation(CreateConversationRequest {
                id: conv_id.into(),
                title: "Terminal environment fixture".into(),
                workspace: workspace.path().to_string_lossy().into_owned(),
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .unwrap();
        facade
            .submit_agent_input(AgentInputRequest {
                conv_id: conv_id.into(),
                text: "Run the isolated terminal fixture".into(),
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
        let pending = facade.renderable_checkpoints(conv_id.into()).await.unwrap();
        assert_eq!(
            pending.last().unwrap().data.phase,
            Some(CheckpointPhase::Interrupted)
        );
        assert!(!workspace.path().join("approval-ran.txt").exists());
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            facade.resume_interrupt(ResumeInterruptRequest {
                conv_id: conv_id.into(),
                interrupt_id: "terminal-environment-call".into(),
                response: serde_json::json!({"values": {"approved": approved}}).to_string(),
                branch_id: None,
                assistant_message_id: "terminal-environment-resume".into(),
                model_binding: None,
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let checkpoints = facade.renderable_checkpoints(conv_id.into()).await.unwrap();
        let terminal = checkpoints.last().unwrap();
        assert_eq!(terminal.data.phase, Some(CheckpointPhase::FinalCompleted));
        let payload = serde_json::to_string(&terminal.data).unwrap();
        assert!(payload.contains("terminal-environment-call"));
        assert!(payload.contains("\"login\":false"));
        assert!(payload.contains("\"refresh_environment\":true"));
        assert_eq!(workspace.path().join("approval-ran.txt").exists(), approved);
        assert!(runtime
            .state()
            .terminal_approval_grants
            .lock()
            .await
            .is_empty());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        if approved && std::env::var_os("OPENAGENT_RETAIN_TERMINAL_FIXTURE").is_some() {
            println!("Terminal checkpoint fixture: {}", storage.keep().display());
        }
    }
}
