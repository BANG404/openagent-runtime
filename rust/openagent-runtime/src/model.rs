//! Native Rig completion-model registration for embedding applications.
//!
//! The Rig driver owns streaming assembly and tool execution; OpenAgent owns
//! checkpointing, approval, cancellation and request recovery.
use rig::{operation::Completion, DynModel};
use std::{collections::HashMap, future::Future, sync::Arc};

pub use rig::completion::{
    CompletionRequest as ModelRequest, CompletionResponse as ModelCompletionResponse,
    Usage as ModelUsage,
};
pub use rig::error::ProviderError as ModelError;
pub use rig::message::AssistantContent as ModelAssistantContent;

/// Supplies a native completion model for the selected configured model name.
/// Built-in and custom wire/transport implementations share the same driver.
pub trait ModelBackend: Send + Sync + 'static {
    fn completion_model(&self, model: &str) -> Result<DynModel<Completion>, ModelError>;
}
pub type SharedModelBackend = Arc<dyn ModelBackend>;
pub(crate) type ModelBackendRegistry = Arc<HashMap<String, SharedModelBackend>>;
tokio::task_local! { static ACTIVE_MODEL_BACKENDS: ModelBackendRegistry; }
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
