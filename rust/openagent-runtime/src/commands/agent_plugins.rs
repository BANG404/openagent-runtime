use crate::agent_plugins::{self, AgentPluginSummary};
use crate::state::AppState;

fn roots(state: &AppState) -> Result<agent_plugins::AgentPluginRoots, String> {
    state
        .agent_plugin_roots
        .clone()
        .ok_or_else(|| "Agent Plugin support is not configured for this Runtime".to_string())
}

async fn refresh_plugin_automation_hooks(state: &AppState) -> Result<(), String> {
    let roots = roots(state)?;
    let hooks =
        agent_plugins::automation_hooks_from_installed_plugins(&roots.packages, &roots.data);
    let mut config = state.config.lock().await;
    config
        .automation_hooks
        .retain(|hook| !hook.id.starts_with("plugin:"));
    config.automation_hooks.extend(hooks);
    Ok(())
}

pub async fn list_agent_plugins(state: &AppState) -> Result<Vec<AgentPluginSummary>, String> {
    let roots = roots(state)?;
    let installed = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .map(|plugin| plugin.summary);
    let mut builtins = agent_plugins::builtin_agent_plugins();
    let chat_groups = builtins.remove(0);
    let cua_driver = builtins.pop().expect("Cua Driver builtin is registered");
    let mut plugins = vec![chat_groups];
    plugins.extend(installed.collect::<Vec<_>>());
    plugins.extend(builtins);
    plugins.push(cua_driver);
    Ok(plugins)
}

pub async fn check_agent_plugin_updates(
    state: &AppState,
) -> Result<Vec<agent_plugins::AgentPluginUpdateSummary>, String> {
    let roots = roots(state)?;
    Ok(agent_plugins::check_plugin_updates(roots.packages, roots.data).await)
}

pub async fn install_agent_plugin(
    state: &AppState,
    source: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let summary = agent_plugins::install_plugin(source.into(), roots.packages, roots.data).await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await?;
    Ok(summary)
}

pub async fn uninstall_agent_plugin(state: &AppState, id: String) -> Result<(), String> {
    let roots = roots(state)?;
    agent_plugins::uninstall_plugin(id, roots.packages).await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await
}

pub async fn read_agent_plugin_asset(
    state: &AppState,
    plugin_id: String,
    entry: String,
) -> Result<agent_plugins::AgentPluginAsset, String> {
    let roots = roots(state)?;
    agent_plugins::read_plugin_asset(roots.packages, plugin_id, entry).await
}
