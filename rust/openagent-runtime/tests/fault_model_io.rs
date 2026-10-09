//! Capture the actual HTTP observer, then replay through Rig and the canonical
//! Runtime with a live sentinel server proving replay never contacts it.
use futures::StreamExt;
use openagent_runtime::{
    checkpoint::{CheckpointPhase, SerializableContent},
    config::{ApprovalMode, Config, DefaultModelBinding, OpenAiApiMode, ProviderConfig},
    replay::{
        read_runtime_capture, run_case, scope_model_io, EventGate, LiveModelCapture,
        ModelIoSession, Record, ReplayAssertion, ReplayCase, ReplayStep, RuntimeAction,
        RuntimeCapture, RuntimeInitial,
    },
    AgentInputRequest, CreateConversationRequest, OpenAgentRuntime, RuntimeTool,
    RuntimeToolContext, RuntimeToolRegistry,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[derive(Deserialize)]
struct EchoArgs {
    value: String,
}

#[tokio::test]
async fn controller_records_retry_clocks_cancellation_exhaustion_and_budget_reset() {
    for profile in [
        "complete",
        "exhausted",
        "cancel",
        "tool-budget",
        "fallback",
        "approval",
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let models = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let count = calls.clone();
        let observed_models = models.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            let count = count.clone();
            let models = observed_models.clone();
            async move {
                let index = count.fetch_add(1, Ordering::SeqCst);
                models
                    .lock()
                    .unwrap()
                    .push(body["model"].as_str().unwrap().into());
                if index == 1
                    || (profile == "exhausted" && index == 2)
                    || (profile == "tool-budget" && index == 3)
                {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        "{\"error\":\"temporary\"}".into(),
                    );
                }
                let wire = if ["tool-budget", "approval"].contains(&profile) && index == 2 {
                    responses_wire(Some("call_fixed"))
                } else {
                    responses_wire(None)
                };
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    wire,
                )
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        let mut settings = config(&origin, true, usize::from(profile != "fallback"));
        settings.multi_agent_v2.enabled = false;
        if profile == "approval" {
            settings.approval_mode = ApprovalMode::Manual;
        }
        settings.model_retry.retry_delay_ms = if profile == "cancel" { 60_000 } else { 25 };
        if profile == "fallback" {
            settings.providers[0].models.push("fixture-fallback".into());
            settings.model_retry.chat_queue.push(DefaultModelBinding {
                provider_id: "recorded-provider".into(),
                model: "fixture-fallback".into(),
            });
        }
        let source = runtime(
            settings,
            effects.clone(),
            root.path(),
            workspace.path().to_str().unwrap(),
        )
        .await;
        source.facade().submit_agent_input(request()).await.unwrap();
        let tip = source
            .facade()
            .active_branch_tip("recorded-turn".into())
            .await
            .unwrap()
            .unwrap();
        source
            .facade()
            .create_branch(
                "clock-branch".into(),
                "recorded-turn".into(),
                None,
                Some(tip.clone()),
                None,
            )
            .await
            .unwrap();
        source
            .facade()
            .set_branch_head("clock-branch".into(), tip.clone())
            .await
            .unwrap();
        let journal_root = tempfile::tempdir().unwrap();
        let capture = RuntimeCapture::start(
            source.clone(),
            journal_root.path(),
            "recorded-turn",
            &"3".repeat(40),
            true,
        )
        .await
        .unwrap();
        let directory = capture.directory().to_owned();
        let mut input = request();
        input.parent_checkpoint_id = Some(tip);
        input.branch_id = Some("clock-branch".into());
        input.user_message_id = Some("clock-user".into());
        input.assistant_message_id = Some("clock-assistant".into());
        let facade = source.facade();
        let run = tokio::spawn(async move { facade.submit_agent_input(input).await });
        if profile == "cancel" {
            wait_observed(|| capture.control_status().retry_wait_active).await;
            source
                .facade()
                .cancel_conversation("recorded-turn".into())
                .await
                .unwrap();
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(20), run)
            .await
            .unwrap()
            .unwrap();
        result.unwrap();
        if profile == "approval" {
            source
                .facade()
                .resume_interrupt(openagent_runtime::ResumeInterruptRequest {
                    conv_id: "recorded-turn".into(),
                    interrupt_id: "fc_fixed".into(),
                    response: json!({"values":{"approved":true}}).to_string(),
                    branch_id: Some("clock-branch".into()),
                    assistant_message_id: "clock-resumed".into(),
                    model_binding: None,
                })
                .await
                .unwrap();
        }
        assert_eq!(capture.finish().await.unwrap().target_version, 5);
        let expected_calls = if profile == "cancel" {
            2
        } else if profile == "tool-budget" {
            5
        } else if profile == "approval" {
            4
        } else {
            3
        };
        let expected_tools = usize::from(["tool-budget", "approval"].contains(&profile));
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(effects.load(Ordering::SeqCst), expected_tools);
        let phase = match profile {
            "exhausted" => "final_failed",
            "cancel" => "final_cancelled",
            _ => "final_completed",
        };
        let assertions = vec![
            ReplayAssertion {
                id: "terminal".into(),
                path: vec!["phase".into()],
                equals: json!(phase),
            },
            ReplayAssertion {
                id: "retry-budget".into(),
                path: vec!["retry_records".into()],
                equals: json!(if profile == "tool-budget" { 2 } else { 1 }),
            },
            ReplayAssertion {
                id: "one-effect".into(),
                path: vec!["tool_call_count".into()],
                equals: json!(expected_tools),
            },
            ReplayAssertion {
                id: "one-result".into(),
                path: vec!["tool_result_count".into()],
                equals: json!(expected_tools),
            },
            ReplayAssertion {
                id: "paired".into(),
                path: vec!["paired_tool_results".into()],
                equals: json!(true),
            },
            ReplayAssertion {
                id: "failure-record".into(),
                path: vec!["errors".into()],
                equals: json!(usize::from(profile == "exhausted")),
            },
            ReplayAssertion {
                id: "cancel-record".into(),
                path: vec!["interruptions".into()],
                equals: json!(usize::from(profile == "cancel")),
            },
            ReplayAssertion {
                id: "logical-turn".into(),
                path: vec!["turn_response_message_id".into()],
                equals: json!("clock-assistant"),
            },
        ];
        let label = format!("retry-clock-{profile}");
        let case = read_runtime_capture(&directory, &label, assertions)
            .await
            .unwrap();
        let waits: Vec<_> = case
            .records
            .iter()
            .filter(|r| r.payload["operation"] == "runtime.retry-wait")
            .collect();
        assert_eq!(waits.len(), if profile == "tool-budget" { 2 } else { 1 });
        if profile == "tool-budget" {
            assert_eq!(waits[0].payload["input"]["attempt"], 1);
            assert_eq!(waits[1].payload["input"]["attempt"], 1);
            assert!(
                waits[1].payload["input"]["request_sequence"]
                    .as_i64()
                    .unwrap()
                    > waits[0].payload["input"]["request_sequence"]
                        .as_i64()
                        .unwrap()
            );
        }
        if profile == "fallback" {
            assert_eq!(models.lock().unwrap().last().unwrap(), "fixture-fallback");
            assert_eq!(case.initial.retry_models[0].model, "fixture-fallback");
        }
        save_evidence(&label, &case, root.path()).await;
        save_capture_evidence(&case, &directory).await;
        for _ in 0..10 {
            let (first, second) = tokio::join!(run_case(&case), run_case(&case));
            for report in [first, second] {
                assert_eq!(report.status, "passed", "{profile}: {report:?}");
            }
        }
        let mut wrong = case.clone();
        wrong.assertions[0].equals = json!("interrupted");
        assert_eq!(run_case(&wrong).await.status, "assertion_failed");
        let mut changed = case.clone();
        let wait = changed
            .records
            .iter_mut()
            .find(|r| r.payload["operation"] == "runtime.retry-wait")
            .unwrap();
        wait.payload["input"]["delay_ms"] = json!(26);
        assert_eq!(run_case(&changed).await.status, "runner_failed");
        let mut missing = case.clone();
        missing
            .schedule
            .retain(|step| step.request.as_deref() != Some(&waits[0].correlation));
        let mut previous = None;
        for step in &mut missing.schedule {
            step.after = previous.into_iter().collect();
            previous = Some(step.step.clone());
        }
        let report = run_case(&missing).await;
        assert!(matches!(
            report.code.as_deref(),
            Some("unscheduled-request" | "schedule-operation")
        ));
        if profile == "cancel" {
            let mut injected = case.clone();
            let outcome = case
                .records
                .iter()
                .find(|r| r.payload["output"]["cancelled"] == true)
                .unwrap();
            injected
                .schedule
                .iter_mut()
                .find(|s| s.record.as_deref() == Some(&outcome.record_id))
                .unwrap()
                .r#do = "resolve".into();
            let report = run_case(&injected).await;
            assert_eq!(report.code.as_deref(), Some("schedule-operation"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(effects.load(Ordering::SeqCst), expected_tools);
        if profile == "complete" {
            {
                let mut config = source.state().config.lock().await;
                config.approval_mode = ApprovalMode::Auto;
                config.flash_agents.tool_approval.enabled = true;
            }
            let result = RuntimeCapture::start(
                source.clone(),
                journal_root.path(),
                "recorded-turn",
                &"3".repeat(40),
                true,
            )
            .await;
            assert_eq!(result.err().unwrap().code, "capture-runtime-profile");
            {
                let mut config = source.state().config.lock().await;
                config.approval_mode = ApprovalMode::Off;
                config.flash_agents.tool_approval.enabled = false;
                let mut foreign = config.providers[0].clone();
                foreign.id = "foreign-provider".into();
                config.providers.push(foreign);
                config.model_retry.chat_queue.push(DefaultModelBinding {
                    provider_id: "foreign-provider".into(),
                    model: "fixture-model".into(),
                });
            }
            let result = RuntimeCapture::start(
                source.clone(),
                journal_root.path(),
                "recorded-turn",
                &"3".repeat(40),
                true,
            )
            .await;
            assert_eq!(result.err().unwrap().code, "capture-retry-provider");
        }
        server.abort();
    }
}

#[tokio::test]
async fn controller_records_approval_allow_deny_and_duplicate_replies() {
    for (approved, duplicate, early, incomplete, unsupported_reply) in [
        (true, false, false, false, false),
        (false, false, false, false, false),
        (true, true, true, false, false),
        (true, false, false, true, false),
        (true, false, false, false, true),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(move || {
            let count = count.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    responses_wire(if count.fetch_add(1, Ordering::SeqCst) == 1 {
                        Some("call_fixed")
                    } else {
                        None
                    }),
                )
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        let mut settings = config(&origin, true, 0);
        settings.multi_agent_v2.enabled = false;
        settings.approval_mode = ApprovalMode::Manual;
        let source = runtime(
            settings,
            effects.clone(),
            root.path(),
            workspace.path().to_str().unwrap(),
        )
        .await;
        let entered_effect = Arc::new(tokio::sync::Notify::new());
        let release_effect = Arc::new(tokio::sync::Notify::new());
        if duplicate {
            let echo = Echo(effects.clone());
            let entered = entered_effect.clone();
            let release = release_effect.clone();
            let count = effects.clone();
            *source.state().tool_server.lock().await = RuntimeToolRegistry::new()
                .dynamic_tool(openagent_runtime::RuntimeDynamicTool::new(
                    "echo",
                    echo.description(),
                    echo.parameters(),
                    move |_, _| {
                        let entered = entered.clone();
                        let release = release.clone();
                        let count = count.clone();
                        Box::pin(async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            entered.notify_one();
                            release.notified().await;
                            Ok(rig::tool::ToolOutput::text("tool-effect"))
                        })
                    },
                ))
                .run();
        }
        source.facade().submit_agent_input(request()).await.unwrap();
        let tip = source
            .facade()
            .active_branch_tip("recorded-turn".into())
            .await
            .unwrap()
            .unwrap();
        source
            .facade()
            .create_branch(
                "approval-branch".into(),
                "recorded-turn".into(),
                None,
                Some(tip.clone()),
                None,
            )
            .await
            .unwrap();
        source
            .facade()
            .set_branch_head("approval-branch".into(), tip.clone())
            .await
            .unwrap();
        let journal_root = tempfile::tempdir().unwrap();
        let capture = RuntimeCapture::start(
            source.clone(),
            journal_root.path(),
            "recorded-turn",
            &"4".repeat(40),
            true,
        )
        .await
        .unwrap();
        let directory = capture.directory().to_owned();
        let mut events = source.subscribe();
        let mut input = request();
        input.parent_checkpoint_id = Some(tip);
        input.branch_id = Some("approval-branch".into());
        input.user_message_id = Some("approval-user".into());
        input.assistant_message_id = Some("approval-assistant".into());
        let facade = source.facade();
        let mut initial = tokio::spawn(async move { facade.submit_agent_input(input).await });
        let interrupt_id = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.name == "chat-user-input-request" {
                    break event.payload["request_id"].as_str().unwrap().to_owned();
                }
            }
        })
        .await
        .unwrap();
        if !early {
            (&mut initial).await.unwrap().unwrap();
        }
        let response = openagent_protocol::ResumeInterruptRequest {
            conv_id: "recorded-turn".into(),
            interrupt_id,
            response: json!({"values":{"approved":approved}}).to_string(),
            branch_id: Some("approval-branch".into()),
            assistant_message_id: "approval-resumed".into(),
            model_binding: None,
        };
        if unsupported_reply {
            let mut invalid = response.clone();
            invalid.response = json!({"access_token":"NEVER_RECORD_RESUME_SECRET"}).to_string();
            // The canonical command treats a missing approval value as denial;
            // recorder rejection must preserve that ordinary command result.
            source.facade().resume_interrupt(invalid).await.unwrap();
            assert_eq!(
                capture.status().failure.as_deref(),
                Some("approval-response")
            );
            assert!(capture.finish().await.is_err());
            assert!(!directory.join("runtime-finalized.json").exists());
            let journal = tokio::fs::read(directory.join("records.jsonl"))
                .await
                .unwrap();
            assert!(!String::from_utf8_lossy(&journal).contains("NEVER_RECORD_RESUME_SECRET"));
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            server.abort();
            continue;
        }
        if incomplete {
            assert_eq!(
                capture.finish().await.unwrap_err().code,
                "capture-terminal-not-committed"
            );
            assert!(!directory.join("runtime-finalized.json").exists());
            assert!(
                read_runtime_capture(&directory, "incomplete-approval", vec![])
                    .await
                    .is_err()
            );
            // Failed observation must not prevent the user's ordinary recovery.
            source.facade().resume_interrupt(response).await.unwrap();
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            server.abort();
            continue;
        }
        let facade = source.facade();
        let first_input = response.clone();
        let first = tokio::spawn(async move { facade.resume_interrupt(first_input).await });
        let second = if duplicate {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                entered_effect.notified(),
            )
            .await
            .unwrap();
            let facade = source.facade();
            Some(tokio::spawn(async move {
                facade.resume_interrupt(response).await
            }))
        } else {
            None
        };
        if duplicate {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while capture.control_status().resume_waits == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            release_effect.notify_one();
        }
        first.await.unwrap().unwrap();
        if let Some(second) = second {
            assert!(second.await.unwrap().is_err());
        }
        if early {
            initial.await.unwrap().unwrap();
        }
        capture.finish().await.unwrap();
        let label = if duplicate {
            "approval-queued-duplicate"
        } else if approved {
            "approval-allow"
        } else {
            "approval-deny"
        };
        let feedback = if approved {
            "tool-effect"
        } else {
            "Tool 'echo' was denied by the user; it was not executed."
        };
        let assertions = vec![
            ReplayAssertion {
                id: "terminal".into(),
                path: vec!["phase".into()],
                equals: json!("final_completed"),
            },
            ReplayAssertion {
                id: "single-paired-call".into(),
                path: vec!["paired_tool_results".into()],
                equals: json!(true),
            },
            ReplayAssertion {
                id: "one-result".into(),
                path: vec!["tool_result_count".into()],
                equals: json!(1),
            },
            ReplayAssertion {
                id: "actual-approval-feedback".into(),
                path: vec![
                    "tool_results".into(),
                    "0".into(),
                    "content".into(),
                    "0".into(),
                    "text".into(),
                ],
                equals: json!(feedback),
            },
            ReplayAssertion {
                id: "preserved-turn-response".into(),
                path: vec!["turn_response_message_id".into()],
                equals: json!("approval-assistant"),
            },
        ];
        let case = read_runtime_capture(&directory, label, assertions)
            .await
            .unwrap();
        assert_eq!(case.target_version, 4);
        assert!(case.initial.effects.is_empty());
        assert_eq!(
            case.records
                .iter()
                .filter(|r| r.payload["operation"] == "tool.effect")
                .count(),
            usize::from(approved)
        );
        if duplicate {
            assert!(
                case.records
                    .iter()
                    .any(|r| r.payload["event"] == "runtime.resume-waiting"),
                "early responses must actually wait for the existing run guard"
            );
            assert_eq!(
                case.records
                    .iter()
                    .filter(|r| r.kind == "request.reject" && r.payload.get("error").is_some())
                    .count(),
                1
            );
        }
        save_evidence(label, &case, root.path()).await;
        save_capture_evidence(&case, &directory).await;
        for _ in 0..20 {
            let report = run_case(&case).await;
            assert_eq!(report.status, "passed", "{report:?}");
        }
        assert_eq!(effects.load(Ordering::SeqCst), usize::from(approved));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let mut wrong = case.clone();
        wrong.assertions.last_mut().unwrap().equals = json!("approval-resumed");
        assert_eq!(run_case(&wrong).await.status, "assertion_failed");
        server.abort();
    }
}

#[tokio::test]
async fn controller_records_batched_approvals_without_reusing_a_resolved_reply() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(move || {
        let count = count.clone();
        async move {
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                if count.fetch_add(1, Ordering::SeqCst) == 1 {
                    responses_batch_wire()
                } else {
                    responses_wire(None)
                },
            )
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let mut settings = config(&origin, true, 0);
    settings.multi_agent_v2.enabled = false;
    settings.approval_mode = ApprovalMode::Manual;
    let source = runtime(
        settings,
        effects.clone(),
        root.path(),
        workspace.path().to_str().unwrap(),
    )
    .await;
    source.facade().submit_agent_input(request()).await.unwrap();
    let tip = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    let journal_root = tempfile::tempdir().unwrap();
    let capture = RuntimeCapture::start(
        source.clone(),
        journal_root.path(),
        "recorded-turn",
        &"4".repeat(40),
        true,
    )
    .await
    .unwrap();
    let directory = capture.directory().to_owned();
    let mut input = request();
    input.parent_checkpoint_id = Some(tip);
    input.user_message_id = Some("batch-user".into());
    input.assistant_message_id = Some("batch-assistant".into());
    source.facade().submit_agent_input(input).await.unwrap();
    let reply =
        |id: &str, approved: bool, assistant: &str| openagent_protocol::ResumeInterruptRequest {
            conv_id: "recorded-turn".into(),
            interrupt_id: id.into(),
            response: json!({"values":{"approved":approved}}).to_string(),
            branch_id: None,
            assistant_message_id: assistant.into(),
            model_binding: None,
        };
    source
        .facade()
        .resume_interrupt(reply("fc_second", true, "batch-first-resumed"))
        .await
        .unwrap();
    assert!(
        !source
            .state()
            .conversation_run_locks
            .is_active("recorded-turn")
            .await
    );
    let checkpoint = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    let checkpoints = source
        .facade()
        .renderable_checkpoints("recorded-turn".into())
        .await
        .unwrap();
    let intermediate = checkpoints
        .iter()
        .find(|checkpoint_data| checkpoint_data.meta.checkpoint_id == checkpoint)
        .unwrap();
    assert_eq!(intermediate.data.phase, Some(CheckpointPhase::Interrupted));
    assert_eq!(
        intermediate
            .data
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|c| matches!(c, SerializableContent::ToolResult { .. }))
            .count(),
        1
    );
    assert!(source
        .facade()
        .resume_interrupt(reply("fc_second", true, "batch-duplicate-resumed"))
        .await
        .is_err());
    source
        .facade()
        .resume_interrupt(reply("fc_fixed", false, "batch-final-resumed"))
        .await
        .unwrap();
    capture.finish().await.unwrap();
    let assertions = vec![
        ReplayAssertion {
            id: "terminal".into(),
            path: vec!["phase".into()],
            equals: json!("final_completed"),
        },
        ReplayAssertion {
            id: "paired".into(),
            path: vec!["paired_tool_results".into()],
            equals: json!(true),
        },
        ReplayAssertion {
            id: "exact-result-count".into(),
            path: vec!["tool_result_count".into()],
            equals: json!(2),
        },
        ReplayAssertion {
            id: "allowed-call-identity".into(),
            path: vec!["tool_results".into(), "0".into(), "tool_use_id".into()],
            equals: json!("fc_second"),
        },
        ReplayAssertion {
            id: "allowed-feedback".into(),
            path: vec![
                "tool_results".into(),
                "0".into(),
                "content".into(),
                "0".into(),
                "text".into(),
            ],
            equals: json!("second-effect"),
        },
        ReplayAssertion {
            id: "denied-call-identity".into(),
            path: vec!["tool_results".into(), "1".into(), "tool_use_id".into()],
            equals: json!("fc_fixed"),
        },
        ReplayAssertion {
            id: "denied-feedback".into(),
            path: vec![
                "tool_results".into(),
                "1".into(),
                "content".into(),
                "0".into(),
                "text".into(),
            ],
            equals: json!("Tool 'echo' was denied by the user; it was not executed."),
        },
        ReplayAssertion {
            id: "logical-turn".into(),
            path: vec!["turn_response_message_id".into()],
            equals: json!("batch-assistant"),
        },
    ];
    let case = read_runtime_capture(
        &directory,
        "approval-batch-allow-deny-duplicate",
        assertions,
    )
    .await
    .unwrap();
    save_evidence(&case.id, &case, root.path()).await;
    save_capture_evidence(&case, &directory).await;
    for _ in 0..20 {
        let report = run_case(&case).await;
        assert_eq!(report.status, "passed", "{report:?}");
    }
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let mut wrong = case.clone();
    let action = wrong
        .records
        .iter_mut()
        .find(|record| record.payload["operation"] == "agent.resume_interrupt")
        .unwrap();
    action.payload["request"]["response"] = json!(json!({"values":{"approved":false}}).to_string());
    assert_ne!(run_case(&wrong).await.status, "passed");
    server.abort();
}

#[tokio::test]
async fn controller_records_classifier_model_io_instead_of_injecting_approval_decisions() {
    for decision in ["allow", "deny", "manual_review"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let classifier_calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let classifiers = classifier_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let count = count.clone(); let classifiers = classifiers.clone();
            async move {
                if body["model"] == "fixture-approval" {
                    classifiers.fetch_add(1, Ordering::SeqCst);
                    let item = json!({"id":"fc_approval","type":"function_call","call_id":"classifier_call","name":"submit","arguments":json!({"decision":decision,"reason":"fixture policy"}).to_string(),"status":"completed"});
                    return ([(axum::http::header::CONTENT_TYPE,"application/json")],
                        json!({"id":"resp_classifier","object":"response","created_at":0,"model":"fixture-approval","status":"completed","output":[item],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5},"tools":[]}).to_string());
                }
                ([(axum::http::header::CONTENT_TYPE,"text/event-stream")],
                    responses_wire(if count.fetch_add(1, Ordering::SeqCst) == 1 { Some("call_fixed") } else { None }))
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        let mut settings = config(&origin, true, 0);
        settings.multi_agent_v2.enabled = false;
        settings.approval_mode = ApprovalMode::Auto;
        settings.flash_agents.tool_approval.enabled = true;
        settings.flash_agents.tool_approval.prompt = "fixture policy".into();
        settings.providers[0].models.push("fixture-approval".into());
        settings.defaults.flash_model.model = "fixture-approval".into();
        let source = runtime(
            settings,
            effects.clone(),
            root.path(),
            workspace.path().to_str().unwrap(),
        )
        .await;
        source.facade().submit_agent_input(request()).await.unwrap();
        let tip = source
            .facade()
            .active_branch_tip("recorded-turn".into())
            .await
            .unwrap()
            .unwrap();
        let journal_root = tempfile::tempdir().unwrap();
        let capture = RuntimeCapture::start(
            source.clone(),
            journal_root.path(),
            "recorded-turn",
            &"5".repeat(40),
            true,
        )
        .await
        .unwrap();
        let directory = capture.directory().to_owned();
        let mut input = request();
        input.parent_checkpoint_id = Some(tip);
        input.user_message_id = Some("classifier-user".into());
        input.assistant_message_id = Some("classifier-assistant".into());
        source.facade().submit_agent_input(input).await.unwrap();
        if decision == "manual_review" {
            let checkpoints = source
                .facade()
                .renderable_checkpoints("recorded-turn".into())
                .await
                .unwrap();
            let tip = source
                .facade()
                .active_branch_tip("recorded-turn".into())
                .await
                .unwrap()
                .unwrap();
            let checkpoint = checkpoints
                .iter()
                .find(|c| c.meta.checkpoint_id == tip)
                .unwrap();
            assert_eq!(checkpoint.data.phase, Some(CheckpointPhase::Interrupted));
            let interrupt_id = checkpoint
                .data
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .find_map(|content| match content {
                    SerializableContent::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .unwrap();
            source
                .facade()
                .resume_interrupt(openagent_protocol::ResumeInterruptRequest {
                    conv_id: "recorded-turn".into(),
                    interrupt_id,
                    response: json!({"values":{"approved":true}}).to_string(),
                    branch_id: None,
                    assistant_message_id: "classifier-resumed".into(),
                    model_binding: None,
                })
                .await
                .unwrap();
        }
        capture.finish().await.unwrap();
        let label = format!("approval-classifier-{decision}");
        let assertions = vec![
            ReplayAssertion {
                id: "terminal".into(),
                path: vec!["phase".into()],
                equals: json!("final_completed"),
            },
            ReplayAssertion {
                id: "paired-calls".into(),
                path: vec!["paired_tool_results".into()],
                equals: json!(true),
            },
            ReplayAssertion {
                id: "one-result".into(),
                path: vec!["tool_result_count".into()],
                equals: json!(1),
            },
            ReplayAssertion {
                id: "preserved-turn".into(),
                path: vec!["turn_response_message_id".into()],
                equals: json!("classifier-assistant"),
            },
        ];
        let case = read_runtime_capture(&directory, &label, assertions)
            .await
            .unwrap();
        assert_eq!(
            case.initial
                .approvals
                .as_ref()
                .unwrap()
                .classifier_model
                .as_deref(),
            Some("fixture-approval")
        );
        assert_eq!(classifier_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            case.records
                .iter()
                .filter(|record| record.payload["operation"] == "model.http"
                    && serde_json::from_str::<serde_json::Value>(
                        record.payload["input"]["body"].as_str().unwrap()
                    )
                    .unwrap()["model"]
                        == "fixture-approval")
                .count(),
            1
        );
        assert_eq!(
            case.records
                .iter()
                .filter(|r| r.payload["operation"] == "tool.effect")
                .count(),
            usize::from(decision != "deny")
        );
        save_evidence(&label, &case, root.path()).await;
        save_capture_evidence(&case, &directory).await;
        for _ in 0..20 {
            let report = run_case(&case).await;
            assert_eq!(report.status, "passed", "{report:?}");
        }
        assert_eq!(
            effects.load(Ordering::SeqCst),
            usize::from(decision != "deny")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(classifier_calls.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

#[tokio::test]
async fn controller_records_execution_errors_and_refusals_without_live_effects_on_replay() {
    for refused in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(move || {
            let count = count.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    responses_wire(if count.fetch_add(1, Ordering::SeqCst) == 1 {
                        Some("call_fixed")
                    } else {
                        None
                    }),
                )
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        let mut settings = config(&origin, true, 0);
        settings.multi_agent_v2.enabled = false;
        let source = runtime(
            settings,
            effects.clone(),
            root.path(),
            workspace.path().to_str().unwrap(),
        )
        .await;
        let effect_count = effects.clone();
        let echo = Echo(effects.clone());
        *source.state().tool_server.lock().await = RuntimeToolRegistry::new()
            .dynamic_tool(openagent_runtime::RuntimeDynamicTool::new(
                "echo",
                echo.description(),
                echo.parameters(),
                move |_, _| {
                    let count = effect_count.clone();
                    Box::pin(async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        let error = if refused {
                            rig::tool::ToolExecutionError::refused("fixture refusal")
                        } else {
                            rig::tool::ToolExecutionError::network("fixture network failure")
                        };
                        Err(error
                            .with_code("fixture-error")
                            .with_http_status(503)
                            .with_retryable(false)
                            .with_model_output(rig::tool::ToolOutput::json(
                                json!({"diagnostic":"fixture failure","recovery":"correct input"}),
                            )))
                    })
                },
            ))
            .run();
        source.facade().submit_agent_input(request()).await.unwrap();
        let tip = source
            .facade()
            .active_branch_tip("recorded-turn".into())
            .await
            .unwrap()
            .unwrap();
        let journal_root = tempfile::tempdir().unwrap();
        let capture = RuntimeCapture::start(
            source.clone(),
            journal_root.path(),
            "recorded-turn",
            &"3".repeat(40),
            true,
        )
        .await
        .unwrap();
        let directory = capture.directory().to_owned();
        let mut input = request();
        input.parent_checkpoint_id = Some(tip);
        input.user_message_id = Some("error-user".into());
        input.assistant_message_id = Some("error-assistant".into());
        source.facade().submit_agent_input(input).await.unwrap();
        capture.finish().await.unwrap();
        let assertions = vec![
            ReplayAssertion {
                id: "terminal".into(),
                path: vec!["phase".into()],
                equals: json!("final_completed"),
            },
            ReplayAssertion {
                id: "paired".into(),
                path: vec!["paired_tool_results".into()],
                equals: json!(true),
            },
            ReplayAssertion {
                id: "typed-error-feedback".into(),
                path: vec![
                    "tool_results".into(),
                    "0".into(),
                    "content".into(),
                    "0".into(),
                ],
                equals: json!({"type":"json","value":{"diagnostic":"fixture failure","recovery":"correct input"}}),
            },
        ];
        let case = read_runtime_capture(
            &directory,
            if refused {
                "controller-refusal"
            } else {
                "controller-tool-error"
            },
            assertions,
        )
        .await
        .unwrap();
        let begin = case
            .records
            .iter()
            .find(|r| r.payload["operation"] == "tool.effect")
            .unwrap();
        let outcome = case
            .records
            .iter()
            .find(|r| r.kind == "request.resolve" && r.correlation == begin.correlation)
            .unwrap();
        assert_eq!(
            outcome.payload["output"]["status"],
            json!(if refused { "refused" } else { "error" })
        );
        save_evidence(
            if refused {
                "controller-refusal"
            } else {
                "controller-tool-error"
            },
            &case,
            root.path(),
        )
        .await;
        save_capture_evidence(&case, &directory).await;
        for _ in 0..20 {
            let report = run_case(&case).await;
            assert_eq!(report.status, "passed", "{report:?}");
        }
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        server.abort();
    }
}

#[tokio::test]
async fn controller_automatically_records_tool_outcomes_across_protocol_and_http_retries() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(move || {
        let count = count.clone();
        async move {
            let index = count.fetch_add(1, Ordering::SeqCst);
            if index == 3 {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    "{\"error\":\"temporary\"}".into(),
                );
            }
            let wire = match index {
                1 => responses_wire(Some("   ")),
                2 => responses_wire(Some("call_fixed")),
                _ => responses_wire(None),
            };
            (
                axum::http::StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                wire,
            )
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let mut settings = config(&origin, true, 1);
    settings.multi_agent_v2.enabled = false;
    let source = runtime(
        settings,
        effects.clone(),
        root.path(),
        workspace.path().to_str().unwrap(),
    )
    .await;
    source.facade().submit_agent_input(request()).await.unwrap();
    let tip = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    let journal_root = tempfile::tempdir().unwrap();
    let capture = RuntimeCapture::start(
        source.clone(),
        journal_root.path(),
        "recorded-turn",
        &"2".repeat(40),
        true,
    )
    .await
    .unwrap();
    let directory = capture.directory().to_owned();
    let mut input = request();
    input.parent_checkpoint_id = Some(tip);
    input.user_message_id = Some("captured-tool-user".into());
    input.assistant_message_id = Some("captured-tool-assistant".into());
    source.facade().submit_agent_input(input).await.unwrap();
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "invalid identity and later HTTP retry cannot repeat the effect"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    let manifest = capture.finish().await.unwrap();
    assert_eq!(manifest.target_version, 3);
    let assertions = vec![
        ReplayAssertion {
            id: "terminal".into(),
            path: vec!["phase".into()],
            equals: json!("final_completed"),
        },
        ReplayAssertion {
            id: "text".into(),
            path: vec!["assistant_text".into()],
            equals: json!("hellohello"),
        },
        ReplayAssertion {
            id: "one-call".into(),
            path: vec!["tool_call_count".into()],
            equals: json!(1),
        },
        ReplayAssertion {
            id: "one-result".into(),
            path: vec!["tool_result_count".into()],
            equals: json!(1),
        },
        ReplayAssertion {
            id: "pair".into(),
            path: vec!["paired_tool_results".into()],
            equals: json!(true),
        },
        ReplayAssertion {
            id: "retained-retries".into(),
            path: vec!["retry_records".into()],
            equals: json!(2),
        },
        ReplayAssertion {
            id: "actual-effect-output".into(),
            path: vec![
                "tool_results".into(),
                "0".into(),
                "content".into(),
                "0".into(),
                "text".into(),
            ],
            equals: json!("tool-effect"),
        },
    ];
    let case = read_runtime_capture(&directory, "controller-tool-retries", assertions)
        .await
        .unwrap();
    assert!(
        case.initial.effects.is_empty(),
        "outcomes must come from observed records"
    );
    assert_eq!(
        case.records
            .iter()
            .filter(|r| r.payload["operation"] == "tool.effect")
            .count(),
        1
    );
    save_evidence("controller-tool-retries", &case, root.path()).await;
    save_capture_evidence(&case, &directory).await;
    for _ in 0..20 {
        let report = run_case(&case).await;
        assert_eq!(report.status, "passed", "{report:?}");
    }
    let mut wrong = case.clone();
    wrong.assertions[0].equals = json!("final_cancelled");
    let report = run_case(&wrong).await;
    assert_eq!(report.status, "assertion_failed", "{report:?}");
    let mut forbidden = case.clone();
    forbidden.initial.tools[0].name = "exec_command".into();
    assert_eq!(run_case(&forbidden).await.status, "unsupported");
    let mut unmatched = case.clone();
    unmatched
        .records
        .iter_mut()
        .find(|r| r.payload["operation"] == "tool.effect")
        .unwrap()
        .payload["input"]["arguments"]["value"] = json!("different");
    let report = run_case(&unmatched).await;
    assert_eq!(report.status, "runner_failed");
    assert_eq!(report.code.as_deref(), Some("tool-effect-request-mismatch"));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        5,
        "all offline runs leave the live sentinel untouched"
    );
    server.abort();
}

#[tokio::test]
async fn controller_observes_real_input_and_restores_the_selected_nonlatest_durable_anchor() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let router = axum::Router::new().route(
        "/api/chat",
        axum::routing::post(move || {
            let count = count.clone();
            async move {
                let index = count.fetch_add(1, Ordering::SeqCst);
                (
                    [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
                    ndjson(
                        match index {
                            0 => "seed",
                            1 => "distractor",
                            _ => "captured",
                        },
                        true,
                    ),
                )
            }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let source = runtime(
        config(&origin, false, 0),
        Arc::new(AtomicUsize::new(0)),
        root.path(),
        workspace.path().to_str().unwrap(),
    )
    .await;
    *source.state().tool_server.lock().await = RuntimeToolRegistry::new().run();
    source.state().config.lock().await.multi_agent_v2.enabled = false;
    source.facade().submit_agent_input(request()).await.unwrap();
    let selected = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    source
        .facade()
        .create_branch(
            "selected-branch".into(),
            "recorded-turn".into(),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    source
        .facade()
        .set_branch_head("selected-branch".into(), selected.clone())
        .await
        .unwrap();
    let mut sibling = request();
    sibling.text = "Different root branch".into();
    sibling.user_message_id = Some("sibling-input".into());
    sibling.assistant_message_id = Some("sibling-output".into());
    source.facade().submit_agent_input(sibling).await.unwrap();
    let unselected = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(unselected, selected);
    source
        .facade()
        .set_active_branch_tip("recorded-turn".into(), selected.clone())
        .await
        .unwrap();
    let journals = tempfile::tempdir().unwrap();
    let capture = RuntimeCapture::start(
        source.clone(),
        journals.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .unwrap();
    let directory = capture.directory().to_owned();
    let mut input = request();
    input.parent_checkpoint_id = Some(selected.clone());
    input.branch_id = Some("selected-branch".into());
    input.user_message_id = Some("captured-input".into());
    input.assistant_message_id = Some("captured-output".into());
    source
        .facade()
        .submit_agent_input(input.clone())
        .await
        .unwrap();
    assert!(capture.status().failure.is_none(), "{:?}", capture.status());
    assert!(capture.finish().await.unwrap().runtime_replayable);
    let assertions = vec![
        ReplayAssertion {
            id: "phase".into(),
            path: vec!["phase".into()],
            equals: json!("final_completed"),
        },
        ReplayAssertion {
            id: "selected-context".into(),
            path: vec!["assistant_text".into()],
            equals: json!("seedcaptured"),
        },
        ReplayAssertion {
            id: "ids".into(),
            path: vec!["unique_message_ids".into()],
            equals: json!(true),
        },
    ];
    let case = read_runtime_capture(&directory, "actual-anchored-input", assertions)
        .await
        .unwrap();
    assert_eq!(case.target_version, 2);
    let anchor = case.initial.anchor.as_ref().unwrap();
    assert_eq!(anchor.active_tip, selected);
    assert!(anchor
        .checkpoints
        .iter()
        .any(|checkpoint| checkpoint.meta.checkpoint_id == unselected));
    let actual: RuntimeAction = serde_json::from_value(
        case.records
            .iter()
            .find(|record| record.kind == "action")
            .unwrap()
            .payload
            .clone(),
    )
    .unwrap();
    let RuntimeAction::Submit { input: actual } = actual else {
        panic!("actual submission")
    };
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(input).unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    for _ in 0..20 {
        let report = run_case(&case).await;
        assert_eq!(report.status, "passed", "{report:?}");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "offline candidate never contacts source"
    );
    save_evidence("controller-anchor", &case, root.path()).await;
    if let Some(root) = std::env::var_os("OPENAGENT_FAULT_TEST_ARTIFACT_ROOT") {
        let archive = tempfile::tempdir_in(root).unwrap().keep();
        for name in [
            "manifest.json",
            "records.jsonl",
            "finalized.json",
            "initial.json",
            "runtime-manifest.json",
            "runtime-finalized.json",
        ] {
            tokio::fs::copy(directory.join(name), archive.join(name))
                .await
                .unwrap();
        }
        tokio::fs::write(
            archive.join("assertions.json"),
            serde_json::to_vec_pretty(&case.assertions).unwrap(),
        )
        .await
        .unwrap();
    }
    let private_root = tempfile::tempdir().unwrap();
    assert!(RuntimeCapture::start(
        source.clone(),
        private_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        false
    )
    .await
    .is_err());
    assert!(tokio::fs::read_dir(private_root.path())
        .await
        .unwrap()
        .next_entry()
        .await
        .unwrap()
        .is_none());
    let guard = source
        .state()
        .conversation_run_locks
        .try_acquire("recorded-turn")
        .await
        .unwrap();
    assert!(RuntimeCapture::start(
        source.clone(),
        private_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true
    )
    .await
    .is_err());
    drop(guard);
    let empty_capture = RuntimeCapture::start(
        source.clone(),
        private_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .unwrap();
    let empty_directory = empty_capture.directory().to_owned();
    assert!(empty_capture.finish().await.is_err());
    assert!(
        !tokio::fs::try_exists(empty_directory.join("runtime-finalized.json"))
            .await
            .unwrap()
    );
    let owner = RuntimeCapture::start(
        source.clone(),
        private_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .unwrap();
    assert!(RuntimeCapture::start(
        source.clone(),
        private_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true
    )
    .await
    .is_err());
    let dropped_directory = owner.directory().to_owned();
    drop(owner);
    assert!(
        !tokio::fs::try_exists(dropped_directory.join("runtime-finalized.json"))
            .await
            .unwrap()
    );
    let mutated = RuntimeCapture::start(
        source.clone(),
        private_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .unwrap();
    let mutated_directory = mutated.directory().to_owned();
    let current = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    source
        .facade()
        .set_active_branch_tip("recorded-turn".into(), current.clone())
        .await
        .unwrap();
    assert_eq!(
        mutated.status().failure.as_deref(),
        Some("capture-tip-mutation")
    );
    let mut uncaptured = request();
    uncaptured.parent_checkpoint_id = Some(current);
    uncaptured.user_message_id = Some("after-invalidation-input".into());
    uncaptured.assistant_message_id = Some("after-invalidation-output".into());
    source
        .facade()
        .submit_agent_input(uncaptured)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(mutated.finish().await.is_err());
    assert!(
        !tokio::fs::try_exists(mutated_directory.join("runtime-finalized.json"))
            .await
            .unwrap()
    );
    let full_root = tempfile::tempdir().unwrap();
    source.state().config.lock().await.multi_agent_v2.enabled = true;
    assert!(RuntimeCapture::start(
        source.clone(),
        full_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .is_err());
    source.state().config.lock().await.multi_agent_v2.enabled = false;
    for index in 0..16 {
        tokio::fs::create_dir(full_root.path().join(index.to_string()))
            .await
            .unwrap();
    }
    assert!(RuntimeCapture::start(
        source.clone(),
        full_root.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .is_err());
    let mut foreign = case.clone();
    foreign.initial.anchor.as_mut().unwrap().checkpoints[0]
        .meta
        .thread_id = "foreign".into();
    assert_ne!(run_case(&foreign).await.status, "passed");
    let mut cyclic = case.clone();
    let cp = &mut cyclic.initial.anchor.as_mut().unwrap().checkpoints[0];
    cp.meta.parent_checkpoint_id = Some(cp.meta.checkpoint_id.clone());
    assert_ne!(run_case(&cyclic).await.status, "passed");
    let mut wrong = case.clone();
    wrong.initial.anchor.as_mut().unwrap().active_tip = unselected;
    assert_ne!(
        run_case(&wrong).await.status,
        "passed",
        "cannot substitute latest for selected"
    );
    let mut damaged = tokio::fs::read(directory.join("initial.json"))
        .await
        .unwrap();
    damaged[0] = b' ';
    tokio::fs::write(directory.join("initial.json"), damaged)
        .await
        .unwrap();
    assert!(
        read_runtime_capture(&directory, "changed-anchor", case.assertions)
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn controller_records_the_second_identical_delta_as_the_real_stop_gate() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let second = Arc::new(tokio::sync::Notify::new());
    let release_second = second.clone();
    let router = axum::Router::new().route(
        "/api/chat",
        axum::routing::post(move || {
            let count = count.clone();
            let second = release_second.clone();
            async move {
                let index = count.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    return axum::response::Response::builder()
                        .header(axum::http::header::CONTENT_TYPE, "application/x-ndjson")
                        .body(axum::body::Body::from(ndjson("seed", true)))
                        .unwrap();
                }
                let frames =
                    futures::stream::once(
                        async move { Ok::<_, Infallible>(ndjson("repeat", false)) },
                    );
                let rest = futures::stream::once(async move {
                    second.notified().await;
                    Ok::<_, Infallible>(ndjson("repeat", false))
                })
                .chain(futures::stream::pending());
                axum::response::Response::builder()
                    .header(axum::http::header::CONTENT_TYPE, "application/x-ndjson")
                    .body(axum::body::Body::from_stream(frames.chain(rest)))
                    .unwrap()
            }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let source = runtime(
        config(&origin, false, 0),
        Arc::new(AtomicUsize::new(0)),
        root.path(),
        workspace.path().to_str().unwrap(),
    )
    .await;
    *source.state().tool_server.lock().await = RuntimeToolRegistry::new().run();
    source.state().config.lock().await.multi_agent_v2.enabled = false;
    source.facade().submit_agent_input(request()).await.unwrap();
    let selected = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    let journals = tempfile::tempdir().unwrap();
    let capture = RuntimeCapture::start(
        source.clone(),
        journals.path(),
        "recorded-turn",
        &"1".repeat(40),
        true,
    )
    .await
    .unwrap();
    let directory = capture.directory().to_owned();
    let mut input = request();
    input.parent_checkpoint_id = Some(selected);
    input.user_message_id = Some("stop-input".into());
    input.assistant_message_id = Some("stop-output".into());
    let mut events = source.subscribe();
    let facade = source.facade();
    let run = tokio::spawn(async move { facade.submit_agent_input(input).await });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let mut repeats = 0;
        while repeats < 2 {
            let event = events.recv().await.unwrap();
            if event.name == "chat-chunk" && event.payload["text"] == "repeat" {
                repeats += 1;
                if repeats == 1 {
                    second.notify_one();
                }
            }
        }
    })
    .await
    .unwrap();
    source
        .facade()
        .cancel_conversation("recorded-turn".into())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(capture.status().failure.is_none(), "{:?}", capture.status());
    assert!(capture.finish().await.unwrap().runtime_replayable);
    let case = read_runtime_capture(
        &directory,
        "stop-on-second-identical-delta",
        vec![
            ReplayAssertion {
                id: "phase".into(),
                path: vec!["phase".into()],
                equals: json!("final_cancelled"),
            },
            ReplayAssertion {
                id: "both-deltas".into(),
                path: vec!["assistant_text".into()],
                equals: json!("seedrepeatrepeat"),
            },
            ReplayAssertion {
                id: "stop-notice".into(),
                path: vec!["interruptions".into()],
                equals: json!(1),
            },
        ],
    )
    .await
    .unwrap();
    let cancel = case
        .records
        .iter()
        .find(|record| record.payload["operation"] == "agent.cancel")
        .unwrap();
    assert_eq!(cancel.payload["after_event"]["occurrence"], 2);
    for _ in 0..20 {
        let report = run_case(&case).await;
        assert_eq!(report.status, "passed", "{report:?}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    save_evidence("controller-stop-occurrence", &case, root.path()).await;
    if let Some(root) = std::env::var_os("OPENAGENT_FAULT_TEST_ARTIFACT_ROOT") {
        let archive = tempfile::tempdir_in(root).unwrap().keep();
        for name in [
            "manifest.json",
            "records.jsonl",
            "finalized.json",
            "initial.json",
            "runtime-manifest.json",
            "runtime-finalized.json",
        ] {
            tokio::fs::copy(directory.join(name), archive.join(name))
                .await
                .unwrap();
        }
        tokio::fs::write(
            archive.join("assertions.json"),
            serde_json::to_vec_pretty(&case.assertions).unwrap(),
        )
        .await
        .unwrap();
    }
    server.abort();
}
struct Echo(Arc<AtomicUsize>);
impl RuntimeTool for Echo {
    const NAME: &'static str = "echo";
    type Args = EchoArgs;
    type Output = String;
    type Error = Infallible;
    fn description(&self) -> String {
        "Return the value".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false})
    }
    async fn call(&self, _: &mut RuntimeToolContext, args: EchoArgs) -> Result<String, Infallible> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(args.value)
    }
}
fn config(base_url: &str, responses: bool, retry: usize) -> Config {
    let mut config = Config::default();
    config.providers = vec![ProviderConfig {
        id: "recorded-provider".into(),
        name: "Recorded provider".into(),
        provider: if responses { "openai" } else { "ollama" }.into(),
        api_key: "SENTINEL_AUTH_MUST_NOT_BE_RECORDED".into(),
        base_url: base_url.into(),
        openai_api_mode: OpenAiApiMode::Responses,
        enabled: true,
        models: vec!["fixture-model".into()],
        model_context_compaction_thresholds: Default::default(),
        model_reasoning_efforts: Default::default(),
        model_reasoning_effort_enabled: Default::default(),
        model_vision_enabled: Default::default(),
    }];
    let binding = DefaultModelBinding {
        provider_id: "recorded-provider".into(),
        model: "fixture-model".into(),
    };
    config.defaults.chat_model = binding.clone();
    config.defaults.flash_model = binding;
    config.approval_mode = ApprovalMode::Off;
    config.context_compaction_enabled = false;
    config.memory_retrieval_enabled = false;
    config.flash_agents.title.enabled = false;
    config.flash_agents.memory.enabled = false;
    config.flash_agents.suggestions.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;
    config.model_retry.retry_count = retry;
    config.model_retry.retry_delay_ms = 0;
    config.model_retry.chat_queue.clear();
    config
}
fn request() -> AgentInputRequest {
    AgentInputRequest {
        conv_id: "recorded-turn".into(),
        text: "Return hello".into(),
        parent_checkpoint_id: None,
        branch_id: None,
        attachments: Vec::new(),
        contexts: Vec::new(),
        model_binding: None,
        user_message_id: Some("input-1".into()),
        assistant_message_id: Some("output-1".into()),
    }
}
async fn runtime(
    config: Config,
    effects: Arc<AtomicUsize>,
    root: &std::path::Path,
    workspace: &str,
) -> Arc<OpenAgentRuntime> {
    let runtime = OpenAgentRuntime::builder(config)
        .tool_servers(
            RuntimeToolRegistry::new().tool(Echo(effects)).run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(workspace)
        .sqlite_store(root)
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: "recorded-turn".into(),
            title: "Fault replay".into(),
            workspace: workspace.into(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    runtime
}
async fn wait_observed(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !predicate() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recorded causal gate");
}
async fn release(session: &ModelIoSession, record: &Record) {
    match record.kind.as_str() {
        "request.begin" => wait_observed(|| session.has_issued(&record.correlation)).await,
        "request.resolve" | "request.reject" => session.release(record).unwrap(),
        "event.deliver"
            if record.payload["event"]
                .as_str()
                .is_some_and(|e| e.starts_with("model.http.")) =>
        {
            if record.payload["event"] == "model.http.abandoned" {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        match session.deliver(record) {
                            Ok(()) => break,
                            Err(error) if error.code == "http-consumer-still-open" => {
                                tokio::task::yield_now().await
                            }
                            Err(error) => panic!("{}", error.code),
                        }
                    }
                })
                .await
                .unwrap();
            } else {
                session.deliver(record).unwrap();
            }
        }
        _ => {}
    }
    session.check(false).unwrap();
}
async fn assert_persisted(
    runtime: &Arc<OpenAgentRuntime>,
    phase: CheckpointPhase,
    partial: &str,
    interrupted: bool,
) {
    let checkpoints = runtime
        .facade()
        .renderable_checkpoints("recorded-turn".into())
        .await
        .unwrap();
    let tip = runtime
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    let checkpoint = checkpoints
        .iter()
        .find(|c| c.meta.checkpoint_id == tip)
        .expect("selected durable tip");
    assert_eq!(checkpoint.data.phase, Some(phase));
    let value = serde_json::to_value(&checkpoint.data).unwrap();
    let serialized = value.to_string();
    assert!(
        serialized.contains(partial),
        "partial/final response survives persistence"
    );
    let notices = checkpoint
        .data
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|item| matches!(item, SerializableContent::RuntimeInterrupted { .. }))
        .count();
    assert_eq!(notices, usize::from(interrupted));
    assert!(
        !runtime
            .state()
            .conversation_run_locks
            .is_active("recorded-turn")
            .await
    );
}
fn ndjson(text: &str, done: bool) -> String {
    format!(
        "{}\n",
        json!({"model":"fixture-model","created_at":"2026-10-09T00:00:00Z","message":{"role":"assistant","content":text},"done":done,"done_reason":if done {Some("stop")} else {None},"prompt_eval_count":3,"eval_count":2})
    )
}

// Explicit task-owned diagnostic output for CLI and read-only checkpoint
// qualification. Routine tests keep all state in self-cleaning temp dirs.
async fn save_evidence(label: &str, case: &ReplayCase, store: &std::path::Path) {
    let Some(root) = std::env::var_os("OPENAGENT_FAULT_TEST_ARTIFACT_ROOT") else {
        return;
    };
    let directory = tempfile::tempdir_in(root)
        .expect("task-owned artifact root")
        .keep();
    let case_bytes = serde_json::to_vec_pretty(case).unwrap();
    tokio::fs::write(directory.join(format!("{label}.json")), case_bytes)
        .await
        .unwrap();
    let store = store.to_owned();
    let destination = directory.join("messages.db");
    tokio::task::spawn_blocking(move || {
        openagent_runtime::conversation_memory::backup_conversation_database(&store, &destination)
    })
    .await
    .unwrap()
    .unwrap();
}

async fn save_capture_evidence(case: &ReplayCase, capture: &std::path::Path) {
    let Some(root) = std::env::var_os("OPENAGENT_FAULT_TEST_ARTIFACT_ROOT") else {
        return;
    };
    let archive = tempfile::tempdir_in(root).unwrap().keep();
    for name in [
        "manifest.json",
        "records.jsonl",
        "finalized.json",
        "initial.json",
        "runtime-manifest.json",
        "runtime-finalized.json",
    ] {
        tokio::fs::copy(capture.join(name), archive.join(name))
            .await
            .unwrap();
    }
    tokio::fs::write(
        archive.join("assertions.json"),
        serde_json::to_vec_pretty(&case.assertions).unwrap(),
    )
    .await
    .unwrap();
}

// Assertions are authored here from the expected product behavior, never copied
// from captured checkpoints. Only ingress and external outcomes become a tape.
fn extracted_case(records: &[Record], retry: bool, cancel: bool) -> ReplayCase {
    let submit = Record {
        record_id: "input-action".into(),
        producer: "sdk".into(),
        epoch: 0,
        seq: 1,
        kind: "action".into(),
        correlation: "input".into(),
        caused_by: vec![],
        monotonic_offset_us: 0,
        payload: serde_json::to_value(RuntimeAction::Submit { input: request() }).unwrap(),
    };
    let cancel_action = Record {
        record_id: "cancel-action".into(),
        producer: "sdk".into(),
        epoch: 0,
        seq: 0,
        kind: "action".into(),
        correlation: "cancel".into(),
        caused_by: vec!["input-action".into()],
        monotonic_offset_us: 0,
        payload: serde_json::to_value(RuntimeAction::Cancel {
            conversation_id: "recorded-turn".into(),
            after_event: EventGate {
                occurrence: 1,
                name: "chat-chunk".into(),
                fields: serde_json::from_value(json!({"text":"partial","conv_id":"recorded-turn"}))
                    .unwrap(),
            },
        })
        .unwrap(),
    };
    let mut tape = vec![submit];
    let mut schedule = vec![];
    let add = |schedule: &mut Vec<ReplayStep>,
               operation: &str,
               record: Option<String>,
               request: Option<String>,
               assertion: Option<String>| {
        let step = format!("step-{}", schedule.len() + 1);
        let after = schedule
            .last()
            .map(|s| vec![s.step.clone()])
            .unwrap_or_default();
        schedule.push(ReplayStep {
            step,
            r#do: operation.into(),
            record,
            request,
            assertion,
            after,
        });
    };
    add(
        &mut schedule,
        "action",
        Some("input-action".into()),
        None,
        None,
    );
    for original in records {
        if cancel && original.payload["event"] == "model.http.abandoned" {
            let mut action = cancel_action.clone();
            action.seq = tape.len() as u64 + 1;
            action.monotonic_offset_us = original.monotonic_offset_us;
            tape.push(action);
            add(
                &mut schedule,
                "action",
                Some("cancel-action".into()),
                None,
                None,
            );
        }
        let mut record = original.clone();
        record.seq = tape.len() as u64 + 1;
        tape.push(record.clone());
        match record.kind.as_str() {
            "request.begin" => add(
                &mut schedule,
                "await-request",
                None,
                Some(record.correlation),
                None,
            ),
            "request.resolve" => add(&mut schedule, "resolve", Some(record.record_id), None, None),
            "request.reject" => add(&mut schedule, "reject", Some(record.record_id), None, None),
            "event.deliver"
                if record.payload["event"]
                    .as_str()
                    .unwrap()
                    .starts_with("model.http.") =>
            {
                add(&mut schedule, "deliver", Some(record.record_id), None, None)
            }
            _ => {}
        }
    }
    add(&mut schedule, "drain", None, None, None);
    let assertions = vec![
        ReplayAssertion {
            id: "phase".into(),
            path: vec!["phase".into()],
            equals: json!(if cancel {
                "final_cancelled"
            } else {
                "final_completed"
            }),
        },
        ReplayAssertion {
            id: "text".into(),
            path: vec!["assistant_text".into()],
            equals: json!(if cancel { "partial" } else { "hello" }),
        },
        ReplayAssertion {
            id: "interruptions".into(),
            path: vec!["interruptions".into()],
            equals: json!(usize::from(cancel)),
        },
        ReplayAssertion {
            id: "unique-ids".into(),
            path: vec!["unique_message_ids".into()],
            equals: json!(true),
        },
    ];
    for assertion in &assertions {
        add(
            &mut schedule,
            "assert",
            None,
            None,
            Some(assertion.id.clone()),
        );
    }
    let echo = Echo(Arc::new(AtomicUsize::new(0)));
    ReplayCase {
        provenance: None,
        format_version: 1,
        target: "runtime".into(),
        target_version: 1,
        id: "real-model-boundary".into(),
        completeness: "full".into(),
        allowed_pending: vec![],
        initial: RuntimeInitial {
            retry_models: vec![],
            approvals: None,
            anchor: None,
            settings: None,
            provider: "ollama".into(),
            model: "fixture-model".into(),
            language: Config::default().language,
            retry_count: usize::from(retry),
            retry_delay_ms: 0,
            conversation_id: "recorded-turn".into(),
            tools: vec![rig::completion::ToolDefinition {
                name: "echo".into(),
                description: echo.description(),
                parameters: echo.parameters(),
            }],
            effects: vec![],
        },
        records: tape,
        schedule,
        assertions,
    }
}

fn responses_batch_wire() -> String {
    let items = vec![
        json!({"id":"fc_fixed","type":"function_call","status":"completed","call_id":"call_fixed","name":"echo","arguments":"{\"value\":\"tool-effect\"}"}),
        json!({"id":"fc_second","type":"function_call","status":"completed","call_id":"call_second","name":"echo","arguments":"{\"value\":\"second-effect\"}"}),
    ];
    let mut events = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let mut added = item.clone();
        added["status"] = json!("in_progress");
        added["arguments"] = json!("");
        events.push(json!({"type":"response.output_item.added","sequence_number":events.len()+1,"output_index":index,"item":added}));
        events.push(json!({"type":"response.output_item.done","sequence_number":events.len()+1,"output_index":index,"item":item}));
    }
    events.push(json!({"type":"response.completed","sequence_number":events.len()+1,"response":{"id":"resp_fixed","object":"response","created_at":0,"model":"fixture-model","status":"completed","output":items,"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5},"tools":[]}}));
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn responses_wire(call_id: Option<&str>) -> String {
    let item = match call_id {
        Some(id) => {
            json!({"id":"fc_fixed","type":"function_call","status":"completed","call_id":id,"name":"echo","arguments":"{\"value\":\"tool-effect\"}"})
        }
        None => {
            json!({"id":"msg_fixed","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]})
        }
    };
    let mut added = item.clone();
    added["status"] = json!("in_progress");
    if call_id.is_some() {
        added["arguments"] = json!("");
    } else {
        added["content"] = json!([]);
    }
    let mut events = vec![
        json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":added}),
        json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":item}),
        json!({"type":"response.completed","sequence_number":3,"response":{"id":"resp_fixed","object":"response","created_at":0,"model":"fixture-model","status":"completed","output":[item],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5},"tools":[]}}),
    ];
    if call_id.is_none() {
        events.insert(1,json!({"type":"response.output_text.delta","sequence_number":2,"output_index":0,"item_id":"msg_fixed","content_index":0,"delta":"hello"}));
    }
    for (index, event) in events.iter_mut().enumerate() {
        event["sequence_number"] = json!(index + 1);
    }
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn real_protocol_failure_rewinds_and_replays_tools_without_repeating_the_external_effect() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(move || {
        let calls = observed.clone();
        async move {
            let response = match calls.fetch_add(1, Ordering::SeqCst) {
                0 => responses_wire(Some("   ")),
                1 => responses_wire(Some("call_fixed")),
                _ => responses_wire(None),
            };
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                response,
            )
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let source = runtime(
        config(&base_url, true, 1),
        effects.clone(),
        root.path(),
        workspace.path().to_str().unwrap(),
    )
    .await;
    let journal_root = tempfile::tempdir().unwrap();
    let live_capture = LiveModelCapture::start(journal_root.path(), &"1".repeat(40), true)
        .await
        .unwrap();
    let capture = live_capture.session();
    scope_model_io(
        capture.clone(),
        source.facade().submit_agent_input(request()),
    )
    .await
    .unwrap();
    assert_persisted(&source, CheckpointPhase::FinalCompleted, "hello", false).await;
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "malformed provider call must not execute"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "rewound request plus valid tool follow-up"
    );
    let directory = live_capture.directory().to_owned();
    live_capture.finish().await.unwrap();
    let (_, records) = openagent_runtime::replay::read_model_capture(&directory)
        .await
        .unwrap();
    assert_eq!(records, capture.records().unwrap());
    let mut case = extracted_case(&records, true, false);
    case.initial.provider = "openai".into();
    let tip = source
        .facade()
        .active_branch_tip("recorded-turn".into())
        .await
        .unwrap()
        .unwrap();
    let checkpoints = source
        .facade()
        .renderable_checkpoints("recorded-turn".into())
        .await
        .unwrap();
    let selected = checkpoints
        .iter()
        .find(|c| c.meta.checkpoint_id == tip)
        .unwrap();
    let source_text: String = selected
        .data
        .messages
        .iter()
        .filter(|m| m.role == "assistant")
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            SerializableContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(source_text, "hello", "source terminal text");
    case.initial
        .effects
        .push(openagent_runtime::replay::ScriptedEffect {
            tool: "echo".into(),
            arguments: json!({"value":"tool-effect"}),
            content: rig::OneOrMany::one(rig::message::ToolResultContent::text("tool-effect")),
        });
    save_evidence("protocol-retry", &case, root.path()).await;
    for _ in 0..5 {
        let report = run_case(&case).await;
        assert_eq!(report.status, "passed", "{report:?}");
    }
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "replay replaces the real effect boundary"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "replay cannot contact the source server"
    );
    let mut forbidden = case.clone();
    forbidden.initial.effects.clear();
    let report = run_case(&forbidden).await;
    assert_eq!(report.status, "runner_failed");
    assert_eq!(report.code.as_deref(), Some("unrecorded-replay-effect"));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn real_runtime_completion_and_http_retry_replay_without_provider_io() {
    for retry in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(move || {
            let calls = observed.clone();
            async move {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                if retry && index == 0 {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        "{\"error\":\"synthetic rate limit\"}".into(),
                    )
                } else {
                    (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
                        ndjson("hello", true),
                    )
                }
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().to_str().unwrap();
        let source_root = tempfile::tempdir().unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        let source = runtime(
            config(&base_url, false, usize::from(retry)),
            effects.clone(),
            source_root.path(),
            workspace,
        )
        .await;
        let journal_root = tempfile::tempdir().unwrap();
        let live_capture = LiveModelCapture::start(journal_root.path(), &"1".repeat(40), true)
            .await
            .unwrap();
        let capture = live_capture.session();
        scope_model_io(
            capture.clone(),
            source.facade().submit_agent_input(request()),
        )
        .await
        .unwrap();
        assert_persisted(&source, CheckpointPhase::FinalCompleted, "hello", false).await;
        let directory = live_capture.directory().to_owned();
        live_capture.finish().await.unwrap();
        let (_, records) = openagent_runtime::replay::read_model_capture(&directory)
            .await
            .unwrap();
        assert_eq!(
            records,
            capture.records().expect("complete real boundary recording")
        );
        let case = extracted_case(&records, retry, false);
        save_evidence(
            if retry { "http-retry" } else { "completion" },
            &case,
            source_root.path(),
        )
        .await;
        let archive = tempfile::tempdir().unwrap();
        let path = openagent_runtime::replay::seal_model_capture(
            archive.path(),
            &records,
            &"1".repeat(40),
        )
        .await
        .unwrap();
        let (manifest, roundtrip) = openagent_runtime::replay::read_model_capture(&path)
            .await
            .unwrap();
        assert!(!manifest.runtime_replayable);
        assert_eq!(roundtrip, records);
        let mut tampered = tokio::fs::read(path.join("records.jsonl")).await.unwrap();
        tampered[0] = b' ';
        tokio::fs::write(path.join("records.jsonl"), tampered)
            .await
            .unwrap();
        assert_eq!(
            openagent_runtime::replay::read_model_capture(&path)
                .await
                .unwrap_err()
                .code,
            "journal-integrity"
        );
        let mut wrong_assertion = case.clone();
        wrong_assertion.assertions[0].equals = json!("final_cancelled");
        assert_eq!(run_case(&wrong_assertion).await.status, "assertion_failed");
        let mut wrong_input = case.clone();
        wrong_input.records[0].payload["input"]["text"] = json!("A different unrecorded request");
        let report = run_case(&wrong_input).await;
        assert_eq!(report.code.as_deref(), Some("model-request-mismatch"));
        let mut opaque = case.clone();
        opaque.records[0].payload["input"]["unexpected"] = json!(true);
        assert_eq!(run_case(&opaque).await.status, "invalid_case");
        let mut unsupported = case.clone();
        unsupported.initial.retry_delay_ms = 1;
        assert_eq!(run_case(&unsupported).await.status, "unsupported");
        let encoded = serde_json::to_string(&records).unwrap();
        assert!(!encoded.contains("SENTINEL_AUTH"));
        assert!(!encoded.contains(&base_url));
        assert_eq!(calls.load(Ordering::SeqCst), if retry { 2 } else { 1 });
        for _ in 0..5 {
            let replay_root = tempfile::tempdir().unwrap();
            let replay = runtime(
                config(&base_url, false, usize::from(retry)),
                effects.clone(),
                replay_root.path(),
                workspace,
            )
            .await;
            let session = ModelIoSession::replay(&records).unwrap();
            let run_session = session.clone();
            let facade = replay.facade();
            let run = tokio::spawn(async move {
                scope_model_io(run_session, facade.submit_agent_input(request())).await
            });
            for record in &records {
                release(&session, record).await;
            }
            tokio::time::timeout(std::time::Duration::from_secs(20), run)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            session.check(true).unwrap();
            assert_persisted(&replay, CheckpointPhase::FinalCompleted, "hello", false).await;
            let report = run_case(&extracted_case(&records, retry, false)).await;
            assert_eq!(report.status, "passed", "{report:?}");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            if retry { 2 } else { 1 },
            "offline replay must not send HTTP"
        );
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

#[tokio::test]
async fn real_partial_stream_stop_replays_canonical_cancellation_and_durable_notice() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        async {
            let stream =
                futures::stream::once(async { Ok::<_, Infallible>(ndjson("partial", false)) })
                    .chain(futures::stream::pending());
            axum::response::Response::builder()
                .header(axum::http::header::CONTENT_TYPE, "application/x-ndjson")
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().to_str().unwrap();
    let root = tempfile::tempdir().unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let source = runtime(
        config(&base_url, false, 0),
        effects.clone(),
        root.path(),
        workspace,
    )
    .await;
    let journal_root = tempfile::tempdir().unwrap();
    let live_capture = LiveModelCapture::start(journal_root.path(), &"1".repeat(40), true)
        .await
        .unwrap();
    let capture = live_capture.session();
    let session = capture.clone();
    let facade = source.facade();
    let mut events = source.subscribe();
    let run =
        tokio::spawn(
            async move { scope_model_io(session, facade.submit_agent_input(request())).await },
        );
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.name == "chat-chunk" && event.payload["text"] == "partial" {
                break;
            }
        }
    })
    .await
    .unwrap();
    source
        .facade()
        .cancel_conversation("recorded-turn".into())
        .await
        .unwrap();
    run.await.unwrap().unwrap();
    assert_persisted(&source, CheckpointPhase::FinalCancelled, "partial", true).await;
    let directory = live_capture.directory().to_owned();
    live_capture.finish().await.unwrap();
    let (_, records) = openagent_runtime::replay::read_model_capture(&directory)
        .await
        .unwrap();
    assert_eq!(records, capture.records().unwrap());
    save_evidence(
        "cancel",
        &extracted_case(&records, false, true),
        root.path(),
    )
    .await;
    assert!(records
        .iter()
        .any(|r| r.payload["event"] == "model.http.abandoned"));
    for _ in 0..5 {
        let root = tempfile::tempdir().unwrap();
        let replay = runtime(
            config(&base_url, false, 0),
            effects.clone(),
            root.path(),
            workspace,
        )
        .await;
        let session = ModelIoSession::replay(&records).unwrap();
        let run_session = session.clone();
        let facade = replay.facade();
        let mut events = replay.subscribe();
        let run = tokio::spawn(async move {
            scope_model_io(run_session, facade.submit_agent_input(request())).await
        });
        for record in &records {
            if record.payload["event"] == "model.http.abandoned" {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        let event = events.recv().await.unwrap();
                        if event.name == "chat-chunk" && event.payload["text"] == "partial" {
                            break;
                        }
                    }
                })
                .await
                .unwrap();
                replay
                    .facade()
                    .cancel_conversation("recorded-turn".into())
                    .await
                    .unwrap();
            }
            release(&session, record).await;
        }
        run.await.unwrap().unwrap();
        session.check(true).unwrap();
        assert_persisted(&replay, CheckpointPhase::FinalCancelled, "partial", true).await;
        let report = run_case(&extracted_case(&records, false, true)).await;
        assert_eq!(report.status, "passed", "{report:?}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}
