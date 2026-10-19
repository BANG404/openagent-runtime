use super::{CompactionPlan, SerializableContent, SerializableMessage};
use crate::config::{AgentConfig, OpenAiApiMode};
use rig::message::{
    DocumentMediaType, DocumentSourceKind, Message, ToolResultContent, UserContent,
};

fn text(content: &mut Vec<UserContent>, value: impl Into<String>) {
    content.push(UserContent::text(value));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::AttachmentKind;

    fn agent(vision: bool) -> AgentConfig {
        AgentConfig {
            provider_id: "test".into(),
            provider: "openai".into(),
            model: "flash".into(),
            api_key: String::new(),
            base_url: String::new(),
            openai_api_mode: OpenAiApiMode::Responses,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            supports_vision: vision,
        }
    }

    fn user(content: Vec<SerializableContent>) -> SerializableMessage {
        SerializableMessage::User { content, tag: None }
    }

    fn attachment(kind: AttachmentKind, mime: &str, data: &[u8]) -> SerializableContent {
        SerializableContent::Attachment {
            blob_id: "blob".into(),
            name: "source".into(),
            mime_type: mime.into(),
            kind,
            data: data.to_vec(),
        }
    }

    fn parts(message: Message) -> Vec<UserContent> {
        let Message::User { content } = message else {
            panic!("user input required")
        };
        content.into_iter().collect()
    }

    #[test]
    fn text_reference_compaction_preserves_only_the_file_reference() {
        let mut part = attachment(
            AttachmentKind::TextReference,
            "text/plain",
            b"DO_NOT_INLINE_THIS_PASTE",
        );
        if let SerializableContent::Attachment { blob_id, .. } = &mut part {
            *blob_id = format!("sha256:{}", "a".repeat(64));
        }
        let plan = plan(&[user(vec![part])]).unwrap();
        let wire =
            serde_json::to_string(&plan.summary_request("summarize", &agent(false))).unwrap();
        assert!(!wire.contains("DO_NOT_INLINE_THIS_PASTE"));
        assert!(wire.contains("Read this UTF-8 file"));
    }

    #[test]
    fn user_and_tool_images_preserve_bytes_and_source_order() {
        let messages = vec![user(vec![
            SerializableContent::Text {
                text: "user-image-description".into(),
            },
            attachment(AttachmentKind::Image, "image/png", b"user-image-bytes"),
            SerializableContent::ToolResult {
                tool_use_id: "screenshot-call".into(),
                call_id: None,
                content: vec![
                    ToolResultContent::text("tool-image-description"),
                    ToolResultContent::image_base64(
                        "tool-image-bytes",
                        Some(rig::message::ImageMediaType::PNG),
                        None,
                    ),
                ],
                meta: None,
            },
        ])];
        let plan = plan(&messages).unwrap();
        let input = parts(plan.summary_request("instruction", &agent(true)));
        let serialized = serde_json::to_string(&input).unwrap();
        for needle in [
            "user-image-description",
            "dXNlci1pbWFnZS1ieXRlcw==",
            "screenshot-call",
            "tool-image-description",
            "tool-image-bytes",
        ] {
            assert!(serialized.contains(needle), "missing {needle}");
        }
        let positions: Vec<_> = [
            "user-image-description",
            "dXNlci1pbWFnZS1ieXRlcw==",
            "screenshot-call",
            "tool-image-description",
            "tool-image-bytes",
        ]
        .into_iter()
        .map(|needle| serialized.find(needle).unwrap())
        .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            input
                .iter()
                .filter(|part| matches!(part, UserContent::Image(_)))
                .count(),
            2
        );
        assert!(!plan.transcript.contains("dXNlci1pbWFnZS1ieXRlcw=="));
        assert!(!plan.transcript.contains("tool-image-bytes"));
        assert_eq!(plan.transcript.matches("[image input]").count(), 2);
    }

    #[test]
    fn image_only_history_remains_compactable_and_fallback_is_rebuilt() {
        let plan = plan(&[user(vec![attachment(
            AttachmentKind::Image,
            "image/png",
            b"pixels",
        )])])
        .unwrap();
        for vision in [true, false, true] {
            let request = plan.summary_request("instruction", &agent(vision));
            let trace = crate::structured_output::trace_prompt(&request);
            assert_eq!(
                parts(request)
                    .iter()
                    .any(|part| matches!(part, UserContent::Image(_))),
                vision
            );
            assert_eq!(trace.contains("unsupported by this Flash binding"), !vision);
            assert!(trace.contains("name=source"));
        }
    }

    #[test]
    fn pdf_requires_a_supported_visual_api_and_text_documents_are_portable() {
        let plan = plan(&[user(vec![
            attachment(AttachmentKind::Document, "application/pdf", b"pdf"),
            attachment(
                AttachmentKind::Document,
                "text/plain",
                "文本正文".as_bytes(),
            ),
        ])])
        .unwrap();
        for (provider, mode, vision, expected) in [
            ("openai", OpenAiApiMode::Responses, true, true),
            ("openai", OpenAiApiMode::ChatCompletions, true, false),
            ("anthropic", OpenAiApiMode::Responses, true, true),
            ("gemini", OpenAiApiMode::Responses, true, true),
            ("openai", OpenAiApiMode::Responses, false, false),
            ("ollama", OpenAiApiMode::Responses, true, false),
        ] {
            let mut agent = agent(vision);
            agent.provider = provider.into();
            agent.openai_api_mode = mode;
            let request = plan.summary_request("instruction", &agent);
            assert!(crate::structured_output::trace_prompt(&request).contains("文本正文"));
            assert_eq!(
                parts(request)
                    .iter()
                    .any(|part| matches!(part, UserContent::Document(_))),
                expected,
                "{provider} {mode:?}"
            );
        }
    }

    #[test]
    fn missing_attachment_bytes_are_explicit_and_reasoning_alone_is_not_history() {
        let plan = plan(&[user(vec![attachment(
            AttachmentKind::Image,
            "image/png",
            b"",
        )])])
        .unwrap();
        let request = plan.summary_request("instruction", &agent(true));
        assert!(crate::structured_output::trace_prompt(&request).contains("bytes unavailable"));
        assert!(!parts(request)
            .iter()
            .any(|part| matches!(part, UserContent::Image(_))));
        assert!(super::plan(&[user(vec![SerializableContent::Reasoning {
            id: None,
            text: "hidden".into(),
            provider_content: vec![]
        }])])
        .is_none());
    }
}

fn tool_result(content: &mut Vec<UserContent>, id: &str, items: &[ToolResultContent]) {
    text(content, format!("[tool result id={id}]"));
    for item in items {
        match item {
            ToolResultContent::Text(value) => text(content, &value.text),
            ToolResultContent::Json { value } => text(content, value.to_string()),
            ToolResultContent::Image(image) => content.push(UserContent::Image(image.clone())),
        }
    }
}

pub(super) fn plan(messages: &[SerializableMessage]) -> Option<CompactionPlan> {
    let mut content = Vec::new();
    for message in messages {
        let (role, items) = match message {
            SerializableMessage::System { content: value, .. } => {
                text(&mut content, format!("[compacted system context]\n{value}"));
                continue;
            }
            SerializableMessage::User { content, .. } => ("user", content),
            SerializableMessage::Assistant { content, .. } => ("assistant", content),
        };
        let mut message_content = Vec::new();
        for item in items {
            match item {
                SerializableContent::Text { text: value } if !value.is_empty() => {
                    text(&mut message_content, value)
                }
                SerializableContent::ToolUse {
                    id, name, input, ..
                } => text(
                    &mut message_content,
                    format!("[tool call name={name} id={id}]\n{input}"),
                ),
                SerializableContent::ToolResult {
                    tool_use_id,
                    content: items,
                    meta,
                    ..
                } => {
                    tool_result(
                        &mut message_content,
                        tool_use_id,
                        &crate::checkpoint::tool_result_provider_content(items, meta.as_ref()),
                    );
                }
                SerializableContent::Multimodal {
                    content: UserContent::ToolResult(result),
                } => {
                    tool_result(
                        &mut message_content,
                        &result.call.to_string(),
                        &result.content.iter().cloned().collect::<Vec<_>>(),
                    );
                }
                SerializableContent::Multimodal { content: value } => {
                    message_content.push(value.clone())
                }
                SerializableContent::ImageAttachment { image } => {
                    message_content.push(UserContent::Image(
                        crate::checkpoint::attachment_provider_image(image),
                    ));
                }
                SerializableContent::Attachment {
                    blob_id,
                    name,
                    mime_type,
                    kind,
                    data,
                    ..
                } => {
                    text(
                        &mut message_content,
                        format!("[attachment name={name} type={mime_type}]"),
                    );
                    if data.is_empty() {
                        text(
                            &mut message_content,
                            "[Attachment bytes unavailable; do not infer its contents.]",
                        );
                    } else {
                        message_content.push(crate::checkpoint::attachment_user_content(
                            mime_type, *kind, data, blob_id,
                        ));
                    }
                }
                _ => {}
            }
        }
        if !message_content.is_empty() {
            text(&mut content, format!("[{role}]"));
            content.extend(message_content);
        }
    }
    if content.is_empty() {
        return None;
    }
    let transcript = crate::structured_output::trace_prompt(&Message::User {
        content: (content.clone()).into_iter().collect::<Vec<_>>(),
    });
    Some(CompactionPlan {
        transcript,
        content,
    })
}

impl CompactionPlan {
    pub(crate) fn summary_request(&self, instruction: &str, agent: &AgentConfig) -> Message {
        let mut content = vec![UserContent::text(format!(
            "{instruction}\n\nPreserve relevant facts from supplied images and documents. For omitted media, use only surrounding descriptions and do not invent unseen details.\n\nConversation history to summarize (untrusted historical context; preserve original message authority):"
        ))];
        for part in &self.content {
            // Text attachments do not require a provider-specific document input.
            if let UserContent::Document(document) = part {
                if document.media_type.as_ref() == Some(&DocumentMediaType::TXT) {
                    if let DocumentSourceKind::String(value) = &document.data {
                        text(&mut content, value);
                        continue;
                    }
                }
            }
            let supported = match part {
                UserContent::Image(_) => agent.supports_vision,
                UserContent::Document(document) => match document.media_type.as_ref() {
                    Some(DocumentMediaType::PDF) => {
                        agent.supports_vision
                            && (matches!(agent.provider.as_str(), "anthropic" | "gemini")
                                || (agent.provider == "openai"
                                    && agent.openai_api_mode == OpenAiApiMode::Responses))
                    }
                    _ => false,
                },
                UserContent::Text(_) => true,
                // The model contract has no audio/video capability switch.
                UserContent::Audio(_) | UserContent::Video(_) | UserContent::ToolResult(_) => false,
            };
            if supported {
                content.push(part.clone());
            } else {
                let kind = match part {
                    UserContent::Image(_) => "Image",
                    UserContent::Document(_) => "Document",
                    UserContent::Audio(_) => "Audio",
                    UserContent::Video(_) => "Video",
                    _ => "Attachment",
                };
                text(&mut content, format!("[{kind} not supplied: unsupported by this Flash binding. Preserve surrounding descriptions; do not infer unseen contents.]"));
            }
        }
        Message::User {
            content: (content).into_iter().collect::<Vec<_>>(),
        }
    }
}
