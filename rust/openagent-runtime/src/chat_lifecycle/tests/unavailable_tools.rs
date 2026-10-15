use super::*;

#[test]
fn unavailable_tool_call_reason_names_the_tool_and_the_allowed_set() {
    let allowed = vec!["apply_patch".to_string(), "exec_command".to_string()];

    let unknown = unavailable_tool_call_reason("web_search", &allowed, &allowed);
    assert!(unknown.starts_with("The tool `web_search` does not exist"));
    assert!(unknown.contains("`apply_patch`, `exec_command`"));

    let registered = vec![
        "apply_patch".to_string(),
        "exec_command".to_string(),
        "write_stdin".to_string(),
    ];
    let restricted = unavailable_tool_call_reason("exec_command", &registered, &allowed);
    assert!(restricted.starts_with("The tool `exec_command` is not allowed in this turn"));
    assert!(restricted.contains("`apply_patch`, `exec_command`"));

    let none = unavailable_tool_call_reason("web_search", &[], &[]);
    assert!(none.contains("No tools are available in this turn"));
}

#[test]
fn unavailable_tool_call_recovery_is_bounded_and_fails_fast() {
    let allowed = vec!["exec_command".to_string()];
    assert!(may_recover_unavailable_tool_call(&allowed, 0));
    assert!(may_recover_unavailable_tool_call(
        &allowed,
        MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS - 1
    ));
    assert!(!may_recover_unavailable_tool_call(
        &allowed,
        MAX_CONSECUTIVE_UNAVAILABLE_TOOL_CALLS
    ));
    assert!(!may_recover_unavailable_tool_call(&[], 0));
}

#[test]
fn rejected_tool_call_prefers_the_provider_call_from_history() {
    let history = vec![
        rig::completion::Message::user("inspect the workspace"),
        assistant_tool_calls(&[
            ("call-1", "exec_command", json!({"cmd": "ls"})),
            ("call-hallucinated", "web_search", json!({"query": "rig"})),
        ]),
    ];

    let recovered = rejected_tool_call(
        &history,
        "web_search",
        Some("call-hallucinated"),
        Some(r#"{"query":"reported"}"#),
    );
    assert_eq!(recovered.id.to_string(), "call-hallucinated");
    assert_eq!(recovered.function.name, "web_search");
    assert_eq!(
        recovered.function.arguments_value(),
        json!({"query": "rig"})
    );

    // A provider that streamed no correlation id still recovers the
    // recorded call rather than the reported arguments.
    let uncorrelated = rejected_tool_call(&history, "web_search", None, Some(r#"{"q":1}"#));
    assert_eq!(uncorrelated.id.to_string(), "call-hallucinated");
    assert_eq!(
        uncorrelated.function.arguments_value(),
        json!({"query": "rig"})
    );

    // Name-delta providers may leave only argument fragments. Rig records
    // no call for them, so the reported payload is the only identity.
    let unrecorded = rejected_tool_call(&history, "gone", None, Some(r#"{"q":1}"#));
    assert_eq!(unrecorded.function.name, "gone");
    assert_eq!(unrecorded.function.arguments_value(), json!({"q": 1}));

    let absent = rejected_tool_call(&history, "gone", Some("call-2"), Some("{"));
    assert_eq!(absent.id.to_string(), "call-2");
    assert_eq!(absent.function.arguments_value(), json!({}));
    assert_eq!(absent.function.invalid_arguments.as_deref(), Some("{"));
}

#[tokio::test]
async fn unavailable_tool_call_answers_with_skip_and_stashes_the_call() {
    let hook = test_hook();
    let allowed = vec!["exec_command".to_string()];
    let history = vec![assistant_tool_calls(&[(
        "call-1",
        "web_search",
        json!({"query": "rig"}),
    )])];

    let action = hook
        .recover_unavailable_tool_call(
            "web_search",
            Some("call-1"),
            Some("internal-1"),
            Some("{}"),
            &allowed,
            &allowed,
            &history,
        )
        .await;

    let Some(rig::agent::InvalidToolCallAction::Skip { reason }) = action else {
        panic!("an unavailable tool call must be answered, not failed: {action:?}");
    };
    assert!(reason.contains("`web_search` does not exist"));

    let stored = hook
        .take_unavailable_tool_call("internal-1")
        .await
        .expect("the synthetic result needs its assistant call");
    assert_eq!(stored.tool_use_id, "call-1");
    assert_eq!(stored.name, "web_search");
    // A dispatched call consumes it, so the reducer cannot pair it twice.
    assert!(hook
        .take_unavailable_tool_call("internal-1")
        .await
        .is_none());
}

#[tokio::test]
async fn unavailable_tool_call_recovery_stops_without_repair() {
    let hook = test_hook();
    let allowed = vec!["exec_command".to_string()];
    let history = vec![assistant_tool_calls(&[(
        "call-1",
        "web_search",
        json!({"query": "rig"}),
    )])];
    // `id` also keys the stashed call, so a distinct one per attempt keeps
    // the assertion about the failed attempt unambiguous.
    let recover = |id: &'static str| {
        hook.recover_unavailable_tool_call(
            "web_search",
            Some("call-1"),
            Some(id),
            Some("{}"),
            &allowed,
            &allowed,
            &history,
        )
    };

    for id in ["internal-1", "internal-2", "internal-3"] {
        let action = recover(id).await;
        assert!(
            matches!(action, Some(rig::agent::InvalidToolCallAction::Skip { .. })),
            "{id} should still be answered: {action:?}"
        );
    }
    let exhausted = recover("internal-exhausted").await;
    assert_eq!(exhausted, Some(rig::agent::InvalidToolCallAction::fail()));
    assert!(
        hook.take_unavailable_tool_call("internal-exhausted")
            .await
            .is_none(),
        "a failed recovery must not leave a synthetic result to pair"
    );

    // Repairing the call restores the budget for the rest of the run.
    hook.note_dispatched_tool_call();
    let repaired = recover("internal-repaired").await;
    assert!(matches!(
        repaired,
        Some(rig::agent::InvalidToolCallAction::Skip { .. })
    ));
}

#[tokio::test]
async fn unavailable_tool_call_result_stays_paired_in_the_checkpoint() {
    let snapshots = Arc::new(Mutex::new(HashMap::new()));
    let writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        snapshots.clone(),
        "conversation".into(),
        None,
        Vec::new(),
    );
    writer
        .begin_request(
            &[],
            &rig::completion::Message::user("inspect the workspace"),
        )
        .await;
    writer
        .append_stream_message(SerializableMessage::Assistant {
            provider_state: None,
            id: None,
            content: vec![SerializableContent::Text {
                text: "checking".into(),
            }],
            tag: None,
        })
        .await;
    writer
        .append_unavailable_tool_call(&UnavailableToolCall {
            tool_use_id: "call-1".into(),
            call_id: None,
            name: "web_search".into(),
            input: json!({"query": "rig"}),
            signature: None,
            additional_params: None,
        })
        .await;
    writer
        .append_stream_message(rejected_tool_result("call-1"))
        .await;

    let snapshot = snapshots
        .lock()
        .await
        .get("conversation")
        .cloned()
        .expect("live snapshot");
    let assistant = snapshot
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .expect("the refused turn is recorded");
    assert!(assistant.content.iter().any(|content| matches!(
        content,
        SerializableContent::ToolUse { id, name, .. }
            if id == "call-1" && name == "web_search"
    )));

    let (history, prompt) =
        request_from_checkpoint(snapshot).expect("the paired result is projectable");
    assert!(matches!(
        history.last(),
        Some(rig::completion::Message::Assistant(_))
    ));
    assert!(matches!(prompt, rig::completion::Message::User { .. }));

    // The same result without its call is not projectable, which is why
    // the reducer records the rejected call beside the synthetic result.
    let orphan_snapshots = Arc::new(Mutex::new(HashMap::new()));
    let orphan_writer = PromptCheckpointWriter::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(HashMap::new())),
        orphan_snapshots.clone(),
        "conversation".into(),
        None,
        Vec::new(),
    );
    orphan_writer
        .begin_request(
            &[],
            &rig::completion::Message::user("inspect the workspace"),
        )
        .await;
    orphan_writer
        .append_stream_message(rejected_tool_result("call-1"))
        .await;
    assert!(request_from_checkpoint(
        orphan_snapshots
            .lock()
            .await
            .get("conversation")
            .cloned()
            .expect("live snapshot")
    )
    .is_none());
}
