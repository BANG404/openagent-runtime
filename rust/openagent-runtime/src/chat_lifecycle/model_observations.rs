//! Bounded public model-message projection, independent of Inspector traces.
use super::*;
use serde_json::{json, Value};

fn bounded_text(text: &str, truncated: &mut bool) -> String {
    let mut end = text.len().min(8192);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    *truncated |= end < text.len();
    text[..end].to_owned()
}

fn bounded_arguments(value: &Value, truncated: &mut bool) -> Value {
    let text = value.to_string();
    if text.len() <= 8192 {
        value.clone()
    } else {
        *truncated = true;
        json!({"truncated":true})
    }
}

pub(super) fn project(messages: &[impl std::borrow::Borrow<rig::completion::Message>]) -> Value {
    let mut truncated = messages.len() > 128;
    let mut remaining = 32768;
    let mut output = Vec::new();
    for message in messages.iter().rev().take(128) {
        let (role, content) = match to_serializable(message.borrow()) {
            SerializableMessage::System { .. } => continue,
            SerializableMessage::User { content, .. } => ("user", content),
            SerializableMessage::Assistant { content, .. } => ("assistant", content),
        };
        let mut text = Vec::new();
        let mut calls = Vec::new();
        let mut results = Vec::new();
        for item in content {
            match item {
                SerializableContent::Text { text: value } => text.push(bounded_text(&value, &mut truncated)),
                SerializableContent::ToolUse { id, name, input, .. } => calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":bounded_arguments(&input, &mut truncated).to_string()}})),
                SerializableContent::ToolResult { tool_use_id, content, .. } => {
                    let texts = content.iter().filter_map(|item| match item {
                        rig::message::ToolResultContent::Text(value) => Some(bounded_text(&value.text, &mut truncated)),
                        _ => None,
                    }).collect::<Vec<_>>();
                    results.push(json!({"role":"tool","tool_call_id":tool_use_id,"content":bounded_text(&texts.join("\n"), &mut truncated)}));
                }
                // System instructions, reasoning, attachments, private metadata
                // and non-message context are outside this public projection.
                _ => {}
            }
        }
        let mut group = Vec::new();
        if !text.is_empty() || !calls.is_empty() {
            let mut value =
                json!({"role":role,"content":bounded_text(&text.join("\n"), &mut truncated)});
            if !calls.is_empty() {
                value["tool_calls"] = Value::Array(calls);
            }
            group.push(value);
        }
        group.extend(results);
        let size = serde_json::to_vec(&group).map_or(usize::MAX, |value| value.len());
        if size > remaining {
            truncated = true;
            continue;
        }
        remaining -= size;
        output.push(group);
    }
    json!({"messages":output.into_iter().rev().flatten().collect::<Vec<_>>(),"truncated":truncated})
}

impl ChatLifecycleHook {
    pub(super) async fn begin_model_observation(
        &self,
        messages: &[Arc<rig::completion::Message>],
    ) -> (String, Value) {
        let id = uuid::Uuid::new_v4().to_string();
        *self.model_request_id.lock().await = Some(id.clone());
        let mut value = project(messages);
        value["version"] = json!(1);
        value["request_id"] = json!(id);
        if let Some((provider, model)) = self.model_identity.as_ref() {
            value["provider"] = json!(provider);
            value["model"] = json!(model);
        }
        (id, value)
    }

    pub(super) async fn finish_model_observation(
        &self,
        event: &ModelTurnFinished<'_>,
    ) -> (Option<String>, Value) {
        let id = self.model_request_id.lock().await.take();
        let message = rig::completion::Message::Assistant(rig::message::AssistantMessage::new(
            event.content.clone(),
        ));
        let mut value = project(&[message]);
        value["version"] = json!(1);
        value["request_id"] = json!(id);
        if let Some((provider, model)) = self.model_identity.as_ref() {
            value["provider"] = json!(provider);
            value["model"] = json!(model);
        }
        if event.usage.is_reported() {
            value["usage"] = json!(crate::checkpoint::TaskTokenUsage::from(event.usage));
        }
        (id, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_keeps_per_call_messages_and_excludes_private_content() {
        let messages = vec![
            rig::completion::Message::System {
                content: "system-secret".into(),
            },
            rig::completion::Message::user("user request"),
            rig::completion::Message::assistant("visible response"),
        ];
        let value = project(&messages);
        assert_eq!(value["messages"][0]["role"], "user");
        assert_eq!(value["messages"][1]["content"], "visible response");
        assert!(!value.to_string().contains("system-secret"));
        let bounded = project(&[rig::completion::Message::user("界".repeat(20000))]);
        assert_eq!(bounded["truncated"], true);
        assert!(bounded.to_string().len() < 32768);
        assert!(!bounded.to_string().contains('\u{fffd}'));
        let calls = rig::completion::Message::Assistant(rig::message::AssistantMessage::new(vec![
            rig::message::AssistantContent::ToolCall(rig::message::ToolCall::from_wire(
                "call-id".to_string(),
                rig::message::ToolFunction::new(
                    rig::message::ToolName::new("exec_command").unwrap(),
                    json!({"cmd":"fixture"}),
                ),
            )),
        ]));
        let (mut tool_round, result) = crate::checkpoint::materialize_provider_request(
            vec![crate::checkpoint::to_serializable(&calls)],
            SerializableMessage::User {
                content: vec![SerializableContent::ToolResult {
                    tool_use_id: "call-id".to_string(),
                    call_id: None,
                    content: vec![rig::message::ToolResultContent::text("fixture result")],
                    meta: None,
                }],
                tag: None,
            },
        )
        .unwrap();
        tool_round.push(result);
        let tool_projection = project(&tool_round);
        assert_eq!(
            tool_projection["messages"][0]["tool_calls"][0]["id"],
            "call-id"
        );
        assert_eq!(tool_projection["messages"][1]["role"], "tool");
        assert_eq!(tool_projection["messages"][1]["tool_call_id"], "call-id");
        assert_eq!(tool_projection["messages"][1]["content"], "fixture result");
        let reasoning =
            rig::completion::Message::Assistant(rig::message::AssistantMessage::new(vec![
                rig::message::AssistantContent::Reasoning(rig::message::Reasoning::new(
                    "reasoning-secret",
                )),
            ]));
        assert!(!project(&[reasoning])
            .to_string()
            .contains("reasoning-secret"));
        let mut truncated = false;
        let arguments = bounded_arguments(&json!({"large":"界".repeat(10000)}), &mut truncated);
        assert!(truncated);
        assert_eq!(arguments, json!({"truncated":true}));
    }
}
