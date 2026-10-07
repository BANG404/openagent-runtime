use rig::completion::CompletionModel;
use rig::extractor::{ExtractionError, ExtractorBuilder};
use schemars::JsonSchema;
use serde::{de::DeserializeOwned, Serialize};

/// Rig owns the output schema, submit function, and typed decoding. The caller
/// owns semantic validation and the configured retry/fallback budget.
pub(crate) async fn extract_validated<M, T>(
    model: M,
    preamble: &str,
    prompt: &str,
    additional_params: Option<serde_json::Value>,
    validate: impl Fn(&T) -> Result<(), String> + Send + Sync,
) -> Result<T, String>
where
    M: CompletionModel,
    T: DeserializeOwned + Serialize + JsonSchema + Send + Sync + 'static,
{
    let builder = ExtractorBuilder::<_, T>::new(model)
        .preamble(preamble)
        .retries(0);
    let builder = if let Some(params) = additional_params {
        builder.additional_params(params)
    } else {
        builder
    };
    let response = builder
        .build()
        .extract(prompt)
        .await
        .map_err(|error| match error {
            ExtractionError::NoData => "structured extraction returned no data".to_string(),
            ExtractionError::DeserializationError(error) => {
                format!("structured extraction decoding failed: {error}")
            }
            error => format!("structured extraction request failed: {error}"),
        })?;
    validate(&response)
        .map_err(|error| format!("structured extraction validation failed: {error}"))?;
    Ok(response)
}
