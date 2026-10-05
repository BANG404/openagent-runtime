use crate::agent_plugins::{self, AgentPluginSummary};
use crate::config::Config;
use crate::state::AppState;

fn install_reporter(state: &AppState) -> agent_plugins::PluginInstallReporter {
    let events = state.events.clone();
    std::sync::Arc::new(move |plugin_id, stage| {
        let _ = events.emit(
            "agent-plugin-install-progress",
            serde_json::json!({
                "plugin_id": plugin_id,
                "stage": stage,
            }),
        );
    })
}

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
    let progress = install_reporter(state);
    let summary = agent_plugins::install_marketplace_plugin_with_progress(
        resolved,
        plugin_name,
        roots.packages,
        roots.data,
        progress.clone(),
    )
    .await?;
    let plugin_id = summary.id.clone();
    progress(&plugin_id, agent_plugins::PluginInstallStage::Connecting);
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
    progress(&summary.id, agent_plugins::PluginInstallStage::Complete);
    Ok(summary)
}

fn valid_official_plugin_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

pub fn validate_official_plugin_source(plugin_id: &str, source_url: &str) -> Result<(), String> {
    if !valid_official_plugin_id(plugin_id) {
        return Err("official plugin id is invalid".to_string());
    }
    let url = reqwest::Url::parse(source_url)
        .map_err(|error| format!("official plugin source URL is invalid: {error}"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "official plugin source URL must be HTTPS without credentials, query, or fragment"
                .to_string(),
        );
    }
    Ok(())
}

/// Install one reviewed registry entry through the Runtime marketplace path.
/// The temporary marketplace stays inside the supported personal marketplace
/// root, so the same source validation and package staging rules apply to
/// official and user-provided marketplace entries.
pub async fn install_official_agent_plugin(
    state: &AppState,
    plugin_id: String,
    display_name: String,
    source_url: String,
) -> Result<AgentPluginSummary, String> {
    validate_official_plugin_source(&plugin_id, &source_url)?;
    if display_name.trim().is_empty() || display_name.len() > 256 {
        return Err("official plugin display name is invalid".to_string());
    }
    let marketplace_root = dirs::home_dir()
        .ok_or_else(|| "cannot locate the personal marketplace directory".to_string())?
        .join(".agents")
        .join("plugins");
    tokio::fs::create_dir_all(&marketplace_root)
        .await
        .map_err(|error| format!("failed to create the personal marketplace directory: {error}"))?;
    let temporary_root = marketplace_root.join(format!(
        ".openagent-official-{}",
        uuid::Uuid::new_v4().simple()
    ));
    tokio::fs::create_dir(&temporary_root)
        .await
        .map_err(|error| {
            format!("failed to create the official marketplace staging directory: {error}")
        })?;
    let marketplace_path = temporary_root.join("marketplace.json");
    let document = serde_json::json!({
        "name": "openagent-official",
        "interface": { "displayName": "OpenAgent Official Plugins" },
        "plugins": [{
            "name": plugin_id,
            "interface": { "displayName": display_name },
            "source": { "source": "url", "url": source_url },
            "policy": {
                "installation": "AVAILABLE",
                "authentication": "ON_INSTALL",
                "products": ["CODEX"]
            }
        }]
    });
    let bytes = match serde_json::to_vec(&document) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&temporary_root).await;
            return Err(format!(
                "failed to encode the official marketplace: {error}"
            ));
        }
    };
    if let Err(error) = tokio::fs::write(&marketplace_path, bytes).await {
        let _ = tokio::fs::remove_dir_all(&temporary_root).await;
        return Err(format!("failed to write the official marketplace: {error}"));
    }
    let result = install_marketplace_agent_plugin(
        state,
        marketplace_path.to_string_lossy().into_owned(),
        document["plugins"][0]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
    .await;
    if let Err(error) = tokio::fs::remove_dir_all(&temporary_root).await {
        tracing::warn!(error = %error, "failed to remove temporary official marketplace");
    }
    result
}

pub async fn check_agent_plugin_updates(
    state: &AppState,
) -> Result<agent_plugins::AgentPluginUpdateReport, String> {
    let roots = roots(state)?;
    Ok(agent_plugins::check_plugin_updates(roots.packages, roots.data, roots.cache).await)
}

pub async fn update_agent_plugin(
    state: &AppState,
    id: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let summary = agent_plugins::update_plugin(id, roots.packages, roots.data, roots.cache).await?;
    super::skills_files_mcp::refresh_mcp_servers(state).await?;
    refresh_plugin_automation_hooks(state).await?;
    Ok(summary)
}

pub async fn install_agent_plugin(
    state: &AppState,
    source: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let progress = install_reporter(state);
    let summary = agent_plugins::install_plugin_with_progress(
        source.into(),
        roots.packages,
        roots.data,
        progress.clone(),
    )
    .await?;
    let plugin_id = summary.id.clone();
    progress(&plugin_id, agent_plugins::PluginInstallStage::Connecting);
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
    progress(&summary.id, agent_plugins::PluginInstallStage::Complete);
    Ok(summary)
}

pub async fn uninstall_agent_plugin(state: &AppState, id: String) -> Result<(), String> {
    let roots = roots(state)?;
    let removed_id = id.clone();
    // Hold the same lock as MCP reload until removal finishes. A concurrent
    // settings refresh must not remount the package between stop and delete.
    let mut connections = state.mcp_join_handles.lock().await;
    let mut retained = Vec::new();
    let mut shutdown_result = Ok(());
    let prefix = format!("plugin:{id}:");
    for connection in connections.drain(..) {
        if connection.server_id().starts_with(&prefix)
            || (id == agent_plugins::CUA_DRIVER_ID && connection.server_id() == id)
        {
            if let Err(error) = connection.shutdown().await {
                shutdown_result = Err(error);
            }
        } else {
            retained.push(connection);
        }
    }
    *connections = retained;
    shutdown_result?;
    let result = agent_plugins::uninstall_plugin(id, roots.packages).await;
    drop(connections);
    if let Err(error) = result {
        // A failed deletion must leave the installed package usable again.
        super::skills_files_mcp::refresh_mcp_servers(state).await?;
        return Err(error);
    }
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

/// Native-host-only launch descriptor. Never expose its bridge environment via
/// the WebView product operation map or a paired browser session.
pub async fn resolve_host_plugin_daemon(
    state: &AppState,
    id: String,
) -> Result<serde_json::Value, String> {
    let roots = roots(state)?;
    let config = state.config.lock().await.clone();
    if id == agent_plugins::CUA_DRIVER_ID
        && !config
            .agent_plugins_host_access
            .get(&id)
            .copied()
            .unwrap_or(false)
    {
        return Err(format!(
            "Plugin '{id}' requires explicit host access before its desktop daemon can start"
        ));
    }
    let enabled = agent_plugins::enabled_plugin_map(&config);
    let policy = state.plugin_process_launch().await;
    let launch = agent_plugins::resolve_installed_plugin_daemon(
        &roots.packages,
        &roots.data,
        &enabled,
        &policy,
        &id,
    )
    .await?;
    let crate::plugin_process_policy::PluginProcessPolicy::Unmanaged { reason, .. } =
        &launch.process_policy
    else {
        return Err(format!(
            "Plugin '{id}' requires explicit host access before its desktop daemon can start"
        ));
    };
    let mut descriptor = serde_json::to_value(&launch).map_err(|error| error.to_string())?;
    descriptor["authorization_reason"] = serde_json::json!(reason);
    descriptor["environment"] = serde_json::json!(launch.environment);
    Ok(descriptor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_daemon_resolution_requires_live_grant_and_enablement() {
        let temp = tempfile::tempdir().unwrap();
        let roots = agent_plugins::AgentPluginRoots::under(temp.path());
        let package = roots.packages.join(agent_plugins::CUA_DRIVER_ID);
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::write(package.join("bin/driver.mjs"), "export {};\n").unwrap();
        std::fs::write(
            package.join("plugin.json"),
            serde_json::json!({
                "name": "cua-driver",
                "extensions": {"openagent": {"daemon": {
                    "command": "bin/driver.mjs", "transport": "socket", "args": ["serve"],
                    "capabilities": ["desktop-control"]
                }}}
            })
            .to_string(),
        )
        .unwrap();
        let mut config = Config::default();
        config.permission_profile = crate::permissions::PermissionProfile::disabled();
        config
            .agent_plugins_enabled
            .insert("cua-driver".into(), true);
        let runtime = crate::OpenAgentRuntime::builder(config)
            .agent_plugin_roots(roots)
            .build()
            .unwrap()
            .runtime;
        let resolve = || resolve_host_plugin_daemon(runtime.state(), "cua-driver".into());
        assert!(resolve()
            .await
            .unwrap_err()
            .contains("explicit host access"));
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_host_access
            .insert("cua-driver".into(), true);
        let launch = resolve().await.unwrap();
        assert_eq!(launch["command"], "node");
        assert!(launch["authorization_reason"]
            .as_str()
            .unwrap()
            .contains("user explicitly authorized"));
        assert!(launch["environment"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pair| pair[0] == "PLUGIN_DATA"));
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_enabled
            .insert("cua-driver".into(), false);
        assert!(resolve()
            .await
            .unwrap_err()
            .contains("not installed or enabled"));
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_host_access
            .remove("cua-driver");
        assert!(resolve()
            .await
            .unwrap_err()
            .contains("explicit host access"));
    }

    fn installed_plugin(id: &str) -> AgentPluginSummary {
        AgentPluginSummary {
            mcp_tool_mode: crate::config::McpToolMode::Direct,
            i18n: None,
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
    fn ordinary_packages_remain_independent_of_runtime_registry() {
        let plugins = merged(
            vec![installed_plugin("zeta"), installed_plugin("alpha")],
            &Config::default(),
        );
        let ids = plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["alpha", "zeta"]);
        assert!(plugins.iter().all(|plugin| !plugin.builtin));
    }
}
