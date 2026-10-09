use super::contract::{
    admit_json, validate_records, ModelHttpRequest, ModelHttpResponse, Record, RecordedHttpError,
    ReplayError,
};
use super::effect::{EffectInput, EffectOutcome};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    future::Future,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot};

tokio::task_local! { static ACTIVE_MODEL_IO: ModelIoSession; }

pub async fn scope_model_io<F: Future>(session: ModelIoSession, future: F) -> F::Output {
    ACTIVE_MODEL_IO.scope(session, future).await
}
pub(crate) fn active() -> Option<ModelIoSession> {
    ACTIVE_MODEL_IO.try_with(Clone::clone).ok()
}

pub(crate) enum Chunk {
    Bytes(Bytes),
    Error(RecordedHttpError),
    End,
}
pub(crate) struct Pending {
    pub response: Option<oneshot::Sender<Result<ModelHttpResponse, RecordedHttpError>>>,
    pub chunks: mpsc::UnboundedSender<Chunk>,
}
pub(crate) struct Reply {
    pub response: oneshot::Receiver<Result<ModelHttpResponse, RecordedHttpError>>,
    pub chunks: mpsc::UnboundedReceiver<Chunk>,
}
enum Mode {
    Capture {
        pending: BTreeSet<String>,
    },
    Replay {
        begins: VecDeque<Record>,
        pending: HashMap<String, Pending>,
        issued: BTreeSet<String>,
        metadata: VecDeque<Value>,
        context: VecDeque<Value>,
        system_context: VecDeque<Value>,
        releases: VecDeque<Record>,
        effect_begins: VecDeque<Record>,
        effect_pending: HashMap<String, oneshot::Sender<EffectOutcome>>,
    },
}
struct State {
    mode: Mode,
    records: Vec<Record>,
    reasons: BTreeSet<String>,
    bytes: usize,
    request_count: u64,
    started: Instant,
    sticky: Option<ReplayError>,
    journal: Option<super::journal::JournalSink>,
    journal_sent: usize,
    frozen: bool,
    effects_enabled: bool,
    controls: Arc<super::control::ControlTape>,
}

/// One scoped model consumer. Payloads remain private; reports contain only codes.
#[derive(Clone)]
pub struct ModelIoSession(Arc<Mutex<State>>);
impl std::fmt::Debug for ModelIoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModelIoSession")
    }
}

impl ModelIoSession {
    pub fn capture(include_private_content: bool) -> Result<Self, ReplayError> {
        if !include_private_content {
            return Err(ReplayError::new(
                "unsupported",
                "private-content-opt-in-required",
            ));
        }
        Ok(Self::new(Mode::Capture {
            pending: BTreeSet::new(),
        }))
    }
    pub fn replay(records: &[Record]) -> Result<Self, ReplayError> {
        if records.iter().any(|record| record.kind == "action") {
            return Err(ReplayError::new(
                "unsupported",
                "runtime-actions-require-case",
            ));
        }
        validate_records(records)?;
        let mut begins = VecDeque::new();
        for record in records {
            admit_json(&record.payload, 0)?;
            if record.kind == "request.begin" && record.payload["operation"] == "model.http" {
                let _: ModelHttpRequest =
                    serde_json::from_value(record.payload["input"].clone())
                        .map_err(|_| ReplayError::new("invalid_case", "model-http-request"))?;
                begins.push_back(record.clone());
            }
        }
        let metadata = records
            .iter()
            .filter(|r| r.payload["event"] == "runtime.user-metadata")
            .map(|r| r.payload["data"].clone())
            .collect();
        let context = records
            .iter()
            .filter(|r| r.payload["event"] == "runtime.prompt-context")
            .map(|r| r.payload["data"].clone())
            .collect();
        let observed_correlations: BTreeSet<_> = records
            .iter()
            .filter(|record| {
                record.payload["operation"] == super::control::RESUME
                    || (record.payload["operation"] == super::control::RETRY
                        && records.iter().any(|outcome| {
                            outcome.correlation == record.correlation
                                && outcome.payload["output"]["cancelled"] == true
                        }))
            })
            .map(|record| &record.correlation)
            .collect();
        let releases = records
            .iter()
            .filter(|r| {
                ((r.kind == "request.resolve" || r.kind == "request.reject")
                    && !observed_correlations.contains(&r.correlation))
                    || r.payload["event"]
                        .as_str()
                        .is_some_and(|e| e.starts_with("model.http."))
            })
            .cloned()
            .collect();
        let system_context = records
            .iter()
            .filter(|r| r.payload["event"] == "runtime.system-context")
            .map(|r| r.payload["data"].clone())
            .collect();
        let effect_begins = records
            .iter()
            .filter(|r| r.kind == "request.begin" && r.payload["operation"] == "tool.effect")
            .cloned()
            .collect();
        let session = Self::new(Mode::Replay {
            begins,
            pending: HashMap::new(),
            issued: BTreeSet::new(),
            metadata,
            context,
            system_context,
            releases,
            effect_begins,
            effect_pending: HashMap::new(),
        });
        session.controls().configure(records);
        if records
            .iter()
            .any(|record| record.payload["operation"] == "tool.effect")
        {
            session.enable_effects();
        }
        Ok(session)
    }
    fn new(mode: Mode) -> Self {
        Self(Arc::new(Mutex::new(State {
            mode,
            records: Vec::new(),
            reasons: BTreeSet::new(),
            bytes: 0,
            request_count: 0,
            started: Instant::now(),
            sticky: None,
            journal: None,
            journal_sent: 0,
            frozen: false,
            effects_enabled: false,
            controls: Arc::new(super::control::ControlTape::default()),
        })))
    }
    pub fn records(&self) -> Result<Vec<Record>, ReplayError> {
        let state = self.0.lock().unwrap();
        if !state.reasons.is_empty()
            || state
                .journal
                .as_ref()
                .is_some_and(|journal| journal.failed())
            || matches!(&state.mode, Mode::Capture { pending } if !pending.is_empty())
        {
            return Err(ReplayError::new(
                "capture_incomplete",
                "model-capture-incomplete",
            ));
        }
        validate_records(&state.records)?;
        Ok(state.records.clone())
    }
    pub fn reasons(&self) -> Vec<String> {
        self.0.lock().unwrap().reasons.iter().cloned().collect()
    }
    pub fn invalidate(&self, code: &str) {
        let mut state = self.0.lock().unwrap();
        if state.frozen {
            return;
        }
        state.reasons.insert(code.to_string());
        if let Some(journal) = &state.journal {
            journal.invalidate(code);
        }
    }
    pub(super) fn attach_journal(
        &self,
        journal: super::journal::JournalSink,
    ) -> Result<(), ReplayError> {
        let mut state = self.0.lock().unwrap();
        if !matches!(&state.mode, Mode::Capture { pending } if pending.is_empty())
            || !state.records.is_empty()
            || state.journal.is_some()
            || state.frozen
        {
            return Err(ReplayError::new("unsupported", "journal-attach-boundary"));
        }
        state.journal = Some(journal);
        Ok(())
    }
    pub(super) fn freeze_capture(&self) -> Result<(usize, u64), ReplayError> {
        let mut state = self.0.lock().unwrap();
        if !matches!(&state.mode, Mode::Capture { pending } if pending.is_empty())
            || !state.reasons.is_empty()
            || state
                .journal
                .as_ref()
                .is_some_and(|journal| journal.failed())
        {
            return Err(ReplayError::new(
                "capture_incomplete",
                "model-capture-incomplete",
            ));
        }
        validate_records(&state.records)?;
        Self::flush_journal(&mut state, true);
        if !state.reasons.is_empty() {
            return Err(ReplayError::new(
                "capture_incomplete",
                "journal-queue-failed",
            ));
        }
        state.frozen = true;
        Ok((
            state.records.len(),
            state.records.last().map_or(0, |record| record.seq),
        ))
    }
    fn flush_journal(state: &mut State, all_admitted: bool) {
        let Some(journal) = &state.journal else {
            return;
        };
        if !state.reasons.is_empty() {
            return;
        }
        while let Some(record) = state.records.get(state.journal_sent) {
            // A key can span raw chunks. Admit the complete observed wire body
            // before any chunk enters persistent storage; retain causal order
            // by holding every later record behind this boundary.
            if !all_admitted
                && record.payload["event"]
                    .as_str()
                    .is_some_and(|event| event.starts_with("model.http."))
            {
                break;
            }
            if let Err(error) = journal.append(record) {
                state.reasons.insert(error.code.into());
                journal.invalidate(error.code);
                break;
            }
            state.journal_sent += 1;
        }
    }
    pub(crate) fn fail(&self, code: &'static str) {
        self.0
            .lock()
            .unwrap()
            .sticky
            .get_or_insert_with(|| ReplayError::new("runner_failed", code));
    }
    pub(crate) fn replaying(&self) -> bool {
        matches!(self.0.lock().unwrap().mode, Mode::Replay { .. })
    }
    pub(super) fn enable_effects(&self) {
        self.0.lock().unwrap().effects_enabled = true;
    }
    pub(crate) fn effects_enabled(&self) -> bool {
        self.0.lock().unwrap().effects_enabled
    }
    pub(super) fn controls(&self) -> Arc<super::control::ControlTape> {
        self.0.lock().unwrap().controls.clone()
    }
    pub(super) fn control_status(&self) -> super::control::RuntimeControlStatus {
        let state = self.0.lock().unwrap();
        super::control::RuntimeControlStatus {
            resume_requests: state
                .records
                .iter()
                .filter(|r| r.payload["operation"] == super::control::RESUME)
                .count(),
            resume_waits: state
                .records
                .iter()
                .filter(|r| r.payload["event"] == super::control::WAITING)
                .count(),
            handoffs: state
                .records
                .iter()
                .filter(|r| r.payload["operation"] == super::control::HANDOFF)
                .count(),
            retry_waits: state
                .records
                .iter()
                .filter(|r| r.payload["operation"] == super::control::RETRY)
                .count(),
            retry_wait_active: state.controls.retry_gate().is_some(),
        }
    }
    pub(crate) fn record(&self, kind: &str, correlation: &str, payload: Value) {
        let mut state = self.0.lock().unwrap();
        if !matches!(state.mode, Mode::Capture { .. }) || !state.reasons.is_empty() || state.frozen
        {
            return;
        }
        if let Err(error) = admit_json(&payload, 0) {
            state.reasons.insert(error.code.into());
            if let Some(journal) = &state.journal {
                journal.invalidate(error.code);
            }
            return;
        }
        let encoded = serde_json::to_vec(&payload).unwrap();
        if encoded.len() > 16 * 1024 * 1024
            || state.bytes + encoded.len() > 128 * 1024 * 1024
            || state.records.len() >= 10000
        {
            state.reasons.insert("capture-budget-exceeded".into());
            if let Some(journal) = &state.journal {
                journal.invalidate("capture-budget-exceeded");
            }
            return;
        }
        state.bytes += encoded.len();
        let seq = state.records.len() as u64 + 1;
        let offset = state.started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let caused_by = state
            .records
            .iter()
            .rev()
            .find(|r| r.correlation == correlation)
            .or_else(|| {
                state
                    .records
                    .iter()
                    .rev()
                    .find(|record| record.kind == "action")
            })
            .map(|r| vec![r.record_id.clone()])
            .unwrap_or_default();
        state.records.push(Record {
            record_id: format!("sdk-{seq}"),
            producer: "sdk".into(),
            epoch: 0,
            seq,
            kind: kind.into(),
            correlation: correlation.into(),
            caused_by,
            monotonic_offset_us: offset,
            payload,
        });
        Self::flush_journal(&mut state, false);
    }
    pub(crate) fn capture_begin(&self, request: &ModelHttpRequest) -> String {
        let id = {
            let mut state = self.0.lock().unwrap();
            state.request_count += 1;
            let id = format!("http-{}", state.request_count);
            if !state.frozen {
                if let Mode::Capture { pending } = &mut state.mode {
                    pending.insert(id.clone());
                }
            }
            id
        };
        if let Ok(value) = serde_json::from_str::<Value>(&request.body) {
            if let Err(error) = admit_json(&value, 0) {
                self.invalidate(error.code);
                return id;
            }
        } else {
            self.invalidate("unsupported-request-body");
            return id;
        }
        self.record(
            "request.begin",
            &id,
            json!({ "operation": "model.http", "input": request }),
        );
        id
    }
    pub(super) fn capture_control_begin(&self, operation: &str, input: Value) -> String {
        let id = {
            let mut state = self.0.lock().unwrap();
            state.request_count += 1;
            let id = format!("control-{}", state.request_count);
            if let Mode::Capture { pending } = &mut state.mode {
                pending.insert(id.clone());
            }
            id
        };
        if let Err(error) = super::control::validate_input(operation, &input) {
            self.invalidate(error.code);
        }
        self.record(
            "request.begin",
            &id,
            json!({"operation":operation,"input":input}),
        );
        id
    }
    pub(super) fn capture_effect_begin(&self, input: &EffectInput) -> String {
        let id = {
            let mut state = self.0.lock().unwrap();
            state.request_count += 1;
            let id = format!("effect-{}", state.request_count);
            if matches!(&state.mode, Mode::Capture { pending } if pending.iter().any(|id| id.starts_with("effect-")))
            {
                state.reasons.insert("concurrent-effect-profile".into());
                if let Some(journal) = &state.journal {
                    journal.invalidate("concurrent-effect-profile");
                }
            }
            if let Mode::Capture { pending } = &mut state.mode {
                pending.insert(id.clone());
            }
            id
        };
        if let Err(error) = super::effect::validate_input(input) {
            self.invalidate(error.code);
        }
        self.record(
            "request.begin",
            &id,
            json!({"operation":"tool.effect","input":input}),
        );
        id
    }
    pub(super) fn capture_effect_result(&self, id: &str, outcome: &EffectOutcome) {
        self.record("request.resolve", id, json!({"output":outcome}));
        self.close_capture(id);
    }
    pub(super) fn begin_effect_replay(
        &self,
        input: &EffectInput,
    ) -> Result<oneshot::Receiver<EffectOutcome>, ReplayError> {
        let mut state = self.0.lock().unwrap();
        let Mode::Replay {
            effect_begins,
            effect_pending,
            issued,
            ..
        } = &mut state.mode
        else {
            unreachable!()
        };
        let expected = effect_begins.pop_front();
        if !expected.as_ref().is_some_and(|record| {
            serde_json::from_value::<EffectInput>(record.payload["input"].clone())
                .is_ok_and(|expected| expected == *input)
        }) {
            let error = ReplayError::new("runner_failed", "tool-effect-request-mismatch");
            state.sticky.get_or_insert(error.clone());
            return Err(error);
        }
        let correlation = expected.unwrap().correlation;
        let (sender, receiver) = oneshot::channel();
        issued.insert(correlation.clone());
        effect_pending.insert(correlation, sender);
        Ok(receiver)
    }
    pub(crate) fn close_capture(&self, correlation: &str) {
        let mut state = self.0.lock().unwrap();
        if let Mode::Capture { pending } = &mut state.mode {
            pending.remove(correlation);
        }
        if state.journal.is_some()
            && state.reasons.is_empty()
            && matches!(&state.mode, Mode::Capture { pending } if pending.is_empty())
        {
            match validate_records(&state.records) {
                Ok(()) => Self::flush_journal(&mut state, true),
                Err(error) => {
                    state.reasons.insert(error.code.into());
                    if let Some(journal) = &state.journal {
                        journal.invalidate(error.code);
                    }
                }
            }
        }
    }
    pub(crate) fn begin_replay(&self, input: &ModelHttpRequest) -> Result<Reply, ReplayError> {
        let mut state = self.0.lock().unwrap();
        let Mode::Replay {
            begins,
            pending,
            issued,
            ..
        } = &mut state.mode
        else {
            unreachable!()
        };
        let expected = begins.pop_front();
        let matches = expected.as_ref().is_some_and(|record| {
            let expected: Result<ModelHttpRequest, _> =
                serde_json::from_value(record.payload["input"].clone());
            expected.is_ok_and(|expected| {
                expected.method == input.method
                    && expected.path == input.path
                    && expected.streaming == input.streaming
                    && serde_json::from_str::<Value>(&expected.body).ok()
                        == serde_json::from_str::<Value>(&input.body).ok()
            })
        });
        if !matches {
            let error = ReplayError::new("runner_failed", "model-request-mismatch");
            state.sticky.get_or_insert(error.clone());
            return Err(error);
        }
        let correlation = expected.unwrap().correlation;
        let (send_response, response) = oneshot::channel();
        let (send_chunks, chunks) = mpsc::unbounded_channel();
        issued.insert(correlation.clone());
        pending.insert(
            correlation,
            Pending {
                response: Some(send_response),
                chunks: send_chunks,
            },
        );
        Ok(Reply { response, chunks })
    }
    pub fn has_issued(&self, correlation: &str) -> bool {
        let state = self.0.lock().unwrap();
        matches!(&state.mode, Mode::Replay { issued, .. } if issued.contains(correlation))
            || state.controls.issued(correlation)
    }
    pub fn release(&self, record: &Record) -> Result<(), ReplayError> {
        let controls = self.controls();
        if controls.pending_release(&record.correlation) {
            let mut state = self.0.lock().unwrap();
            let Mode::Replay { releases, .. } = &mut state.mode else {
                unreachable!()
            };
            if releases.front() != Some(record) {
                return Err(ReplayError::new("runner_failed", "control-release-order"));
            }
            controls.release_dependency(record)?;
            releases.pop_front();
            return Ok(());
        }
        {
            let mut state = self.0.lock().unwrap();
            if let Mode::Replay {
                effect_pending,
                releases,
                ..
            } = &mut state.mode
            {
                if effect_pending.contains_key(&record.correlation) {
                    if record.kind != "request.resolve" || releases.front() != Some(record) {
                        return Err(ReplayError::new("runner_failed", "effect-release-order"));
                    }
                    let outcome: EffectOutcome =
                        serde_json::from_value(record.payload["output"].clone())
                            .map_err(|_| ReplayError::new("invalid_case", "effect-output"))?;
                    outcome.validate()?;
                    effect_pending
                        .remove(&record.correlation)
                        .unwrap()
                        .send(outcome)
                        .map_err(|_| ReplayError::new("runner_failed", "effect-consumer-closed"))?;
                    releases.pop_front();
                    return Ok(());
                }
            }
        }
        let result = match record.kind.as_str() {
            "request.reject" => Err(serde_json::from_value(record.payload.clone())
                .map_err(|_| ReplayError::new("invalid_case", "http-error"))?),
            "request.resolve" => Ok(serde_json::from_value(record.payload["output"].clone())
                .map_err(|_| ReplayError::new("invalid_case", "http-response"))?),
            _ => return Err(ReplayError::new("invalid_case", "http-outcome-kind")),
        };
        let mut state = self.0.lock().unwrap();
        let Mode::Replay {
            pending, releases, ..
        } = &mut state.mode
        else {
            return Err(ReplayError::new("runner_failed", "not-a-replay"));
        };
        if releases.front() != Some(record) {
            return Err(ReplayError::new("runner_failed", "http-release-order"));
        }
        let entry = pending
            .get_mut(&record.correlation)
            .ok_or_else(|| ReplayError::new("runner_failed", "unissued-http-outcome"))?;
        let sender = entry
            .response
            .take()
            .ok_or_else(|| ReplayError::new("runner_failed", "duplicate-http-outcome"))?;
        sender
            .send(result)
            .map_err(|_| ReplayError::new("runner_failed", "http-response-consumer-closed"))?;
        releases.pop_front();
        if record.kind == "request.reject" {
            pending.remove(&record.correlation);
        }
        Ok(())
    }
    pub fn deliver(&self, record: &Record) -> Result<(), ReplayError> {
        let mut state = self.0.lock().unwrap();
        let Mode::Replay {
            pending, releases, ..
        } = &mut state.mode
        else {
            return Err(ReplayError::new("runner_failed", "not-a-replay"));
        };
        if releases.front() != Some(record) {
            return Err(ReplayError::new("runner_failed", "http-release-order"));
        }
        let event = record.payload["event"]
            .as_str()
            .ok_or_else(|| ReplayError::new("invalid_case", "http-event"))?;
        let entry = pending
            .get(&record.correlation)
            .ok_or_else(|| ReplayError::new("runner_failed", "http-stream-not-started"))?;
        if event == "model.http.abandoned" {
            let closed = entry
                .response
                .as_ref()
                .map_or_else(|| entry.chunks.is_closed(), oneshot::Sender::is_closed);
            if !closed {
                return Err(ReplayError::new(
                    "runner_failed",
                    "http-consumer-still-open",
                ));
            }
            pending.remove(&record.correlation);
            releases.pop_front();
            return Ok(());
        }
        if entry.response.is_some() {
            return Err(ReplayError::new(
                "runner_failed",
                "http-headers-not-released",
            ));
        }
        let chunk =
            match event {
                "model.http.chunk" => Chunk::Bytes(Bytes::from(
                    STANDARD
                        .decode(record.payload["data"]["base64"].as_str().ok_or_else(|| {
                            ReplayError::new("invalid_case", "http-body-encoding")
                        })?)
                        .map_err(|_| ReplayError::new("invalid_case", "http-body-encoding"))?,
                )),
                "model.http.end" => Chunk::End,
                "model.http.error" => Chunk::Error(
                    serde_json::from_value(record.payload["data"].clone())
                        .map_err(|_| ReplayError::new("invalid_case", "http-error"))?,
                ),
                _ => return Err(ReplayError::new("unsupported", "model-http-event")),
            };
        entry
            .chunks
            .send(chunk)
            .map_err(|_| ReplayError::new("runner_failed", "http-stream-consumer-closed"))?;
        releases.pop_front();
        if event != "model.http.chunk" {
            pending.remove(&record.correlation);
        }
        Ok(())
    }
    pub(crate) fn user_metadata(
        &self,
        actual: crate::checkpoint::ProviderMessageMetadata,
    ) -> crate::checkpoint::ProviderMessageMetadata {
        if self.replaying() {
            let mut state = self.0.lock().unwrap();
            let Mode::Replay { metadata, .. } = &mut state.mode else {
                unreachable!()
            };
            if let Some(value) = metadata
                .pop_front()
                .and_then(|v| serde_json::from_value(v).ok())
            {
                return value;
            }
            state.sticky.get_or_insert_with(|| {
                ReplayError::new("runner_failed", "unrecorded-user-metadata")
            });
            actual
        } else {
            self.record(
                "event.deliver",
                "user-metadata",
                json!({"event":"runtime.user-metadata", "data":actual}),
            );
            actual
        }
    }
    pub(crate) fn prompt_context(&self) -> Option<Vec<String>> {
        let mut state = self.0.lock().unwrap();
        let Mode::Replay { context, .. } = &mut state.mode else {
            return None;
        };
        if let Some(value) = context
            .pop_front()
            .and_then(|v| serde_json::from_value(v).ok())
        {
            return Some(value);
        }
        state
            .sticky
            .get_or_insert_with(|| ReplayError::new("runner_failed", "unrecorded-prompt-context"));
        Some(Vec::new())
    }
    pub(crate) fn system_context(&self) -> Option<String> {
        let mut state = self.0.lock().unwrap();
        let Mode::Replay { system_context, .. } = &mut state.mode else {
            return None;
        };
        if let Some(value) = system_context
            .pop_front()
            .and_then(|v| serde_json::from_value(v).ok())
        {
            return Some(value);
        }
        state
            .sticky
            .get_or_insert_with(|| ReplayError::new("runner_failed", "unrecorded-system-context"));
        Some(String::new())
    }
    pub fn check(&self, finish: bool) -> Result<(), ReplayError> {
        if finish {
            self.controls().check()?;
        }
        let state = self.0.lock().unwrap();
        if let Some(error) = &state.sticky {
            return Err(error.clone());
        }
        if finish
            && matches!(&state.mode, Mode::Replay { begins, pending, metadata, context, system_context, releases, effect_begins, effect_pending, .. } if !begins.is_empty() || !pending.is_empty() || !metadata.is_empty() || !context.is_empty() || !system_context.is_empty() || !releases.is_empty() || !effect_begins.is_empty() || !effect_pending.is_empty())
        {
            return Err(ReplayError::new("runner_failed", "unconsumed-model-io"));
        }
        Ok(())
    }
}
