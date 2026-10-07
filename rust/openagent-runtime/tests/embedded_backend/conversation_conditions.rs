use super::scheduled_hooks::{conversation, fixture, snapshot};
use super::*;
use openagent_runtime::checkpoint::BranchMeta;
use openagent_runtime::multi_agent_v2::{MultiAgentV2ToolContext, SpawnAgentArgs, SpawnAgentTool};
use openagent_runtime::tools::{
    ScheduleChatHookArgs, ScheduleChatHookTool, ACTIVE_BRANCH_ID, ACTIVE_CONV_ID,
};
use rig::tool::Tool;
use std::time::Duration;

async fn child(runtime: &Arc<OpenAgentRuntime>, id: &str, phase: Option<CheckpointPhase>) {
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: id.into(),
            title: "Child".into(),
            workspace: runtime
                .state()
                .current_workspace
                .lock()
                .await
                .clone()
                .unwrap(),
            parent_conv_id: Some("parent".into()),
            role_id: None,
        })
        .await
        .unwrap();
    if let Some(phase) = phase {
        snapshot(runtime, id, "child-tip", "Child fixture", phase).await;
        runtime
            .state()
            .conversation_memory
            .lock()
            .await
            .as_ref()
            .unwrap()
            .set_active_branch_tip(id.into(), "child-tip".into())
            .await
            .unwrap();
    }
}

async fn register(
    runtime: &Arc<OpenAgentRuntime>,
    branch: Option<&str>,
    value: serde_json::Value,
) -> Result<String, openagent_runtime::tools::ToolCallError> {
    let args: ScheduleChatHookArgs = serde_json::from_value(value).unwrap();
    ACTIVE_CONV_ID
        .scope(
            "parent".into(),
            ACTIVE_BRANCH_ID.scope(
                branch.map(str::to_string),
                ScheduleChatHookTool {
                    runtime_handle: runtime.state().runtime_handle.clone(),
                }
                .call(&mut rig::tool::ToolContext::new(), args),
            ),
        )
        .await
}

async fn done(events: &mut openagent_runtime::RuntimeEventReceiver) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.name == "chat-done" && event.payload["conv_id"] == "parent" {
                assert!(event.payload["error"].is_null());
                return;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn already_finished_children_wake_once_for_each_lifecycle_phase() {
    for (event, phase) in [
        ("completed", CheckpointPhase::FinalCompleted),
        ("interrupted", CheckpointPhase::Interrupted),
        ("cancelled", CheckpointPhase::FinalCancelled),
        ("errored", CheckpointPhase::FinalFailed),
        ("stopped", CheckpointPhase::FinalFailed),
    ] {
        let (storage, runtime, backend) = fixture();
        conversation(
            &runtime,
            "parent",
            storage.path().to_string_lossy().as_ref(),
        )
        .await;
        child(&runtime, "role-child", Some(phase)).await;
        let guard = runtime
            .state()
            .conversation_run_locks
            .acquire("parent")
            .await;
        let mut events = runtime.subscribe();
        register(&runtime, None, serde_json::json!({"message":"PRIVATE_CHILD_WAKE", "condition":{"kind":"subagent", "target":"role-child", "event":event}})).await.unwrap();
        assert!(backend.requests.lock().await.is_empty());
        drop(guard);
        done(&mut events).await;
        let requests = backend.requests.lock().await;
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("PRIVATE_CHILD_WAKE"));
        assert!(requests[0].contains(event) || event == "stopped");
        let records = runtime
            .facade()
            .renderable_checkpoints("parent".into())
            .await
            .unwrap();
        assert_eq!(
            records.last().unwrap().data.phase,
            Some(CheckpointPhase::FinalCompleted)
        );
        let memory = runtime.state().conversation_memory.lock().await;
        let (_, child) = memory
            .as_ref()
            .unwrap()
            .get_checkpoint("child-tip".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            child.phase,
            Some(phase),
            "parent wake cannot change the child checkpoint"
        );
    }
}

#[tokio::test]
async fn real_spawn_completion_resolves_task_name_and_resumes_parent() {
    let (storage, runtime, backend) = fixture();
    conversation(
        &runtime,
        "parent",
        storage.path().to_string_lossy().as_ref(),
    )
    .await;
    let state = runtime.state();
    let parent_guard = state.conversation_run_locks.acquire("parent").await;
    let context = MultiAgentV2ToolContext {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        runtime_handle: state.runtime_handle.clone(),
        conversation_memory: state.conversation_memory.clone(),
        cancel_flags: state.cancel_flags.clone(),
    };
    let mut events = runtime.subscribe();
    let args: SpawnAgentArgs = serde_json::from_value(
        serde_json::json!({"task_name":"worker", "message":"Child task", "fork_turns":"none"}),
    )
    .unwrap();
    let spawned = ACTIVE_CONV_ID
        .scope(
            "parent".into(),
            SpawnAgentTool(context).call(&mut rig::tool::ToolContext::new(), args),
        )
        .await
        .unwrap();
    assert!(!spawned.agent_id.is_empty());
    register(&runtime, None, serde_json::json!({"message":"PRIVATE_SPAWN_WAKE", "condition":{"kind":"subagent", "target":"worker"}})).await.unwrap();
    drop(parent_guard);
    done(&mut events).await;
    let requests = backend.requests.lock().await;
    assert_eq!(requests.len(), 2, "one child run plus one parent wake");
    assert!(requests[1].contains("PRIVATE_SPAWN_WAKE"));
}

#[tokio::test]
async fn real_role_dispatch_completion_wakes_parent_by_child_conversation_id() {
    use openagent_runtime::sub_agent::{DispatchRoleArgs, DispatchRoleTool};
    let (storage, runtime, backend) = fixture();
    conversation(
        &runtime,
        "parent",
        storage.path().to_string_lossy().as_ref(),
    )
    .await;
    let state = runtime.state();
    state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .unwrap()
        .save_agent_role(
            None,
            "global".into(),
            "hook_worker".into(),
            "Complete the assigned child task".into(),
            Vec::new(),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    let tool = DispatchRoleTool {
        config: state.config.clone(),
        workspace: state.current_workspace.clone(),
        runtime_handle: state.runtime_handle.clone(),
        interrupt_channels: state.interrupt_channels.clone(),
        conversation_memory: state.conversation_memory.clone(),
        embedding_model: state.embedding_model.clone(),
        terminal_sessions: state.terminal_sessions.clone(),
        terminal_approval_grants: state.terminal_approval_grants.clone(),
        process_sandbox: None,
        cancel_flags: state.cancel_flags.clone(),
        agent_plugin_roots: None,
    };
    let guard = state.conversation_run_locks.acquire("parent").await;
    let mut events = runtime.subscribe();
    let args: DispatchRoleArgs = serde_json::from_value(serde_json::json!({"role_name":"hook_worker", "instruction":"Child task", "return_output":false})).unwrap();
    let result = ACTIVE_CONV_ID
        .scope(
            "parent".into(),
            tool.call(&mut rig::tool::ToolContext::new(), args),
        )
        .await
        .unwrap();
    let target = result
        .split_whitespace()
        .last()
        .unwrap()
        .trim_end_matches('.');
    register(&runtime, None, serde_json::json!({"message":"PRIVATE_ROLE_WAKE", "condition":{"kind":"subagent", "target":target}})).await.unwrap();
    drop(guard);
    done(&mut events).await;
    let requests = backend.requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("PRIVATE_ROLE_WAKE"));
}

#[tokio::test]
async fn started_condition_matches_a_busy_child_and_rejects_unrelated_targets() {
    let (storage, runtime, backend) = fixture();
    conversation(
        &runtime,
        "parent",
        storage.path().to_string_lossy().as_ref(),
    )
    .await;
    conversation(
        &runtime,
        "unrelated",
        storage.path().to_string_lossy().as_ref(),
    )
    .await;
    child(&runtime, "child", None).await;
    for target in ["parent", "unrelated", "missing"] {
        assert!(register(&runtime, None, serde_json::json!({"message":"resume", "condition":{"kind":"subagent", "target":target}})).await.is_err());
    }
    let child_guard = runtime
        .state()
        .conversation_run_locks
        .acquire("child")
        .await;
    let mut events = runtime.subscribe();
    register(&runtime, None, serde_json::json!({"message":"STARTED_WAKE", "condition":{"kind":"subagent", "target":"child", "event":"started"}})).await.unwrap();
    done(&mut events).await;
    assert_eq!(backend.requests.lock().await.len(), 1);
    drop(child_guard);
}

#[tokio::test]
async fn cancelled_pending_hooks_stay_cancelled_after_the_next_user_turn_reset() {
    for explicit in [false, true] {
        let (storage, runtime, backend) = fixture();
        conversation(
            &runtime,
            "parent",
            storage.path().to_string_lossy().as_ref(),
        )
        .await;
        child(&runtime, "child", Some(CheckpointPhase::FinalCompleted)).await;
        let guard = runtime
            .state()
            .conversation_run_locks
            .acquire("parent")
            .await;
        let response = register(&runtime, None, serde_json::json!({"message":"CANCELLED_WAKE", "condition":{"kind":"subagent", "target":"child"}})).await.unwrap();
        if explicit {
            let id = response
                .split_whitespace()
                .nth(3)
                .unwrap()
                .trim_end_matches(':');
            openagent_runtime::tools::ManageChatHooksTool {
                runtime_handle: runtime.state().runtime_handle.clone(),
            }
            .call(
                &mut rig::tool::ToolContext::new(),
                openagent_runtime::tools::ManageChatHooksArgs::Cancel { id: id.into() },
            )
            .await
            .unwrap();
        } else {
            let cancellation = runtime
                .state()
                .cancel_flags
                .lock()
                .await
                .get("parent")
                .cloned()
                .unwrap();
            cancellation.cancel();
            cancellation.reset();
        }
        drop(guard);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(backend.requests.lock().await.is_empty());
    }
}

#[tokio::test]
async fn wake_uses_the_registering_branch_latest_head_without_selecting_it() {
    let (storage, runtime, backend) = fixture();
    conversation(
        &runtime,
        "parent",
        storage.path().to_string_lossy().as_ref(),
    )
    .await;
    child(&runtime, "child", Some(CheckpointPhase::FinalCompleted)).await;
    {
        let memory = runtime.state().conversation_memory.lock().await;
        let memory = memory.as_ref().unwrap();
        for id in ["branch-a", "branch-b"] {
            memory
                .create_branch(BranchMeta {
                    id: id.into(),
                    conv_id: "parent".into(),
                    parent_branch_id: None,
                    forked_from_checkpoint_id: None,
                    forked_from_message_id: None,
                    head_checkpoint_id: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .await
                .unwrap();
        }
    }
    let guard = runtime
        .state()
        .conversation_run_locks
        .acquire("parent")
        .await;
    let mut events = runtime.subscribe();
    register(&runtime, Some("branch-a"), serde_json::json!({"message":"BRANCH_WAKE", "condition":{"kind":"subagent", "target":"child"}})).await.unwrap();
    snapshot(
        &runtime,
        "parent",
        "a-new",
        "LATEST_A",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    snapshot(
        &runtime,
        "parent",
        "b-tip",
        "SELECTED_B",
        CheckpointPhase::FinalCompleted,
    )
    .await;
    {
        let memory = runtime.state().conversation_memory.lock().await;
        let memory = memory.as_ref().unwrap();
        memory
            .set_branch_head("branch-a".into(), "a-new".into())
            .await
            .unwrap();
        memory
            .set_branch_head("branch-b".into(), "b-tip".into())
            .await
            .unwrap();
        memory
            .set_active_branch_tip("parent".into(), "b-tip".into())
            .await
            .unwrap();
    }
    drop(guard);
    done(&mut events).await;
    assert!(backend.requests.lock().await[0].contains("LATEST_A"));
    assert!(!backend.requests.lock().await[0].contains("SELECTED_B"));
    let memory = runtime.state().conversation_memory.lock().await;
    assert_eq!(
        memory
            .as_ref()
            .unwrap()
            .get_active_branch_tip("parent".into())
            .await
            .unwrap()
            .as_deref(),
        Some("b-tip")
    );
}
