use super::*;
use crate::chat_lifecycle::tool_validation::{
    rejected_tool_protocol_error, tool_argument_validation_error, tool_call_protocol_complete,
    tool_turn_protocol_error,
};

fn call(arguments: serde_json::Value) -> rig::message::ToolCall {
    let mut call = rig::message::ToolCall::new(
        "item-1".into(),
        rig::message::ToolFunction::new("host_echo".into(), arguments),
    );
    call.call_id = Some("call-1".into());
    call
}

fn definitions() -> Vec<rig::completion::ToolDefinition> {
    vec![rig::completion::ToolDefinition {
        name: "host_echo".into(),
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
    call.call_id = None;
    assert!(!tool_call_protocol_complete(&call, true));
    assert!(tool_call_protocol_complete(&call, false));
    call.id.clear();
    assert!(!tool_call_protocol_complete(&call, false));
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
        let content = rig::OneOrMany::one(rig::message::AssistantContent::ToolCall(call(args)));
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
    damaged.call_id = None;
    let content = rig::OneOrMany::many(vec![
        rig::message::AssistantContent::ToolCall(invalid),
        rig::message::AssistantContent::ToolCall(damaged),
    ])
    .unwrap();
    assert!(tool_turn_protocol_error(&content, true)
        .unwrap()
        .contains("call_id"));
}

#[test]
fn missing_call_id_is_recoverable_only_when_the_provider_requires_it() {
    for id in [None, Some(""), Some(" \t")] {
        let mut missing = call(json!({"value":"ok"}));
        missing.call_id = id.map(str::to_string);
        let content = rig::OneOrMany::one(rig::message::AssistantContent::ToolCall(missing));
        assert!(tool_turn_protocol_error(&content, true)
            .unwrap()
            .contains("call_id"));
        assert!(tool_turn_protocol_error(&content, false).is_none());
    }
}

#[test]
fn other_identity_damage_does_not_enter_call_id_rewind() {
    for missing_name in [false, true] {
        let mut damaged = call(json!({}));
        damaged.call_id = None;
        if missing_name {
            damaged.function.name.clear();
        } else {
            damaged.id.clear();
        }
        let content = rig::OneOrMany::one(rig::message::AssistantContent::ToolCall(damaged));
        assert!(tool_turn_protocol_error(&content, true).is_none());
    }
}

#[test]
fn rejected_call_rewind_requires_recorded_protocol_damage() {
    let rejected = call(json!({}));
    assert!(rejected_tool_protocol_error(&[], &rejected, true).is_none());
    let history = vec![rig::completion::Message::Assistant {
        id: None,
        content: rig::OneOrMany::one(rig::message::AssistantContent::ToolCall(rejected.clone())),
    }];
    assert!(rejected_tool_protocol_error(&history, &rejected, true).is_none());
    let mut damaged = rejected.clone();
    damaged.id = "damaged-peer".into();
    damaged.call_id = None;
    let history = vec![rig::completion::Message::Assistant {
        id: None,
        content: rig::OneOrMany::many(vec![
            rig::message::AssistantContent::ToolCall(rejected.clone()),
            rig::message::AssistantContent::ToolCall(damaged),
        ])
        .unwrap(),
    }];
    assert!(rejected_tool_protocol_error(&history, &rejected, true)
        .unwrap()
        .contains("call_id"));
    assert!(rejected_tool_protocol_error(&history, &rejected, false).is_none());
    assert!(rejected_tool_protocol_error(&[], &rejected, true).is_none());
}
