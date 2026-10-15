//! Bind public product policy to private execution and storage capabilities.
use crate::storage::EngineStorage;
use anyhow::Context;
use openagent_app::bootstrap::{ExternalRuntimeLaunch, LaunchContext};
use openagent_app::embedding_resource::EmbeddingResourceManager;
use openagent_app::persistence::PersistenceTransitionPlan;
use openagent_runtime::config;
use openagent_runtime::conversation_memory::ConversationMemory;
use openagent_runtime::state::OpenAgentRuntime;
use openagent_runtime::{agent_plugins::AgentPluginRoots, RuntimeBootstrap, RuntimeBuilder};
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) fn select_product_data_root() -> anyhow::Result<()> {
    let explicit = std::env::var_os("OPENAGENT_HOME").map(PathBuf::from);
    let selected = openagent_app::paths::select_data_root(
        explicit.as_deref(),
        dirs::home_dir().as_deref(),
        env!("CARGO_PKG_VERSION"),
        cfg!(debug_assertions),
    )
    .map_err(anyhow::Error::msg)?;
    // Executed before worker threads or durable state are created.
    std::env::set_var("OPENAGENT_HOME", selected);
    Ok(())
}

pub(crate) fn pending_desktop_persistence_transition(
) -> anyhow::Result<Option<PersistenceTransitionPlan>> {
    select_product_data_root()?;
    openagent_app::persistence::pending_persistence_transition(&EngineStorage)
}

pub(crate) fn prepare_desktop_external_runtime_launch() -> anyhow::Result<ExternalRuntimeLaunch> {
    select_product_data_root()?;
    openagent_app::bootstrap::prepare_external_runtime_launch(
        LaunchContext::from_arguments(std::env::args()),
        &EngineStorage,
    )
}

pub(crate) fn bootstrap_runtime() -> anyhow::Result<RuntimeBootstrap> {
    // Normal supervised launches receive the selected root from the host.
    // Keep environment initialization outside Tokio in the process entrypoint.
    openagent_runtime::terminal::initialize_terminal_environment()
        .map_err(|error| anyhow::anyhow!(error.to_string()))
        .context("Failed to capture terminal launch environment")?;
    let config = openagent_app::bootstrap::prepare_product_configuration(&EngineStorage)?;
    let conversation_memory = ConversationMemory::try_new(config::config_dir())
        .context("Failed to initialize conversation storage")?;
    let bootstrap = RuntimeBuilder::new(config)
        .conversation_memory(conversation_memory)
        .agent_plugin_roots(AgentPluginRoots::under(config::config_dir()))
        .process_sandbox(
            openagent_runtime::process_sandbox::NativeProcessSandbox::new()
                .with_state_root(config::config_dir().join("sandbox")),
        )
        .build()?;
    openagent_runtime::commands::start_local_plugin_source_watcher(&bootstrap.runtime);
    Ok(bootstrap)
}

pub(crate) async fn load_installed_embedding_model(
    runtime: Arc<OpenAgentRuntime>,
) -> Result<bool, String> {
    let manager = EmbeddingResourceManager::default();
    if !manager.status().await.ready() {
        return Ok(false);
    }
    load_embedding_model(runtime, manager.model_dir().to_path_buf()).await?;
    Ok(true)
}

pub(crate) async fn load_embedding_model(
    runtime: Arc<OpenAgentRuntime>,
    model_dir: PathBuf,
) -> Result<(), String> {
    let model = tokio::task::spawn_blocking(move || {
        openagent_runtime::embedding::load_bundled_model(model_dir).map(Arc::new)
    })
    .await
    .map_err(|error| format!("embedding task failed: {error}"))??;
    *runtime.state().embedding_model.lock().await = Some(model);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires OPENAGENT_TEST_EMBEDDING_MODEL_DIR with the verified bundled model"]
    async fn verified_seed_installs_and_loads() {
        let seed = std::env::var_os("OPENAGENT_TEST_EMBEDDING_MODEL_DIR")
            .map(PathBuf::from)
            .expect("select an exported model fixture");
        let root = tempfile::tempdir().unwrap();
        let manager = EmbeddingResourceManager::new(root.path().join("installed"));
        let status = manager.prepare(Some(seed), |_| {}).await.unwrap();
        assert!(status.ready());
        let model =
            openagent_runtime::embedding::load_bundled_model(manager.model_dir().to_path_buf())
                .unwrap();
        let embeddings = model
            .embed(
                vec![
                    "A desktop agent remembers useful context.",
                    "桌面智能体会记住有用的上下文。",
                ],
                None,
            )
            .unwrap();
        assert_eq!(embeddings.len(), 2);
        assert!(embeddings
            .iter()
            .all(|vector| vector.len() == openagent_protocol::EMBEDDING_DIMENSIONS));
        assert!(embeddings.iter().flatten().all(|value| value.is_finite()));
    }
}
