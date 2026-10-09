use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// The same envelope vocabulary as the public consumer replay target.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub record_id: String,
    pub producer: String,
    pub epoch: u32,
    pub seq: u64,
    pub kind: String,
    pub correlation: String,
    pub caused_by: Vec<String>,
    pub monotonic_offset_us: u64,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelHttpRequest {
    pub method: String,
    /// Origin and authentication are intentionally absent from the journal.
    pub path: String,
    pub streaming: bool,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelHttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedHttpError {
    pub category: String,
    pub status: Option<u16>,
    pub body: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayCase {
    pub format_version: u32,
    pub target: String,
    pub target_version: u32,
    pub id: String,
    pub completeness: String,
    pub allowed_pending: Vec<String>,
    pub initial: RuntimeInitial,
    pub records: Vec<Record>,
    pub schedule: Vec<ReplayStep>,
    pub assertions: Vec<ReplayAssertion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<RuntimeCaptureProvenance>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCaptureProvenance {
    pub source_revision: String,
    pub session_id: String,
    pub initial_sha256: String,
    pub journal_sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayStep {
    pub step: String,
    pub r#do: String,
    pub record: Option<String>,
    pub request: Option<String>,
    pub assertion: Option<String>,
    pub after: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayAssertion {
    pub id: String,
    pub path: Vec<String>,
    pub equals: Value,
}
/// Deliberately explicit profile; never accept a full product configuration,
/// credentials, workspace paths, installed packages or enabled background jobs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeInitial {
    pub provider: String,
    pub model: String,
    pub language: String,
    pub retry_count: usize,
    pub retry_delay_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_models: Vec<RuntimeRetryModel>,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<super::RuntimeAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<RuntimeReplaySettings>,
    pub tools: Vec<rig::completion::ToolDefinition>,
    pub effects: Vec<ScriptedEffect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<RuntimeApprovalSettings>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRetryModel {
    pub model: String,
    pub reasoning_effort: Option<crate::config::ReasoningEffort>,
    pub supports_reasoning_effort: bool,
    pub supports_vision: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeApprovalSettings {
    pub mode: crate::config::ApprovalMode,
    pub prompt: String,
    pub classifier_model: Option<String>,
    pub classifier_reasoning_effort: Option<crate::config::ReasoningEffort>,
    pub classifier_supports_reasoning_effort: bool,
    pub classifier_supports_vision: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeReplaySettings {
    pub agent_turn_limit_enabled: bool,
    pub agent_max_turns: usize,
    pub reasoning_effort: Option<crate::config::ReasoningEffort>,
    pub supports_reasoning_effort: bool,
    pub supports_vision: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptedEffect {
    pub tool: String,
    pub arguments: Value,
    /// Exact typed model-visible output; no shell or external operation runs.
    pub content: rig::OneOrMany<rig::message::ToolResultContent>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", deny_unknown_fields)]
pub enum RuntimeAction {
    #[serde(rename = "agent.submit_input")]
    Submit {
        input: openagent_protocol::AgentInputRequest,
    },
    #[serde(rename = "agent.cancel")]
    Cancel {
        conversation_id: String,
        after_event: EventGate,
    },
    #[serde(rename = "agent.resume_interrupt")]
    Resume {
        request: openagent_protocol::ResumeInterruptRequest,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventGate {
    pub name: String,
    pub fields: serde_json::Map<String, Value>,
    #[serde(default = "first_occurrence")]
    pub occurrence: usize,
}
fn first_occurrence() -> usize {
    1
}
#[derive(Clone, Debug, Serialize)]
pub struct ReplayReport {
    pub case_id: String,
    pub target: String,
    pub status: String,
    pub step: Option<String>,
    pub assertion: Option<String>,
    pub code: Option<String>,
    pub assertions_passed: Vec<String>,
    pub steps_completed: usize,
    pub coverage: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayError {
    pub status: &'static str,
    pub code: &'static str,
}

impl ReplayError {
    pub fn new(status: &'static str, code: &'static str) -> Self {
        Self { status, code }
    }
}
impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code)
    }
}
impl std::error::Error for ReplayError {}

/// Reject credentials and unsafe/deep structures before storing payloads.
pub(crate) fn admit_json(value: &Value, depth: usize) -> Result<(), ReplayError> {
    if depth > 40 {
        return Err(ReplayError::new(
            "capture_incomplete",
            "payload-depth-limit",
        ));
    }
    match value {
        Value::Array(values) => {
            for value in values {
                admit_json(value, depth + 1)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                let lower = key.to_ascii_lowercase().replace('-', "_");
                if [
                    "authorization",
                    "cookie",
                    "set_cookie",
                    "password",
                    "api_key",
                    "apikey",
                    "access_token",
                    "refresh_token",
                    "client_secret",
                ]
                .contains(&lower.as_str())
                {
                    return Err(ReplayError::new("capture_incomplete", "credential-field"));
                }
                if ["__proto__", "prototype", "constructor"].contains(&key.as_str()) {
                    return Err(ReplayError::new("invalid_case", "unsafe-key"));
                }
                admit_json(value, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Inspect quoted field names even in malformed JSON/SSE. Decode escaped keys
/// and join chunks first, so framing cannot conceal a credential. Malformed
/// values remain available to the real decoder; opaque/binary bodies do not.
pub(crate) fn admit_wire(bytes: &[u8]) -> Result<(), ReplayError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ReplayError::new("capture_incomplete", "opaque-response-body"))?;
    let pattern = regex::Regex::new(r#"\"(?:[^\"\\]|\\.)*\"\s*:"#).expect("constant regex");
    for field in pattern.find_iter(text) {
        let key: String =
            serde_json::from_str(field.as_str().trim_end().trim_end_matches(':').trim_end())
                .map_err(|_| ReplayError::new("capture_incomplete", "opaque-response-field"))?;
        let mut object = serde_json::Map::new();
        object.insert(key, Value::Null);
        admit_json(&Value::Object(object), 0)?;
    }
    Ok(())
}

pub(crate) fn validate_error(error: &RecordedHttpError) -> Result<(), ReplayError> {
    let valid = match error.category.as_str() {
        "status" => error.status.is_some_and(|n| (100..600).contains(&n)),
        "stream-ended" | "no-headers" => error.status.is_none() && error.body.is_none(),
        _ => false,
    };
    if !valid {
        return Err(ReplayError::new("unsupported", "http-error-category"));
    }
    if let Some(body) = &error.body {
        admit_wire(body.as_bytes())?;
    }
    Ok(())
}

/// Prove producer order, causal references, exactly one outcome/closure and
/// bounded wire payloads before any replay can run or capture can be exported.
pub(crate) fn validate_records(records: &[Record]) -> Result<(), ReplayError> {
    validate_records_boundary(records, true)
}
pub(super) fn validate_prefix(records: &[Record]) -> Result<(), ReplayError> {
    validate_records_boundary(records, false)
}
fn validate_records_boundary(records: &[Record], require_closed: bool) -> Result<(), ReplayError> {
    if records.len() > 10000 {
        return Err(ReplayError::new("invalid_case", "record-budget"));
    }
    let mut seen = HashSet::new();
    let mut requests: HashMap<&str, (bool, bool, Vec<u8>)> = HashMap::new();
    let mut effects: HashMap<&str, bool> = HashMap::new();
    let mut controls: HashMap<&str, (&str, bool, bool, bool)> = HashMap::new();
    let mut bytes = 0;
    let mut offset = 0;
    for (index, record) in records.iter().enumerate() {
        if record.producer != "sdk"
            || record.epoch != 0
            || record.seq != index as u64 + 1
            || record.record_id.is_empty()
            || record.correlation.is_empty()
            || record.monotonic_offset_us < offset
            || record.caused_by.iter().any(|id| !seen.contains(id))
            || !seen.insert(record.record_id.clone())
        {
            return Err(ReplayError::new("invalid_case", "record-integrity"));
        }
        offset = record.monotonic_offset_us;
        let size = serde_json::to_vec(record).expect("record JSON").len();
        bytes += size;
        if size > 16 * 1024 * 1024 || bytes > 128 * 1024 * 1024 {
            return Err(ReplayError::new("invalid_case", "payload-budget"));
        }
        admit_json(&record.payload, 0)?;
        let expected = match record.kind.as_str() {
            "action" if record.payload["operation"] == "agent.submit_input" => {
                &["operation", "input"][..]
            }
            "action" if record.payload["operation"] == "agent.cancel" => {
                &["operation", "conversation_id", "after_event"][..]
            }
            "action" if record.payload["operation"] == "agent.resume_interrupt" => {
                &["operation", "request"][..]
            }
            "request.begin" => &["operation", "input"][..],
            "request.resolve" => &["output"][..],
            "event.deliver" => &["event", "data"][..],
            "request.reject" if controls.contains_key(record.correlation.as_str()) => {
                &["error"][..]
            }
            "request.reject" => &["category", "status", "body"][..],
            _ => return Err(ReplayError::new("unsupported", "sdk-record-kind")),
        };
        require_keys(&record.payload, expected)?;
        match record.kind.as_str() {
            "action" => {
                let _: RuntimeAction = serde_json::from_value(record.payload.clone())
                    .map_err(|_| ReplayError::new("invalid_case", "runtime-action"))?;
            }
            "request.begin" => {
                if let Some(operation) = record.payload["operation"].as_str().filter(|op| {
                    [
                        super::control::RESUME,
                        super::control::HANDOFF,
                        super::control::RETRY,
                    ]
                    .contains(op)
                }) {
                    super::control::validate_input(operation, &record.payload["input"])?;
                    if requests.contains_key(record.correlation.as_str())
                        || effects.contains_key(record.correlation.as_str())
                        || controls
                            .insert(&record.correlation, (operation, false, false, false))
                            .is_some()
                    {
                        return Err(ReplayError::new("invalid_case", "duplicate-request"));
                    }
                    continue;
                }
                if record.payload["operation"] == "tool.effect" {
                    let input: super::effect::EffectInput =
                        serde_json::from_value(record.payload["input"].clone())
                            .map_err(|_| ReplayError::new("invalid_case", "effect-input"))?;
                    super::effect::validate_input(&input)?;
                    if effects.values().any(|closed| !closed) {
                        return Err(ReplayError::new("unsupported", "concurrent-effect-profile"));
                    }
                    if controls.contains_key(record.correlation.as_str())
                        || requests.contains_key(record.correlation.as_str())
                        || effects.insert(&record.correlation, false).is_some()
                    {
                        return Err(ReplayError::new("invalid_case", "duplicate-request"));
                    }
                    continue;
                }
                if record.payload["operation"] != "model.http" {
                    return Err(ReplayError::new("unsupported", "model-operation"));
                }
                let request: ModelHttpRequest =
                    serde_json::from_value(record.payload["input"].clone())
                        .map_err(|_| ReplayError::new("invalid_case", "model-http-request"))?;
                if request.method != "POST"
                    || !request.path.starts_with('/')
                    || request.path.contains(['?', '#'])
                {
                    return Err(ReplayError::new("unsupported", "model-http-path"));
                }
                let body: Value = serde_json::from_str(&request.body)
                    .map_err(|_| ReplayError::new("unsupported", "model-request-body"))?;
                admit_json(&body, 0)?;
                if controls.contains_key(record.correlation.as_str())
                    || effects.contains_key(record.correlation.as_str())
                    || requests
                        .insert(&record.correlation, (false, false, Vec::new()))
                        .is_some()
                {
                    return Err(ReplayError::new("invalid_case", "duplicate-request"));
                }
            }
            "request.resolve" | "request.reject" => {
                if let Some((operation, closed, acquired, _)) =
                    controls.get_mut(record.correlation.as_str())
                {
                    if *closed
                        || (*operation == super::control::RESUME && !*acquired)
                        || (*operation == super::control::HANDOFF
                            && record.kind != "request.resolve")
                        || (*operation == super::control::RETRY && record.kind != "request.resolve")
                    {
                        return Err(ReplayError::new("invalid_case", "control-outcome-order"));
                    }
                    if record.kind == "request.resolve" {
                        if *operation == super::control::RETRY {
                            require_keys(&record.payload["output"], &["cancelled"])?;
                            if !record.payload["output"]["cancelled"].is_boolean() {
                                return Err(ReplayError::new("invalid_case", "retry-outcome"));
                            }
                        } else {
                            require_keys(&record.payload["output"], &[])?;
                        }
                    } else {
                        admit_wire(
                            record.payload["error"]
                                .as_str()
                                .ok_or_else(|| ReplayError::new("invalid_case", "resume-error"))?
                                .as_bytes(),
                        )?;
                    }
                    *closed = true;
                    continue;
                }
                if let Some(closed) = effects.get_mut(record.correlation.as_str()) {
                    if *closed || record.kind != "request.resolve" {
                        return Err(ReplayError::new("invalid_case", "effect-outcome-order"));
                    }
                    let outcome: super::effect::EffectOutcome =
                        serde_json::from_value(record.payload["output"].clone())
                            .map_err(|_| ReplayError::new("invalid_case", "effect-output"))?;
                    outcome.validate()?;
                    *closed = true;
                    continue;
                }
                let entry = requests
                    .get_mut(record.correlation.as_str())
                    .ok_or_else(|| ReplayError::new("invalid_case", "unmatched-outcome"))?;
                if entry.0 || entry.1 {
                    return Err(ReplayError::new("invalid_case", "duplicate-outcome"));
                }
                entry.0 = true;
                if record.kind == "request.reject" {
                    let error = serde_json::from_value(record.payload.clone())
                        .map_err(|_| ReplayError::new("invalid_case", "http-error"))?;
                    validate_error(&error)?;
                    entry.1 = true;
                } else {
                    let response: ModelHttpResponse =
                        serde_json::from_value(record.payload["output"].clone())
                            .map_err(|_| ReplayError::new("invalid_case", "http-response"))?;
                    if !(200..300).contains(&response.status)
                        || response
                            .content_type
                            .as_ref()
                            .is_some_and(|v| http::HeaderValue::from_str(v).is_err())
                    {
                        return Err(ReplayError::new("invalid_case", "http-response"));
                    }
                }
            }
            "event.deliver" if record.payload["event"] == "runtime.prompt-context" => {
                let _: Vec<String> = serde_json::from_value(record.payload["data"].clone())
                    .map_err(|_| ReplayError::new("invalid_case", "prompt-context"))?;
            }
            "event.deliver" if record.payload["event"] == "runtime.system-context" => {
                if !record.payload["data"].is_string() {
                    return Err(ReplayError::new("invalid_case", "system-context"));
                }
            }
            "event.deliver" if record.payload["event"] == "runtime.user-metadata" => {
                require_keys(&record.payload["data"], &["local_date", "utc_offset"])?;
                let metadata: crate::checkpoint::ProviderMessageMetadata =
                    serde_json::from_value(record.payload["data"].clone())
                        .map_err(|_| ReplayError::new("invalid_case", "user-metadata"))?;
                if chrono::NaiveDate::parse_from_str(&metadata.local_date, "%Y-%m-%d").is_err()
                    || metadata.utc_offset.parse::<chrono::FixedOffset>().is_err()
                {
                    return Err(ReplayError::new("invalid_case", "user-metadata"));
                }
            }
            "event.deliver" if record.payload["event"] == super::control::APPROVAL => {
                require_keys(&record.payload["data"], &["conversation_id", "request_id"])?;
                if ["conversation_id", "request_id"].iter().any(|field| {
                    record.payload["data"][field]
                        .as_str()
                        .is_none_or(str::is_empty)
                }) {
                    return Err(ReplayError::new("invalid_case", "approval-event"));
                }
            }
            "event.deliver"
                if [super::control::ACQUIRED, super::control::WAITING]
                    .iter()
                    .any(|event| record.payload["event"] == *event) =>
            {
                require_keys(&record.payload["data"], &[])?;
                let (operation, closed, acquired, waiting) = controls
                    .get_mut(record.correlation.as_str())
                    .ok_or_else(|| ReplayError::new("invalid_case", "resume-acquire-order"))?;
                if *operation != super::control::RESUME || *closed || *acquired {
                    return Err(ReplayError::new("invalid_case", "resume-acquire-order"));
                }
                if record.payload["event"] == super::control::ACQUIRED {
                    *acquired = true;
                } else if *waiting {
                    return Err(ReplayError::new("invalid_case", "resume-acquire-order"));
                } else {
                    *waiting = true;
                }
            }
            "event.deliver" => {
                let entry = requests
                    .get_mut(record.correlation.as_str())
                    .ok_or_else(|| ReplayError::new("invalid_case", "unmatched-http-event"))?;
                let event = record.payload["event"]
                    .as_str()
                    .ok_or_else(|| ReplayError::new("invalid_case", "http-event"))?;
                if entry.1 || (!entry.0 && event != "model.http.abandoned") {
                    return Err(ReplayError::new("invalid_case", "http-event-order"));
                }
                match event {
                    "model.http.chunk" => {
                        require_keys(&record.payload["data"], &["base64"])?;
                        let encoded =
                            record.payload["data"]["base64"].as_str().ok_or_else(|| {
                                ReplayError::new("invalid_case", "http-body-encoding")
                            })?;
                        entry.2.extend(
                            STANDARD.decode(encoded).map_err(|_| {
                                ReplayError::new("invalid_case", "http-body-encoding")
                            })?,
                        );
                    }
                    "model.http.error" => {
                        let error = serde_json::from_value(record.payload["data"].clone())
                            .map_err(|_| ReplayError::new("invalid_case", "http-error"))?;
                        validate_error(&error)?;
                        entry.1 = true;
                    }
                    "model.http.end" | "model.http.abandoned" => {
                        require_keys(&record.payload["data"], &[])?;
                        entry.1 = true;
                    }
                    _ => return Err(ReplayError::new("unsupported", "model-http-event")),
                }
            }
            _ => return Err(ReplayError::new("unsupported", "sdk-record-kind")),
        }
    }
    if require_closed && controls.values().any(|(_, closed, _, _)| !closed) {
        return Err(ReplayError::new(
            "capture_incomplete",
            "unclosed-runtime-control",
        ));
    }
    if require_closed && effects.values().any(|closed| !closed) {
        return Err(ReplayError::new(
            "capture_incomplete",
            "unclosed-effect-request",
        ));
    }
    for (_, (_, closed, body)) in requests {
        if require_closed && !closed {
            return Err(ReplayError::new(
                "capture_incomplete",
                "unclosed-model-request",
            ));
        }
        admit_wire(&body)?;
    }
    Ok(())
}

fn require_keys(value: &Value, keys: &[&str]) -> Result<(), ReplayError> {
    if !value.as_object().is_some_and(|object| {
        object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
    }) {
        return Err(ReplayError::new("invalid_case", "payload-fields"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credential_fields_cannot_hide_in_wire_encoding_or_escaped_json_keys() {
        for text in [
            r#"{"api_key":"private"}"#,
            r#"data: {"access_\u0074oken":"private"}\n\n"#,
            r#"{"nested":{"Set-Cookie":"private"}}"#,
        ] {
            assert_eq!(
                admit_wire(text.as_bytes()).unwrap_err().code,
                "credential-field"
            );
        }
        admit_wire(b"data: {broken provider frame}\n\n").unwrap();
    }
    #[test]
    fn malformed_and_unclosed_capture_never_passes_validation() {
        let request = ModelHttpRequest {
            method: "POST".into(),
            path: "/responses".into(),
            streaming: true,
            body: "{}".into(),
        };
        let record = Record {
            record_id: "r1".into(),
            producer: "sdk".into(),
            epoch: 0,
            seq: 1,
            kind: "request.begin".into(),
            correlation: "q1".into(),
            caused_by: vec![],
            monotonic_offset_us: 0,
            payload: serde_json::json!({"operation":"model.http","input":request}),
        };
        assert_eq!(
            validate_records(std::slice::from_ref(&record))
                .unwrap_err()
                .code,
            "unclosed-model-request"
        );
        let mut invalid = record.clone();
        invalid.seq = 2;
        assert_eq!(
            validate_records(&[invalid]).unwrap_err().code,
            "record-integrity"
        );
        let mut invalid = record.clone();
        invalid.caused_by.push("future-record".into());
        assert_eq!(
            validate_records(&[invalid]).unwrap_err().code,
            "record-integrity"
        );
        let mut invalid = record;
        invalid.payload["unexpected"] = Value::Bool(true);
        assert_eq!(
            validate_records(&[invalid]).unwrap_err().code,
            "payload-fields"
        );
    }
}
