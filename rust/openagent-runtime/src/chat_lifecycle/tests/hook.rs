use super::*;

#[test]
fn hook_execution_identity_is_shared_by_clones_and_distinct_between_runs() {
    let first = test_hook();
    assert_eq!(first.execution_id, first.clone().execution_id);
    let next = test_hook();
    assert_eq!(first.conv_id, next.conv_id);
    assert_ne!(first.execution_id, next.execution_id);
}

#[test]
fn terminal_poll_allows_provider_compatible_automatic_tool_choice() {
    assert_eq!(TERMINAL_POLL_TOOL_CHOICE, rig::message::ToolChoice::Auto);
}

#[test]
fn first_response_accepts_text_reasoning_and_tool_use() {
    assert!(is_observable_model_response(&SerializableContent::Text {
        text: "answer".into(),
    }));
    assert!(is_observable_model_response(
        &SerializableContent::Reasoning {
            id: None,
            text: "thinking".into(),
            provider_content: Vec::new(),
        }
    ));
    assert!(is_observable_model_response(
        &SerializableContent::Reasoning {
            id: None,
            text: String::new(),
            provider_content: vec![rig::message::ReasoningContent::Encrypted("opaque".into(),)],
        }
    ));
    assert!(is_observable_model_response(
        &SerializableContent::ToolUse {
            id: "tool-1".into(),
            call_id: None,
            name: "terminal_exec".into(),
            input: json!({}),
            signature: None,
            additional_params: None,
        }
    ));
    assert!(!is_observable_model_response(&SerializableContent::Text {
        text: String::new(),
    }));
}

#[test]
fn text_delta_handoff_follows_frontend_queue_state() {
    let turn_control = Arc::new(ChatCancellation::new());
    let hook = ChatLifecycleHook::new(
        Arc::new(Mutex::new(crate::config::Config::default())),
        crate::state::SharedRuntimeHandle::default(),
        crate::RuntimeEventBus::default().emitter(),
        "conversation".into(),
        None,
        false,
        24_000,
        turn_control.clone(),
        Arc::new(Mutex::new(None)),
        None,
    );

    assert!(!hook.should_handoff_text_delta());
    turn_control.set_queued_message_pending(true);
    assert!(hook.should_handoff_text_delta());
    turn_control.set_queued_message_pending(false);
    assert!(!hook.should_handoff_text_delta());
}

#[test]
fn lifecycle_hook_observes_batch_approval_boundaries() {
    let hook = ChatLifecycleHook::new(
        Arc::new(Mutex::new(crate::config::Config::default())),
        crate::state::SharedRuntimeHandle::default(),
        crate::RuntimeEventBus::default().emitter(),
        "conversation".into(),
        None,
        false,
        24_000,
        Arc::new(ChatCancellation::new()),
        Arc::new(Mutex::new(None)),
        None,
    );

    assert!(rig::agent::AgentHook::observes(
        &hook,
        rig::agent::StepEventKind::ModelTurnFinished
    ));
    assert!(rig::agent::AgentHook::observes(
        &hook,
        rig::agent::StepEventKind::ToolCallDelta
    ));
}

#[tokio::test]
async fn tool_approval_wait_stops_when_the_turn_is_cancelled() {
    let turn_control = Arc::new(ChatCancellation::new());
    let hook = ChatLifecycleHook::new(
        Arc::new(Mutex::new(crate::config::Config::default())),
        crate::state::SharedRuntimeHandle::default(),
        crate::RuntimeEventBus::default().emitter(),
        "conversation".into(),
        None,
        false,
        24_000,
        turn_control.clone(),
        Arc::new(Mutex::new(None)),
        None,
    );

    let (approval_started_tx, approval_started_rx) = tokio::sync::oneshot::channel();
    let cancellation = turn_control.clone();
    tokio::spawn(async move {
        approval_started_rx.await.expect("approval started");
        cancellation.cancel();
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        hook.wait_for_tool_approval(async move {
            approval_started_tx.send(()).expect("signal approval start");
            std::future::pending::<()>().await;
        }),
    )
    .await;

    assert_eq!(result, Ok(None));
}
