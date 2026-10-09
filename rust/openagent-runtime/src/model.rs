//! Extension boundary for third-party completion backends.
//!
//! Backends receive Rig's normalized completion request, including the system
//! prompt, canonical provider history, tool definitions, tool choice, and
//! provider-independent generation settings. They return Rig streaming choices
//! so the standard OpenAgent agent loop continues to own tool execution,
//! checkpointing, cancellation, interrupts, retries, and final reconciliation.

use async_trait::async_trait;
use rig::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse, GetTokenUsage, Usage,
};
use rig::streaming::StreamingCompletionResponse;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

pub use async_trait::async_trait as model_backend;
pub use rig::completion::{
    CompletionError as ModelError, CompletionRequest as ModelRequest,
    CompletionResponse as ModelCompletionResponse, Usage as ModelUsage,
};
pub use rig::streaming::{
    RawStreamingChoice as ModelStreamChoice, RawStreamingToolCall as ModelToolCall,
    StreamingCompletionResponse as ModelStreamResponse, StreamingResult as ModelStream,
};
pub use rig::{message::AssistantContent as ModelAssistantContent, OneOrMany as ModelContent};

/// Provider-specific response data retained by Rig while OpenAgent consumes a
/// third-party model stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelResponse {
    #[serde(default)]
    pub raw: serde_json::Value,
    pub usage: Usage,
}

impl ModelResponse {
    pub fn new(raw: serde_json::Value, usage: Usage) -> Self {
        Self { raw, usage }
    }

    pub fn without_usage(raw: serde_json::Value) -> Self {
        Self {
            raw,
            usage: Usage::new(),
        }
    }
}

impl GetTokenUsage for ModelResponse {
    fn token_usage(&self) -> Usage {
        self.usage
    }
}

/// A completion backend supplied by an embedding Rust application.
///
/// Implementations may call a remote provider, a local inference engine, or
/// another process. The `model` value is the model selected by the runtime
/// binding. Implementations must preserve stream order and emit complete tool
/// calls using `ModelStreamChoice::ToolCall` when tools are requested.
#[async_trait]
pub trait ModelBackend: Send + Sync + 'static {
    async fn completion(
        &self,
        model: &str,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<ModelResponse>, CompletionError>;

    async fn stream(
        &self,
        model: &str,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<ModelResponse>, CompletionError>;
}

pub type SharedModelBackend = Arc<dyn ModelBackend>;
pub(crate) type ModelBackendRegistry = Arc<HashMap<String, SharedModelBackend>>;

tokio::task_local! {
    static ACTIVE_MODEL_BACKENDS: ModelBackendRegistry;
}

pub(crate) async fn scope_model_backends<F>(registry: ModelBackendRegistry, future: F) -> F::Output
where
    F: Future,
{
    ACTIVE_MODEL_BACKENDS.scope(registry, future).await
}

pub(crate) fn active_model_backend(provider_id: &str) -> Option<SharedModelBackend> {
    ACTIVE_MODEL_BACKENDS
        .try_with(|registry| registry.get(provider_id).cloned())
        .ok()
        .flatten()
}

pub(crate) fn model_credentials_available(agent: &crate::config::AgentConfig) -> bool {
    active_model_backend(agent.provider_id.as_str()).is_some()
        || crate::config::agent_credentials_configured(agent)
}

/// Type-erased adapter that lets Rig's generic agent driver execute a backend
/// registered through `RuntimeBuilder::model_backend`.
#[derive(Clone)]
pub(crate) struct RuntimeCompletionModel {
    backend: SharedModelBackend,
    model: String,
}

impl RuntimeCompletionModel {
    pub(crate) fn new(backend: SharedModelBackend, model: impl Into<String>) -> Self {
        Self {
            backend,
            model: model.into(),
        }
    }
}

impl CompletionModel for RuntimeCompletionModel {
    type Response = ModelResponse;
    type StreamingResponse = ModelResponse;
    type Client = SharedModelBackend;

    fn make(client: &Self::Client, model: impl Into<String>) -> Self {
        Self::new(client.clone(), model)
    }

    async fn completion(
        &self,
        mut request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        if let Some(session) = crate::replay::session::active() {
            if session.replaying() {
                session.fail("unrecorded-host-model-backend");
                return Err(CompletionError::ProviderError(
                    "unrecorded-host-model-backend".into(),
                ));
            }
            session.invalidate("unsupported-host-model-backend");
        }
        request.model = Some(self.model.clone());
        self.backend.completion(&self.model, request).await
    }

    async fn stream(
        &self,
        mut request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        if let Some(session) = crate::replay::session::active() {
            if session.replaying() {
                session.fail("unrecorded-host-model-backend");
                return Err(CompletionError::ProviderError(
                    "unrecorded-host-model-backend".into(),
                ));
            }
            session.invalidate("unsupported-host-model-backend");
        }
        request.model = Some(self.model.clone());
        self.backend.stream(&self.model, request).await
    }
}

/// Ollama does not supply tool-call IDs. Assign them before Rig accumulates
/// history so approval routes, checkpoints, and results share one identity.
#[derive(Clone)]
pub(crate) struct IdentifiedOllamaModel<C = rig::http_client::ReqwestClient>(
    pub rig::providers::ollama::CompletionModel<C>,
);

impl<C> CompletionModel for IdentifiedOllamaModel<C>
where
    C: rig::http_client::HttpClientExt + Clone + Default + std::fmt::Debug + Send + 'static,
{
    type Response = <rig::providers::ollama::CompletionModel<C> as CompletionModel>::Response;
    type StreamingResponse =
        <rig::providers::ollama::CompletionModel<C> as CompletionModel>::StreamingResponse;
    type Client = <rig::providers::ollama::CompletionModel<C> as CompletionModel>::Client;

    fn make(client: &Self::Client, model: impl Into<String>) -> Self {
        Self(rig::providers::ollama::CompletionModel::make(client, model))
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        let mut response = self.0.completion(request).await?;
        for item in response.choice.iter_mut() {
            if let rig::message::AssistantContent::ToolCall(call) = item {
                if call.id.trim().is_empty() {
                    call.id = uuid::Uuid::new_v4().to_string();
                }
            }
        }
        Ok(response)
    }

    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        use futures::StreamExt;
        use rig::streaming::{
            RawStreamingChoice as Raw, RawStreamingToolCall, StreamedAssistantContent as Item,
        };
        let stream = self.0.stream(request).await?;
        let normalized = stream.flat_map(|item| {
            let choices = match item {
                Err(error) => vec![Err(error)],
                Ok(Item::Text(text)) => vec![Ok(Raw::Message(text.text))],
                Ok(Item::ToolCall {
                    tool_call,
                    internal_call_id,
                }) => {
                    let id = if tool_call.id.trim().is_empty() {
                        internal_call_id.clone()
                    } else {
                        tool_call.id
                    };
                    vec![Ok(Raw::ToolCall(
                        RawStreamingToolCall::new(
                            id,
                            tool_call.function.name,
                            tool_call.function.arguments,
                        )
                        .with_internal_call_id(internal_call_id)
                        .with_signature(tool_call.signature)
                        .with_additional_params(tool_call.additional_params),
                    ))]
                }
                Ok(Item::ToolCallDelta {
                    id,
                    internal_call_id,
                    content,
                }) => {
                    let id = if id.trim().is_empty() {
                        internal_call_id.clone()
                    } else {
                        id
                    };
                    vec![Ok(Raw::ToolCallDelta {
                        id,
                        internal_call_id,
                        content,
                    })]
                }
                Ok(Item::Reasoning(reasoning)) => reasoning
                    .content
                    .into_iter()
                    .map(|content| {
                        Ok(Raw::Reasoning {
                            id: reasoning.id.clone(),
                            content,
                        })
                    })
                    .collect(),
                Ok(Item::ReasoningDelta { id, reasoning }) => {
                    vec![Ok(Raw::ReasoningDelta { id, reasoning })]
                }
                Ok(Item::Final(response)) => vec![Ok(Raw::FinalResponse(response))],
                Ok(Item::Unknown(value)) => vec![Ok(Raw::Unknown(value))],
            };
            futures::stream::iter(choices)
        });
        Ok(StreamingCompletionResponse::stream(Box::pin(normalized)))
    }
}
