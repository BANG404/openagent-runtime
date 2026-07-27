use openagent_app::commands::{get_remote_gateway_status, set_workspace, start_remote_gateway};
use openagent_app::state::RuntimeHost;
use openagent_app::{bootstrap_runtime, tracing_setup};
use std::path::Path;
use std::sync::Arc;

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

#[tokio::main]
async fn main() -> Result<(), String> {
    tracing_setup::init_tracing();
    let bootstrap = bootstrap_runtime(false);
    let runtime = bootstrap.runtime;
    if !runtime.set_host(Arc::new(StandaloneHost)) {
        return Err("Runtime host was already initialized".to_string());
    }

    if let Some(workspace) = argument_value("--workspace") {
        set_workspace(runtime.clone(), Some(workspace)).await?;
    }

    start_remote_gateway(runtime)?;
    let status = get_remote_gateway_status().await?;
    println!("OpenAgent server: {}", status.url);
    println!("Pairing code: {}", status.pairing_code);
    if let Some(lan_url) = status.lan_url {
        println!("LAN URL: {lan_url}");
    }
    println!("Press Ctrl+C to stop.");

    tokio::signal::ctrl_c()
        .await
        .map_err(|error| error.to_string())?;
    tracing_setup::shutdown_tracing();
    Ok(())
}
