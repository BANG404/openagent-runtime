use fs2::FileExt;
mod bootstrap;
mod plugin_updates;
mod storage;
use bootstrap::{
    bootstrap_runtime, load_embedding_model, load_installed_embedding_model,
    pending_desktop_persistence_transition, prepare_desktop_external_runtime_launch,
};
use openagent_app::embedding_resource::EmbeddingResourceManager;
use openagent_app::persistence::{
    apply_persistence_transition, conversation_upgrade_requires_restart,
};
#[cfg(debug_assertions)]
use openagent_runtime::commands::start_dev_api;
use openagent_runtime::commands::{
    effective_mcp_servers, set_workspace, start_desktop_gateway, start_remote_gateway,
    DesktopGatewayOptions,
};
use openagent_runtime::process_sandbox::run_native_process_sandbox_helper_if_requested;
use openagent_runtime::state::RuntimeHost;
use openagent_runtime::tracing_setup;
use serde_json::json;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use storage::EngineStorage;
use tokio::io::{AsyncBufReadExt, BufReader};

const DESKTOP_PRIMARY_LOCK_FILE: &str = "desktop-primary.lock";

#[cfg(all(target_os = "linux", not(debug_assertions)))]
const _: &str = env!(
    "CODEX_BWRAP_SHA256",
    "release Linux builds must embed the SHA-256 of the bundled Codex bwrap resource"
);

struct DesktopRuntimeHost {
    embedding_resource: EmbeddingResourceManager,
    embedding_seed: Option<PathBuf>,
}

#[async_trait::async_trait]
impl RuntimeHost for DesktopRuntimeHost {
    fn translate(&self, _key: &str, fallback: &str) -> String {
        fallback.to_string()
    }

    fn open_path(&self, _path: &Path) -> Result<(), String> {
        Err("Opening desktop paths is unavailable in openagent-server".to_string())
    }

    fn activate_workspace_window(&self, _context: serde_json::Value) -> Result<(), String> {
        Ok(())
    }

    async fn embedding_resource_status(
        &self,
        runtime: Arc<openagent_runtime::state::OpenAgentRuntime>,
    ) -> Result<openagent_runtime::state::EmbeddingResourceStatus, String> {
        let resource = self.embedding_resource.status().await;
        if resource.ready() && runtime.state().embedding_model.lock().await.is_none() {
            load_embedding_model(runtime, self.embedding_resource.model_dir().to_path_buf())
                .await?;
        }
        Ok(resource)
    }

    async fn prepare_embedding_resource(
        &self,
        runtime: Arc<openagent_runtime::state::OpenAgentRuntime>,
    ) -> Result<openagent_runtime::state::EmbeddingResourceStatus, String> {
        let events = runtime.state().events.clone();
        let installed = self
            .embedding_resource
            .prepare(self.embedding_seed.clone(), move |progress| {
                if let Err(error) = events.emit("embedding-resource-progress", progress) {
                    tracing::warn!(%error, "failed to emit embedding resource progress");
                }
            })
            .await?;
        load_embedding_model(runtime, self.embedding_resource.model_dir().to_path_buf()).await?;
        Ok(installed)
    }
}

fn argument_value(name: &str) -> Option<String> {
    let mut arguments = std::env::args_os();
    while let Some(argument) = arguments.next() {
        if argument == name {
            return arguments
                .next()
                .map(|value| value.to_string_lossy().into_owned());
        }
    }
    None
}

fn has_argument(name: &str) -> bool {
    std::env::args_os().any(|argument| argument == name)
}

fn acquire_desktop_primary_lock() -> Result<File, String> {
    let path = openagent_runtime::config::config_dir().join(DESKTOP_PRIMARY_LOCK_FILE);
    acquire_desktop_primary_lock_at(&path)
}

fn acquire_desktop_primary_lock_at(path: &Path) -> Result<File, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!("Failed to prepare the desktop primary lock directory: {error}")
        })?;
    }
    let mut lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|error| format!("Failed to open the desktop primary lock: {error}"))?;
    lock.try_lock_exclusive().map_err(|error| {
        let owner = std::fs::read_to_string(path)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(|pid| format!(" (owner PID {pid})"))
            .unwrap_or_default();
        format!(
            "Another primary desktop Runtime already owns this OpenAgent data directory{owner}: {error}"
        )
    })?;
    lock.set_len(0)
        .map_err(|error| format!("Failed to reset the desktop primary lock: {error}"))?;
    lock.seek(SeekFrom::Start(0))
        .map_err(|error| format!("Failed to seek the desktop primary lock: {error}"))?;
    write!(lock, "{}", std::process::id())
        .map_err(|error| format!("Failed to record the desktop primary owner: {error}"))?;
    lock.sync_data()
        .map_err(|error| format!("Failed to persist the desktop primary owner: {error}"))?;
    Ok(lock)
}

async fn start_primary_desktop_services(runtime: Arc<openagent_runtime::state::OpenAgentRuntime>) {
    openagent_runtime::channels::start_channel_supervisor(
        runtime.clone(),
        openagent_runtime::config::config_dir(),
    );
    if let Err(error) = start_remote_gateway(runtime.clone()) {
        tracing::warn!(%error, "OpenAgent remote gateway did not start");
    }
    match openagent_runtime::tools::restore_scheduled_chat_hooks(runtime.clone()).await {
        Ok(count) if count > 0 => {
            tracing::info!(count, "restored scheduled chat hooks");
        }
        Ok(_) => {}
        Err(error) => tracing::error!(%error, "scheduled chat hook restoration failed"),
    }
    let state = runtime.state();
    let config = state.config.lock().await.clone();
    let servers = effective_mcp_servers(state, &config).await;
    let launch = state.plugin_process_launch().await;
    *state.mcp_join_handles.lock().await =
        openagent_runtime::mcp::connect_mcp_servers_for_runtime(state, &servers, Some(&launch));
}

fn main() -> Result<(), String> {
    run_native_process_sandbox_helper_if_requested();
    if has_argument("--version-json") {
        return write_json_line(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "sdk_protocol": openagent_protocol::SDK_PROTOCOL_VERSION,
            "plugin_contract": openagent_runtime::plugin_compatibility::runtime_contract()
        }));
    }
    bootstrap::select_product_data_root().map_err(|error| format!("{error:#}"))?;
    if let Some(command) = argument_value("--runtime-plugin-update") {
        return run_runtime_plugin_update_command(&command);
    }
    if let Some(command) = argument_value("--desktop-bootstrap") {
        return run_desktop_bootstrap_command(&command);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Failed to create server runtime: {error}"))?
        .block_on(run())
}

fn write_json_line(value: serde_json::Value) -> Result<(), String> {
    println!("{value}");
    std::io::stdout()
        .flush()
        .map_err(|error| format!("Failed to flush desktop bootstrap response: {error}"))
}

fn plugin_update_inputs() -> Result<
    (
        openagent_runtime::agent_plugins::AgentPluginRoots,
        std::collections::BTreeMap<String, bool>,
    ),
    String,
> {
    let config = openagent_runtime::config::load_config().map_err(|e| e.to_string())?;
    Ok((
        openagent_runtime::agent_plugins::AgentPluginRoots::under(
            openagent_runtime::config::config_dir(),
        ),
        openagent_runtime::agent_plugins::enabled_plugin_map(&config),
    ))
}

fn run_runtime_plugin_update_command(command: &str) -> Result<(), String> {
    use openagent_runtime::agent_plugins::runtime_update;
    let (roots, enabled) = plugin_update_inputs()?;
    let version = env!("CARGO_PKG_VERSION");
    match command {
        "prepare" => {
            let source = std::env::var("OPENAGENT_PREVIOUS_RUNTIME_VERSION")
                .map_err(|_| "Runtime plugin preparation requires the running source version")?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let result = runtime.block_on(async move {
                let prepare = runtime_update::prepare(roots, enabled, source, version.into());
                if has_argument("--runtime-plugin-owner-stdin") {
                    tokio::select! {
                        result = prepare => result,
                        _ = wait_for_shutdown_from(
                            BufReader::new(tokio::io::stdin()), true,
                            std::future::pending::<Result<(), String>>(),
                        ) => Err("Desktop owner closed during plugin preparation".into()),
                    }
                } else {
                    prepare.await
                }
            });
            // stdin uses a blocking worker; do not await that read after a
            // successful preparation while the desktop still holds its pipe.
            runtime.shutdown_background();
            result?;
        }
        "rollback" => {
            let _primary = runtime_update::rollback_requires_stopped_runtime(&roots)?
                .then(acquire_desktop_primary_lock)
                .transpose()?;
            runtime_update::rollback(&roots)?;
        }
        "commit" => runtime_update::commit(&roots, version)?,
        _ => return Err("Unknown Runtime/plugin update command".into()),
    }
    write_json_line(json!({"schema_version":1,"status":command,"runtime_version":version}))
}

fn run_desktop_bootstrap_command(command: &str) -> Result<(), String> {
    use openagent_app::compatibility_policy::Operation;
    if !matches!(command, "inspect" | "apply-transition") {
        return Err(format!("Unsupported --desktop-bootstrap command {command}; expected inspect or apply-transition"));
    }
    let operation = match std::env::var("OPENAGENT_POLICY_OPERATION").as_deref() {
        Ok("online_activation") => Operation::OnlineActivation,
        Ok("startup") | Err(_) => Operation::Startup,
        Ok(_) => return Err("Invalid compatibility policy operation".into()),
    };
    let policy = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(bootstrap::inspect_compatibility_policy(operation))
        .map_err(|error| format!("{error:#}"))?;
    match command {
        "inspect" => {
            if let Some(plan) = pending_desktop_persistence_transition()
                .map_err(|error| format!("{error:#}"))?
            {
                return write_json_line(json!({
                    "schema_version": 1,
                    "status": "transition_required",
                    "compatibility_policy": policy,
                    "transition": {
                        "data_dir": plan.data_dir,
                        "backup_dir": plan.backup_dir,
                        "reset_config": plan.reset_config,
                        "reset_conversations": plan.reset_conversations,
                    }
                }));
            }
            let launch = prepare_desktop_external_runtime_launch()
                .map_err(|error| format!("{error:#}"))?;
            let (roots, enabled) = plugin_update_inputs()?;
            let conflicts = if matches!(operation, Operation::OnlineActivation)
                || openagent_runtime::agent_plugins::runtime_update::pending(&roots)? {
                openagent_runtime::agent_plugins::runtime_update::inspect(&roots, &enabled, env!("CARGO_PKG_VERSION"))?
            } else { Vec::new() };
            let unsupported_update_host = matches!(operation, Operation::OnlineActivation)
                && std::env::var("OPENAGENT_RUNTIME_PLUGIN_UPDATE_PROTOCOL").as_deref() != Ok("1");
            write_json_line(json!({
                "schema_version": 1,
                "status": if unsupported_update_host || policy.restart_required || conversation_upgrade_requires_restart(&launch.openagent_home, &EngineStorage) { "restart_required" } else if matches!(operation, Operation::OnlineActivation) && !conflicts.is_empty() { "plugins_incompatible" } else { "ready" },
                "restart_reason": unsupported_update_host.then_some("Upgrade the desktop shell to coordinate Runtime/plugin transactions"),
                "plugin_conflicts": conflicts,
                "plugin_contract": openagent_runtime::plugin_compatibility::runtime_contract(),
                "compatibility_policy": policy,
                "launch": {
                    "openagent_home": launch.openagent_home,
                    "workspace": launch.workspace,
                    "conversation_id": launch.conversation_id,
                    "message_id": launch.message_id,
                    "new_conversation": launch.new_conversation,
                    "initial_locale": launch.initial_locale,
                }
            }))
        }
        "apply-transition" => {
            // Maintenance must never reset storage while a primary Runtime
            // still owns it. Keep the lease until every transition step exits.
            let _maintenance_lock = acquire_desktop_primary_lock()?;
            let Some(plan) = pending_desktop_persistence_transition()
                .map_err(|error| format!("{error:#}"))?
            else {
                return write_json_line(json!({
                    "schema_version": 1,
                    "status": "no_transition",
                }));
            };
            let backup_dir =
                apply_persistence_transition(&plan, &EngineStorage).map_err(|error| format!("{error:#}"))?;
            write_json_line(json!({
                "schema_version": 1,
                "status": "transition_applied",
                "backup_dir": backup_dir,
            }))
        }
        _ => Err(format!(
            "Unsupported --desktop-bootstrap command {command}; expected inspect or apply-transition"
        )),
    }
}

async fn run() -> Result<(), String> {
    let expose_product_api = has_argument("--desktop-api");
    if !expose_product_api {
        return Err("openagent-server only supports the supervised desktop runtime".to_string());
    }
    bootstrap::inspect_compatibility_policy(
        openagent_app::compatibility_policy::Operation::Startup,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let primary_desktop_services = has_argument("--desktop-primary");
    if primary_desktop_services && !expose_product_api {
        return Err("--desktop-primary requires --desktop-api".to_string());
    }
    // Acquire this before runtime bootstrap opens any durable state. The file
    // handle remains locked until the process exits, including graceful drain.
    let _desktop_primary_lock = primary_desktop_services
        .then(acquire_desktop_primary_lock)
        .transpose()?;
    let (plugin_roots, plugin_enabled) = plugin_update_inputs()?;
    let startup_roots = plugin_roots.clone();
    let _plugin_process_lease = tokio::task::spawn_blocking(move || -> Result<_, String> {
        if primary_desktop_services {
            openagent_runtime::agent_plugins::runtime_update::activate_on_startup(
                &startup_roots,
                &plugin_enabled,
                env!("CARGO_PKG_VERSION"),
            )?;
        }
        let lease =
            openagent_runtime::agent_plugins::runtime_update::process_lease(&startup_roots)?;
        if openagent_runtime::agent_plugins::runtime_update::pending(&startup_roots)? {
            let plugin_conflicts = openagent_runtime::agent_plugins::runtime_update::conflicts(
                &openagent_runtime::agent_plugins::runtime_update::inventory(
                    &startup_roots,
                    &plugin_enabled,
                )?,
            );
            if !plugin_conflicts.is_empty() {
                return Err(format!(
                    "Runtime startup would disable enabled plugins: {}",
                    serde_json::to_string(&plugin_conflicts).map_err(|e| e.to_string())?
                ));
            }
        }
        Ok(lease)
    })
    .await
    .map_err(|error| error.to_string())??;
    if primary_desktop_services
        && !cfg!(debug_assertions)
        && !openagent_runtime::agent_plugins::runtime_update::pending(&plugin_roots)?
    {
        if let Err(error) =
            plugin_updates::synchronize_plugins_for_runtime(env!("CARGO_PKG_VERSION")).await
        {
            eprintln!("[openagent] Runtime plugin synchronization deferred: {error}");
        }
    }
    let diagnostic_logs_enabled = openagent_runtime::config::load_config()
        .map(|config| config.diagnostic_log_collection_enabled)
        .unwrap_or(true);
    let bootstrap = bootstrap_runtime().map_err(|error| format!("{error:#}"))?;
    let runtime = bootstrap.runtime;
    if let Err(error) = load_installed_embedding_model(runtime.clone()).await {
        eprintln!("[openagent] Failed to load verified embedding resource: {error}");
    }
    let embedding_seed = argument_value("--embedding-seed")
        .map(PathBuf::from)
        .filter(|path| path.is_dir());
    if !runtime.set_host(Arc::new(DesktopRuntimeHost {
        embedding_resource: EmbeddingResourceManager::default(),
        embedding_seed,
    })) {
        return Err("Runtime host was already initialized".to_string());
    }
    tokio::spawn(openagent_runtime::commands::watch_config(runtime.clone()));

    let workspace = argument_value("--workspace")
        .ok_or_else(|| "--workspace is required for the supervised desktop Runtime".to_string())?;
    set_workspace(runtime.clone(), Some(workspace.clone())).await?;
    if primary_desktop_services {
        start_primary_desktop_services(runtime.clone()).await;
        #[cfg(debug_assertions)]
        if let Err(error) = start_dev_api(runtime.clone()) {
            tracing::warn!(%error, "OpenAgent dev API did not start");
        }
    }
    let listen = argument_value("--listen")
        .unwrap_or_else(|| "127.0.0.1:0".to_string())
        .parse::<SocketAddr>()
        .map_err(|error| format!("Invalid --listen address: {error}"))?;
    let token_env = argument_value("--token-env")
        .unwrap_or_else(|| "OPENAGENT_DESKTOP_RUNTIME_TOKEN".to_string());
    let bearer_token = std::env::var(&token_env)
        .map_err(|_| format!("Runtime token environment variable {token_env} is not set"))?;
    let gateway = start_desktop_gateway(
        runtime,
        DesktopGatewayOptions {
            listen,
            bearer_token,
        },
    )
    .await?;
    let endpoint = format!("http://{}", gateway.local_addr());
    let ready = json!({
        "type": "ready",
        "endpoint": endpoint,
        "protocol": {
            "min": openagent_protocol::SDK_PROTOCOL_VERSION,
            "max": openagent_protocol::SDK_PROTOCOL_VERSION,
        },
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
    });
    if argument_value("--output").as_deref() == Some("json") {
        println!("{ready}");
    } else {
        println!("OpenAgent desktop runtime: {endpoint}");
        println!(
            "Protocol version: {}",
            openagent_protocol::SDK_PROTOCOL_VERSION
        );
        println!("Press Ctrl+C to stop.");
    }
    std::io::stdout()
        .flush()
        .map_err(|error| format!("Failed to flush Runtime readiness: {error}"))?;
    // stdout is the inherited lifecycle/control channel in supervised mode.
    // Publish and flush readiness before tracing can emit any diagnostics.
    tracing_setup::set_diagnostic_log_collection_enabled(diagnostic_logs_enabled);
    tracing_setup::init_tracing_with_service_version(env!("CARGO_PKG_VERSION"));

    let shutdown = wait_for_shutdown(expose_product_api, argument_value("--control-file")).await;
    gateway.shutdown().await;
    tracing_setup::shutdown_tracing();
    shutdown
}

async fn wait_for_shutdown(supervised: bool, control_file: Option<String>) -> Result<(), String> {
    if let Some(path) = control_file {
        return wait_for_file_shutdown(std::path::Path::new(&path)).await;
    }
    wait_for_shutdown_from(BufReader::new(tokio::io::stdin()), supervised, async {
        tokio::signal::ctrl_c()
            .await
            .map_err(|error| error.to_string())
    })
    .await
}

/// File-backed ownership control for sandboxed subprocesses whose platform
/// cannot create child stdio pipes. Removal is loss of the owner, like stdin EOF.
async fn wait_for_file_shutdown(path: &std::path::Path) -> Result<(), String> {
    loop {
        match tokio::fs::read_to_string(path).await {
            Ok(command) if command.trim() == "running" => {}
            Ok(command) if is_shutdown_command(&command) => return Ok(()),
            Ok(_) => return Err("Unsupported Runtime file control command".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("Cannot read Runtime control file: {error}")),
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn wait_for_shutdown_from<R, F>(input: R, supervised: bool, signal: F) -> Result<(), String>
where
    R: tokio::io::AsyncBufRead + Unpin,
    F: Future<Output = Result<(), String>>,
{
    let mut input = input.lines();
    tokio::pin!(signal);
    tokio::select! {
        signal = &mut signal => signal,
        command = input.next_line() => match command.map_err(|error| error.to_string())? {
            Some(command) if is_shutdown_command(&command) => Ok(()),
            Some(_) => Err("Unsupported Runtime control command".to_string()),
            None if supervised => Ok(()),
            None => signal.await,
        },
    }
}

fn is_shutdown_command(command: &str) -> bool {
    command.trim() == "shutdown"
}

#[cfg(test)]
mod tests {
    use super::{
        acquire_desktop_primary_lock_at, is_shutdown_command, run_desktop_bootstrap_command,
        wait_for_file_shutdown, wait_for_shutdown_from,
    };

    #[tokio::test]
    async fn file_control_retains_owner_until_shutdown_and_handles_owner_loss() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control");
        tokio::fs::write(&path, "running").await.unwrap();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(20),
            wait_for_file_shutdown(&path)
        )
        .await
        .is_err());
        tokio::fs::write(&path, "shutdown").await.unwrap();
        assert!(wait_for_file_shutdown(&path).await.is_ok());
        tokio::fs::remove_file(&path).await.unwrap();
        assert!(wait_for_file_shutdown(&path).await.is_ok());
        tokio::fs::write(&path, "unsupported").await.unwrap();
        assert!(wait_for_file_shutdown(&path).await.is_err());
    }

    #[test]
    fn accepts_only_the_explicit_runtime_shutdown_command() {
        assert!(is_shutdown_command("shutdown\n"));
        assert!(!is_shutdown_command("stop"));
        assert!(!is_shutdown_command("shutdown now"));
    }

    #[test]
    fn desktop_primary_lock_rejects_a_concurrent_owner_and_releases_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desktop-primary.lock");
        let first = acquire_desktop_primary_lock_at(&path).unwrap();

        let error = acquire_desktop_primary_lock_at(&path).unwrap_err();
        assert!(error.contains("Another primary desktop Runtime"));
        if !cfg!(windows) {
            assert!(error.contains("owner PID"));
        }

        drop(first);
        acquire_desktop_primary_lock_at(&path).unwrap();
    }

    #[tokio::test]
    async fn supervised_runtime_treats_control_pipe_eof_as_shutdown() {
        let signal = std::future::pending::<Result<(), String>>();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            wait_for_shutdown_from(tokio::io::BufReader::new(tokio::io::empty()), true, signal),
        )
        .await;

        assert_eq!(result.unwrap(), Ok(()));
    }

    #[test]
    fn rejects_unknown_desktop_bootstrap_commands() {
        let error = run_desktop_bootstrap_command("reset-everything").unwrap_err();
        assert!(error.contains("expected inspect or apply-transition"));
    }
}
