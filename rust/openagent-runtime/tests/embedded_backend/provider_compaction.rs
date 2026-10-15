use super::*;

#[tokio::test]
async fn automatic_compaction_uses_only_completed_provider_usage() {
    for (usage, expected_summaries, reject_summary) in [
        (None, 0, false),
        (Some((20, 5)), 0, false),
        (Some((99_950, 50)), 1, false),
        (Some((100_000, 50)), 1, true),
    ] {
        let backend = ContextRecoveryModel {
            first_usage: usage,
            reject_first_summary: reject_summary,
            ..Default::default()
        };
        let streams = backend.stream_requests.clone();
        let summaries = backend.compaction_requests.clone();
        let storage = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = embedded_config();
        config.context_compaction_enabled = true;
        config.model_retry.retry_count = 0;
        config.context_compaction_threshold = 100_000;
        config.providers[0].models.push("host-flash".into());
        config.defaults.flash_model.model = "host-flash".into();
        let runtime = OpenAgentRuntime::builder(config)
            .model_backend("host-provider", backend)
            .tool_servers(
                RuntimeToolRegistry::new().run(),
                RuntimeToolRegistry::new().run(),
            )
            .workspace(workspace.path().to_string_lossy())
            .sqlite_store(storage.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        let mut events = runtime.subscribe();
        let facade = runtime.facade();
        facade
            .create_conversation(CreateConversationRequest {
                id: "provider-only-compaction".into(),
                title: "Provider accounting".into(),
                workspace: workspace.path().to_string_lossy().into_owned(),
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .unwrap();
        let outcome = facade
            .submit_agent_input(AgentInputRequest {
                conv_id: "provider-only-compaction".into(),
                text: "large local estimate ".repeat(25_000),
                parent_checkpoint_id: None,
                branch_id: None,
                attachments: vec![],
                contexts: vec![],
                model_binding: None,
                user_message_id: None,
                assistant_message_id: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome, SubmissionOutcome::RunCompleted);
        assert_eq!(streams.load(Ordering::SeqCst), 1);
        assert_eq!(summaries.load(Ordering::SeqCst), expected_summaries);
        let mut usage_events = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event.name == "chat-model-usage" {
                usage_events.push(event);
            }
        }
        assert_eq!(
            usage_events.len(),
            usize::from(usage.is_some()),
            "only real provider measurements may update context occupancy"
        );
        if let Some((input, output)) = usage {
            assert_eq!(
                usage_events[0].payload["usage"]["active_context_tokens"],
                input + output
            );
        }
        let checkpoints = facade
            .renderable_checkpoints("provider-only-compaction".into())
            .await
            .unwrap();
        let messages = &checkpoints.last().unwrap().data.messages;
        let answer = messages.iter().position(|message| message.content.iter().any(|content| {
            matches!(content, openagent_runtime::checkpoint::SerializableContent::Text {text} if text == "completed after context recovery")
        })).expect("the completed response stays durable");
        let boundary = messages.iter().position(|message| {
            message
                .tags
                .contains(&openagent_runtime::checkpoint::AgentMessageTag::ContextCompaction)
        });
        if expected_summaries > 0 && !reject_summary {
            assert!(
                boundary.unwrap() > answer,
                "save the final reply before its summary"
            );
        } else {
            assert!(
                boundary.is_none(),
                "estimates and failed summaries must not append a compaction boundary"
            );
        }
    }
}
