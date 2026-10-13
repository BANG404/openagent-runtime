//! OpenAgent product composition over the reusable execution runtime.
//!
//! This crate owns process-environment discovery and OpenAgent defaults. Rust
//! embedders that provide their own configuration, storage, and workspace can
//! depend on `openagent-runtime` directly.

use anyhow::Context;
use openagent_runtime::commands::get_workspace_launch_context;
use openagent_runtime::config::{self, ensure_global_memory, load_config};
use openagent_runtime::conversation_memory::ConversationMemory;
use openagent_runtime::state::OpenAgentRuntime;
use openagent_runtime::{agent_plugins::AgentPluginRoots, RuntimeBootstrap, RuntimeBuilder};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod embedding_resource;
mod persistence;
mod plugin_updates;
pub use plugin_updates::synchronize_plugins_for_runtime;

pub use embedding_resource::{
    EmbeddingResourceManager, EmbeddingResourceProgress, EmbeddingResourceState,
    EmbeddingResourceStatus,
};
pub use persistence::{
    apply_persistence_transition, conversation_upgrade_requires_restart,
    pending_persistence_transition, PersistenceTransitionPlan,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalRuntimeLaunch {
    pub openagent_home: PathBuf,
    pub workspace: PathBuf,
    pub conversation_id: Option<String>,
    pub message_id: Option<String>,
    pub new_conversation: bool,
    pub initial_locale: String,
}

/// Resolve product-owned launch inputs without constructing a Runtime or
/// opening its SQLite store. A supervising desktop host uses this before it
/// starts the single external process that owns durable state.
pub fn prepare_external_runtime_launch() -> anyhow::Result<ExternalRuntimeLaunch> {
    config::ensure_config_dir().context("Failed to prepare application data directory")?;
    if let Some(plan) = pending_persistence_transition()? {
        anyhow::bail!(
            "A confirmed persistence transition is required for {} before startup; back up data under {}",
            plan.scope_label(),
            plan.backup_dir.display()
        );
    }
    let config = load_config().context("Failed to load persisted OpenAgent configuration")?;
    let launch_context = get_workspace_launch_context();
    let workspace = resolve_external_workspace(
        launch_context.workspace.as_deref(),
        (!config.workspace.is_empty()).then_some(config.workspace.as_str()),
        dirs::home_dir().as_deref(),
    )
    .context("Failed to resolve an existing workspace for the external Runtime")?;
    Ok(ExternalRuntimeLaunch {
        openagent_home: config::config_dir(),
        workspace,
        conversation_id: launch_context.conversation_id,
        message_id: launch_context.message_id,
        new_conversation: launch_context.new_conversation,
        initial_locale: config.language,
    })
}

/// Resolve an external desktop Runtime launch while keeping development state
/// isolated from an installed release. An explicit `OPENAGENT_HOME` still
/// takes precedence for task-specific fixtures.
pub fn prepare_development_external_runtime_launch() -> anyhow::Result<ExternalRuntimeLaunch> {
    ensure_development_data_root()?;
    prepare_external_runtime_launch()
}

fn resolve_external_workspace(
    launch_workspace: Option<&str>,
    configured_workspace: Option<&str>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    launch_workspace
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(|| {
            configured_workspace
                .map(PathBuf::from)
                .filter(|path| path.is_dir())
        })
        .or_else(|| home.map(Path::to_path_buf).filter(|path| path.is_dir()))
}

/// Load the verified persistent embedding resource into a freshly constructed
/// Runtime. Missing resources are an onboarding state rather than a startup
/// failure; corrupt resources remain unloaded until the product repairs them.
pub async fn load_installed_embedding_model(
    runtime: Arc<OpenAgentRuntime>,
) -> Result<bool, String> {
    let manager = EmbeddingResourceManager::default();
    if !manager.status().await.ready() {
        return Ok(false);
    }
    load_embedding_model(runtime, manager.model_dir().to_path_buf()).await?;
    Ok(true)
}

/// Load a verified host-managed embedding resource into an existing Runtime.
/// Resource installation and verification remain the product host's policy;
/// this helper only swaps the ready model into the transport-independent core.
pub async fn load_embedding_model(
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

#[cfg(all(target_os = "linux", not(debug_assertions)))]
const _: &str = env!(
    "CODEX_BWRAP_SHA256",
    "release Linux builds must embed the SHA-256 of the bundled Codex bwrap resource"
);

/// Dispatch the hidden first-party sandbox wrapper mode before a product host
/// initializes an async runtime or any user-facing application state.
pub fn run_native_process_sandbox_helper_if_requested() {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .next()
        .as_deref()
        .and_then(|arg0| std::path::Path::new(arg0).file_name())
        == Some(std::ffi::OsStr::new(
            codex_sandboxing::landlock::CODEX_LINUX_SANDBOX_ARG0,
        ))
    {
        codex_linux_sandbox::run_main();
    }

    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            codex_windows_sandbox::CODEX_WINDOWS_SANDBOX_ARG1,
        ))
    {
        qualify_windows_sandbox_setup_user();
        codex_windows_sandbox::run_windows_sandbox_wrapper_main();
    }
}

#[cfg(windows)]
fn qualify_windows_sandbox_setup_user() {
    let Some(account) = qualified_windows_account_name(
        std::env::var("USERNAME").ok().as_deref(),
        std::env::var("USERDOMAIN").ok().as_deref(),
    ) else {
        return;
    };

    // This is the dedicated wrapper process, before Tokio or Tauri starts.
    // The target command environment was already serialized into argv by the
    // parent, so qualifying Codex's setup lookup cannot leak into the child.
    std::env::set_var("USERNAME", account);
}

#[cfg(windows)]
fn qualified_windows_account_name(username: Option<&str>, domain: Option<&str>) -> Option<String> {
    let username = username?.trim();
    if username.is_empty() {
        return None;
    }
    if username.contains('\\') || username.contains('@') {
        return Some(username.to_string());
    }
    let domain = domain?.trim();
    if domain.is_empty() {
        return None;
    }
    Some(format!("{domain}\\{username}"))
}

/// Construct the OpenAgent product runtime from its conventional application
/// directory, persistent SQLite store, bundled skills, and launch context.
pub fn bootstrap_runtime(agent_server: bool) -> anyhow::Result<RuntimeBootstrap> {
    bootstrap_runtime_inner(agent_server)
}

/// Construct a development desktop runtime without sharing writable product
/// state with an installed release. An explicit `OPENAGENT_HOME` still wins so
/// developers can deliberately select another fixture or test root.
pub fn bootstrap_development_runtime(agent_server: bool) -> anyhow::Result<RuntimeBootstrap> {
    ensure_development_data_root()?;
    bootstrap_runtime_inner(agent_server)
}

pub fn pending_development_persistence_transition(
) -> anyhow::Result<Option<PersistenceTransitionPlan>> {
    ensure_development_data_root()?;
    pending_persistence_transition()
}

fn ensure_development_data_root() -> anyhow::Result<()> {
    if std::env::var_os("OPENAGENT_HOME").is_none() {
        let home = dirs::home_dir().context("Failed to resolve development user home")?;
        // Bootstrap runs before the product creates worker threads or child
        // processes, so establishing the process-wide product root is safe.
        std::env::set_var("OPENAGENT_HOME", home.join(".openagent-dev"));
    }
    Ok(())
}

fn bootstrap_runtime_inner(agent_server: bool) -> anyhow::Result<RuntimeBootstrap> {
    openagent_runtime::terminal::initialize_terminal_environment()
        .map_err(|error| anyhow::anyhow!(error.to_string()))
        .context("Failed to capture terminal launch environment")?;
    config::ensure_config_dir().context("Failed to prepare application data directory")?;
    if let Some(plan) = pending_persistence_transition()? {
        anyhow::bail!(
            "A confirmed persistence transition is required for {} before startup; back up data under {}",
            plan.scope_label(),
            plan.backup_dir.display()
        );
    }
    config::migrate_legacy_config()
        .context("Failed to migrate persisted OpenAgent configuration")?;
    // A malformed or forward-incompatible persisted configuration is user
    // data, not evidence that this is a first launch. Abort before exposing a
    // default snapshot that a settings surface could save over the original.
    let mut config = load_config().context("Failed to load persisted OpenAgent configuration")?;
    if !config::config_path().exists() {
        match config::update_config(config.clone(), |_| Ok(())) {
            Ok((saved, ())) => config = saved,
            Err(error) => {
                eprintln!("[openagent] Failed to create default config: {error}");
            }
        }
    }
    let _ = ensure_global_memory();
    if let Err(error) = openagent_runtime::skills::ensure_default_skills() {
        eprintln!("[openagent] Failed to install default skills: {error}");
    }

    let conversation_memory = ConversationMemory::try_new(config::config_dir())
        .context("Failed to initialize conversation storage")?;
    let initial_workspace = agent_server
        .then(get_workspace_launch_context)
        .and_then(|context| context.workspace)
        .filter(|workspace| !workspace.is_empty());
    let mut builder = RuntimeBuilder::new(config)
        .conversation_memory(conversation_memory)
        .agent_plugin_roots(AgentPluginRoots::under(config::config_dir()))
        .process_sandbox(
            openagent_runtime::process_sandbox::NativeProcessSandbox::new()
                .with_state_root(config::config_dir().join("sandbox")),
        );
    if let Some(workspace) = initial_workspace {
        builder = builder.workspace(workspace);
    }
    let bootstrap = builder.build()?;
    openagent_runtime::commands::start_local_plugin_source_watcher(&bootstrap.runtime);
    Ok(bootstrap)
}

#[cfg(test)]
mod tests {
    use super::resolve_external_workspace;

    #[test]
    fn external_workspace_prefers_launch_then_config_then_home() {
        let launch = tempfile::tempdir().unwrap();
        let configured = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let missing = launch.path().join("missing");

        assert_eq!(
            resolve_external_workspace(
                launch.path().to_str(),
                configured.path().to_str(),
                Some(home.path()),
            ),
            Some(launch.path().to_path_buf())
        );
        assert_eq!(
            resolve_external_workspace(
                missing.to_str(),
                configured.path().to_str(),
                Some(home.path()),
            ),
            Some(configured.path().to_path_buf())
        );
        assert_eq!(
            resolve_external_workspace(missing.to_str(), Some(""), Some(home.path())),
            Some(home.path().to_path_buf())
        );
    }

    #[cfg(windows)]
    #[test]
    fn qualifies_bare_windows_username_for_sandbox_setup_acl() {
        use super::qualified_windows_account_name;

        assert_eq!(
            qualified_windows_account_name(Some("agent"), Some("WORKSTATION")),
            Some(r"WORKSTATION\agent".to_string())
        );
        assert_eq!(
            qualified_windows_account_name(Some(r"DOMAIN\agent"), Some("WORKSTATION")),
            Some(r"DOMAIN\agent".to_string())
        );
        assert_eq!(
            qualified_windows_account_name(Some("agent@example.com"), Some("WORKSTATION")),
            Some("agent@example.com".to_string())
        );
    }
}
