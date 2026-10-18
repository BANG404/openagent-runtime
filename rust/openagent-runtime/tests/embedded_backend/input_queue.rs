use super::*;
use openagent_protocol::{
    InputDelivery, InputQueueAction, InputQueueRequest, QueuedInputStatus, UserMessageContext,
};
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Clone, Default)]
struct QueueModel {
    requests: Arc<Mutex<Vec<String>>>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}
fixture_model_backend!(QueueModel);
#[fixture_backend]
impl FixtureBackend for QueueModel {
    async fn completion(
        &self,
        _: &str,
        _: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        unreachable!()
    }
    async fn stream(
        &self,
        _: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        let mut requests = self.requests.lock().await;
        requests.push(serde_json::to_string(&request.chat_history).unwrap());
        let first = requests.len() == 1;
        drop(requests);
        if first {
            self.entered.notify_one();
            let release = self.release.clone();
            Ok(FixtureStreamResponse::stream(Box::pin(
                futures::stream::unfold(0, move |step| {
                    let release = release.clone();
                    async move {
                        let item = match step {
                            0 => FixtureStreamChoice::Message("original-prefix ".into()),
                            1 => {
                                release.notified().await;
                                FixtureStreamChoice::Message("original-suffix".into())
                            }
                            2 => FixtureStreamChoice::FinalResponse(
                                FixtureResponse::without_usage(serde_json::json!({})),
                            ),
                            _ => return None,
                        };
                        Some((Ok(item), step + 1))
                    }
                }),
            )))
        } else {
            Ok(FixtureStreamResponse::stream(Box::pin(
                futures::stream::iter([
                    Ok(FixtureStreamChoice::Message("follow-up complete".into())),
                    Ok(FixtureStreamChoice::FinalResponse(
                        FixtureResponse::without_usage(serde_json::json!({})),
                    )),
                ]),
            )))
        }
    }
}

fn input(id: &str, text: &str) -> AgentInputRequest {
    AgentInputRequest {
        conv_id: "queue".into(),
        text: text.into(),
        branch_id: Some("branch".into()),
        parent_checkpoint_id: None,
        attachments: vec![],
        contexts: vec![],
        model_binding: None,
        user_message_id: Some(id.into()),
        assistant_message_id: Some(format!("assistant-{id}")),
    }
}
async fn fixture() -> (Arc<OpenAgentRuntime>, QueueModel, tempfile::TempDir) {
    let backend = QueueModel::default();
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().to_string_lossy().into_owned();
    let runtime = OpenAgentRuntime::builder(embedded_config())
        .model_backend("host-provider", backend.clone())
        .tool_servers(
            RuntimeToolRegistry::new().run(),
            RuntimeToolRegistry::new().run(),
        )
        .workspace(&workspace)
        .sqlite_store(directory.path())
        .unwrap()
        .build()
        .unwrap()
        .runtime;
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: "queue".into(),
            title: "Queue".into(),
            workspace,
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    runtime
        .facade()
        .create_branch("branch".into(), "queue".into(), None, None, None)
        .await
        .unwrap();
    (runtime, backend, directory)
}
async fn mutate(
    runtime: &Arc<OpenAgentRuntime>,
    action: InputQueueAction,
) -> openagent_protocol::InputQueueSnapshot {
    runtime
        .facade()
        .mutate_input_queue(InputQueueRequest {
            conv_id: "queue".into(),
            action,
        })
        .await
        .unwrap()
}
fn add(id: &str, text: &str) -> InputQueueAction {
    InputQueueAction::Add {
        input: input(id, text),
        delivery: InputDelivery::NextTurn,
        expected_run_id: None,
    }
}
async fn start(
    runtime: &Arc<OpenAgentRuntime>,
    model: &QueueModel,
) -> tokio::task::JoinHandle<Result<SubmissionOutcome, String>> {
    let facade = runtime.facade();
    let run = tokio::spawn(async move {
        facade
            .submit_agent_input(input("initial", "initial input"))
            .await
    });
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified())
        .await
        .unwrap();
    run
}
async fn idle(runtime: &Arc<OpenAgentRuntime>) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let queue = runtime.facade().input_queue("queue".into()).await.unwrap();
            assert!(
                !queue
                    .items
                    .iter()
                    .any(|item| item.status == QueuedInputStatus::Failed),
                "Unexpected failed input: {:?}",
                queue.items
            );
            if queue.items.is_empty()
                && !runtime
                    .state()
                    .conversation_run_locks
                    .is_active("queue")
                    .await
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dispatch_waits_for_completion_and_resolves_the_future_branch_head() {
    let (runtime, model, _directory) = fixture().await;
    let run = start(&runtime, &model).await;
    mutate(&runtime, add("one", "first queued")).await;
    let queue = mutate(&runtime, add("two", "second queued")).await;
    let queue = mutate(
        &runtime,
        InputQueueAction::Reorder {
            ids: vec!["two".into(), "one".into()],
            expected_revision: queue.revision,
        },
    )
    .await;
    mutate(
        &runtime,
        InputQueueAction::Update {
            id: "one".into(),
            input: input("one", "edited queued"),
            expected_revision: queue.revision,
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!run.is_finished());
    assert_eq!(model.requests.lock().await.len(), 1);
    model.release.notify_one();
    run.await.unwrap().unwrap();
    idle(&runtime).await;
    let requests = model.requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert!(requests[1].contains("original-suffix") && requests[1].contains("second queued"));
    assert!(requests[2].contains("second queued") && requests[2].contains("edited queued"));
    drop(requests);
    mutate(&runtime, add("two", "second queued")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        model.requests.lock().await.len(),
        3,
        "An acknowledged receipt was replayed"
    );
}

#[tokio::test]
async fn steering_is_bound_to_the_run_and_durable_before_provider_continuation() {
    let (runtime, model, directory) = fixture().await;
    let mut events = runtime.subscribe();
    let run = start(&runtime, &model).await;
    let attachment = directory.path().join("steering.txt");
    tokio::fs::write(&attachment, "immutable steering attachment")
        .await
        .unwrap();
    let mut steer = input("steer", "adjust current task");
    steer
        .attachments
        .push(attachment.to_string_lossy().into_owned());
    steer.contexts.push(UserMessageContext::Quote {
        text: "quoted steering context".into(),
        source_message_id: Some("earlier".into()),
    });
    let action = |expected: &str| InputQueueAction::Add {
        input: steer.clone(),
        delivery: InputDelivery::Steer,
        expected_run_id: Some(expected.into()),
    };
    assert!(runtime
        .facade()
        .mutate_input_queue(InputQueueRequest {
            conv_id: "queue".into(),
            action: action("stale-run")
        })
        .await
        .unwrap_err()
        .contains("active_run_conflict"));
    let accepted = mutate(&runtime, action("assistant-initial")).await;
    let saved = accepted
        .items
        .iter()
        .find(|item| item.id == "steer")
        .unwrap()
        .input
        .clone();
    tokio::fs::remove_file(&attachment).await.unwrap();
    mutate(&runtime, action("assistant-initial")).await;
    mutate(&runtime, add("next", "ordinary follow up")).await;
    while let Ok(event) = events.try_recv() {
        assert_ne!(
            event.name, "chat-input-consumed",
            "Acceptance is not consumption"
        );
    }
    model.release.notify_one();
    run.await.unwrap().unwrap();
    idle(&runtime).await;
    let requests = model.requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert!(requests[1].contains("adjust current task"));
    assert!(requests[1].contains("quoted steering context"));
    assert!(requests[1].contains("immutable steering attachment"));
    assert!(!requests[1].contains("ordinary follow up"));
    assert!(requests[2].contains("ordinary follow up"));
    drop(requests);
    let checkpoints = runtime
        .facade()
        .renderable_checkpoints("queue".into())
        .await
        .unwrap();
    let authored = checkpoints
        .last()
        .unwrap()
        .data
        .messages
        .iter()
        .filter(|message| message.id == "steer")
        .collect::<Vec<_>>();
    assert_eq!(authored.len(), 1);
    assert!(authored[0].timestamp > 0 && authored[0].tags.is_empty());
    let mut consumed = Vec::new();
    let mut continuation_started = false;
    while let Ok(event) = events.try_recv() {
        if event.name == "chat-input-consumed" {
            assert!(
                !continuation_started,
                "Consumption must precede provider continuation"
            );
            consumed.push(event.payload);
        } else if event.name == "chat-response-started" {
            continuation_started = true;
        }
    }
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0]["run_id"], "assistant-initial");
    assert_eq!(
        consumed[0]["message"],
        serde_json::to_value(authored[0]).unwrap()
    );
    mutate(
        &runtime,
        InputQueueAction::Add {
            input: saved,
            delivery: InputDelivery::Steer,
            expected_run_id: Some("assistant-initial".into()),
        },
    )
    .await;
    assert!(runtime
        .facade()
        .input_queue("queue".into())
        .await
        .unwrap()
        .items
        .is_empty());
    while let Ok(event) = events.try_recv() {
        assert_ne!(
            event.name, "chat-input-consumed",
            "An acceptance retry cannot replay consumption"
        );
    }
}

#[tokio::test]
async fn removed_steering_never_publishes_an_authored_input() {
    let (runtime, model, _directory) = fixture().await;
    let run = start(&runtime, &model).await;
    let mut events = runtime.subscribe();
    for (id, remove) in [("deleted", false), ("cleared", true)] {
        mutate(
            &runtime,
            InputQueueAction::Add {
                input: input(id, "must remain outside the transcript"),
                delivery: InputDelivery::Steer,
                expected_run_id: Some("assistant-initial".into()),
            },
        )
        .await;
        mutate(
            &runtime,
            if remove {
                InputQueueAction::Clear
            } else {
                InputQueueAction::Delete { id: id.into() }
            },
        )
        .await;
    }
    model.release.notify_one();
    run.await.unwrap().unwrap();
    idle(&runtime).await;
    while let Ok(event) = events.try_recv() {
        assert_ne!(event.name, "chat-input-consumed");
    }
    let checkpoints = runtime
        .facade()
        .renderable_checkpoints("queue".into())
        .await
        .unwrap();
    assert!(!checkpoints
        .last()
        .unwrap()
        .data
        .messages
        .iter()
        .any(|message| message.id == "deleted" || message.id == "cleared"));
}

#[tokio::test]
async fn stop_preserves_followups_until_explicit_resume() {
    let (runtime, model, _directory) = fixture().await;
    let run = start(&runtime, &model).await;
    mutate(&runtime, add("next", "retained after stop")).await;
    runtime
        .facade()
        .cancel_conversation("queue".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let queue = runtime.facade().input_queue("queue".into()).await.unwrap();
    assert!(queue.paused);
    assert_eq!(queue.items.len(), 1);
    assert_eq!(queue.items[0].id, "next");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests.lock().await.len(), 1);
    mutate(&runtime, InputQueueAction::SetPaused { paused: false }).await;
    idle(&runtime).await;
    assert_eq!(model.requests.lock().await.len(), 2);
}
