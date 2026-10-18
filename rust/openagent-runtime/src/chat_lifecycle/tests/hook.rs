use super::*;

#[tokio::test]
async fn request_checkpoint_publishes_readable_files_before_terminal_output() {
    let home = tempfile::tempdir().expect("temporary database");
    let memory = ConversationMemory::try_new(home.path().into()).expect("database");
    let messages = crate::checkpoint_file_projection::tests::operation(
        "create",
        "create_file",
        json!({"path": "live.txt", "content": "streamed file\n"}),
        r#"{"status":"applied"}"#,
    );
    let snapshots = Arc::new(Mutex::new(HashMap::from([(
        "conversation".into(),
        CheckpointData {
            messages,
            file_change_ids: Vec::new(),
            phase: None,
            flow: None,
        },
    )])));
    let memory = Arc::new(Mutex::new(Some(memory)));
    let writer = PromptCheckpointWriter::new(
        memory.clone(),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        Vec::new(),
    )
    .with_branch_id(Some("branch".into()));
    let bus = crate::RuntimeEventBus::default();
    let mut receiver = bus.subscribe();
    let mut hook = test_hook();
    hook.events = bus.emitter();
    hook.checkpoint_writer = Some(writer);
    let prompt = rig::completion::Message::user("continue");
    hook.persist_request_checkpoint(&prompt, &[])
        .await
        .expect("persist request");
    let event = receiver.try_recv().expect("live file event");
    assert_eq!(event.name, "chat-file-change");
    assert_eq!(event.payload["conv_id"], "conversation");
    assert_eq!(event.payload["branch_id"], "branch");
    let guard = memory.lock().await;
    let stored = guard.as_ref().expect("memory");
    let checkpoint_id = event.payload["change"]["checkpoint_id"]
        .as_str()
        .unwrap()
        .to_string();
    let files = stored
        .get_live_file_changes("conversation".into(), checkpoint_id)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(
        files[0].checkpoint_id,
        event.payload["change"]["checkpoint_id"]
    );
    assert!(
        stored
            .get_file_changes("conversation".into())
            .await
            .unwrap()
            .is_empty(),
        "recovery checkpoint leaked into durable Files"
    );
    assert_eq!(
        files[0].projection.as_ref().unwrap().content.as_deref(),
        Some("streamed file\n")
    );
    assert_eq!(
        stored
            .get_active_branch_tip("conversation".into())
            .await
            .unwrap(),
        None
    );
    drop(guard);
    assert_eq!(
        snapshots.lock().await["conversation"].phase,
        Some(CheckpointPhase::BeforeCompletion)
    );
    hook.persist_request_checkpoint(&prompt, &[]).await.unwrap();
    assert!(
        receiver.try_recv().is_err(),
        "duplicate request published a second tip"
    );
    snapshots.lock().await.clear();
    assert!(hook.persist_request_checkpoint(&prompt, &[]).await.is_err());
    assert!(
        receiver.try_recv().is_err(),
        "failed persistence published a tip"
    );
}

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
            provider_content: vec![crate::checkpoint::ReasoningContent::Encrypted(
                "opaque".into(),
            )],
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
fn text_delta_handoff_is_reserved_for_package_continuations() {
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
