use super::*;
use crate::chat_lifecycle::tool_validation::{
    rejected_tool_protocol_error, tool_argument_validation_error, tool_call_protocol_complete,
    tool_turn_protocol_error,
};

fn call(arguments: serde_json::Value) -> rig::message::ToolCall {
    rig::message::ToolCall::from_wire(
        "call-1",
        rig::message::ToolFunction::new(
            rig::message::ToolName::new("host_echo").unwrap(),
            arguments,
        ),
    )
}

fn definitions() -> Vec<rig::completion::ToolDefinition> {
    vec![rig::completion::ToolDefinition {
        annotations: Default::default(),
        name: rig::message::ToolName::new("host_echo").unwrap(),
        description: "echo".into(),
        parameters: json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"],
            "additionalProperties": false
        }),
    }]
}

#[test]
fn protocol_completeness_remains_provider_specific() {
    let mut call = call(json!({}));
    assert!(tool_call_protocol_complete(&call, true));
    call.id = rig::message::CallId::from_wire("");
    assert!(!tool_call_protocol_complete(&call, true));
    assert!(tool_call_protocol_complete(&call, false));
}

#[test]
fn pre_dispatch_validation_checks_required_types_and_unknown_arguments() {
    for args in [
        json!({}),
        json!({"value": 1}),
        json!({"value": "ok", "typo": true}),
    ] {
        assert!(
            tool_argument_validation_error(&definitions(), "host_echo", &args.to_string())
                .is_some()
        );
        let content = vec![rig::message::AssistantContent::ToolCall(call(args))];
        assert!(tool_turn_protocol_error(&content, true).is_none());
    }
    assert!(
        tool_argument_validation_error(&definitions(), "host_echo", r#"{"value":"ok"}"#).is_none()
    );
}

#[test]
fn a_peer_missing_required_call_id_rewinds_the_whole_batch() {
    let invalid = call(json!({}));
    let mut damaged = call(json!({"value":"ok"}));
    damaged.id = rig::message::CallId::from_wire("");
    let content = (vec![
        rig::message::AssistantContent::ToolCall(invalid),
        rig::message::AssistantContent::ToolCall(damaged),
    ])
    .into_iter()
    .collect::<Vec<_>>();
    assert!(tool_turn_protocol_error(&content, true)
        .unwrap()
        .contains("call_id"));
}

#[test]
fn missing_call_id_is_recoverable_only_when_the_provider_requires_it() {
    for id in ["", " \t"] {
        let mut missing = call(json!({"value":"ok"}));
        missing.id = rig::message::CallId::from_wire(id);
        let content = vec![rig::message::AssistantContent::ToolCall(missing)];
        assert!(tool_turn_protocol_error(&content, true)
            .unwrap()
            .contains("call_id"));
        assert!(tool_turn_protocol_error(&content, false).is_none());
    }
}

#[test]
fn typed_identity_rejects_empty_names_and_mints_local_ids() {
    assert!(rig::message::ToolName::new("").is_err());
    let first = rig::message::CallId::from_wire("");
    let second = rig::message::CallId::from_wire("");
    assert_ne!(first, second);
    assert!(first.provider().is_none());
}

#[test]
fn rejected_call_rewind_requires_recorded_protocol_damage() {
    let rejected = call(json!({}));
    assert!(rejected_tool_protocol_error(&[], &rejected, true).is_none());
    let history = vec![rig::completion::Message::Assistant(
        rig::message::AssistantMessage::new(vec![rig::message::AssistantContent::ToolCall(
            rejected.clone(),
        )]),
    )];
    assert!(rejected_tool_protocol_error(&history, &rejected, true).is_none());
    let mut damaged = rejected.clone();
    damaged.id = rig::message::CallId::from_wire("");
    let history = vec![rig::completion::Message::Assistant(
        rig::message::AssistantMessage::new(
            (vec![
                rig::message::AssistantContent::ToolCall(rejected.clone()),
                rig::message::AssistantContent::ToolCall(damaged),
            ])
            .into_iter()
            .collect::<Vec<_>>(),
        ),
    )];
    assert!(rejected_tool_protocol_error(&history, &rejected, true)
        .unwrap()
        .contains("call_id"));
    assert!(rejected_tool_protocol_error(&history, &rejected, false).is_none());
    assert!(rejected_tool_protocol_error(&[], &rejected, true).is_none());
}
