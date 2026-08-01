use openagent_runtime::{config::Config, OpenAgentRuntime};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bootstrap = OpenAgentRuntime::builder(Config::default())
        .workspace(std::env::current_dir()?.to_string_lossy())
        .build()?;
    let runtime = bootstrap.runtime;

    let _events = runtime.subscribe();
    let _agent = runtime.facade();
    Ok(())
}
