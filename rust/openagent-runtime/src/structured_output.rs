use rig::extractor::ExtractorBuilder;
use rig::message::{Message, UserContent};
use rig::{operation::Completion, DynModel};
use schemars::JsonSchema;
use serde::{de::DeserializeOwned, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct SubmissionObserved(Arc<AtomicBool>);

impl rig::agent::AgentHook for SubmissionObserved {
    async fn on_model_turn_finished(
        &self,
        _ctx: &rig::agent::HookContext,
        event: rig::agent::ModelTurnFinished<'_>,
    ) -> rig::agent::ModelTurnAction {
        self.0.store(
            event.content.iter().any(|part| {
                matches!(part,
                    rig::message::AssistantContent::ToolCall(call) if call.function.name == "submit"
                )
            }),
            Ordering::SeqCst,
        );
        rig::agent::ModelTurnAction::continue_run()
    }
}

/// Rig owns the output schema, submit function, and typed decoding. The caller
/// owns semantic validation and the configured retry/fallback budget.
pub(crate) async fn extract_validated<T>(
    model: DynModel<Completion>,
    preamble: &str,
    prompt: Message,
    options: rig::completion::GenerationOptions,
    validate: impl Fn(&T) -> Result<(), String> + Send + Sync,
) -> Result<T, String>
where
    T: DeserializeOwned + Serialize + JsonSchema + Send + Sync + 'static,
{
    let submitted = Arc::new(AtomicBool::new(false));
    let builder = ExtractorBuilder::<T>::from_agent_builder(
        rig::agent::AgentBuilder::new(model).options(options),
    )
    .add_hook(SubmissionObserved(submitted.clone()))
    .append_preamble(preamble)
    .retries(0);
    let response = builder
        .build()
        .extract(prompt)
        .await
        .map_err(|error| match error {
            rig::completion::StructuredOutputError::EmptyResponse => {
                "structured extraction returned no data".to_owned()
            }
            rig::completion::StructuredOutputError::Deserialization { error, .. } => {
                format!("structured extraction decoding failed: {error}")
            }
            error => format!("structured extraction request failed: {error}"),
        })?
        .output;
    // Rig accepts schema-valid text as a fallback; Flash requires an explicit
    // submission so missing tool use consumes the caller's retry budget.
    if !submitted.load(Ordering::SeqCst) {
        return Err("structured extraction returned no data".to_owned());
    }
    validate(&response)
        .map_err(|error| format!("structured extraction validation failed: {error}"))?;
    Ok(response)
}

/// Inspector records the actual input shape without duplicating media payloads.
pub(crate) fn trace_prompt(prompt: &Message) -> String {
    let Message::User { content } = prompt else {
        return String::new();
    };
    content
        .iter()
        .map(|part| match part {
            UserContent::Text(text) => text.text.clone(),
            UserContent::Image(_) => "[image input]".to_string(),
            UserContent::Document(_) => "[document input]".to_string(),
            UserContent::Audio(_) => "[audio input]".to_string(),
            UserContent::Video(_) => "[video input]".to_string(),
            UserContent::ToolResult(_) => "[tool result input]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
