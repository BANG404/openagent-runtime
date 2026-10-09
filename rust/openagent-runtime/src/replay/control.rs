//! Observe canonical approval responses and wait results; schedule scoped dependencies.
use super::{contract::admit_wire, session, ModelIoSession, Record, ReplayError};
use openagent_protocol::ResumeInterruptRequest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Mutex;
use tokio::sync::oneshot;

pub(super) const RESUME: &str = "runtime.resume";
pub(super) const HANDOFF: &str = "runtime.handoff";
pub(super) const ACQUIRED: &str = "runtime.resume-acquired";
pub(super) const WAITING: &str = "runtime.resume-waiting";
pub(super) const APPROVAL: &str = "runtime.approval-request";
pub(super) const RETRY: &str = "runtime.retry-wait";
/// Bounded metadata for private recorder diagnostics; no response payloads.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RuntimeControlStatus {
    pub resume_requests: usize,
    pub resume_waits: usize,
    pub handoffs: usize,
    pub retry_waits: usize,
    pub retry_wait_active: bool,
}
tokio::task_local! { static RESUME_ID: String; }

fn failure(code: &'static str) -> ReplayError {
    ReplayError::new("runner_failed", code)
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HandoffInput {
    pub conversation_id: String,
    pub assistant_message_id: String,
    pub phase: String,
}
pub(super) fn validate_input(operation: &str, input: &Value) -> Result<(), ReplayError> {
    match operation {
        RESUME => {
            let request: ResumeInterruptRequest = serde_json::from_value(input.clone())
                .map_err(|_| ReplayError::new("invalid_case", "resume-input"))?;
            let object = input.as_object().ok_or_else(|| failure("resume-input"))?;
            if object.keys().any(|key| {
                ![
                    "convId",
                    "interruptId",
                    "response",
                    "branchId",
                    "assistantMessageId",
                    "modelBinding",
                ]
                .contains(&key.as_str())
            }) || request.conv_id.is_empty()
                || request.interrupt_id.is_empty()
                || request.assistant_message_id.is_empty()
                || request.model_binding.is_some()
            {
                return Err(ReplayError::new("unsupported", "resume-input"));
            }
            let response: Value = serde_json::from_str(&request.response)
                .map_err(|_| ReplayError::new("unsupported", "approval-response"))?;
            if response.as_object().is_none_or(|v| v.len() != 1)
                || response["values"].as_object().is_none_or(|v| v.len() != 1)
                || !response["values"]["approved"].is_boolean()
            {
                return Err(ReplayError::new("unsupported", "approval-response"));
            }
        }
        HANDOFF => {
            let input: HandoffInput = serde_json::from_value(input.clone())
                .map_err(|_| ReplayError::new("invalid_case", "handoff-input"))?;
            if input.conversation_id.is_empty()
                || input.assistant_message_id.is_empty()
                || ![
                    "interrupted",
                    "final_completed",
                    "final_failed",
                    "final_cancelled",
                ]
                .contains(&input.phase.as_str())
            {
                return Err(ReplayError::new("unsupported", "handoff-input"));
            }
        }
        RETRY => {
            let input: super::retry::RetryInput = serde_json::from_value(input.clone())
                .map_err(|_| ReplayError::new("invalid_case", "retry-input"))?;
            if input.conversation_id.is_empty()
                || input.request_sequence < 1
                || input.model.is_empty()
                || !["openai", "ollama"].contains(&input.provider.as_str())
                || input.attempt < 1
                || input.attempt >= input.max_attempts
                || input.max_attempts > 121
                || input.delay_ms == 0
            {
                return Err(ReplayError::new("unsupported", "retry-input"));
            }
        }
        _ => return Err(ReplayError::new("unsupported", "control-operation")),
    }
    super::contract::admit_json(input, 0)
}

/// Per-session observation state. Outcomes are checked against actual execution,
/// never returned in place of the canonical resume result.
#[derive(Default)]
pub(super) struct ControlTape {
    inner: Mutex<Tape>,
}
#[derive(Default)]
struct Tape {
    enabled: bool,
    begins: HashMap<String, VecDeque<Record>>,
    outcomes: HashMap<String, Record>,
    acquired: HashMap<String, VecDeque<Record>>,
    issued: BTreeSet<String>,
    observed: BTreeSet<String>,
    pending: HashMap<String, oneshot::Sender<()>>,
    events: VecDeque<Record>,
    active_retry: Option<String>,
}
impl ControlTape {
    pub(super) fn configure(&self, records: &[Record]) {
        let mut tape = self.inner.lock().unwrap();
        let correlations: BTreeSet<_> = records
            .iter()
            .filter(|r| {
                r.kind == "request.begin"
                    && [RESUME, HANDOFF, RETRY]
                        .contains(&r.payload["operation"].as_str().unwrap_or(""))
            })
            .map(|r| r.correlation.clone())
            .collect();
        for record in records
            .iter()
            .filter(|r| correlations.contains(&r.correlation))
        {
            match record.kind.as_str() {
                "request.begin" => tape
                    .begins
                    .entry(record.payload["operation"].as_str().unwrap().into())
                    .or_default()
                    .push_back(record.clone()),
                "request.resolve" | "request.reject" => {
                    tape.outcomes
                        .insert(record.correlation.clone(), record.clone());
                }
                "event.deliver" => {
                    tape.acquired
                        .entry(record.correlation.clone())
                        .or_default()
                        .push_back(record.clone());
                }
                _ => {}
            }
        }
        tape.events = records
            .iter()
            .filter(|record| record.payload["event"] == APPROVAL)
            .cloned()
            .collect();
    }
    pub(super) fn enable(&self) {
        self.inner.lock().unwrap().enabled = true;
    }
    pub(super) fn enabled(&self) -> bool {
        self.inner.lock().unwrap().enabled
    }
    pub(super) fn begin(&self, operation: &str, input: &Value) -> Result<String, ReplayError> {
        let mut tape = self.inner.lock().unwrap();
        let record = tape
            .begins
            .get_mut(operation)
            .and_then(VecDeque::pop_front)
            .filter(|r| r.payload["input"] == *input)
            .ok_or_else(|| failure("control-request-mismatch"))?;
        if operation == RESUME {
            tape.issued.insert(record.correlation.clone());
        }
        Ok(record.correlation)
    }
    pub(super) fn issued(&self, correlation: &str) -> bool {
        self.inner.lock().unwrap().issued.contains(correlation)
    }
    pub(super) fn observed(&self, record: &str) -> bool {
        self.inner.lock().unwrap().observed.contains(record)
    }
    fn event(&self, data: &Value) -> Result<(), ReplayError> {
        let mut tape = self.inner.lock().unwrap();
        let record = tape
            .events
            .pop_front()
            .filter(|record| record.payload["data"] == *data)
            .ok_or_else(|| failure("approval-event-mismatch"))?;
        tape.observed.insert(record.record_id);
        Ok(())
    }
    fn acquire_event(&self, correlation: &str, event: &str) -> Result<(), ReplayError> {
        let mut tape = self.inner.lock().unwrap();
        let record = tape
            .acquired
            .get_mut(correlation)
            .and_then(VecDeque::pop_front)
            .filter(|record| record.payload["event"] == event)
            .ok_or_else(|| failure("resume-acquire-mismatch"))?;
        tape.observed.insert(record.record_id);
        Ok(())
    }
    pub(super) fn finished(
        &self,
        correlation: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<(), ReplayError> {
        let mut tape = self.inner.lock().unwrap();
        tape.pending.remove(correlation);
        if tape.active_retry.as_deref() == Some(correlation) {
            tape.active_retry = None;
        }
        let record = tape
            .outcomes
            .remove(correlation)
            .filter(|r| r.kind == kind && r.payload == *payload)
            .ok_or_else(|| failure("control-observation-mismatch"))?;
        tape.observed.insert(record.record_id);
        Ok(())
    }
    pub(super) fn wait_release(&self, correlation: String) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        let mut tape = self.inner.lock().unwrap();
        tape.issued.insert(correlation.clone());
        tape.pending.insert(correlation, sender);
        receiver
    }
    pub(super) fn set_retry(&self, correlation: Option<String>) {
        self.inner.lock().unwrap().active_retry = correlation;
    }
    pub(super) fn retry_gate(&self) -> Option<super::EventGate> {
        self.inner
            .lock()
            .unwrap()
            .active_retry
            .as_ref()
            .map(|id| super::EventGate {
                name: RETRY.into(),
                fields: serde_json::from_value(json!({"correlation":id})).unwrap(),
                occurrence: 1,
            })
    }
    pub(super) fn pending_release(&self, correlation: &str) -> bool {
        self.inner.lock().unwrap().pending.contains_key(correlation)
    }
    pub(super) fn release_dependency(&self, record: &Record) -> Result<(), ReplayError> {
        let mut tape = self.inner.lock().unwrap();
        if tape.outcomes.get(&record.correlation) != Some(record) {
            return Err(failure("control-outcome-mismatch"));
        }
        tape.pending
            .remove(&record.correlation)
            .ok_or_else(|| failure("control-not-issued"))?
            .send(())
            .map_err(|_| failure("control-consumer-closed"))?;
        Ok(())
    }
    pub(super) fn check(&self) -> Result<(), ReplayError> {
        let tape = self.inner.lock().unwrap();
        if tape.begins.values().any(|q| !q.is_empty())
            || !tape.outcomes.is_empty()
            || tape.acquired.values().any(|q| !q.is_empty())
            || !tape.pending.is_empty()
            || !tape.events.is_empty()
        {
            return Err(failure("unconsumed-runtime-controls"));
        }
        Ok(())
    }
}
pub(crate) fn active() -> Option<ModelIoSession> {
    session::active().filter(|session| session.controls().enabled())
}
pub(crate) fn observe_event(event: &crate::RuntimeEvent) {
    if event.name != "chat-user-input-request" || event.payload["kind"] != "tool_approval" {
        return;
    }
    let Some(session) = active() else {
        return;
    };
    let data = json!({"conversation_id":event.payload["conv_id"],"request_id":event.payload["request_id"]});
    if session.replaying() {
        if let Err(error) = session.controls().event(&data) {
            session.fail(error.code);
        }
    } else {
        session.record(
            "event.deliver",
            "approval-request",
            json!({"event":APPROVAL,"data":data}),
        );
    }
}
pub(crate) async fn observe_resume<F>(
    request: &ResumeInterruptRequest,
    execute: F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let Some(session) = active() else {
        return execute.await;
    };
    let input = serde_json::to_value(request).expect("resume input");
    let id = if session.replaying() {
        match session.controls().begin(RESUME, &input) {
            Ok(id) => id,
            Err(error) => {
                session.fail(error.code);
                return Err(error.code.into());
            }
        }
    } else {
        session.capture_control_begin(RESUME, input)
    };
    let mut guard = ControlGuard {
        session: session.clone(),
        id: id.clone(),
        finished: false,
    };
    let result = RESUME_ID.scope(id.clone(), execute).await;
    let (kind, payload) = match &result {
        Ok(()) => ("request.resolve", json!({"output":{}})),
        Err(error) => ("request.reject", json!({"error":error})),
    };
    if session.replaying() {
        if let Err(error) = session.controls().finished(&id, kind, &payload) {
            session.fail(error.code);
        }
    } else {
        if let Err(message) = &result {
            if let Err(error) = admit_wire(message.as_bytes()) {
                session.invalidate(error.code);
            }
        }
        session.record(kind, &id, payload);
        session.close_capture(&id);
    }
    guard.finished = true;
    result
}
fn acquire_event(event: &str) {
    let Some(session) = active() else {
        return;
    };
    let Ok(id) = RESUME_ID.try_with(Clone::clone) else {
        session.fail("resume-scope-missing");
        return;
    };
    if session.replaying() {
        if let Err(error) = session.controls().acquire_event(&id, event) {
            session.fail(error.code);
        }
    } else {
        session.record("event.deliver", &id, json!({"event":event,"data":{}}));
    }
}
pub(crate) async fn acquire_resume(
    locks: &crate::state::ConversationRunLocks,
    conversation: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    if active().is_none() {
        return locks.acquire(conversation).await;
    }
    locks
        .acquire_observed(conversation, |acquired| {
            acquire_event(if acquired { ACQUIRED } else { WAITING })
        })
        .await
}
pub(crate) struct ControlGuard {
    session: ModelIoSession,
    id: String,
    finished: bool,
}
impl Drop for ControlGuard {
    fn drop(&mut self) {
        if !self.finished {
            if self.session.replaying() {
                self.session.fail("runtime-control-abandoned");
            } else {
                self.session.invalidate("runtime-control-abandoned");
            }
        }
    }
}
impl ControlGuard {
    pub(crate) fn finish_handoff(mut self) {
        if self.session.replaying() {
            if let Err(error) =
                self.session
                    .controls()
                    .finished(&self.id, "request.resolve", &json!({"output":{}}))
            {
                self.session.fail(error.code);
            }
        } else {
            self.session
                .record("request.resolve", &self.id, json!({"output":{}}));
            self.session.close_capture(&self.id);
        }
        self.finished = true;
    }
}
pub(crate) async fn before_handoff(
    conversation: &str,
    assistant: &str,
    phase: &str,
) -> Option<ControlGuard> {
    let session = active()?;
    let input = serde_json::to_value(HandoffInput {
        conversation_id: conversation.into(),
        assistant_message_id: assistant.into(),
        phase: phase.into(),
    })
    .expect("handoff input");
    let id = if session.replaying() {
        match session.controls().begin(HANDOFF, &input) {
            Ok(id) => {
                if session.controls().wait_release(id.clone()).await.is_err() {
                    session.fail("handoff-outcome-unavailable");
                    return None;
                }
                id
            }
            Err(error) => {
                session.fail(error.code);
                return None;
            }
        }
    } else {
        session.capture_control_begin(HANDOFF, input)
    };
    Some(ControlGuard {
        session,
        id,
        finished: false,
    })
}
