use super::*;
use bytes::Bytes;
use rig::http_client::{
    HttpClientExt, LazyBody, MultipartForm, Request, ReqwestClient, Response, Result as HttpResult,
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
) -> Result<anthropic::Anthropic, String> {
    let config = anthropic::AnthropicConfig::new(api_key);
    let config = if base_url.trim().is_empty() {
        config
    } else {
        config.with_base_url(base_url.trim())
    };
    Ok(config.client())
}

pub(super) fn make_anthropic_completion_model(
    api_key: &str,
    base_url: &str,
    model_name: &str,
) -> Result<rig::DynModel<rig::operation::Completion>, String> {
    let mut model = make_anthropic_client(api_key, base_url)?.completion(model_name);
    if model.wire.default_max_tokens.is_none() {
        model.wire = model.wire.with_default_max_tokens(2_048);
    }
    model.wire = model.wire.with_prompt_caching();
    Ok(model.erase())
}
#[derive(Clone, Debug, Default)]
pub(super) struct OpenAiCompatibilityHttpClient {
    inner: ReqwestClient,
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
        self.inner.send(request)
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
        // Defer incomplete completed-call events until their arguments are
        // available. Rig owns metadata and usage decoding.
        let is_responses = request.uri().path().ends_with("/responses");
        let inner = self.inner.clone();
        async move {
            let response = inner.send_streaming(request).await?;
            if is_responses {
                let (parts, body) = response.into_parts();
                let body: rig::http_client::BoxedStream =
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
) -> Result<openai::OpenAI, String> {
    Ok(openai::OpenAIConfig::new(api_key)
        .with_base_url(crate::config::normalize_openai_base_url(base_url))
        .connect(OpenAiCompatibilityHttpClient::default()))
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

/// Provider dialects share one erased Rig driver; only wire selection differs.
pub(super) async fn make_provider_completion_model(
    provider: &str,
    api_key: &str,
    base_url: &str,
    openai_api_mode: crate::config::OpenAiApiMode,
    model_name: &str,
    auth_events: Option<crate::RuntimeEventEmitter>,
) -> Result<rig::DynModel<rig::operation::Completion>, String> {
    match provider {
        "anthropic" => make_anthropic_completion_model(api_key, base_url, model_name),
        "openai" => {
            let client = make_openai_responses_client(api_key, base_url)?;
            Ok(match openai_api_mode {
                crate::config::OpenAiApiMode::Responses => client.responses(model_name).erase(),
                crate::config::OpenAiApiMode::ChatCompletions => client.chat(model_name).erase(),
            })
        }
        "chatgpt" => {
            use rig::providers::chatgpt::{
                auth::{AuthSource, Authenticator, DeviceCodeHandler, MemoryTokenStore},
                DIALECT,
            };
            let config = openai::OpenAIConfig::with_key(&DIALECT, api_key);
            let mut config = if base_url.trim().is_empty() {
                config
            } else {
                config.with_base_url(base_url.trim())
            };
            if api_key.trim().is_empty() {
                let allow_device_flow = auth_events.is_some();
                let handler = auth_events
                    .map(|events| {
                        DeviceCodeHandler::new(move |prompt| {
                            if let Err(error) = emit_provider_auth_device_code(
                                &events,
                                &prompt.verification_uri,
                                &prompt.user_code,
                            ) {
                                tracing::warn!(%error, "failed to emit provider auth device code");
                            }
                        })
                    })
                    .unwrap_or_default();
                let context = Authenticator::new(
                    AuthSource::OAuth,
                    MemoryTokenStore::default(),
                    handler,
                    allow_device_flow,
                )
                .auth_context(&OpenAiCompatibilityHttpClient::default())
                .await
                .map_err(|error| error.to_string())?;
                config.api_key = context.api_key;
                if let Some(account_id) = context.account_id {
                    config = config.with_account_id(account_id);
                }
            }
            let client = config.connect(OpenAiCompatibilityHttpClient::default());
            Ok(client.responses(model_name).erase())
        }
        "ollama" => {
            let config = rig::providers::ollama::OllamaConfig::new().with_api_key(api_key);
            let config = if base_url.trim().is_empty() {
                config
            } else {
                config.with_base_url(base_url.trim())
            };
            Ok(config.client().native_completion(model_name).erase())
        }
        "cohere" => {
            let config = rig::providers::cohere::CohereConfig::new(api_key);
            let config = if base_url.trim().is_empty() {
                config
            } else {
                config.with_base_url(base_url.trim())
            };
            let mut model = config.client().completion(model_name);
            model.wire = model
                .wire
                .with_route(rig::providers::cohere::ChatRoute::Native);
            Ok(model.erase())
        }
        other => {
            let vendor = match other {
                "azure" => "azure.openai",
                "llamafile" => "llamacpp",
                other => other,
            };
            if other == "azure" && base_url.trim().is_empty() {
                return Err("Azure OpenAI requires its resource endpoint URL".to_string());
            }
            let mut options = rig::providers::registry::ConnectOptions::new()
                .api_key(api_key)
                .http(OpenAiCompatibilityHttpClient::default());
            if !base_url.trim().is_empty() {
                options = options.base_url(base_url.trim());
            }
            rig::catalog::Catalog::builtin()
                .connect_with(format!("{vendor}/{model_name}").as_str(), options)
                .map_err(|error| error.to_string())
        }
    }
}

macro_rules! with_provider_completion_model {
    ($provider:expr, $api_key:expr, $base_url:expr, $openai_api_mode:expr, $model_name:expr, $auth_events:expr, |$model:ident| $body:block) => {{
        let $model = crate::commands::providers::make_provider_completion_model(
            $provider,
            $api_key,
            $base_url,
            $openai_api_mode,
            $model_name,
            $auth_events,
        )
        .await?;
        $body
    }};
}
/// Execute a block with either a host-registered completion backend or the
/// built-in Rig provider selected by configuration. Both paths yield a normal
/// Rig `DynModel<Completion>`, so the surrounding Agent loop and all runtime
/// persistence invariants remain identical.
macro_rules! with_runtime_completion_model {
    ($state:expr, $agent:expr, $auth_events:expr, |$model:ident| $body:block) => {{
        if let Some(backend) = $state
            .model_backends
            .get($agent.provider_id.as_str())
            .cloned()
        {
            let $model = backend
                .completion_model($agent.model.as_str())
                .map_err(|error| error.to_string())?;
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
            let $model = backend
                .completion_model($agent.model.as_str())
                .map_err(|error| error.to_string())?;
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

#[cfg(test)]
pub(crate) fn reasoning_to_stream_text(reasoning: &rig::message::Reasoning) -> String {
    if reasoning.redacted {
        String::new()
    } else {
        reasoning.text.clone()
    }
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
    use std::sync::Arc;
    use tokio::sync::Mutex;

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

    #[tokio::test]
    async fn anthropic_compatible_model_has_required_max_tokens_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let captured = Arc::new(Mutex::new(None));
        let requests = captured.clone();
        let router = axum::Router::new().fallback(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let requests = requests.clone();
            async move {
                *requests.lock().await = Some(body);
                axum::Json(serde_json::json!({
                    "id":"msg_fixture", "type":"message", "role":"assistant", "model":"MiniMax-M3",
                    "content":[{"type":"text", "text":"hello"}], "stop_reason":"end_turn",
                    "usage":{"input_tokens":1,"output_tokens":1}
                }))
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let model = make_anthropic_completion_model("test-key", &base_url, "MiniMax-M3").unwrap();
        model
            .call(rig::completion::CompletionRequest::new("hello"))
            .await
            .unwrap();
        assert_eq!(captured.lock().await.as_ref().unwrap()["max_tokens"], 2_048);
        server.abort();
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

macro_rules! stream_chat_agent_tracked {
    (
        $runtime:expr, $cid:expr, $agent:expr, $prompt:expr, $prompt_text:expr, $history:expr, $cancel:expr,
        $tools_used:expr, $max_turns:expr,
        $config:expr, $fallback_agent:expr, $system_prompt:expr,
        $context_compaction_threshold:expr, $checkpoint_writer:expr, $lifecycle_hook:expr
    ) => {{
        // Keep the provider/tool streaming state on the heap. This macro
        // retains tool, compaction and recovery futures; polling
        // their combined state inline can exceed Tokio's default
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
            let mut next_model_output = true;
            let mut model_output_start = (0, 0);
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
                let mut steering_boundary = false;
                $checkpoint_writer
                    .begin_request(&history_vec, &prompt_message)
                    .await;
                let mut stream = $agent
                    .prompt(prompt_message.clone()).history(history_vec.clone())
                    .tool_context($lifecycle_hook.tool_context())
                    .max_turns($max_turns).stream();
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
                    Err(error) => match error {
                        rig::completion::PromptError::Cancelled { reason, .. }
                            if reason == crate::chat_lifecycle::STEERING_BOUNDARY_REASON => {
                            steering_boundary = true;
                            break;
                        }
                        rig::completion::PromptError::Cancelled { reason, .. }
                            if reason
                                == crate::chat_lifecycle::PACKAGE_MESSAGE_HANDOFF_REASON =>
                        {
                            break;
                        }
                        rig::completion::PromptError::Cancelled {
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
                            let (compacted, did_compact, compaction_was_cancelled, compaction_error) = Box::pin(compact_history_middleware(
                                Some(&runtime_events),
                                Some($cid),
                                $config,
                                $fallback_agent,
                                history_to_compact,
                                $system_prompt,
                                "",
                                true,
                                $context_compaction_threshold,
                                $lifecycle_hook.compaction_reserved_tokens(true).await,
                                Some($cancel.clone()),
                            )).await;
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
                };
                // A final approval from a multi-tool interrupt starts as a
                // direct Rig ToolResult prompt. Only materialize it after the
                // model request is under way, preserving the direct-resume
                // path while keeping terminal checkpoint linkage intact.
                if next_model_output && matches!(&item, MultiTurnStreamItem::StreamAssistantItem(_)) {
                    model_output_start = (full_response.len(), stream_items.len());
                    next_model_output = false;
                }
                match item {
                    // ── Text chunk ──────────────────────────────────────────
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text { text: chunk, .. })) => {
                        for (is_thinking, part) in
                            split_thinking_segments(&chunk, &mut in_tagged_thinking)
                        {
                            if part.is_empty() {
                                continue;
                            }
                            if is_thinking {
                                $checkpoint_writer.append_stream_message(
                                    crate::checkpoint::SerializableMessage::Assistant {
                                        provider_state: None,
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
                                        provider_state: None,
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
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Reasoning { text: reasoning, .. })) => {
                        let id: Option<String> = None;
                        if !reasoning.is_empty() {
                            $checkpoint_writer.append_stream_message(
                                crate::checkpoint::SerializableMessage::Assistant {
                                    provider_state: None,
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

                    MultiTurnStreamItem::ToolCall { tool_call } => {
                        let internal_call_id = tool_call.id.to_string();
                        let tc_name = tool_call.function.name.to_string();
                        let tc_args = tool_call.function.arguments_value();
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
                                "tool_use_id": &internal_call_id,
                                "name": &tc_name,
                                "args": &tc_args,
                                "mcp_ui": &mcp_ui,
                            }))
                            .ok();
                            mcp_ui_by_internal_call.insert(internal_call_id.clone(), mcp_ui);
                        } else {
                            runtime_events.emit("chat-tool-call", serde_json::json!({
                                "conv_id": $cid,
                                "tool_use_id": &internal_call_id,
                                "name": &tc_name,
                                "args": &tc_args,
                            }))
                            .ok();
                        }

                    }

                    // ── Tool result ─────────────────────────────────────────
                    MultiTurnStreamItem::ToolResult { tool_result } => {
                        let internal_call_id = tool_result.call.to_string();
                        let tool_use_id = internal_call_id.clone();
                        let call_id = tool_result.call.provider().map(|id| id.as_str().to_owned());
                        let mut result_content = tool_result.content.iter().cloned().collect::<Vec<_>>();
                        let content = crate::checkpoint::tool_result_text(&result_content);
                        let mut meta = load_tool_calls
                            .remove(&internal_call_id)
                            .then(|| crate::mcp::load_tool_metadata_from_result(&content))
                            .flatten();
                        if tool_result.is_error {
                            meta.get_or_insert_with(crate::checkpoint::ToolResultMeta::default).is_error = true;
                        }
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
                        $checkpoint_writer.prepare_tool_result_images(&mut result_content, &mut meta).await?;
                        let image_attachments = meta.as_ref().map(|meta| meta.image_attachments.clone()).unwrap_or_default();
                        if let Some(ui) = mcp_ui.as_mut() {
                            ui.content = crate::checkpoint::tool_result_ui_content(&result_content, meta.as_ref());
                            if let Some(result) = ui.tool_result.as_mut().and_then(serde_json::Value::as_object_mut) {
                                result.insert("content".into(), serde_json::Value::Array(ui.content.clone()));
                            }
                            meta.get_or_insert_with(crate::checkpoint::ToolResultMeta::default).mcp_ui = Some(ui.clone());
                        }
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
                            "image_attachments": image_attachments,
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

                    }

                    MultiTurnStreamItem::CompletionCall(call) => {
                        next_model_output = true;
                        if call.usage.is_reported() {
                            last_usage = call.usage;
                        }
                        usage += call.usage;
                    }

                    MultiTurnStreamItem::ModelTurnRetried { .. } => {
                        $checkpoint_writer.discard_model_response().await;
                        full_response.truncate(model_output_start.0);
                        let rejected_items = stream_items.split_off(model_output_start.1);
                        let model = &($fallback_agent).model;
                        $checkpoint_writer.append_retry_attempt(
                            rejected_items.clone(), 1, 2, model, "",
                        ).await?;
                        stream_items.push(serde_json::json!({
                            "type": "retry", "items": rejected_items,
                            "attempt": 1, "maxAttempts": 2, "model": model,
                        }));
                        in_tagged_thinking = false;
                        runtime_events.emit("chat-retry", serde_json::json!({
                            "conv_id": $cid, "attempt": 2, "max_attempts": 2,
                            "model": model, "restored_checkpoint": true,
                        })).ok();
                    }

                    _ => {}
                }
            }
            if !was_cancelled && stream_error.is_none() && interrupt.is_none() {
                if super::input_queue::consume_steering(
                    &$runtime, $cid, &$cancel, &$checkpoint_writer, $fallback_agent, !steering_boundary,
                ).await? {
                    let (projected_history, projected_prompt) = $checkpoint_writer.latest_request().await?
                        .ok_or("Steering checkpoint did not produce a provider projection")?;
                    history_vec = projected_history;
                    prompt_message = projected_prompt;
                    next_model_output = true;
                    continue 'after_compaction;
                }
                if let Some(turn) = $lifecycle_hook.take_response_compaction() {
                    let (compacted, cancelled, error) = Box::pin(compact_completed_response(
                        &runtime_events, $cid, $config, $fallback_agent, $system_prompt,
                        $context_compaction_threshold, &$checkpoint_writer, &$lifecycle_hook,
                        $cancel.clone(), turn,
                    )).await?;
                    was_runtime_compacted |= compacted;
                    was_cancelled = cancelled;
                    stream_error = error;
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
    use super::{make_openai_responses_client, reasoning_to_stream_text};
    use futures::StreamExt;
    use rig::completion::{CompletionRequest, ToolDefinition};
    use rig::message::{AssistantContent, Reasoning, ToolName};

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
        let model = rig::providers::ollama::OllamaConfig::new()
            .with_base_url(base_url)
            .client()
            .native_completion("test-model");
        let request = CompletionRequest::new("update goal");
        let mut stream = model.stream(request).unwrap();
        let mut emitted = Vec::new();
        while let Some(item) = stream.next().await {
            if let rig::streaming::Item::Event(rig::streaming::StreamEvent::End {
                content: AssistantContent::ToolCall(tool_call),
                ..
            }) = item.unwrap()
            {
                assert!(tool_call.id.provider().is_none());
                emitted.push(tool_call.id);
            }
        }
        assert_eq!(emitted.len(), 2);
        assert_ne!(emitted[0], emitted[1]);
        let response = stream.finish().await.unwrap();
        let durable = response
            .choice
            .iter()
            .filter_map(|item| match item {
                AssistantContent::ToolCall(call) => Some(call.id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(emitted, durable);
        assert_eq!(response.usage.input_tokens, Some(3));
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
    async fn captured_tool_arguments(
        model: rig::DynModel<rig::operation::Completion>,
    ) -> serde_json::Value {
        let request = CompletionRequest::new("weather in Paris?").tool(ToolDefinition {
            annotations: Default::default(),
            name: ToolName::new("get_weather").unwrap(),
            description: "Get the weather for a city".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"],
            }),
        });

        let mut stream = model.stream(request).unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
        stream
            .finish()
            .await
            .unwrap()
            .choice
            .iter()
            .find_map(|content| match content {
                AssistantContent::ToolCall(call) => Some(call.function.arguments_value()),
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
        let model = client.responses("MiniMax-M3").erase();
        assert_eq!(
            captured_tool_arguments(model).await,
            serde_json::json!({"city": "Paris"}),
            "arguments streamed after the completed function call must reach the tool layer"
        );
    }

    #[tokio::test]
    async fn responses_extractor_decodes_native_provider_fields() {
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
        let client = rig::providers::openai::OpenAIConfig::new("test-key")
            .with_base_url(&base_url)
            .client();
        let model = client.responses("MiniMax-M3").erase();
        #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
        struct Output {
            title: String,
        }
        let response = rig::extractor::ExtractorBuilder::<Output>::from_agent_builder(
            rig::agent::AgentBuilder::new(model),
        )
        .build()
        .extract("Generate a title")
        .await
        .expect("normalized extraction");
        assert_eq!(response.output.title, "Typed extraction");
        assert_eq!(response.usage.total_tokens, Some(15));
        assert_eq!(response.usage.cached_input_tokens, Some(8));
        server.abort();
    }

    /// A built-in provider whose completion model is rig's Responses
    /// implementation shares the compatibility layer with the configurable
    /// OpenAI provider, so the same provider quirks cannot reappear per provider.
    #[tokio::test]
    async fn built_in_responses_provider_shares_the_compatibility_layer() -> Result<(), String> {
        let base_url = serve_minimax_function_call_stream().await;
        let model = super::make_provider_completion_model(
            "xai",
            "test-key",
            &base_url,
            crate::config::OpenAiApiMode::Responses,
            "grok-code-fast-1",
            None,
        )
        .await?;
        assert_eq!(
            captured_tool_arguments(model).await,
            serde_json::json!({"city": "Paris"}),
            "a built-in Responses provider must normalize through the shared client"
        );
        Ok(())
    }

    #[test]
    fn visible_reasoning_excludes_opaque_provider_payloads() {
        let reasoning = Reasoning::new("summary");
        assert_eq!(reasoning_to_stream_text(&reasoning), "summary");
        let reasoning = Reasoning {
            redacted: true,
            ..reasoning
        };
        assert_eq!(reasoning_to_stream_text(&reasoning), "");
    }
}
