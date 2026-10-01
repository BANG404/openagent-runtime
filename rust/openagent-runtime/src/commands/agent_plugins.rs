use crate::agent_plugins::{self, AgentPluginSummary};
use crate::config::Config;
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
    let enabled_plugins = agent_plugins::enabled_plugin_map(&config);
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
    // Product behavior is supplied only by installed packages. The Runtime
    // does not synthesize Goal, Graph, Group, or other domain cards.
    let builtins = Vec::new();
    let installed = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .map(|plugin| plugin.summary)
        .filter(|plugin| plugin.id != agent_plugins::MULTI_AGENT_V2_ID)
        .collect::<Vec<_>>();
    Ok(merge_builtin_and_installed_plugins(
        builtins, installed, &config,
    ))
}

/// Return the installed package cards in a stable order. The `builtins`
/// parameter remains for callers compiled against the old helper, but is
/// intentionally ignored: a Runtime registry entry must never become a
/// second implementation or a fake card for an ordinary plugin.
fn merge_builtin_and_installed_plugins(
    _builtins: Vec<AgentPluginSummary>,
    mut installed: Vec<AgentPluginSummary>,
    config: &Config,
) -> Vec<AgentPluginSummary> {
    for plugin in &mut installed {
        plugin.enabled = crate::config::agent_plugin_enabled(config, &plugin.id);
    }
    installed.sort_by(|left, right| left.name.cmp(&right.name));
    installed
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
) -> Result<agent_plugins::AgentPluginUpdateReport, String> {
    let roots = roots(state)?;
    let token = agent_plugins::github_token(&state.config.lock().await.github_token);
    Ok(agent_plugins::check_plugin_updates(roots.packages, roots.data, roots.cache, token).await)
}

pub async fn update_agent_plugin(
    state: &AppState,
    id: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let token = agent_plugins::github_token(&state.config.lock().await.github_token);
    let summary =
        agent_plugins::update_plugin(id, roots.packages, roots.data, roots.cache, token).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An installed package summary. The optional runtime field is provenance
    /// metadata and never changes the merge behavior.
    fn installed_plugin(id: &str, runtime: Option<&str>) -> AgentPluginSummary {
        AgentPluginSummary {
            id: id.to_string(),
            name: id.to_string(),
            builtin: false,
            enabled: true,
            version: Some("9.9.9".to_string()),
            description: None,
            path: format!("package://{id}"),
            repository: Some(format!("https://github.com/BANG404/openagent-{id}")),
            homepage: Some(format!("https://example.invalid/{id}")),
            license: Some("MIT".to_string()),
            author: Some(agent_plugins::AgentPluginAuthorSummary {
                name: Some(format!("{id} maintainers")),
                email: None,
                url: None,
            }),
            keywords: vec![id.to_string()],
            runtime: runtime.map(str::to_string),
            capabilities: vec![format!("{id}-overlay")],
            commands: vec![format!("{id}:portable")],
            command_specs: Vec::new(),
            message_policies: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            sidebar_views: Vec::new(),
            automation_hooks: Vec::new(),
            daemon: None,
            openai: None,
            warnings: Vec::new(),
            error: None,
        }
    }

    fn merged(installed: Vec<AgentPluginSummary>, config: &Config) -> Vec<AgentPluginSummary> {
        merge_builtin_and_installed_plugins(
            agent_plugins::builtin_agent_plugins(),
            installed,
            config,
        )
    }

    #[test]
    fn ordinary_packages_remain_independent_of_runtime_provenance() {
        let plugins = merged(
            vec![
                installed_plugin("zeta", Some("goal")),
                installed_plugin("alpha", Some("graph")),
            ],
            &Config::default(),
        );
        let ids = plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["alpha", "zeta"]);
        assert!(plugins.iter().all(|plugin| !plugin.builtin));
        assert_eq!(plugins[0].runtime.as_deref(), Some("graph"));
    }
}
