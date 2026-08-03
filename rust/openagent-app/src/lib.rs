//! OpenAgent product composition over the reusable execution runtime.
//!
//! This crate owns process-environment discovery and OpenAgent defaults. Rust
//! embedders that provide their own configuration, storage, and workspace can
//! depend on `openagent-runtime` directly.

use anyhow::Context;
use openagent_runtime::commands::get_workspace_launch_context;
use openagent_runtime::config::{self, ensure_global_memory, load_config};
use openagent_runtime::conversation_memory::ConversationMemory;
use openagent_runtime::{RuntimeBootstrap, RuntimeBuilder};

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
        codex_windows_sandbox::run_windows_sandbox_wrapper_main();
    }
}

/// Construct the OpenAgent product runtime from its conventional application
/// directory, persistent SQLite store, bundled skills, and launch context.
pub fn bootstrap_runtime(agent_server: bool) -> anyhow::Result<RuntimeBootstrap> {
    config::ensure_config_dir().context("Failed to prepare application data directory")?;
    let mut config = load_config().unwrap_or_else(|error| {
        eprintln!("[openagent] Failed to load config, using defaults: {error}");
        Default::default()
    });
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
        .process_sandbox(
            openagent_runtime::process_sandbox::NativeProcessSandbox::new()
                .with_state_root(config::config_dir().join("sandbox")),
        );
    if let Some(workspace) = initial_workspace {
        builder = builder.workspace(workspace);
    }
    builder.build().map_err(Into::into)
}
