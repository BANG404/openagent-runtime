use super::*;
use openagent_runtime::checkpoint::{CheckpointData, CheckpointMessage};
use openagent_runtime::commands::run_background_chat_hook;
use openagent_runtime::tools::{ScheduleChatHookArgs, ScheduleChatHookTool};
use rig::tool::Tool;

#[derive(Clone)]
struct HookManagementModel {
    hook_id: String,
    requests: Arc<AtomicUsize>,
}

fixture_model_backend!(HookManagementModel);
#[fixture_backend]
impl FixtureBackend for HookManagementModel {
    async fn completion(
        &self,
        _model: &str,
        _request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::text("Hook management fixture")),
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
        assert!(request
            .tools
            .iter()
            .any(|tool| tool.name == "manage_chat_hooks"));
        let step = self.requests.fetch_add(1, Ordering::SeqCst);
        if step == 1 {
            let history = serde_json::to_string(&request.chat_history).unwrap();
            assert!(history.contains(&self.hook_id));
            assert!(history.contains("interval_minutes"));
        }
        let mut choices = if step < 2 {
            vec![Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                id: format!("provider-manage-{step}"),
                internal_call_id: format!("manage-{step}"),
                call_id: None,
                name: "manage_chat_hooks".into(),
                arguments: if step == 0 {
                    serde_json::json!({"action": "list"})
                } else {
                    serde_json::json!({"action": "cancel", "id": self.hook_id})
                },
                signature: None,
                additional_params: None,
            }))]
        } else {
            vec![Ok(FixtureStreamChoice::Message(
                "Schedule cancelled".into(),
            ))]
        };
        choices.push(Ok(FixtureStreamChoice::FinalResponse(
            FixtureResponse::without_usage(serde_json::json!({})),
        )));
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

#[tokio::test]
async fn agent_lists_and_cancels_a_recurring_hook_through_the_model_tool_registry() {
    use openagent_runtime::tools::{ManageChatHooksArgs, ManageChatHooksTool};
    // Reminder persistence uses a process-wide application root. Run this single
    // test in a child so parallel tests and installed user state remain untouched.
    if std::env::var_os("OPENAGENT_HOOK_MANAGEMENT_TEST_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "scheduled_hooks::agent_lists_and_cancels_a_recurring_hook_through_the_model_tool_registry", "--nocapture"])
            .env("OPENAGENT_HOME", root.path())
            .env("OPENAGENT_HOOK_MANAGEMENT_TEST_CHILD", "1")
            .status().unwrap();
        assert!(status.success());
        return;
    }
    let storage = tempfile::tempdir().unwrap();
    let hook_id = uuid::Uuid::new_v4().to_string();
    let backend = HookManagementModel {
        hook_id: hook_id.clone(),
        requests: Arc::new(AtomicUsize::new(0)),
    };
    let mut config = embedded_config();
    config.flash_agents.hook.enabled = true;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend.clone())
        .workspace(storage.path().to_string_lossy().as_ref())
        .sqlite_store(storage.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    conversation(
        &runtime,
        "manage-hooks",
        storage.path().to_string_lossy().as_ref(),
    )
    .await;
    let args: ScheduleChatHookArgs = serde_json::from_value(serde_json::json!({
        "message": "Recurring test", "recurrence": "interval_minutes", "interval_minutes": 60,
    }))
    .unwrap();
    // A task-owned sleeping registration has the same durable record as a real reminder,
    // without racing a firing while the Agent manages it.
    let handle = tokio::spawn(std::future::pending::<()>());
    let registration = handle.abort_handle();
    runtime.state().scheduled_chat_hooks.lock().await.insert(
        hook_id.clone(),
        openagent_runtime::state::ScheduledChatHookState {
            record: openagent_runtime::state::ScheduledChatHookRecord {
                id: hook_id.clone(),
                message: args.message.clone(),
                conv_id: None,
                role_id: None,
                schedule: "every 60 minute(s)".into(),
                recurring: true,
                created_at: 1,
                next_run_at: i64::MAX,
                triggered_conversations: Vec::new(),
            },
            args,
            handle,
        },
    );
    openagent_runtime::tools::persist_scheduled_chat_hooks(runtime.state())
        .await
        .unwrap();
    let _flash_guard = runtime.state().memory_lock.write().await;
    runtime
        .facade()
        .submit_agent_input(AgentInputRequest {
            conv_id: "manage-hooks".into(),
            text: "Stop the recurring test".into(),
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
    assert_eq!(backend.requests.load(Ordering::SeqCst), 3);
    assert!(runtime.state().scheduled_chat_hooks.lock().await.is_empty());
    tokio::task::yield_now().await;
    assert!(registration.is_finished());
    let persisted: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(openagent_runtime::config::config_dir().join("scheduled_chat_hooks.json"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!persisted
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["record"]["id"] == hook_id));
    assert_eq!(
        openagent_runtime::tools::restore_scheduled_chat_hooks(runtime.clone())
            .await
            .unwrap(),
        0
    );
    let tool = ManageChatHooksTool {
        runtime_handle: runtime.state().runtime_handle.clone(),
    };
    assert!(tool
        .call(
            &mut rig::tool::ToolContext::new(),
            ManageChatHooksArgs::Cancel { id: hook_id }
        )
        .await
        .unwrap_err()
        .to_string()
        .starts_with("Error: Unknown scheduled chat hook"));
    let pending = runtime.state().pending_flash_agent_run.lock().await;
    assert!(pending
        .as_ref()
        .is_none_or(|request| request.skip_hook_agent));
}

#[test]
fn hook_management_requires_an_exact_id_and_rejects_schedule_fields() {
    use openagent_runtime::tools::ManageChatHooksArgs;
    for value in [
        serde_json::json!({"action": "cancel"}),
        serde_json::json!({"action": "list", "message": "new reminder"}),
        serde_json::json!({"action": "delete", "id": "hook"}),
    ] {
        assert!(serde_json::from_value::<ManageChatHooksArgs>(value).is_err());
    }
}

pub(super) fn fixture() -> (tempfile::TempDir, Arc<OpenAgentRuntime>, TerminalWakeModel) {
    let storage = tempfile::tempdir().unwrap();
    let backend = TerminalWakeModel::default();
    let mut config = embedded_config();
    config.flash_agents.hook.enabled = true;
    let runtime = OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend.clone())
        .workspace(storage.path().to_string_lossy().as_ref())
        .sqlite_store(storage.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    (storage, runtime, backend)
}

pub(super) async fn conversation(runtime: &Arc<OpenAgentRuntime>, id: &str, workspace: &str) {
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: id.into(),
            title: "Scheduled routing fixture".into(),
            workspace: workspace.into(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
}

pub(super) async fn snapshot(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: &str,
    checkpoint_id: &str,
    text: &str,
    phase: CheckpointPhase,
) {
    let message: CheckpointMessage = serde_json::from_value(serde_json::json!({
        "id": format!("message-{checkpoint_id}"), "role": "user", "timestamp": 1,
        "content": [{"type": "text", "text": text}]
    }))
    .unwrap();
    runtime
        .state()
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .unwrap()
        .create_checkpoint(
            conv_id.into(),
            checkpoint_id.into(),
            None,
            "{}".into(),
            &CheckpointData {
                messages: vec![message],
                file_change_ids: Vec::new(),
                phase: Some(phase),
                flow: None,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn scheduled_hooks_reject_missing_and_foreign_targets_before_registration_or_execution() {
    let (storage, runtime, backend) = fixture();
    conversation(&runtime, "foreign", "another-workspace").await;
    let path = storage.path().to_string_lossy().into_owned();
    for target in ["missing", path.as_str(), "foreign"] {
        let tool = ScheduleChatHookTool {
            runtime_handle: runtime.state().runtime_handle.clone(),
        };
        let args: ScheduleChatHookArgs = serde_json::from_value(serde_json::json!({
            "message": "resume", "delay_minutes": 0, "conv_id": target
        }))
        .unwrap();
        assert!(tool
            .call(&mut rig::tool::ToolContext::new(), args)
            .await
            .is_err());
        assert!(run_background_chat_hook(
            runtime.clone(),
            Some(target.into()),
            None,
            "resume".into()
        )
        .await
        .is_err());
        assert!(runtime
            .facade()
            .renderable_checkpoints(target.into())
            .await
            .unwrap()
            .is_empty());
    }
    assert!(backend.requests.lock().await.is_empty());
    assert!(runtime.state().scheduled_chat_hooks.lock().await.is_empty());
}

#[tokio::test]
async fn scheduled_hooks_without_target_create_fresh_conversations_without_flash_recursion() {
    let (_storage, runtime, backend) = fixture();
    // Hold the Flash execution lock so an accidental queued batch is observable.
    let _flash_guard = runtime.state().memory_lock.write().await;
    let first = run_background_chat_hook(runtime.clone(), None, None, "recurring reminder".into())
        .await
        .unwrap();
    let second = run_background_chat_hook(runtime.clone(), None, None, "recurring reminder".into())
        .await
        .unwrap();
    assert_ne!(first.conv_id, second.conv_id);
    assert_eq!(backend.requests.lock().await.len(), 2);
    for id in [first.conv_id, second.conv_id] {
        assert!(runtime
            .facade()
            .conversation(id.clone())
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            runtime
                .facade()
                .renderable_checkpoints(id)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    assert!(runtime
        .state()
        .pending_flash_agent_run
        .lock()
        .await
        .is_none());
    assert!(!runtime.state().is_memory_syncing.load(Ordering::SeqCst));
}

#[tokio::test]
async fn scheduled_hooks_resolve_selected_branch_after_waiting_for_the_run_guard() {
    let (storage, runtime, backend) = fixture();
    let conv_id = "selected";
    conversation(&runtime, conv_id, storage.path().to_string_lossy().as_ref()).await;
    snapshot(
        &runtime,
        conv_id,
        "selected-old",
        "SELECTED_OLD",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    snapshot(
        &runtime,
        conv_id,
        "newer-sibling",
        "UNSELECTED_SIBLING",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    for (branch, head) in [
        ("selected-branch", "selected-old"),
        ("sibling-branch", "newer-sibling"),
    ] {
        runtime
            .facade()
            .create_branch(branch.into(), conv_id.into(), None, None, None)
            .await
            .unwrap();
        runtime
            .facade()
            .set_branch_head(branch.into(), head.into())
            .await
            .unwrap();
    }
    runtime
        .facade()
        .set_active_branch_tip(conv_id.into(), "selected-old".into())
        .await
        .unwrap();
    let guard = runtime
        .state()
        .conversation_run_locks
        .acquire(conv_id)
        .await;
    let wake = run_background_chat_hook(
        runtime.clone(),
        Some(conv_id.into()),
        None,
        "continue".into(),
    );
    tokio::pin!(wake);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut wake)
            .await
            .is_err()
    );
    assert!(backend.requests.lock().await.is_empty());
    snapshot(
        &runtime,
        conv_id,
        "selected-after-wait",
        "SELECTED_AFTER_WAIT",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    runtime
        .facade()
        .set_branch_head("selected-branch".into(), "selected-after-wait".into())
        .await
        .unwrap();
    runtime
        .facade()
        .set_active_branch_tip(conv_id.into(), "selected-after-wait".into())
        .await
        .unwrap();
    snapshot(
        &runtime,
        conv_id,
        "sibling-after-wait",
        "UNSELECTED_AFTER_WAIT",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    runtime
        .facade()
        .set_branch_head("sibling-branch".into(), "sibling-after-wait".into())
        .await
        .unwrap();
    drop(guard);
    wake.await.unwrap();
    let requests = backend.requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("SELECTED_AFTER_WAIT"));
    assert!(!requests[0].contains("SELECTED_OLD"));
    assert!(!requests[0].contains("UNSELECTED_SIBLING"));
    assert!(!requests[0].contains("UNSELECTED_AFTER_WAIT"));
    let tip = runtime
        .facade()
        .active_branch_tip(conv_id.into())
        .await
        .unwrap();
    let branches = runtime.facade().branches(conv_id.into()).await.unwrap();
    assert_eq!(
        branches
            .iter()
            .find(|b| b.id == "selected-branch")
            .unwrap()
            .head_checkpoint_id,
        tip
    );
    assert_eq!(
        branches
            .iter()
            .find(|b| b.id == "sibling-branch")
            .unwrap()
            .head_checkpoint_id
            .as_deref(),
        Some("sibling-after-wait")
    );
}

#[tokio::test]
async fn scheduled_hooks_preserve_unresolved_interrupts_and_branchless_selected_tips() {
    let (storage, runtime, backend) = fixture();
    let conv_id = "branchless";
    conversation(&runtime, conv_id, storage.path().to_string_lossy().as_ref()).await;
    snapshot(
        &runtime,
        conv_id,
        "waiting",
        "approval pending",
        CheckpointPhase::Interrupted,
    )
    .await;
    runtime
        .facade()
        .set_active_branch_tip(conv_id.into(), "waiting".into())
        .await
        .unwrap();
    let error =
        run_background_chat_hook(runtime.clone(), Some(conv_id.into()), None, "resume".into())
            .await
            .err()
            .unwrap();
    assert!(error.contains("interrupted"));
    assert!(backend.requests.lock().await.is_empty());
    assert_eq!(
        runtime
            .facade()
            .active_branch_tip(conv_id.into())
            .await
            .unwrap()
            .as_deref(),
        Some("waiting")
    );
    snapshot(
        &runtime,
        conv_id,
        "resolved",
        "RESOLVED_BRANCHLESS",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    runtime
        .facade()
        .set_active_branch_tip(conv_id.into(), "resolved".into())
        .await
        .unwrap();
    run_background_chat_hook(runtime.clone(), Some(conv_id.into()), None, "resume".into())
        .await
        .unwrap();
    assert!(backend.requests.lock().await[0].contains("RESOLVED_BRANCHLESS"));
}
