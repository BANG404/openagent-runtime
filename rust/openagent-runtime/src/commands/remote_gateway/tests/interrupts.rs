use super::*;

#[test]
fn approval_response_requires_the_desktop_payload_shape() {
    let interrupt = RemoteInterrupt {
        id: "call-1".into(),
        kind: "tool_approval".into(),
        tool_name: "terminal_exec".into(),
        arguments: serde_json::json!({}),
        fields: Vec::new(),
    };
    assert!(
        validate_interrupt_value(&interrupt, &serde_json::json!({"values":{"approved":true}}))
            .is_ok()
    );
    assert!(validate_interrupt_value(&interrupt, &serde_json::json!({"approved":true})).is_err());
}

#[test]
fn ordinary_tools_are_not_exposed_as_interrupts_before_completion() {
    let snapshot: CheckpointData = serde_json::from_value(serde_json::json!({
        "messages": [{
            "id": "assistant-1",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "terminal-1",
                "name": "terminal_exec",
                "input": {"command": "pwd"}
            }],
            "status": "completed",
            "timestamp": 1
        }],
        "file_change_ids": [],
        "phase": "before_completion"
    }))
    .unwrap();

    assert!(remote_interrupts(&snapshot).is_empty());
}

#[test]
fn stale_mermaid_tools_are_not_exposed_after_a_terminal_checkpoint() {
    let snapshot: CheckpointData = serde_json::from_value(serde_json::json!({
        "messages": [{
            "id": "assistant-1",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "mermaid-1",
                "name": "render_mermaid",
                "input": {"source": "flowchart TB\nA-->B"}
            }],
            "status": "completed",
            "timestamp": 1
        }],
        "file_change_ids": [],
        "phase": "final_failed"
    }))
    .unwrap();

    assert!(remote_interrupts(&snapshot).is_empty());
}
