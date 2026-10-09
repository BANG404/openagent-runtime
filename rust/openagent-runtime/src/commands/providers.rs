use super::*;
use crate::replay::http::ModelHttpClient;
use bytes::Bytes;
use rig::http_client::{
    HttpClientExt, LazyBody, MultipartForm, Request, Response, Result as HttpResult,
    StreamingResponse,
};
use rig::wasm_compat::WasmCompatSend;
use std::future::Future;

#[derive(Deserialize)]
pub struct ProviderProbeRequest {
    pub provider: ProviderConfig,
}

#[derive(Serialize)]
pub struct ProviderProbeResult {
    pub ok: bool,
    pub message: String,
    pub models: Vec<String>,
}

// ─── Provider Helpers ─────────────────────────────────────────────────────────

pub(super) fn make_anthropic_client(
    api_key: &str,
    base_url: &str,
) -> Result<anthropic::Client<ModelHttpClient>, String> {
    let builder = anthropic::Client::builder()
        .api_key(api_key)
        .http_client(ModelHttpClient::default());
    let builder = if base_url.trim().is_empty() {
        builder
    } else {
        builder.base_url(base_url.trim())
    };
    builder.build().map_err(|e| e.to_string())
}

pub(super) fn make_anthropic_completion_model(
    api_key: &str,
    base_url: &str,
    model_name: &str,
) -> Result<anthropic::completion::CompletionModel<ModelHttpClient>, String> {
    let client = make_anthropic_client(api_key, base_url)?;
    Ok(
        anthropic::completion::CompletionModel::with_model(client, model_name)
            .with_automatic_caching(),
    )
}

#[derive(Clone, Debug, Default)]
pub(super) struct OpenAiCompatibilityHttpClient {
    inner: ModelHttpClient,
}

fn omit_openai_image_detail<T>(request: Request<T>) -> Request<Bytes>
where
    T: Into<Bytes>,
{
    let (parts, body) = request.into_parts();
    let body = body.into();
    if !parts.uri.path().ends_with("/chat/completions") {
        return Request::from_parts(parts, body);
    }

    let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return Request::from_parts(parts, body);
    };
    let Some(messages) = json
        .get_mut("messages")
        .and_then(|value| value.as_array_mut())
    else {
        return Request::from_parts(parts, body);
    };
    for message in messages {
        let Some(content) = message
            .get_mut("content")
            .and_then(|value| value.as_array_mut())
        else {
            continue;
        };
        for item in content {
            if item.get("type").and_then(|value| value.as_str()) != Some("image_url") {
                continue;
            }
            if let Some(image_url) = item
                .get_mut("image_url")
                .and_then(|value| value.as_object_mut())
            {
                image_url.remove("detail");
            }
        }
    }

    match serde_json::to_vec(&json) {
        Ok(body) => Request::from_parts(parts, Bytes::from(body)),
        Err(_) => Request::from_parts(parts, body),
    }
}

impl HttpClientExt for OpenAiCompatibilityHttpClient {
    fn send<T, U>(
        &self,
        request: Request<T>,
    ) -> impl Future<Output = HttpResult<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        T: Into<Bytes> + WasmCompatSend,
        U: From<Bytes> + WasmCompatSend + 'static,
    {
        let request = omit_openai_image_detail(request);
        let is_responses = request.uri().path().ends_with("/responses");
        let inner = self.inner.clone();
        async move {
            let response = inner.send::<_, Bytes>(request).await?;
            let normalize = is_responses && response.status().is_success();
            let (parts, body) = response.into_parts();
            let body: LazyBody<U> = Box::pin(async move {
                let bytes = body.await?;
                let normalized = normalize
                    .then(|| std::str::from_utf8(&bytes).ok())
                    .flatten()
                    .and_then(crate::openai_compat::normalize_responses_body);
                Ok(U::from(normalized.map(Bytes::from).unwrap_or(bytes)))
            });
            Ok(Response::from_parts(parts, body))
        }
    }

    fn send_multipart<U>(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = HttpResult<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        U: From<Bytes> + WasmCompatSend + 'static,
    {
        self.inner.send_multipart(request)
    }

    fn send_streaming<T>(
        &self,
        request: Request<T>,
    ) -> impl Future<Output = HttpResult<StreamingResponse>> + WasmCompatSend
    where
        T: Into<Bytes> + WasmCompatSend,
    {
        let request = omit_openai_image_detail(request);
        // Compatible services answer the Responses API with wire shapes rig
        // cannot always decode; a dropped terminal frame silently loses the
        // provider's token usage, which the transcript's cache footer needs.
        let is_responses = request.uri().path().ends_with("/responses");
        let inner = self.inner.clone();
        async move {
            let response = inner.send_streaming(request).await?;
            if is_responses {
                let (parts, body) = response.into_parts();
                let body: rig::http_client::sse::BoxedStream =
                    Box::pin(crate::openai_compat::ResponsesSseStream::new(body));
                return Ok(Response::from_parts(parts, body));
            }
            Ok(response)
        }
    }
}

pub(super) fn make_openai_responses_client(
    api_key: &str,
    base_url: &str,
) -> Result<openai::Client<OpenAiCompatibilityHttpClient>, String> {
    let builder = openai::Client::builder()
        .api_key(api_key)
        .http_client(OpenAiCompatibilityHttpClient::default());
    let normalized_base_url = crate::config::normalize_openai_base_url(base_url);
    let builder = builder.base_url(normalized_base_url);
    builder.build().map_err(|e| e.to_string())
}

pub(super) fn make_openai_completions_client(
    api_key: &str,
    base_url: &str,
) -> Result<openai::CompletionsClient<OpenAiCompatibilityHttpClient>, String> {
    let builder = openai::CompletionsClient::builder()
        .api_key(api_key)
        .http_client(OpenAiCompatibilityHttpClient::default());
    let normalized_base_url = crate::config::normalize_openai_base_url(base_url);
    let builder = builder.base_url(normalized_base_url);
    builder.build().map_err(|e| e.to_string())
}

macro_rules! configured_api_key_client {
    ($module:ident, $api_key:expr, $base_url:expr) => {{
        let builder = rig::providers::$module::Client::builder()
            .api_key($api_key)
            .http_client($crate::replay::http::ModelHttpClient::default());
        let builder = if $base_url.trim().is_empty() {
            builder
        } else {
            builder.base_url($base_url.trim())
        };
        builder.build().map_err(|error| error.to_string())?
    }};
}

/// Build a Rig provider client whose completion model speaks the OpenAI
/// Responses dialect.
///
/// Rig's client for these providers is generic over its HTTP client, so a
/// built-in Responses provider shares [`OpenAiCompatibilityHttpClient`] with the
/// configurable OpenAI provider instead of waiting for a provider-specific
/// workaround for the same wire shapes.
macro_rules! configured_responses_client {
    ($module:ident, $api_key:expr, $base_url:expr) => {{
        let builder = rig::providers::$module::Client::builder()
            .api_key($api_key)
            .http_client(crate::commands::providers::OpenAiCompatibilityHttpClient::default());
        let builder = if $base_url.trim().is_empty() {
            builder
        } else {
            builder.base_url($base_url.trim())
        };
        builder.build().map_err(|error| error.to_string())?
    }};
}

pub(crate) fn emit_provider_auth_device_code(
    events: &crate::RuntimeEventEmitter,
    verification_uri: &str,
    user_code: &str,
) -> Result<(), crate::EventSinkError> {
    events.emit(
        "provider-auth-device-code",
        serde_json::json!({
            "provider": "chatgpt",
            "verification_uri": verification_uri,
            "user_code": user_code,
        }),
    )
}

/// Build a Rig 0.41 provider-native completion model and execute the supplied
/// block with it. Every branch is intentionally concrete so provider dialect
/// behavior stays in Rig's built-in client and `OpenAICompatibleProvider`
/// hooks instead of being flattened into OpenAgent's generic OpenAI client.
macro_rules! with_provider_completion_model {
    ($provider:expr, $api_key:expr, $base_url:expr, $openai_api_mode:expr, $model_name:expr, $auth_events:expr, |$model:ident| $body:block) => {{
        match $provider {
            "anthropic" => {
                let $model = make_anthropic_completion_model($api_key, $base_url, $model_name)?;
                $body
            }
            "openai" => {
                match $openai_api_mode {
                    $crate::config::OpenAiApiMode::Responses => {
                        let client = make_openai_responses_client($api_key, $base_url)?;
                        let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                        $body
                    }
                    $crate::config::OpenAiApiMode::ChatCompletions => {
                        let client = make_openai_completions_client($api_key, $base_url)?;
                        let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                        $body
                    }
                }
            }
            "azure" => {
                if $base_url.trim().is_empty() {
                    return Err("Azure OpenAI requires its resource endpoint URL".to_string());
                }
                let client = rig::providers::azure::Client::builder()
                    .api_key(rig::providers::azure::AzureOpenAIAuth::ApiKey(
                        $api_key.to_string(),
                    ))
                    .azure_endpoint($base_url.trim().to_string())
                    .http_client($crate::replay::http::ModelHttpClient::default())
                    .build()
                    .map_err(|error| error.to_string())?;
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "chatgpt" => {
                if let Some(session) = $crate::replay::session::active() {
                    if $api_key.trim().is_empty() {
                        if session.replaying() { session.fail("unsupported-replay-oauth"); return Err("unsupported-replay-oauth".to_string()); }
                        session.invalidate("unsupported-capture-oauth");
                    }
                }
                let builder = rig::providers::chatgpt::Client::builder()
                    .http_client(
                        crate::commands::providers::OpenAiCompatibilityHttpClient::default(),
                    );
                let builder = if $base_url.trim().is_empty() {
                    builder
                } else {
                    builder.base_url($base_url.trim())
                };
                let client = if $api_key.trim().is_empty() {
                    let builder = builder.oauth();
                    let builder = if let Some(events) = $auth_events {
                        builder.on_device_code(move |prompt| {
                            if let Err(error) = $crate::commands::providers::emit_provider_auth_device_code(
                                &events,
                                &prompt.verification_uri,
                                &prompt.user_code,
                            ) {
                                tracing::warn!(%error, "failed to emit provider auth device code");
                            }
                        })
                    } else {
                        builder.allow_device_flow(false)
                    };
                    builder.build()
                } else {
                    builder.api_key($api_key).build()
                }
                .map_err(|error| error.to_string())?;
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "ollama" => {
                let builder =
                    rig::providers::ollama::Client::builder().api_key($api_key.to_string()).http_client($crate::replay::http::ModelHttpClient::default());
                let builder = if $base_url.trim().is_empty() {
                    builder
                } else {
                    builder.base_url($base_url.trim())
                };
                let client = builder.build().map_err(|error| error.to_string())?;
                let $model = $crate::model::IdentifiedOllamaModel(
                    rig::client::CompletionClient::completion_model(&client, $model_name),
                );
                $body
            }
            "llamafile" => {
                let builder =
                    rig::providers::llamafile::Client::builder().api_key(rig::client::Nothing).http_client($crate::replay::http::ModelHttpClient::default());
                let builder = if $base_url.trim().is_empty() {
                    builder
                } else {
                    builder.base_url($base_url.trim())
                };
                let client = builder.build().map_err(|error| error.to_string())?;
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "gemini" => {
                let client = configured_api_key_client!(gemini, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "mistral" => {
                let client = configured_api_key_client!(mistral, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "cohere" => {
                let client = configured_api_key_client!(cohere, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "xai" => {
                let client = configured_responses_client!(xai, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "perplexity" => {
                let client = configured_api_key_client!(perplexity, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "deepseek" => {
                let client = configured_api_key_client!(deepseek, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "groq" => {
                let client = configured_api_key_client!(groq, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "together" => {
                let client = configured_api_key_client!(together, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "openrouter" => {
                let client = configured_api_key_client!(openrouter, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "hyperbolic" => {
                let client = configured_api_key_client!(hyperbolic, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "moonshot" => {
                let client = configured_api_key_client!(moonshot, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "minimax" => {
                let client = configured_api_key_client!(minimax, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "zai" => {
                let client = configured_api_key_client!(zai, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "xiaomimimo" => {
                let client = configured_api_key_client!(xiaomimimo, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "mira" => {
                let client = configured_api_key_client!(mira, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "doubleword" => {
                let client = configured_api_key_client!(doubleword, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            "huggingface" => {
                let client = configured_api_key_client!(huggingface, $api_key, $base_url);
                let $model = rig::client::CompletionClient::completion_model(&client, $model_name);
                $body
            }
            other => return Err(format!("Unsupported provider type: {other}")),
        }
    }};
}

/// Execute a block with either a host-registered completion backend or the
/// built-in Rig provider selected by configuration. Both paths yield a normal
/// Rig `CompletionModel`, so the surrounding Agent loop and all runtime
/// persistence invariants remain identical.
macro_rules! with_runtime_completion_model {
    ($state:expr, $agent:expr, $auth_events:expr, |$model:ident| $body:block) => {{
        if let Some(backend) = $state
            .model_backends
            .get($agent.provider_id.as_str())
            .cloned()
        {
            let $model = crate::model::RuntimeCompletionModel::new(backend, $agent.model.as_str());
            Box::pin(async { $body }).await
        } else {
            with_provider_completion_model!(
                $agent.provider.as_str(),
                &$agent.api_key,
                &$agent.base_url,
                $agent.openai_api_mode,
                $agent.model.as_str(),
                $auth_events,
                |$model| { Box::pin(async { $body }).await }
            )
        }
    }};
}

/// Resolve a host backend from the active facade submission scope. Structured
/// flash requests, compaction, approval classification, and the main chat turn
/// therefore use the same backend without threading host state through every
/// internal helper.
macro_rules! with_active_completion_model {
    ($agent:expr, $auth_events:expr, |$model:ident| $body:block) => {{
        if let Some(backend) = crate::model::active_model_backend($agent.provider_id.as_str()) {
            let $model = crate::model::RuntimeCompletionModel::new(backend, $agent.model.as_str());
            Box::pin(async { $body }).await
        } else {
            with_provider_completion_model!(
                $agent.provider.as_str(),
                &$agent.api_key,
                &$agent.base_url,
                $agent.openai_api_mode,
                $agent.model.as_str(),
                $auth_events,
                |$model| { Box::pin(async { $body }).await }
            )
        }
    }};
}

/// Run compaction as an internal Chat-model turn. The complete provider
/// history stays in the request prefix so providers can reuse their prompt
/// cache; the compaction instruction is the final user message and no tools
/// are exposed.
pub(crate) async fn request_chat_compaction_summary(
    agent_config: &AgentConfig,
    system_prompt: &str,
    history: &[Message],
    instruction: &str,
) -> Result<String, String> {
    let prompt = Message::User {
        content: OneOrMany::one(UserContent::Text(Text::new(instruction.to_string()))),
    };
    let history = history.to_vec();
    with_active_completion_model!(agent_config, None::<crate::RuntimeEventEmitter>, |model| {
        let agent = rig::agent::AgentBuilder::new(model)
            .preamble(system_prompt)
            .build();
        let mut stream = agent.stream_chat(prompt, history).max_turns(1).await;
        let mut output = None;
        while let Some(item) = futures::StreamExt::next(&mut stream).await {
            match item {
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    output = Some(response.output);
                }
                Ok(_) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        output.ok_or_else(|| "compaction Chat model returned no text".to_string())
    })
}

pub(crate) fn reasoning_to_stream_text(reasoning: &rig::message::Reasoning) -> String {
    reasoning
        .content
        .iter()
        .map(|content| match content {
            rig::message::ReasoningContent::Text { text, .. } => text.clone(),
            rig::message::ReasoningContent::Summary(text) => text.clone(),
            rig::message::ReasoningContent::Encrypted(_)
            | rig::message::ReasoningContent::Redacted { .. } => String::new(),
            _ => String::new(),
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("")
}

pub(crate) fn split_thinking_segments(input: &str, in_thinking: &mut bool) -> Vec<(bool, String)> {
    let mut segments = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let needle = if *in_thinking { "</think>" } else { "<think>" };
        let lower = rest.to_ascii_lowercase();
        if let Some(idx) = lower.find(needle) {
            let (before, after_start) = rest.split_at(idx);
            if !before.is_empty() {
                segments.push((*in_thinking, before.to_string()));
            }
            rest = &after_start[needle.len()..];
            *in_thinking = !*in_thinking;
        } else {
            segments.push((*in_thinking, rest.to_string()));
            break;
        }
    }
    segments
}

#[cfg(test)]
mod compatibility_http_client_tests {
    use super::{
        emit_provider_auth_device_code, make_anthropic_completion_model, omit_openai_image_detail,
    };
    use rig::http_client::Request;

    #[test]
    fn chat_completion_request_omits_image_detail_only_from_image_parts() {
        let request = Request::post("https://api.example.com/v1/chat/completions")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "model": "vision",
                    "messages": [{
                        "role": "user",
                        "content": [
                            {"type": "text", "text": "inspect"},
                            {
                                "type": "image_url",
                                "image_url": {
                                    "url": "data:image/png;base64,aW1hZ2U=",
                                    "detail": "auto"
                                }
                            },
                            {
                                "type": "text",
                                "text": "preserve nested tool-shaped data",
                                "metadata": {"image_url": {"detail": "keep"}}
                            }
                        ]
                    }]
                }))
                .expect("request json"),
            )
            .expect("request");

        let request = omit_openai_image_detail(request);
        let json: serde_json::Value =
            serde_json::from_slice(request.body()).expect("rewritten json");

        assert!(json["messages"][0]["content"][1]["image_url"]
            .get("detail")
            .is_none());
        assert_eq!(
            json["messages"][0]["content"][2]["metadata"]["image_url"]["detail"],
            "keep"
        );
    }

    #[test]
    fn non_chat_request_body_is_unchanged() {
        let body = br#"{"image_url":{"detail":"auto"}}"#.to_vec();
        let request = Request::post("https://api.example.com/v1/embeddings")
            .body(body.clone())
            .expect("request");

        let request = omit_openai_image_detail(request);

        assert_eq!(request.body().as_ref(), body);
    }

    #[test]
    fn anthropic_compatible_model_has_required_max_tokens_fallback() {
        let model = make_anthropic_completion_model("test-key", "", "MiniMax-M3")
            .expect("Anthropic-compatible model");

        assert_eq!(model.default_max_tokens, Some(2_048));
    }

    #[tokio::test]
    async fn chatgpt_device_code_uses_the_runtime_event_contract() {
        let bus = crate::RuntimeEventBus::new(1);
        let mut receiver = bus.subscribe();

        emit_provider_auth_device_code(
            &bus.emitter(),
            "https://auth.openai.com/codex/device",
            "ABCD-EFGH",
        )
        .expect("device-code event should emit");

        let event = receiver.recv().await.expect("device-code event");
        assert_eq!(event.name, "provider-auth-device-code");
        assert_eq!(
            event.payload,
            serde_json::json!({
                "provider": "chatgpt",
                "verification_uri": "https://auth.openai.com/codex/device",
                "user_code": "ABCD-EFGH",
            })
        );
    }
}

pub(super) fn resolve_tracked_file_path(raw: &str, workspace: Option<&str>) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else if let Some(workspace) = workspace {
        PathBuf::from(workspace).join(path)
    } else {
        path
    }
}

pub(super) fn apply_patch_paths(patch: &str) -> Vec<(String, String)> {
    let mut paths = Vec::new();
    let mut update_source = None;
    for line in patch.lines() {
        let trimmed = line.trim();
        if let Some(path) = trimmed.strip_prefix("*** Update File: ") {
            let path = path.trim();
            if !path.is_empty() {
                update_source = Some(path.to_string());
                paths.push((path.to_string(), "apply_patch".to_string()));
            }
        } else if let Some(path) = trimmed.strip_prefix("*** Add File: ") {
            let path = path.trim();
            if !path.is_empty() {
                paths.push((path.to_string(), "apply_patch".to_string()));
            }
        } else if let Some(path) = trimmed.strip_prefix("*** Delete File: ") {
            let path = path.trim();
            if !path.is_empty() {
                paths.push((path.to_string(), "delete".to_string()));
            }
        } else if let Some(path) = trimmed.strip_prefix("*** Move to: ") {
            let path = path.trim();
            if !path.is_empty() {
                if let Some(source) = update_source.take() {
                    if let Some(index) = paths.iter().rposition(|(existing, operation)| {
                        existing == &source && operation == "apply_patch"
                    }) {
                        paths.remove(index);
                    }
                    paths.push((path.to_string(), "apply_patch".to_string()));
                    paths.push((source, "delete".to_string()));
                } else {
                    paths.push((path.to_string(), "apply_patch".to_string()));
                }
            }
        }
    }
    paths
}

pub(super) async fn snapshot_tool_file_state(
    state: &AppState,
    tool_name: &str,
    args: &serde_json::Value,
) -> Vec<(String, Option<String>, String)> {
    if !matches!(tool_name, "write_file" | "edit_file" | "apply_patch") {
        return Vec::new();
    }
    let paths = if tool_name == "apply_patch" {
        args.get("patch")
            .and_then(|value| value.as_str())
            .map(apply_patch_paths)
            .unwrap_or_default()
    } else {
        args.get("file_path")
            .and_then(|value| value.as_str())
            .map(|path| vec![(path.to_string(), tool_name.to_string())])
            .unwrap_or_default()
    };

    let mut snapshots = Vec::new();
    for (raw, operation) in paths {
        let workspace = state.current_workspace.lock().await.clone();
        let path = resolve_tracked_file_path(&raw, workspace.as_deref())
            .to_string_lossy()
            .to_string();
        let old_content = tokio::fs::read_to_string(&path).await.ok();
        snapshots.push((path, old_content, operation));
    }
    snapshots
}

// ─── Streaming macro with file-change tracking ────────────────────────────────
//
// $snapshot_q : &mut VecDeque<Option<Vec<(String, Option<String>, String)>>>
//               Each element = all paths touched by one file-changing tool call
// $pending_fc : &mut Vec<FileChange>
// $tools_used : &mut Vec<String>
// $ck_id      : &str  (checkpoint_id for new FileChange records)
// $cid        : &str  (conv_id)

macro_rules! stream_chat_agent_tracked {
    (
        $runtime:expr, $cid:expr, $agent:expr, $prompt:expr, $prompt_text:expr, $history:expr, $cancel:expr,
        $snapshot_q:expr, $pending_fc:expr, $tools_used:expr, $ck_id:expr, $max_turns:expr,
        $config:expr, $fallback_agent:expr, $system_prompt:expr,
        $context_compaction_threshold:expr, $checkpoint_writer:expr, $lifecycle_hook:expr
    ) => {{
        // Keep the provider/tool streaming state on the heap. This macro is
        // instantiated once for every concrete Rig provider branch; polling
        // the resulting aggregate future inline can exceed Tokio's default
        // worker-thread stack in debug builds before the first network await.
        Box::pin(async {
            let runtime_events = $runtime.state().events.clone();
            let mut history_vec: Vec<Message> = $history.collect();
            let mut prompt_message: Message = $prompt.clone();

            let mut full_response = String::new();
            let mut was_cancelled = false;
            let mut was_runtime_compacted = false;
            let mut runtime_compacted_history: Option<Vec<Message>> = None;
            let mut stream_error: Option<String> = None;
            let mut interrupt: Option<ChatInterrupt> = None;
            let mut usage = rig::completion::Usage::default();
            let mut last_usage = rig::completion::Usage::default();
            let mut in_tagged_thinking = false;
            let mut temporary_terminal_poll = false;
            let mut stream_items: Vec<serde_json::Value> = Vec::new();
            let mut mcp_ui_by_internal_call: std::collections::HashMap<
                String,
                crate::mcp::McpUiInvocation,
            > = std::collections::HashMap::new();
            let mut load_tool_calls = std::collections::HashSet::<String>::new();
            let mut cancel_rx = $cancel.subscribe();
            let mut pause_rx = $cancel.subscribe_stream_pause();
            let mut disconnect_rx = $cancel.subscribe_disconnect();
            let _active_model_request = $cancel.begin_model_request();

            'after_compaction: loop {
                $checkpoint_writer
                    .begin_request(&history_vec, &prompt_message)
                    .await;
                let mut stream = $agent
                    .stream_chat(prompt_message.clone(), history_vec.clone())
                    .max_turns($max_turns)
                    .await;
            loop {
                if $cancel.is_cancelled() {
                    was_cancelled = true;
                    break;
                }
                if $cancel.is_stream_paused() {
                    tokio::select! {
                        biased;
                        changed = cancel_rx.changed() => {
                            if changed.is_ok() && *cancel_rx.borrow() {
                                was_cancelled = true;
                                break;
                            }
                        }
                        changed = disconnect_rx.changed() => {
                            if changed.is_ok() {
                                stream_error = Some("Model request disconnected from OpenAgent Dev Inspector".to_string());
                                tracing::warn!(
                                    conv_id = $cid,
                                    "debug inspector disconnected active model request"
                                );
                                break;
                            }
                        }
                        _ = pause_rx.changed() => {}
                    }
                    continue;
                }
                let item = tokio::select! {
                    biased;
                    changed = cancel_rx.changed() => {
                        if changed.is_ok() && *cancel_rx.borrow() {
                            was_cancelled = true;
                            break;
                        }
                        continue;
                    }
                    changed = disconnect_rx.changed() => {
                        if changed.is_ok() {
                            stream_error = Some("Model request disconnected from OpenAgent Dev Inspector".to_string());
                            tracing::warn!(
                                conv_id = $cid,
                                "debug inspector disconnected active model request"
                            );
                            break;
                        }
                        continue;
                    }
                    _ = pause_rx.changed() => continue,
                    item = stream.next() => item,
                };
                let Some(item) = item else {
                    break;
                };
                if $cancel.is_cancelled() {
                    was_cancelled = true;
                    break;
                }
                let item = match item {
                    Ok(item) => item,
                    Err(rig::agent::StreamingError::Prompt(error)) => match *error {
                        rig::completion::PromptError::PromptCancelled { reason, .. }
                            if reason
                                == crate::chat_lifecycle::QUEUED_MESSAGE_HANDOFF_REASON =>
                        {
                            break;
                        }
                        rig::completion::PromptError::PromptCancelled {
                            chat_history,
                            reason,
                        } if reason == crate::chat_lifecycle::CONTEXT_COMPACTION_INTERRUPT_REASON => {
                            // Include the boundary prompt in the summary. In this path it is
                            // commonly a ToolResult whose protocol call is being discarded;
                            // retaining it separately would undo the compaction.
                            let (mut history_to_compact, boundary_prompt) =
                                $checkpoint_writer.take_staged_compaction().await
                                    .unwrap_or((chat_history, prompt_message.clone()));
                            if !history_to_compact.last().is_some_and(|message| {
                                crate::commands::messages_match(message, &boundary_prompt)
                            }) {
                                history_to_compact.push(boundary_prompt);
                            }
                            let durable_uncompacted = history_to_compact.clone();
                            let (compacted, did_compact, compaction_was_cancelled, compaction_error) = compact_history_middleware(
                                Some(&runtime_events),
                                Some($cid),
                                $config,
                                $fallback_agent,
                                history_to_compact,
                                $system_prompt,
                                "",
                                true,
                                $context_compaction_threshold,
                                Some($cancel.clone()),
                            ).await;
                            if compaction_was_cancelled {
                                was_cancelled = true;
                                break 'after_compaction;
                            }
                            if let Some(error) = compaction_error {
                                stream_error = Some(format!("Context compaction failed: {error}"));
                                break 'after_compaction;
                            }
                            if !did_compact || compacted.is_empty() {
                                stream_error = Some("Context compaction could not produce a resumable history".to_string());
                                break 'after_compaction;
                            }
                            // A ToolResult is a user-role protocol message, not a user-authored
                            // request. Replay the newest textual user message from the complete
                            // application snapshot after the summary boundary instead.
                            let Some(replayed_user_prompt) =
                                $checkpoint_writer.latest_text_user_prompt().await
                            else {
                                stream_error = Some("Context compaction lost the turn's user prompt".to_string());
                                break 'after_compaction;
                            };
                            let Some(summary) = compacted.first().cloned() else {
                                stream_error = Some("Context compaction returned an empty summary history".to_string());
                                break 'after_compaction;
                            };
                            prompt_message = replayed_user_prompt;
                            let mut durable_history = durable_uncompacted;
                            durable_history.push(summary.clone());
                            $checkpoint_writer
                                .persist_compacted(&prompt_message, &durable_history)
                                .await
                                .map_err(|error| format!("Failed to persist compacted checkpoint: {error}"))?;
                            let Some((projected_history, projected_prompt)) =
                                $checkpoint_writer.latest_request().await?
                            else {
                                return Err("Compacted checkpoint did not produce a provider projection".to_string());
                            };
                            history_vec = projected_history;
                            prompt_message = projected_prompt;
                            // Keep the exact compacted request prefix. A
                            // provider may omit the synthetic system message
                            // from FinalResponse.history, but its replayed user
                            // prompt lets checkpoint persistence identify and
                            // append only the newly completed suffix.
                            let mut compacted_request = history_vec.clone();
                            compacted_request.push(prompt_message.clone());
                            runtime_compacted_history = Some(compacted_request);
                            was_runtime_compacted = true;
                            // The summary is ready and the retry can begin now. The
                            // durable marker is written when the turn checkpoint is
                            // finalized, but the transient progress card should not
                            // remain visible for the rest of the agent run.
                            emit_compaction_progress(Some(&runtime_events), Some($cid), "done", None);
                            continue 'after_compaction;
                        }
                        error => {
                            stream_error = Some(error.to_string());
                            break;
                        }
                    },
                    Err(e) => {
                        stream_error = Some(e.to_string());
                        break;
                    }
                };
                // A final approval from a multi-tool interrupt starts as a
                // direct Rig ToolResult prompt. Only materialize it after the
                // model request is under way, preserving the direct-resume
                // path while keeping terminal checkpoint linkage intact.
                match item {
                    // ── Text chunk ──────────────────────────────────────────
                    MultiTurnStreamItem::StreamAssistantItem(StreamedAssistantContent::Text(
                        Text { text: chunk, .. },
                    )) => {
                        for (is_thinking, part) in
                            split_thinking_segments(&chunk, &mut in_tagged_thinking)
                        {
                            if part.is_empty() {
                                continue;
                            }
                            if is_thinking {
                                $checkpoint_writer.append_stream_message(
                                    crate::checkpoint::SerializableMessage::Assistant {
                                        id: None,
                                    content: vec![crate::checkpoint::SerializableContent::Reasoning {
                                        id: None,
                                        text: part.clone(),
                                        provider_content: Vec::new(),
                                    }],
                                        tag: temporary_terminal_poll.then_some(
                                            crate::checkpoint::AgentMessageTag::TerminalPoll,
                                        ),
                                    },
                                ).await;
                                if let Some(last) = stream_items.last_mut() {
                                    if last.get("type").and_then(|v| v.as_str()) == Some("thinking") {
                                        if let Some(serde_json::Value::String(content)) =
                                            last.get_mut("content")
                                        {
                                            content.push_str(&part);
                                        }
                                    } else {
                                        stream_items.push(serde_json::json!({
                                            "type": "thinking",
                                            "content": part.trim_start(),
                                        }));
                                    }
                                } else {
                                    stream_items.push(serde_json::json!({
                                        "type": "thinking",
                                        "content": part.trim_start(),
                                    }));
                                }
                                runtime_events.emit("chat-thinking-chunk", serde_json::json!({
                                    "conv_id": $cid,
                                    "text": part,
                                }))
                                .ok();
                            } else {
                                full_response.push_str(&part);
                                $checkpoint_writer.append_stream_message(
                                    crate::checkpoint::SerializableMessage::Assistant {
                                        id: None,
                                        content: vec![crate::checkpoint::SerializableContent::Text {
                                            text: part.clone(),
                                        }],
                                        tag: temporary_terminal_poll.then_some(
                                            crate::checkpoint::AgentMessageTag::TerminalPoll,
                                        ),
                                    },
                                ).await;
                                if let Some(last) = stream_items.last_mut() {
                                    if last.get("type").and_then(|v| v.as_str()) == Some("text") {
                                        if let Some(serde_json::Value::String(content)) =
                                            last.get_mut("content")
                                        {
                                            content.push_str(&part);
                                        }
                                    } else {
                                        stream_items.push(serde_json::json!({
                                            "type": "text",
                                            "content": part.trim_start(),
                                        }));
                                    }
                                } else {
                                    stream_items.push(serde_json::json!({
                                        "type": "text",
                                        "content": part.trim_start(),
                                    }));
                                }
                                runtime_events.emit("chat-chunk", serde_json::json!({
                                    "conv_id": $cid,
                                    "text": part,
                                }))
                                .ok();
                            }
                        }
                    }

                    // ── Tool call ───────────────────────────────────────────
                    MultiTurnStreamItem::StreamAssistantItem(
                        StreamedAssistantContent::Reasoning(reasoning),
                    ) => {
                        let chunk = reasoning_to_stream_text(&reasoning);
                        let reasoning_id = reasoning.id.clone();
                        if !chunk.is_empty() || !reasoning.content.is_empty() {
                            $checkpoint_writer.append_stream_message(
                                crate::checkpoint::SerializableMessage::Assistant {
                                    id: None,
                                    content: vec![crate::checkpoint::SerializableContent::Reasoning {
                                        id: reasoning_id,
                                        text: chunk.clone(),
                                        provider_content: reasoning.content.clone(),
                                    }],
                                    tag: temporary_terminal_poll.then_some(
                                        crate::checkpoint::AgentMessageTag::TerminalPoll,
                                    ),
                                },
                            ).await;
                        }
                        if !chunk.is_empty() {
                            if let Some(last) = stream_items.last_mut() {
                                if last.get("type").and_then(|v| v.as_str()) == Some("thinking") {
                                    if let Some(serde_json::Value::String(content)) =
                                        last.get_mut("content")
                                    {
                                        content.push_str(&chunk);
                                    }
                                } else {
                                    stream_items.push(serde_json::json!({
                                        "type": "thinking",
                                        "content": chunk.trim_start(),
                                    }));
                                }
                            } else {
                                stream_items.push(serde_json::json!({
                                    "type": "thinking",
                                    "content": chunk.trim_start(),
                                }));
                            }
                            runtime_events.emit("chat-thinking-chunk", serde_json::json!({
                                "conv_id": $cid,
                                "text": chunk,
                            }))
                            .ok();
                        }
                    }

                    MultiTurnStreamItem::StreamAssistantItem(
                        StreamedAssistantContent::ReasoningDelta { reasoning, id },
                    ) => {
                        if !reasoning.is_empty() {
                            $checkpoint_writer.append_stream_message(
                                crate::checkpoint::SerializableMessage::Assistant {
                                    id: None,
                                    content: vec![crate::checkpoint::SerializableContent::Reasoning {
                                        id: id.clone(),
                                        text: reasoning.clone(),
                                        provider_content: Vec::new(),
                                    }],
                                    tag: temporary_terminal_poll.then_some(
                                        crate::checkpoint::AgentMessageTag::TerminalPoll,
                                    ),
                                },
                            ).await;
                            if let Some(last) = stream_items.last_mut() {
                                if last.get("type").and_then(|v| v.as_str()) == Some("thinking") {
                                    if let Some(serde_json::Value::String(content)) =
                                        last.get_mut("content")
                                    {
                                        content.push_str(&reasoning);
                                    }
                                } else {
                                    stream_items.push(serde_json::json!({
                                        "type": "thinking",
                                        "content": reasoning.trim_start(),
                                    }));
                                }
                            } else {
                                stream_items.push(serde_json::json!({
                                    "type": "thinking",
                                    "content": reasoning.trim_start(),
                                }));
                            }
                            runtime_events.emit("chat-thinking-chunk", serde_json::json!({
                                "conv_id": $cid,
                                "text": reasoning,
                            }))
                            .ok();
                        }
                    }

                    MultiTurnStreamItem::StreamAssistantItem(
                        StreamedAssistantContent::ToolCall {
                            tool_call,
                            internal_call_id,
                        },
                    ) => {
                        $lifecycle_hook
                            .record_streamed_tool_call(&internal_call_id, &tool_call.id)
                            .await;
                        let tc_name = tool_call.function.name.clone();
                        let tc_args = tool_call.function.arguments.clone();
                        if tc_name == "load_tool" {
                            load_tool_calls.insert(internal_call_id.clone());
                        }
                        if tc_name == "ask_user" {
                            // Keep the original model payload available when serde rejects it
                            // before AskUserTool::call can run. Checkpoints only contain a
                            // request after successful deserialization.
                            tracing::debug!(arguments = %tc_args, "received ask_user arguments");
                        }
                        $tools_used.push(tc_name.clone());
                        $checkpoint_writer.append_stream_message(
                            crate::checkpoint::SerializableMessage::Assistant {
                                id: None,
                                content: vec![crate::checkpoint::SerializableContent::ToolUse {
                                    id: tool_call.id.clone(),
                                    call_id: tool_call.call_id.clone(),
                                    name: tc_name.clone(),
                                    input: tc_args.clone(),
                                    signature: tool_call.signature.clone(),
                                    additional_params: tool_call.additional_params.clone(),
                                }],
                                tag: temporary_terminal_poll.then_some(
                                    crate::checkpoint::AgentMessageTag::TerminalPoll,
                                ),
                            },
                        ).await;
                        if tc_name != "ask_user" {
                            let args = tc_args
                                .as_str()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| {
                                    serde_json::to_string_pretty(&tc_args)
                                        .unwrap_or_else(|_| tc_args.to_string())
                                });
                            stream_items.push(serde_json::json!({
                                "type": "tool_call",
                                "name": &tc_name,
                                "args": args,
                            }));
                        }

                        let mcp_ui = if tc_name != "ask_user" {
                            crate::mcp::ui_invocation_for_tool(
                                &*$runtime.state().mcp_join_handles.lock().await,
                                Some($cid),
                                &tc_name,
                                tc_args.clone(),
                                Vec::new(),
                                None,
                            )
                            .await
                        } else {
                            None
                        };
                        if let Some(mcp_ui) = mcp_ui {
                            runtime_events.emit("chat-tool-call", serde_json::json!({
                                "conv_id": $cid,
                                "tool_use_id": &tool_call.id,
                                "name": &tc_name,
                                "args": &tc_args,
                                "mcp_ui": &mcp_ui,
                            }))
                            .ok();
                            mcp_ui_by_internal_call.insert(internal_call_id.clone(), mcp_ui);
                        } else {
                            runtime_events.emit("chat-tool-call", serde_json::json!({
                                "conv_id": $cid,
                                "tool_use_id": &tool_call.id,
                                "name": &tc_name,
                                "args": &tc_args,
                            }))
                            .ok();
                        }

                        // Capture pre-write file state before the tool runs
                        if tc_name == "write_file" || tc_name == "edit_file" || tc_name == "apply_patch" {
                            let snapshots = snapshot_tool_file_state(
                                $runtime.state(),
                                &tc_name,
                                &tc_args,
                            )
                            .await;
                            $snapshot_q.push_back((!snapshots.is_empty()).then_some(snapshots));
                        } else {
                            $snapshot_q.push_back(None);
                        }
                    }

                    // ── Tool result ─────────────────────────────────────────
                    MultiTurnStreamItem::StreamUserItem(StreamedUserContent::ToolResult {
                        tool_result,
                        internal_call_id,
                    }) => {
                        let tool_use_id = tool_result.id.clone();
                        let call_id = tool_result.call_id.clone();
                        let result_content = tool_result.content.iter().cloned().collect::<Vec<_>>();
                        let content = crate::checkpoint::tool_result_text(&result_content);
                        let meta = load_tool_calls
                            .remove(&internal_call_id)
                            .then(|| crate::mcp::load_tool_metadata_from_result(&content))
                            .flatten();
                        let mut mcp_ui = mcp_ui_by_internal_call.remove(&internal_call_id);
                        if let Some(ui) = mcp_ui.as_mut() {
                            ui.content = result_content
                                .iter()
                                .filter_map(|value| serde_json::to_value(value).ok())
                                .collect();
                            ui.structured_content = result_content
                                .iter()
                                .find_map(|value| value.as_json().cloned());
                            // Rig's stream item exposes the model-facing
                            // content directly. Preserve the serialized result
                            // as an additional envelope when the provider type
                            // carries `_meta`/`isError`, so the UI bridge can
                            // forward those fields without projection loss.
                            if let Ok(raw) = serde_json::to_value(&tool_result) {
                                let descriptor_meta = ui.meta.clone();
                                ui.tool_result = Some(raw.clone());
                                ui.is_error = raw
                                    .get("isError")
                                    .or_else(|| raw.get("is_error"))
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                ui.result_meta = raw
                                    .get("_meta")
                                    .or_else(|| raw.get("meta"))
                                    .cloned();
                                ui.meta = descriptor_meta;
                            }
                        }
                        let is_temporary_terminal_poll =
                            crate::terminal::is_temporary_terminal_result(&result_content);
                        // A call the turn could not dispatch never reached the
                        // tool-call item above, so record its assistant ToolUse
                        // here: the synthetic result must keep its durable pair
                        // or the next provider request cannot be projected from
                        // the checkpoint. Rig already rolled the turn back, so
                        // this reproduces the one call the model sees.
                        let unavailable_tool_call = $lifecycle_hook
                            .take_unavailable_tool_call(&internal_call_id)
                            .await;
                        if let Some(call) = unavailable_tool_call.as_ref() {
                            $checkpoint_writer
                                .append_unavailable_tool_call(call)
                                .await;
                            let args = call
                                .input
                                .as_str()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| {
                                    serde_json::to_string_pretty(&call.input)
                                        .unwrap_or_else(|_| call.input.to_string())
                                });
                            stream_items.push(serde_json::json!({
                                "type": "tool_call",
                                "name": &call.name,
                                "args": args,
                            }));
                            runtime_events.emit("chat-tool-call", serde_json::json!({
                                "conv_id": $cid,
                                "tool_use_id": &call.tool_use_id,
                                "name": &call.name,
                                "args": &call.input,
                            }))
                            .ok();
                        }
                        $checkpoint_writer.append_stream_message(
                            crate::checkpoint::SerializableMessage::User {
                                content: vec![crate::checkpoint::SerializableContent::ToolResult {
                                    tool_use_id: tool_use_id.clone(),
                                    call_id,
                                content: result_content,
                                meta,
                            }],
                                tag: is_temporary_terminal_poll.then_some(
                                    crate::checkpoint::AgentMessageTag::TerminalPoll,
                                ),
                            },
                        ).await;
                        temporary_terminal_poll = is_temporary_terminal_poll;
                        if let Ok(envelope) =
                            serde_json::from_str::<AskUserInterruptEnvelope>(&content)
                        {
                            if envelope.marker
                                && matches!(envelope.kind.as_str(), "ask_user" | "tool_approval")
                            {
                                $checkpoint_writer.discard_interrupt_tool_result().await;
                                let snapshot = $checkpoint_writer
                                    .snapshot_live_messages(crate::checkpoint::CheckpointPhase::Interrupted)
                                    .await;
                                interrupt = Some(ChatInterrupt {
                                    request: envelope.request,
                                    history: crate::checkpoint::messages_for_provider_from_checkpoint(
                                        &snapshot.messages,
                                    ),
                                });
                                break;
                            }
                        }
                        let mut result_event = serde_json::json!({
                            "conv_id": $cid,
                            "tool_use_id": tool_use_id,
                            "result": content,
                        });
                        if let Some(mcp_ui) = mcp_ui {
                            result_event["mcp_ui"] = serde_json::to_value(mcp_ui).unwrap_or_default();
                        }
                        runtime_events.emit("chat-tool-result", result_event).ok();
                        for item in stream_items.iter_mut().rev() {
                            if item.get("type").and_then(|v| v.as_str()) == Some("tool_call")
                                && item.get("result").is_none()
                            {
                                item["result"] = serde_json::Value::String(content.clone());
                                break;
                            }
                        }

                        // Match with corresponding pre-write snapshot. An
                        // undispatched call queued none, and popping here would
                        // attribute a later call's file changes to this result.
                        if unavailable_tool_call.is_none() {
                            if let Some(Some(snapshots)) = $snapshot_q.pop_front() {
                                for file_change in crate::commands::chat_common::file_changes_from_snapshots(
                                    snapshots,
                                    $cid,
                                    $ck_id,
                                    $pending_fc.len(),
                                )
                                .await
                                {
                                    $pending_fc.push(file_change.clone());
                                    runtime_events.emit("chat-file-change", serde_json::json!({
                                        "conv_id": $cid,
                                        "change": file_change,
                                    })).ok();
                                }
                            }
                        }
                    }

                    MultiTurnStreamItem::CompletionCall(call) => {
                        if call.usage.has_values() {
                            last_usage = call.usage;
                        }
                        usage += call.usage;
                    }

                    _ => {}
                }
            }
            break;
            }

            Ok::<(String, bool, bool, Option<Vec<Message>>, Option<String>, Option<ChatInterrupt>, Vec<serde_json::Value>, rig::completion::Usage, rig::completion::Usage), String>((
                full_response,
                was_cancelled,
                was_runtime_compacted,
                runtime_compacted_history,
                stream_error,
                interrupt,
                stream_items,
                usage,
                last_usage,
            ))
        })
        .await
    }};
}

#[cfg(test)]
mod tests {
    use super::{
        apply_patch_paths, make_openai_responses_client, reasoning_to_stream_text,
        resolve_tracked_file_path,
    };
    use futures::StreamExt;
    use rig::completion::{CompletionModel, ToolDefinition};
    use rig::message::{AssistantContent, Reasoning, ReasoningContent};
    use std::path::PathBuf;

    #[tokio::test]
    async fn ollama_tool_ids_survive_stream_and_checkpoint_approval() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(|| async {
            let response = serde_json::json!({
                "model": "test-model", "created_at": "2026-01-01T00:00:00Z",
                "message": { "role": "assistant", "content": "", "tool_calls": [
                    {"function": {"name": "update_goal", "arguments": {"run": "first"}}},
                    {"function": {"name": "update_goal", "arguments": {"run": "second"}}}
                ] },
                "done": true, "done_reason": "stop", "prompt_eval_count": 3, "eval_count": 2
            });
            (
                [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
                format!("{response}\n"),
            )
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = rig::providers::ollama::Client::builder()
            .api_key("")
            .base_url(&base_url)
            .build()
            .unwrap();
        let model = crate::model::IdentifiedOllamaModel(
            rig::client::CompletionClient::completion_model(&client, "test-model"),
        );
        let request = model
            .completion_request(rig::completion::Message::user("update goal"))
            .build();
        let mut stream = model.stream(request).await.unwrap();
        let mut emitted = Vec::new();
        while let Some(item) = stream.next().await {
            if let rig::streaming::StreamedAssistantContent::ToolCall { tool_call, .. } =
                item.unwrap()
            {
                assert!(!tool_call.id.trim().is_empty());
                emitted.push(tool_call.id);
            }
        }
        assert_eq!(emitted.len(), 2);
        assert_ne!(emitted[0], emitted[1]);
        let durable = stream
            .choice
            .iter()
            .filter_map(|item| match item {
                AssistantContent::ToolCall(call) => Some(call.id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(emitted, durable);
        assert_eq!(stream.usage().input_tokens, 3);
        server.abort();
    }

    /// Serve the captured MiniMax Responses frame order over loopback and return
    /// the provider base URL.
    async fn serve_minimax_function_call_stream() -> String {
        use axum::http::header::CONTENT_TYPE;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(|| async {
            (
                [(CONTENT_TYPE, "text/event-stream")],
                crate::openai_compat::minimax_function_call_stream(),
            )
        });
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        base_url
    }

    /// Drive one completion through `model` and return the arguments rig
    /// assembled for the provider's function call.
    async fn captured_tool_arguments<M>(model: M) -> serde_json::Value
    where
        M: CompletionModel,
    {
        let request = model
            .completion_request(rig::completion::Message::user("weather in Paris?"))
            .tool(ToolDefinition {
                name: "get_weather".to_string(),
                description: "Get the weather for a city".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"],
                }),
            })
            .build();

        let mut stream = model.stream(request).await.unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
        stream
            .choice
            .iter()
            .find_map(|content| match content {
                AssistantContent::ToolCall(call) => Some(call.function.arguments.clone()),
                _ => None,
            })
            .expect("the assistant turn should carry the tool call")
    }

    /// A provider that completes a `function_call` item before streaming its
    /// arguments must still reach the tool layer with those arguments.
    #[tokio::test]
    async fn responses_stream_restores_arguments_completed_before_the_delta() {
        let base_url = serve_minimax_function_call_stream().await;
        let client = make_openai_responses_client("test-key", &base_url).unwrap();
        let model = rig::client::CompletionClient::completion_model(&client, "MiniMax-M3");
        assert_eq!(
            captured_tool_arguments(model).await,
            serde_json::json!({"city": "Paris"}),
            "arguments streamed after the completed function call must reach the tool layer"
        );
    }

    #[tokio::test]
    async fn recorded_wire_replays_through_the_actual_responses_compatibility_decoder() {
        use crate::replay::{scope_model_io, ModelIoSession};
        let base_url = serve_minimax_function_call_stream().await;
        let client = make_openai_responses_client("not-recorded-key", &base_url).unwrap();
        let model = rig::client::CompletionClient::completion_model(&client, "MiniMax-M3");
        let capture = ModelIoSession::capture(true).unwrap();
        assert_eq!(
            scope_model_io(capture.clone(), captured_tool_arguments(model)).await,
            serde_json::json!({"city":"Paris"})
        );
        let records = capture.records().unwrap();
        assert!(!serde_json::to_string(&records)
            .unwrap()
            .contains("not-recorded-key"));
        for _ in 0..5 {
            // A deliberately unreachable origin must never be consulted.
            let client =
                make_openai_responses_client("offline-placeholder", "http://127.0.0.1:1/v1")
                    .unwrap();
            let model = rig::client::CompletionClient::completion_model(&client, "MiniMax-M3");
            let session = ModelIoSession::replay(&records).unwrap();
            let execution = session.clone();
            let run = tokio::spawn(async move {
                scope_model_io(execution, captured_tool_arguments(model)).await
            });
            for record in &records {
                match record.kind.as_str() {
                    "request.begin" => {
                        tokio::time::timeout(std::time::Duration::from_secs(10), async {
                            while !session.has_issued(&record.correlation) {
                                session.check(false).unwrap();
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap()
                    }
                    "request.resolve" | "request.reject" => session.release(record).unwrap(),
                    "event.deliver" => session.deliver(record).unwrap(),
                    _ => panic!("unexpected adapter record"),
                }
            }
            assert_eq!(run.await.unwrap(), serde_json::json!({"city":"Paris"}));
            session.check(true).unwrap();
        }
    }

    #[tokio::test]
    async fn responses_extractor_normalizes_non_streaming_provider_fields() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(|| async {
            axum::Json(serde_json::json!({
                "id": "resp_extract", "object": "response", "status": "completed", "created_at": 0,
                "model": "MiniMax-M3", "top_p": 0.95, "tools": null,
                "output": [{"type": "function_call", "id": "fc_extract", "status": "completed",
                    "call_id": "call_extract", "name": "submit", "arguments": "{\"title\":\"Typed extraction\"}"}],
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15,
                    "input_tokens_details": {"cached_tokens": 8}}
            }))
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = make_openai_responses_client("test-key", &base_url).unwrap();
        let model = rig::client::CompletionClient::completion_model(&client, "MiniMax-M3");
        #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
        struct Output {
            title: String,
        }
        let response = rig::extractor::ExtractorBuilder::<_, Output>::new(model)
            .build()
            .extract_with_usage("Generate a title")
            .await
            .expect("normalized extraction");
        assert_eq!(response.data.title, "Typed extraction");
        assert_eq!(response.usage.total_tokens, 15);
        assert_eq!(response.usage.cached_input_tokens, 8);
        server.abort();
    }

    /// A built-in provider whose completion model is rig's Responses
    /// implementation shares the compatibility layer with the configurable
    /// OpenAI provider, so the same provider quirks cannot reappear per provider.
    #[tokio::test]
    async fn built_in_responses_provider_shares_the_compatibility_layer() -> Result<(), String> {
        let base_url = serve_minimax_function_call_stream().await;
        let client = configured_responses_client!(xai, "test-key", &base_url);
        let model = rig::client::CompletionClient::completion_model(&client, "grok-code-fast-1");
        assert_eq!(
            captured_tool_arguments(model).await,
            serde_json::json!({"city": "Paris"}),
            "a built-in Responses provider must normalize through the shared client"
        );
        Ok(())
    }

    #[test]
    fn tracked_relative_file_paths_resolve_from_workspace() {
        let workspace = PathBuf::from("workspace-root");
        assert_eq!(
            resolve_tracked_file_path("nested/file.txt", workspace.to_str()),
            workspace.join("nested/file.txt")
        );
    }

    #[test]
    fn apply_patch_tracking_covers_every_file_and_move_endpoint() {
        assert_eq!(
            apply_patch_paths(
                "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n@@\n-old\n+new\n*** Add File: added.txt\n+added\n*** Delete File: removed.txt\n*** End Patch"
            ),
            vec![
                ("new.txt".into(), "apply_patch".into()),
                ("old.txt".into(), "delete".into()),
                ("added.txt".into(), "apply_patch".into()),
                ("removed.txt".into(), "delete".into()),
            ]
        );
    }

    #[test]
    fn visible_reasoning_excludes_opaque_provider_payloads() {
        let mut reasoning = Reasoning::summaries(vec!["summary".into()]);
        reasoning.id = Some("rs_1".into());
        reasoning
            .content
            .push(ReasoningContent::Encrypted("gAAAAAopaque".into()));
        reasoning.content.push(ReasoningContent::Redacted {
            data: "redacted".into(),
        });

        assert_eq!(reasoning_to_stream_text(&reasoning), "summary");
    }
}
