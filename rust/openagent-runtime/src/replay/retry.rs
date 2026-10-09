//! Scoped chat retry timer. Cancellation remains a canonical Runtime action.
use super::{control, ModelIoSession};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{future::Future, sync::Arc};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetryInput {
    pub conversation_id: String,
    pub request_sequence: i64,
    pub attempt: usize,
    pub max_attempts: usize,
    pub provider: String,
    pub model: String,
    pub delay_ms: u64,
}
struct Guard {
    session: ModelIoSession,
    finished: bool,
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.session.controls().set_retry(None);
        if !self.finished {
            if self.session.replaying() {
                self.session.fail("retry-wait-abandoned");
            } else {
                self.session.invalidate("retry-wait-abandoned");
            }
        }
    }
}
pub(crate) async fn wait<F: Future<Output = bool>>(
    input: RetryInput,
    cancellation: &Arc<crate::state::ChatCancellation>,
    ordinary: F,
) -> bool {
    let Some(session) = control::active().filter(|_| input.delay_ms != 0) else {
        return ordinary.await;
    };
    let input = serde_json::to_value(input).expect("retry input");
    let (id, timer) = if session.replaying() {
        let id = match session.controls().begin(control::RETRY, &input) {
            Ok(id) => id,
            Err(error) => {
                session.fail(error.code);
                return true;
            }
        };
        session.controls().set_retry(Some(id.clone()));
        let timer = session.controls().wait_release(id.clone());
        (id, Some(timer))
    } else {
        (session.capture_control_begin(control::RETRY, input), None)
    };
    session.controls().set_retry(Some(id.clone()));
    let mut guard = Guard {
        session: session.clone(),
        finished: false,
    };
    let cancelled = if let Some(timer) = timer {
        let mut receiver = cancellation.subscribe();
        tokio::select! {
            result = timer => {
                if result.is_err() { session.fail("retry-timer-unavailable"); }
                cancellation.is_cancelled()
            },
            _ = receiver.wait_for(|cancelled| *cancelled) => true,
        }
    } else {
        ordinary.await
    };
    let payload = json!({"output":{"cancelled":cancelled}});
    if session.replaying() {
        if let Err(error) = session
            .controls()
            .finished(&id, "request.resolve", &payload)
        {
            session.fail(error.code);
        }
    } else {
        session.record("request.resolve", &id, payload);
        session.close_capture(&id);
    }
    guard.finished = true;
    cancelled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::scope_model_io;

    #[tokio::test]
    async fn dropping_an_entered_wait_refuses_capture_completion() {
        let session = ModelIoSession::capture(true).unwrap();
        session.controls().enable();
        let task_session = session.clone();
        let run = tokio::spawn(async move {
            scope_model_io(
                task_session,
                wait(
                    RetryInput {
                        conversation_id: "clock".into(),
                        request_sequence: 1,
                        attempt: 1,
                        max_attempts: 2,
                        provider: "ollama".into(),
                        model: "fixture".into(),
                        delay_ms: 60_000,
                    },
                    &Arc::new(crate::state::ChatCancellation::default()),
                    std::future::pending(),
                ),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while session.controls().retry_gate().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(session.records().is_err());
        run.abort();
        let _ = run.await;
        assert!(session
            .reasons()
            .iter()
            .any(|reason| reason == "retry-wait-abandoned"));
        assert!(session.records().is_err());
    }

    #[tokio::test]
    async fn scheduled_timer_never_polls_the_ordinary_wait() {
        let input = RetryInput {
            conversation_id: "clock".into(),
            request_sequence: 1,
            attempt: 1,
            max_attempts: 2,
            provider: "openai".into(),
            model: "fixture".into(),
            delay_ms: 60_000,
        };
        let capture = ModelIoSession::capture(true).unwrap();
        capture.controls().enable();
        let cancellation = Arc::new(crate::state::ChatCancellation::default());
        assert!(
            !scope_model_io(
                capture.clone(),
                wait(input.clone(), &cancellation, async { false })
            )
            .await
        );
        let records = capture.records().unwrap();
        let replay = ModelIoSession::replay(&records).unwrap();
        replay.controls().enable();
        let task_session = replay.clone();
        let run = tokio::spawn(async move {
            scope_model_io(
                task_session,
                wait(input, &cancellation, async {
                    panic!("offline execution polled the live timer")
                }),
            )
            .await
        });
        while !replay.has_issued(&records[0].correlation) {
            tokio::task::yield_now().await;
        }
        replay.release(&records[1]).unwrap();
        assert!(
            !tokio::time::timeout(std::time::Duration::from_secs(1), run)
                .await
                .unwrap()
                .unwrap()
        );
        replay.check(true).unwrap();
    }
}
