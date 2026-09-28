use crate::agent_plugins::{self, AgentPluginSummary};
use crate::state::AppState;

fn roots(state: &AppState) -> Result<agent_plugins::AgentPluginRoots, String> {
    state
        .agent_plugin_roots
        .clone()
        .ok_or_else(|| "Agent Plugin support is not configured for this Runtime".to_string())
}

pub(crate) async fn refresh_plugin_automation_hooks(state: &AppState) -> Result<(), String> {
    let roots = roots(state)?;
    let mut config = state.config.lock().await;
    let enabled_plugins = config.agent_plugins_enabled.clone();
    let mut hooks =
        agent_plugins::automation_hooks_from_installed_plugins(&roots.packages, &roots.data);
    hooks.retain(|hook| {
        hook.id
            .split(':')
            .nth(1)
            .and_then(|id| enabled_plugins.get(id).copied())
            .unwrap_or(true)
    });
    config
        .automation_hooks
        .retain(|hook| !hook.id.starts_with("plugin:"));
    config.automation_hooks.extend(hooks);
    Ok(())
}

pub async fn list_agent_plugins(state: &AppState) -> Result<Vec<AgentPluginSummary>, String> {
    let roots = roots(state)?;
    let config = state.config.lock().await.clone();
    let mut builtins = agent_plugins::builtin_agent_plugins();
    for plugin in &mut builtins {
        plugin.enabled = crate::config::agent_plugin_enabled(&config, &plugin.id);
    }
    let mut installed = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .map(|plugin| plugin.summary)
        .collect::<Vec<_>>();
    for plugin in &mut installed {
        plugin.enabled = config
            .agent_plugins_enabled
            .get(&plugin.id)
            .copied()
            .unwrap_or(true);
    }
    installed.sort_by(|left, right| left.name.cmp(&right.name));
    let mut plugins = Vec::with_capacity(builtins.len() + installed.len());
    for id in ["chat-groups", "goal", "graph", "cua-driver"] {
        if let Some(index) = builtins.iter().position(|plugin| plugin.id == id) {
            let mut builtin = builtins.remove(index);
            if let Some(installed_index) = installed
                .iter()
                .position(|plugin| plugin.id == id && plugin.runtime.as_deref() == Some(id))
            {
                let overlay = installed.remove(installed_index);
                builtin.path = overlay.path;
                builtin.version = overlay.version.or(builtin.version);
                builtin.repository = overlay.repository.or(builtin.repository);
                builtin.capabilities.extend(overlay.capabilities);
                builtin.commands.extend(overlay.commands);
                builtin.command_specs.extend(overlay.command_specs);
                builtin.message_policies.extend(overlay.message_policies);
                builtin.skills = overlay.skills;
                builtin.mcp_servers = overlay.mcp_servers;
                builtin.sidebar_views = overlay.sidebar_views;
                builtin.automation_hooks = overlay.automation_hooks;
                builtin.daemon = overlay.daemon.or(builtin.daemon);
                builtin.warnings = overlay.warnings;
                builtin.error = overlay.error;
            }
            builtin.enabled = config
                .agent_plugins_enabled
                .get(id)
                .copied()
                .unwrap_or(builtin.enabled);
            plugins.push(builtin);
        }
        if id == "chat-groups" {
            plugins.append(&mut installed);
        }
    }
    Ok(plugins)
}

pub async fn list_agent_plugin_marketplaces(
    state: &AppState,
) -> Result<Vec<agent_plugins::AgentPluginMarketplaceSummary>, String> {
    let roots = roots(state)?;
    let workspace = state.current_workspace.lock().await.clone();
    let workspace = workspace.as_deref().map(std::path::Path::new);
    Ok(agent_plugins::discover_agent_plugin_marketplaces(
        workspace,
        dirs::home_dir().as_deref(),
        &roots.packages,
        &roots.data,
    )
    .await)
}

pub async fn install_marketplace_agent_plugin(
    state: &AppState,
    marketplace_path: String,
    plugin_name: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let path = std::path::PathBuf::from(&marketplace_path);
    let resolved = std::fs::canonicalize(&path)
        .map_err(|error| format!("marketplace path is unavailable: {error}"))?;
    if resolved.file_name().and_then(|value| value.to_str()) != Some("marketplace.json") {
        return Err("marketplace path must point to marketplace.json".to_string());
    }
    let workspace = state.current_workspace.lock().await.clone();
    let mut allowed_roots = Vec::new();
    if let Some(workspace) = workspace {
        allowed_roots.push(std::path::PathBuf::from(&workspace).join(".agents/plugins"));
        allowed_roots.push(std::path::PathBuf::from(workspace).join(".claude-plugin"));
    }
    if let Some(home) = dirs::home_dir() {
        allowed_roots.push(home.join(".agents/plugins"));
    }
    let allowed = allowed_roots
        .into_iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .any(|root| resolved.starts_with(root));
    if !allowed {
        return Err(
            "marketplace path is outside the supported repository or personal marketplace roots"
                .to_string(),
        );
    }
    let summary = agent_plugins::install_marketplace_plugin(
        resolved,
        plugin_name,
        roots.packages,
        roots.data,
    )
    .await?;
    let plugin_id = summary.id.clone();
    super::settings::update_config(state, move |config| {
        config
            .agent_plugins_enabled
            .entry(plugin_id)
            .or_insert(true);
        Ok(())
    })
    .await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await?;
    Ok(summary)
}

pub async fn check_agent_plugin_updates(
    state: &AppState,
) -> Result<Vec<agent_plugins::AgentPluginUpdateSummary>, String> {
    let roots = roots(state)?;
    Ok(agent_plugins::check_plugin_updates(roots.packages, roots.data).await)
}

pub async fn update_agent_plugin(
    state: &AppState,
    id: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let summary = agent_plugins::update_plugin(id, roots.packages, roots.data).await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await?;
    Ok(summary)
}

pub async fn install_agent_plugin(
    state: &AppState,
    source: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let summary = agent_plugins::install_plugin(source.into(), roots.packages, roots.data).await?;
    let plugin_id = summary.id.clone();
    super::settings::update_config(state, move |config| {
        config
            .agent_plugins_enabled
            .entry(plugin_id)
            .or_insert(true);
        Ok(())
    })
    .await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await?;
    Ok(summary)
}

pub async fn uninstall_agent_plugin(state: &AppState, id: String) -> Result<(), String> {
    let roots = roots(state)?;
    let removed_id = id.clone();
    agent_plugins::uninstall_plugin(id, roots.packages).await?;
    super::settings::update_config(state, move |config| {
        config.agent_plugins_enabled.remove(&removed_id);
        Ok(())
    })
    .await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await
}

pub async fn read_agent_plugin_asset(
    state: &AppState,
    plugin_id: String,
    entry: String,
) -> Result<agent_plugins::AgentPluginAsset, String> {
    let roots = roots(state)?;
    let config = state.config.lock().await.clone();
    if !crate::config::agent_plugin_enabled(&config, &plugin_id) {
        return Err("Agent Plugin is disabled".to_string());
    }
    let declared = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .find(|plugin| plugin.summary.id == plugin_id)
        .ok_or_else(|| "Agent Plugin is not installed".to_string())?;
    if declared.summary.error.is_some()
        || !declared
            .summary
            .sidebar_views
            .iter()
            .any(|view| view.entry == entry)
    {
        return Err("Plugin asset is not a declared sidebar entry".to_string());
    }
    agent_plugins::read_plugin_asset(roots.packages, plugin_id, entry).await
}
