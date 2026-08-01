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
        request.model = Some(self.model.clone());
        self.backend.completion(&self.model, request).await
    }

    async fn stream(
        &self,
        mut request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        request.model = Some(self.model.clone());
        self.backend.stream(&self.model, request).await
    }
}
