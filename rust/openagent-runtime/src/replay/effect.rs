//! Typed, scheduled external tool outcomes. Never execute a source fallback.
use super::{
    contract::{admit_json, admit_wire},
    ReplayError,
};
use rig::{
    message::ToolResultContent,
    tool::{ToolExecutionError, ToolOutput, ToolResult},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EffectInput {
    pub tool: String,
    pub arguments: Value,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum EffectOutcome {
    Success {
        content: rig::OneOrMany<ToolResultContent>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        plain_text_indices: Vec<usize>,
    },
    Error {
        error: EffectError,
    },
    Refused {
        error: EffectError,
    },
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EffectError {
    kind: String,
    message: String,
    content: rig::OneOrMany<ToolResultContent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    plain_text_indices: Vec<usize>,
    retryable: Option<bool>,
    code: Option<String>,
    http_status: Option<u16>,
}
fn invalid(code: &'static str) -> ReplayError {
    ReplayError::new("unsupported", code)
}
fn plain_text_indices(content: &rig::OneOrMany<ToolResultContent>) -> Vec<usize> {
    content
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            matches!(block, ToolResultContent::Text(text) if text.additional_params.is_none())
                .then_some(index)
        })
        .collect()
}
fn decode_output(
    content: &rig::OneOrMany<ToolResultContent>,
    plain: &[usize],
) -> Result<ToolOutput, ReplayError> {
    let mut content = content.clone();
    let mut seen = std::collections::BTreeSet::new();
    for &index in plain {
        if !seen.insert(index) {
            return Err(invalid("effect-text-shape"));
        }
        match content.iter_mut().nth(index) {
            Some(ToolResultContent::Text(text))
                if text.additional_params.as_ref().is_none_or(|value| {
                    value.as_object().is_some_and(|object| object.is_empty())
                }) =>
            {
                text.additional_params = None
            }
            _ => return Err(invalid("effect-text-shape")),
        }
    }
    Ok(ToolOutput::content(content))
}
impl EffectError {
    fn capture(error: &ToolExecutionError) -> Self {
        Self {
            kind: error.kind().as_str().into(),
            message: error.message().into(),
            content: error.model_output().as_content().clone(),
            plain_text_indices: plain_text_indices(error.model_output().as_content()),
            retryable: error.retryable(),
            code: error.code().map(str::to_owned),
            http_status: error.http_status(),
        }
    }
    fn decode(&self, refused: bool) -> Result<ToolExecutionError, ReplayError> {
        let mut error = if refused {
            if self.kind != "permission_denied" {
                return Err(invalid("effect-refusal-kind"));
            }
            ToolExecutionError::refused(&self.message)
        } else {
            match self.kind.as_str() {
                "invalid_args" => ToolExecutionError::invalid_args(&self.message),
                "timeout" => ToolExecutionError::timeout(&self.message),
                "cancelled" => ToolExecutionError::cancelled(&self.message),
                "not_found" => ToolExecutionError::not_found(&self.message),
                "permission_denied" => ToolExecutionError::permission_denied(&self.message),
                "rate_limited" => ToolExecutionError::rate_limited(&self.message),
                "provider" => ToolExecutionError::provider(&self.message),
                "network" => ToolExecutionError::network(&self.message),
                "other" => ToolExecutionError::other(&self.message),
                _ => return Err(invalid("effect-error-kind")),
            }
        };
        if let Some(retryable) = self.retryable {
            error = error.with_retryable(retryable);
        }
        if error.retryable() != self.retryable {
            return Err(invalid("effect-error-retryable"));
        }
        if let Some(code) = &self.code {
            error = error.with_code(code);
        }
        if let Some(status) = self.http_status {
            if !(100..600).contains(&status) {
                return Err(invalid("effect-error-status"));
            }
            error = error.with_http_status(status);
        }
        Ok(error.with_model_output(decode_output(&self.content, &self.plain_text_indices)?))
    }
}
impl EffectOutcome {
    pub(super) fn capture(result: &ToolResult) -> Result<Self, ReplayError> {
        let outcome = if let Some(error) = result.error() {
            Self::Error {
                error: EffectError::capture(error),
            }
        } else if let Some(error) = result.refusal() {
            Self::Refused {
                error: EffectError::capture(error),
            }
        } else if result.is_success() {
            Self::Success {
                content: result.output().as_content().clone(),
                plain_text_indices: plain_text_indices(result.output().as_content()),
            }
        } else {
            return Err(invalid("effect-skipped-execution"));
        };
        outcome.validate()?;
        Ok(outcome)
    }
    pub(super) fn validate(&self) -> Result<(), ReplayError> {
        let value = serde_json::to_value(self).map_err(|_| invalid("effect-output-json"))?;
        admit_json(&value, 0)?;
        let content = match self {
            Self::Success { content, .. } => content,
            Self::Error { error } | Self::Refused { error } => {
                admit_wire(error.message.as_bytes())?;
                &error.content
            }
        };
        for block in content.iter() {
            match block {
                ToolResultContent::Text(text) => admit_wire(text.text.as_bytes())?,
                ToolResultContent::Json { value } => admit_json(value, 0)?,
                _ => return Err(invalid("effect-content-capability")),
            }
        }
        let _ = self.decode()?;
        Ok(())
    }
    pub(super) fn decode(&self) -> Result<Result<ToolOutput, ToolExecutionError>, ReplayError> {
        Ok(match self {
            Self::Success {
                content,
                plain_text_indices,
            } => Ok(decode_output(content, plain_text_indices)?),
            Self::Error { error } => Err(error.decode(false)?),
            Self::Refused { error } => Err(error.decode(true)?),
        })
    }
}
pub(super) fn validate_input(input: &EffectInput) -> Result<(), ReplayError> {
    if input.tool != "echo" || !input.arguments.is_object() {
        return Err(invalid("effect-adapter"));
    }
    admit_json(&input.arguments, 0)
}

struct CaptureGuard {
    session: super::ModelIoSession,
    id: String,
    completed: bool,
}
impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.session.invalidate("effect-execution-abandoned");
        }
    }
}
/// Called at the existing composed tool boundary after argument/approval checks
/// and timeout stripping. Capture never changes the ordinary execution result.
pub(crate) async fn observe<F>(
    session: super::ModelIoSession,
    tool: &str,
    arguments: Value,
    execute: F,
) -> Result<ToolOutput, ToolExecutionError>
where
    F: std::future::Future<Output = ToolResult>,
{
    let input = EffectInput {
        tool: tool.into(),
        arguments,
    };
    if session.replaying() {
        let result = async {
            validate_input(&input)?;
            let outcome = session
                .begin_effect_replay(&input)?
                .await
                .map_err(|_| ReplayError::new("runner_failed", "effect-outcome-unavailable"))?;
            outcome.decode()
        }
        .await;
        return match result {
            Ok(result) => result,
            Err(error) => {
                session.fail(error.code);
                Err(ToolExecutionError::refused(error.code))
            }
        };
    }
    let mut guard = CaptureGuard {
        id: session.capture_effect_begin(&input),
        session: session.clone(),
        completed: false,
    };
    let result = execute.await;
    match EffectOutcome::capture(&result) {
        Ok(outcome) => session.capture_effect_result(&guard.id, &outcome),
        Err(error) => session.invalidate(error.code),
    }
    guard.completed = true;
    if let Some(error) = result.error().or_else(|| result.refusal()) {
        Err(error.clone())
    } else {
        Ok(result.output().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn serialized_outcomes_preserve_plain_text_and_explicit_empty_text_parameters() {
        for params in [None, Some(json!({})), Some(json!({"source":"fixture"}))] {
            let output = ToolOutput::one(ToolResultContent::Text(rig::message::Text {
                text: "fixture text".into(),
                additional_params: params,
            }));
            let outcome = EffectOutcome::capture(&ToolResult::success(output.clone())).unwrap();
            let decoded: EffectOutcome =
                serde_json::from_slice(&serde_json::to_vec(&outcome).unwrap()).unwrap();
            let restored = decoded.decode().unwrap().unwrap();
            assert_eq!(restored, output);
            assert_eq!(restored.render(), output.render());
            let failed =
                ToolExecutionError::network("fixture failure").with_model_output(output.clone());
            let outcome = EffectOutcome::capture(&ToolResult::failed(failed)).unwrap();
            let decoded: EffectOutcome =
                serde_json::from_slice(&serde_json::to_vec(&outcome).unwrap()).unwrap();
            assert_eq!(
                decoded.decode().unwrap().unwrap_err().model_output(),
                &output
            );
        }
    }
    #[test]
    fn errors_and_refusals_preserve_typed_content_and_disposition() {
        for refused in [false, true] {
            let error = if refused {
                ToolExecutionError::refused("fixture refusal")
            } else {
                ToolExecutionError::network("fixture network failure")
            };
            let error = error
                .with_code("fixture-code")
                .with_http_status(503)
                .with_retryable(false)
                .with_model_output(ToolOutput::json(
                    json!({"reason":"fixture","next":"repair"}),
                ));
            let outcome = EffectOutcome::capture(&ToolResult::failed(error)).unwrap();
            let bytes = serde_json::to_vec(&outcome).unwrap();
            let decoded: EffectOutcome = serde_json::from_slice(&bytes).unwrap();
            let restored = decoded.decode().unwrap().unwrap_err();
            assert_eq!(restored.is_refusal(), refused);
            assert_eq!(
                restored.kind().as_str(),
                if refused {
                    "permission_denied"
                } else {
                    "network"
                }
            );
            assert_eq!(restored.retryable(), Some(false));
            assert_eq!(restored.code(), Some("fixture-code"));
            assert_eq!(restored.http_status(), Some(503));
            assert_eq!(
                restored.model_output().as_json(),
                Some(&json!({"reason":"fixture","next":"repair"}))
            );
        }
    }
    #[test]
    fn credential_shaped_tool_text_and_unknown_error_codecs_refuse_capture() {
        let result = ToolResult::success(ToolOutput::text(r#"{"access_token":"private"}"#));
        assert_eq!(
            EffectOutcome::capture(&result).err().unwrap().code,
            "credential-field"
        );
        let result = ToolResult::success(ToolOutput::json(json!({"answer":7})));
        let outcome = EffectOutcome::capture(&result).unwrap();
        let mut value = serde_json::to_value(outcome).unwrap();
        value["unexpected"] = json!(true);
        assert!(serde_json::from_value::<EffectOutcome>(value).is_err());
        let error = ToolExecutionError::network("fixture");
        let mut value =
            serde_json::to_value(EffectOutcome::capture(&ToolResult::failed(error)).unwrap())
                .unwrap();
        value["error"]["kind"] = json!("unknown-failure");
        let outcome: EffectOutcome = serde_json::from_value(value).unwrap();
        assert_eq!(outcome.validate().unwrap_err().code, "effect-error-kind");
    }
}
