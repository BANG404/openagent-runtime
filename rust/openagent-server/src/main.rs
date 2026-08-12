use openagent_app::{bootstrap_runtime, run_native_process_sandbox_helper_if_requested};
use openagent_runtime::commands::{set_workspace, start_headless_gateway, RemoteGatewayOptions};
use openagent_runtime::state::RuntimeHost;
use openagent_runtime::tracing_setup;
use serde_json::json;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

struct StandaloneHost;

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

fn main() -> Result<(), String> {
    run_native_process_sandbox_helper_if_requested();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Failed to create server runtime: {error}"))?
        .block_on(run())
}

async fn run() -> Result<(), String> {
    if has_argument("--inspect-persistence") {
        let transition = openagent_app::pending_persistence_transition()
            .map_err(|error| format!("Failed to inspect persisted data: {error:#}"))?
            .map(|plan| {
                json!({
                    "data_dir": plan.data_dir,
                    "backup_dir": plan.backup_dir,
                    "reset_config": plan.reset_config,
                    "reset_conversations": plan.reset_conversations,
                })
            });
        println!("{}", json!({ "transition": transition }));
        return Ok(());
    }
    if has_argument("--approve-persistence-transition") {
        let plan = openagent_app::pending_persistence_transition()
            .map_err(|error| format!("Failed to inspect persisted data: {error:#}"))?
            .ok_or_else(|| "No persistence transition is pending".to_string())?;
        let backup_dir = openagent_app::apply_persistence_transition(&plan)
            .map_err(|error| format!("Failed to apply persistence transition: {error:#}"))?;
        println!("{}", json!({ "backup_dir": backup_dir }));
        return Ok(());
    }
    let diagnostic_logs_enabled = openagent_runtime::config::load_config()
        .map(|config| config.diagnostic_log_collection_enabled)
        .unwrap_or(true);
    tracing_setup::set_diagnostic_log_collection_enabled(diagnostic_logs_enabled);
    tracing_setup::init_tracing_with_service_version(env!("CARGO_PKG_VERSION"));
    let bootstrap = bootstrap_runtime(false).map_err(|error| format!("{error:#}"))?;
    let runtime = bootstrap.runtime;
    if !runtime.set_host(Arc::new(StandaloneHost)) {
        return Err("Runtime host was already initialized".to_string());
    }
    tokio::spawn(openagent_runtime::commands::watch_config(runtime.clone()));

    let workspace = argument_value("--workspace")
        .ok_or_else(|| "--workspace is required for the headless server".to_string())?;
    set_workspace(runtime.clone(), Some(workspace.clone())).await?;
    if has_argument("--native-client") {
        initialize_native_client(runtime.clone()).await;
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
            allowed_workspaces: vec![workspace],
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

    if has_argument("--shutdown-on-stdin-close") {
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.map_err(|error| error.to_string())?,
            result = wait_for_stdin_close() => result?,
        }
    } else {
        tokio::signal::ctrl_c()
            .await
            .map_err(|error| error.to_string())?;
    }
    gateway.shutdown().await;
    tracing_setup::shutdown_tracing();
    Ok(())
}

async fn initialize_native_client(runtime: Arc<openagent_runtime::state::OpenAgentRuntime>) {
    openagent_runtime::channels::start_channel_supervisor(
        runtime.clone(),
        openagent_runtime::config::config_dir(),
    );

    let scheduled_runtime = runtime.clone();
    tokio::spawn(async move {
        match openagent_runtime::tools::restore_scheduled_chat_hooks(scheduled_runtime).await {
            Ok(count) if count > 0 => {
                tracing::info!(target: "openagent::app", count, "restored scheduled chat hooks");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(target: "openagent::app", %error, "scheduled chat hook restoration failed");
            }
        }
    });

    let state = runtime.state();
    let config = state.config.lock().await.clone();
    let tool_server = state.tool_server.lock().await.clone();
    let recall_tool_server = state.recall_tool_server.lock().await.clone();
    let servers = openagent_runtime::commands::effective_mcp_servers(state, &config).await;
    let handles =
        openagent_runtime::mcp::connect_mcp_servers(&servers, &[tool_server, recall_tool_server]);
    *state.mcp_join_handles.lock().await = handles;

    let Some(model_dir) = native_embedding_model_dir() else {
        tracing::warn!(
            target: "openagent::app",
            "native client embedding resources were not found; memory search will use its fallback scorer"
        );
        return;
    };
    let embedding_model = state.embedding_model.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            openagent_runtime::embedding::load_bundled_model(model_dir).map(Arc::new)
        })
        .await;
        match result {
            Ok(Ok(model)) => {
                *embedding_model.lock().await = Some(model);
                tracing::info!(target: "openagent::app", "embedding model ready");
            }
            Ok(Err(error)) => {
                tracing::error!(target: "openagent::app", %error, "embedding model initialization failed");
            }
            Err(error) => {
                tracing::error!(target: "openagent::app", %error, "embedding model task failed");
            }
        }
    });
}

fn native_embedding_model_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("OPENAGENT_EMBEDDING_MODEL_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
    {
        return Some(path);
    }
    let model_dir = std::env::current_exe()
        .ok()?
        .parent()?
        .join("resources")
        .join("models")
        .join("all-MiniLM-L6-v2-q");
    model_dir.is_dir().then_some(model_dir)
}

async fn wait_for_stdin_close() -> Result<(), String> {
    let mut stdin = tokio::io::stdin();
    let mut byte = [0_u8; 1];
    loop {
        match stdin.read(&mut byte).await {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) => return Err(format!("Failed to monitor server stdin: {error}")),
        }
    }
}
