use openagent_app::{
    apply_persistence_transition, bootstrap_runtime, load_embedding_model,
    load_installed_embedding_model, run_native_process_sandbox_helper_if_requested,
    EmbeddingResourceManager,
};
#[cfg(debug_assertions)]
use openagent_app::{
    pending_development_persistence_transition as pending_desktop_persistence_transition,
    prepare_development_external_runtime_launch as prepare_desktop_external_runtime_launch,
};
#[cfg(not(debug_assertions))]
use openagent_app::{
    pending_persistence_transition as pending_desktop_persistence_transition,
    prepare_external_runtime_launch as prepare_desktop_external_runtime_launch,
};
#[cfg(debug_assertions)]
use openagent_runtime::commands::start_dev_api;
use openagent_runtime::commands::{
    effective_mcp_servers, set_workspace, start_headless_gateway, start_remote_gateway,
    HeadlessWorkspaceAuthorization, RemoteGatewayOptions,
};
use openagent_runtime::state::RuntimeHost;
use openagent_runtime::tracing_setup;
use serde_json::json;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};

struct StandaloneHost {
    embedding_resource: EmbeddingResourceManager,
    embedding_seed: Option<PathBuf>,
}

#[async_trait::async_trait]
impl RuntimeHost for StandaloneHost {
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
    *state.mcp_join_handles.lock().await = openagent_runtime::mcp::connect_mcp_servers(&servers);
}

fn main() -> Result<(), String> {
    run_native_process_sandbox_helper_if_requested();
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

fn run_desktop_bootstrap_command(command: &str) -> Result<(), String> {
    match command {
        "inspect" => {
            if let Some(plan) = pending_desktop_persistence_transition()
                .map_err(|error| format!("{error:#}"))?
            {
                return write_json_line(json!({
                    "schema_version": 1,
                    "status": "transition_required",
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
            write_json_line(json!({
                "schema_version": 1,
                "status": "ready",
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
            let Some(plan) = pending_desktop_persistence_transition()
                .map_err(|error| format!("{error:#}"))?
            else {
                return write_json_line(json!({
                    "schema_version": 1,
                    "status": "no_transition",
                }));
            };
            let backup_dir =
                apply_persistence_transition(&plan).map_err(|error| format!("{error:#}"))?;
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
    let diagnostic_logs_enabled = openagent_runtime::config::load_config()
        .map(|config| config.diagnostic_log_collection_enabled)
        .unwrap_or(true);
    let bootstrap = bootstrap_runtime(false).map_err(|error| format!("{error:#}"))?;
    let runtime = bootstrap.runtime;
    if let Err(error) = load_installed_embedding_model(runtime.clone()).await {
        eprintln!("[openagent] Failed to load verified embedding resource: {error}");
    }
    let embedding_seed = argument_value("--embedding-seed")
        .map(PathBuf::from)
        .filter(|path| path.is_dir());
    if !runtime.set_host(Arc::new(StandaloneHost {
        embedding_resource: EmbeddingResourceManager::default(),
        embedding_seed,
    })) {
        return Err("Runtime host was already initialized".to_string());
    }
    tokio::spawn(openagent_runtime::commands::watch_config(runtime.clone()));

    let workspace = argument_value("--workspace")
        .ok_or_else(|| "--workspace is required for the headless server".to_string())?;
    set_workspace(runtime.clone(), Some(workspace.clone())).await?;
    let expose_product_api = has_argument("--desktop-api");
    if has_argument("--desktop-primary") {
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
    let token_env =
        argument_value("--token-env").unwrap_or_else(|| "OPENAGENT_HARNESS_TOKEN".to_string());
    let bearer_token = std::env::var(&token_env)
        .map_err(|_| format!("Harness token environment variable {token_env} is not set"))?;
    let gateway = start_headless_gateway(
        runtime,
        RemoteGatewayOptions {
            listen,
            bearer_token,
            workspace_authorization: if expose_product_api {
                HeadlessWorkspaceAuthorization::RuntimeSelected
            } else {
                HeadlessWorkspaceAuthorization::Fixed(vec![workspace])
            },
            expose_product_api,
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
        println!("OpenAgent harness server: {endpoint}");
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

    wait_for_shutdown().await?;
    gateway.shutdown().await;
    tracing_setup::shutdown_tracing();
    Ok(())
}

async fn wait_for_shutdown() -> Result<(), String> {
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal.map_err(|error| error.to_string()),
        command = input.next_line() => match command.map_err(|error| error.to_string())? {
            Some(command) if is_shutdown_command(&command) => Ok(()),
            Some(_) => Err("Unsupported Runtime control command".to_string()),
            None => tokio::signal::ctrl_c().await.map_err(|error| error.to_string()),
        },
    }
}

fn is_shutdown_command(command: &str) -> bool {
    command.trim() == "shutdown"
}

#[cfg(test)]
mod tests {
    use super::{is_shutdown_command, run_desktop_bootstrap_command};

    #[test]
    fn accepts_only_the_explicit_runtime_shutdown_command() {
        assert!(is_shutdown_command("shutdown\n"));
        assert!(!is_shutdown_command("stop"));
        assert!(!is_shutdown_command("shutdown now"));
    }

    #[test]
    fn rejects_unknown_desktop_bootstrap_commands() {
        let error = run_desktop_bootstrap_command("reset-everything").unwrap_err();
        assert!(error.contains("expected inspect or apply-transition"));
    }
}
