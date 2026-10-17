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

fn installed_settings_schema(
    roots: &agent_plugins::AgentPluginRoots,
    plugin_id: &str,
) -> Result<agent_plugins::configuration::PluginConfiguration, String> {
    // Inspect the manifest directly so a malformed user value can be repaired
    // even when its process cannot load. Package containment remains mandatory.
    agent_plugins::configuration::installed_schema(roots, plugin_id)
}

pub async fn get_agent_plugin_configuration(
    state: &AppState,
    plugin_id: String,
) -> Result<agent_plugins::configuration::PluginConfigurationStatus, String> {
    let roots = roots(state)?;
    tokio::task::spawn_blocking(move || {
        let schema = installed_settings_schema(&roots, &plugin_id)?;
        agent_plugins::configuration::status(&roots.data, &plugin_id, &schema)
    })
    .await
    .map_err(|_| "Plugin configuration task failed".to_string())?
}

pub async fn save_agent_plugin_configuration(
    state: &AppState,
    plugin_id: String,
    values: std::collections::BTreeMap<String, serde_json::Value>,
    revision: String,
) -> Result<agent_plugins::configuration::PluginConfigurationStatus, String> {
    let roots = roots(state)?;
    let (status, connectors) = tokio::task::spawn_blocking(move || {
        let schema = installed_settings_schema(&roots, &plugin_id)?;
        let connectors: std::collections::BTreeSet<_> = schema
            .fields
            .iter()
            .filter(|field| values.contains_key(&field.key))
            .filter_map(|field| field.mcp.as_ref())
            .map(|binding| format!("plugin:{plugin_id}:{}", binding.server))
            .collect();
        let status = agent_plugins::configuration::save(
            &roots.data,
            &plugin_id,
            &schema,
            values,
            &revision,
        )?;
        Ok::<_, String>((status, connectors))
    })
    .await
    .map_err(|_| "Plugin configuration task failed".to_string())??;
    for connector in connectors {
        crate::mcp_oauth::revoke_authorization(&crate::config::config_dir(), &connector).await?;
    }
    refresh_plugin_automation_hooks(state).await?;
    super::skills_files_mcp::refresh_mcp_servers(state, "plugin_configuration_save").await?;
    Ok(status)
}

async fn installed_http_server(
    state: &AppState,
    plugin_id: &str,
    server_name: &str,
    require_enabled: bool,
) -> Result<crate::config::McpServerConfig, String> {
    let roots = roots(state)?;
    if !agent_plugins::configuration::valid_plugin_id(plugin_id) {
        return Err("Invalid plugin identity".into());
    }
    let config = state.config.lock().await.clone();
    if require_enabled && !crate::config::agent_plugin_enabled(&config, plugin_id) {
        return Err("Enable the plugin before using its connector".into());
    }
    let plugin = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .find(|plugin| plugin.summary.id == plugin_id && plugin.summary.error.is_none())
        .ok_or("Installed plugin is unavailable")?;
    let id = format!("plugin:{plugin_id}:{server_name}");
    plugin
        .mcp_servers
        .into_iter()
        .find(|server| server.id == id && server.transport == crate::config::McpTransport::Http)
        .ok_or_else(|| "Plugin HTTP connector is unavailable".into())
}

pub async fn test_agent_plugin_connector(
    state: &AppState,
    plugin_id: String,
    server_name: String,
) -> Result<crate::mcp::McpProbeOutcome, String> {
    let server = installed_http_server(state, &plugin_id, &server_name, true).await?;
    super::skills_files_mcp::test_mcp_server(state, server).await
}
pub async fn begin_agent_plugin_oauth(
    state: &AppState,
    plugin_id: String,
    server_name: String,
) -> Result<crate::mcp_oauth::OAuthAuthorizationStart, String> {
    let server = installed_http_server(state, &plugin_id, &server_name, true).await?;
    super::skills_files_mcp::begin_mcp_oauth(server).await
}
pub async fn get_agent_plugin_oauth_status(
    state: &AppState,
    plugin_id: String,
    server_name: String,
) -> Result<crate::mcp_oauth::OAuthAuthorizationStatus, String> {
    let server = installed_http_server(state, &plugin_id, &server_name, false).await?;
    super::skills_files_mcp::get_mcp_oauth_status(server.id).await
}
pub async fn revoke_agent_plugin_oauth(
    state: &AppState,
    plugin_id: String,
    server_name: String,
) -> Result<(), String> {
    let server = installed_http_server(state, &plugin_id, &server_name, false).await?;
    crate::mcp_oauth::revoke_authorization(&crate::config::config_dir(), &server.id).await?;
    super::skills_files_mcp::revoke_mcp_server(state, &server.id).await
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
    let sources = agent_plugins::local_plugin_sources(&roots.data)?;
    let installed = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .map(|plugin| {
            let mut summary = plugin.summary;
            summary.local_source = sources.get(&summary.id).map(|source| source.source.clone());
            summary
        })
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
    finish_plugin_install(state, summary, progress).await
}

async fn finish_plugin_install(
    state: &AppState,
    summary: AgentPluginSummary,
    progress: agent_plugins::PluginInstallReporter,
) -> Result<AgentPluginSummary, String> {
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
    super::skills_files_mcp::refresh_mcp_servers(state, "plugin_marketplace_install").await?;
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
    if agent_plugins::is_release_repository(&source_url) {
        let progress = install_reporter(state);
        let summary = agent_plugins::install_repository_plugin(
            plugin_id,
            source_url,
            roots(state)?,
            progress.clone(),
        )
        .await?;
        return finish_plugin_install(state, summary, progress).await;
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
    if agent_plugins::local_plugin_sources(&roots.data)?.contains_key(&id) {
        return Err("This plugin follows a local source; use Refresh to update it".into());
    }
    let prepared = agent_plugins::prepare_plugin_update(
        id.clone(),
        roots.packages,
        roots.data,
        roots.cache,
        std::time::Duration::from_secs(30),
    )
    .await?;
    let summary =
        mutate_plugin_package(state, &id, agent_plugins::activate_plugin_update(prepared)).await?;
    super::skills_files_mcp::refresh_mcp_servers(state, "plugin_update").await?;
    refresh_plugin_automation_hooks(state).await?;
    Ok(summary)
}

pub async fn install_agent_plugin(
    state: &AppState,
    source: String,
) -> Result<AgentPluginSummary, String> {
    let roots = roots(state)?;
    let source_path = std::fs::canonicalize(&source).map_err(|error| error.to_string())?;
    let candidate = agent_plugins::inspect_plugin_source(&source_path, &roots.data);
    if let Some(error) = candidate.error {
        return Err(error);
    }
    if roots.packages.join(&candidate.id).exists() {
        let _serial = state.local_plugin_refresh_lock.lock().await;
        let prepared =
            agent_plugins::prepare_local_plugin(roots.clone(), candidate.id.clone(), source)
                .await?;
        let record = prepared.record.clone();
        let Some(_maintenance) = state.conversation_run_locks.try_package_update() else {
            return Err("Local plugin refresh is waiting for active conversations to finish; retry when idle".into());
        };
        let mut summary =
            super::local_plugin_refresh::activate_prepared_local_plugin(state, prepared).await?;
        summary.local_source = Some(record.source);
        super::skills_files_mcp::refresh_mcp_servers(state, "plugin_local_reinstall").await?;
        refresh_plugin_automation_hooks(state).await?;
        state
            .events
            .emit(
                "agent-plugins-changed",
                serde_json::json!({"id": summary.id}),
            )
            .map_err(|error| error.to_string())?;
        return Ok(summary);
    }
    let progress = install_reporter(state);
    let mut summary = agent_plugins::install_plugin_with_progress(
        source_path.clone(),
        roots.packages.clone(),
        roots.data.clone(),
        progress.clone(),
    )
    .await?;
    let digest = agent_plugins::local_plugin_digest(&roots.packages.join(&summary.id))?;
    agent_plugins::save_local_plugin_source(
        &roots.data,
        &summary.id,
        &agent_plugins::LocalPluginSource {
            version: 1,
            source: source_path.to_string_lossy().into(),
            digest,
        },
    )?;
    summary.local_source = Some(source_path.to_string_lossy().into());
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
    super::skills_files_mcp::refresh_mcp_servers(state, "plugin_local_install").await?;
    refresh_plugin_automation_hooks(state).await?;
    progress(&summary.id, agent_plugins::PluginInstallStage::Complete);
    Ok(summary)
}

pub(super) async fn mutate_plugin_package<T>(
    state: &AppState,
    id: &str,
    mutation: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    // Keep MCP reload excluded until the package mutation finishes. In
    // particular, Windows cannot rename a package while its process holds it.
    let _refresh = state.mcp_refresh_lock.lock().await;
    let mut connections = state.mcp_join_handles.lock().await;
    let prefix = format!("plugin:{id}:");
    let (removed, retained): (Vec<_>, Vec<_>) = connections
        .drain(..)
        .partition(|connection| connection.server_id().starts_with(&prefix));
    for connection in &removed {
        connection.revoke();
    }
    *connections = retained;
    drop(connections);
    let mut shutdown_result = {
        let mut retired = state.retired_mcp_connections.lock().await;
        let ids = retired
            .iter()
            .filter(|connection| {
                connection.server_id.starts_with(&prefix) || connection.server_id == id
            })
            .map(|connection| connection.server_id.clone())
            .collect::<Vec<_>>();
        crate::mcp::revoke_retired_connections(&mut retired, &ids).await
    };
    for connection in removed {
        if let Err(error) = connection.shutdown().await {
            shutdown_result = Err(error);
        }
    }
    let result = match shutdown_result {
        Ok(()) => mutation.await,
        Err(error) => Err(error),
    };
    drop(_refresh);
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            // Shutdown, download, validation or activation can fail; reconnect
            // the package that remains installed without losing the cause.
            if let Err(recovery) =
                super::skills_files_mcp::refresh_mcp_servers(state, "plugin_mutation_recovery")
                    .await
            {
                return Err(format!(
                    "{error}; failed to restore plugin connections: {recovery}"
                ));
            }
            Err(error)
        }
    }
}

pub async fn uninstall_agent_plugin(state: &AppState, id: String) -> Result<(), String> {
    let roots = roots(state)?;
    let removed_id = id.clone();
    mutate_plugin_package(
        state,
        &id,
        agent_plugins::uninstall_plugin(id.clone(), roots.packages.clone()),
    )
    .await?;
    agent_plugins::forget_local_plugin_source(&roots.data, &id)?;
    super::settings::update_config(state, move |config| {
        config.agent_plugins_enabled.remove(&removed_id);
        Ok(())
    })
    .await?;
    super::skills_files_mcp::refresh_mcp_servers(state, "plugin_uninstall").await?;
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
            && !declared
                .summary
                .ui_components
                .iter()
                .any(|component| component.entry == entry)
            && !declared
                .summary
                .theme
                .as_ref()
                .is_some_and(|theme| theme.fonts.iter().any(|font| font.entry == entry))
    {
        return Err("Plugin asset is not a declared UI or theme font entry".to_string());
    }
    agent_plugins::read_plugin_asset(roots.packages, plugin_id, entry).await
}

/// A sandboxed conversation frame can replace only its own bounded props.
pub async fn set_conversation_ui_props(
    runtime: &std::sync::Arc<crate::state::OpenAgentRuntime>,
    conv_id: String,
    branch_id: String,
    message_id: String,
    props: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state = runtime.state();
    let memory_guard = state.conversation_memory.lock().await;
    let memory = memory_guard
        .as_ref()
        .ok_or_else(|| "Conversation storage unavailable".to_string())?;
    let branch = memory
        .get_branches(conv_id.clone())
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|branch| branch.id == branch_id)
        .ok_or_else(|| "Conversation branch not found".to_string())?;
    let active_branch = state
        .active_run_branches
        .lock()
        .await
        .get(&conv_id)
        .cloned()
        .flatten();
    let live = if state.conversation_run_locks.is_active(&conv_id).await
        && active_branch.as_deref() == Some(&branch_id)
    {
        state
            .conversation_snapshots
            .lock()
            .await
            .get(&conv_id)
            .cloned()
    } else {
        None
    };
    let data = if let Some(data) = live {
        data
    } else {
        let head = branch
            .head_checkpoint_id
            .ok_or_else(|| "Conversation branch has no checkpoint".to_string())?;
        memory
            .get_checkpoint(head)
            .await
            .map_err(|error| error.to_string())?
            .map(|(_, data)| data)
            .ok_or_else(|| "Conversation checkpoint unavailable".to_string())?
    };
    drop(memory_guard);
    let message = data
        .messages
        .iter()
        .find(|message| message.id == message_id && message.role == "ui")
        .ok_or_else(|| "Conversation UI record not found".to_string())?;
    let [crate::checkpoint::SerializableContent::Ui { ui }] = message.content.as_slice() else {
        return Err("Invalid conversation UI record".into());
    };
    let plugin = ui
        .plugin_id
        .as_deref()
        .ok_or_else(|| "Built-in Runtime UI state cannot be replaced".to_string())?;
    if !crate::config::agent_plugin_enabled(&*state.config.lock().await, plugin) {
        return Err("Agent Plugin is disabled".into());
    }
    let local_id = message_id
        .strip_prefix(&format!("plugin:{plugin}:ui:"))
        .ok_or_else(|| "Conversation UI record cannot be edited".to_string())?;
    let mut ui = ui.clone();
    ui.props = props;
    ui.entry = None;
    crate::plugin_bridge::conversation_ui_set(
        runtime,
        &serde_json::json!({
            "conv_id": conv_id, "branch_id": branch_id, "id": local_id, "ui": ui,
        }),
        plugin,
    )
    .await
}

/// Native-host-only launch descriptor. Never expose its bridge environment via
/// the WebView product operation map or a paired browser session.
pub async fn resolve_host_plugin_daemon(
    state: &AppState,
    id: String,
) -> Result<serde_json::Value, String> {
    let roots = roots(state)?;
    let config = state.config.lock().await.clone();
    if !config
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

    #[cfg(windows)]
    fn locking_server(
        id: &str,
        held: &std::path::Path,
        ready: &std::path::Path,
    ) -> crate::config::McpServerConfig {
        let mut server: crate::config::McpServerConfig =
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "command": "powershell.exe",
                "args": ["-NoProfile", "-Command", format!(
                    "$f=[IO.File]::Open('{}', 'Create', 'Write', 'None'); \
                     [IO.File]::WriteAllText('{}', 'ready'); Start-Sleep -Seconds 60",
                    held.display(), ready.display()
                )],
                "enabled": true, "transport": "stdio"
            }))
            .unwrap();
        let plugin_id = id
            .strip_prefix("plugin:")
            .and_then(|id| id.split(':').next())
            .unwrap_or(id);
        server.plugin_process = Some(crate::plugin_process_policy::PluginProcessIdentity::new(
            plugin_id.to_string(),
            held.parent().unwrap().to_path_buf(),
            held.parent().unwrap().join("data"),
        ));
        server
    }

    #[cfg(windows)]
    async fn wait_for_file(path: &std::path::Path) {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_preparation_does_not_wait_for_the_mcp_reload_lock() {
        let temp = tempfile::tempdir().unwrap();
        let roots = agent_plugins::AgentPluginRoots::under(temp.path());
        for id in ["first", "second"] {
            let package = roots.packages.join(id);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("plugin.json"), format!(
                r#"{{"name":"{id}","version":"1.0.0","repository":"https://example.invalid/plugin"}}"#
            )).unwrap();
        }
        let runtime = crate::OpenAgentRuntime::builder(Config::default())
            .agent_plugin_roots(roots)
            .build()
            .unwrap()
            .runtime;
        let _reload = runtime.state().mcp_refresh_lock.lock().await;
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(
                update_agent_plugin(runtime.state(), "first".into()),
                update_agent_plugin(runtime.state(), "second".into()),
            )
        })
        .await
        .expect("release resolution must run outside the MCP reload lock");
        for result in [first, second] {
            assert!(result
                .unwrap_err()
                .contains("repository is not a supported GitHub URL"));
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn package_replacement_releases_target_locks_and_excludes_reload() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("package");
        std::fs::create_dir(&package).unwrap();
        let held = package.join("held.txt");
        let ready = temp.path().join("ready.txt");
        let other_held = temp.path().join("other-held.txt");
        let other_ready = temp.path().join("other-ready.txt");
        let runtime = crate::OpenAgentRuntime::builder(Config::default())
            .build()
            .unwrap()
            .runtime;
        let servers = [
            locking_server("plugin:cua-driver:tools", &held, &ready),
            locking_server(
                "plugin:cua-driver:secondary",
                &package.join("reserved.txt"),
                &temp.path().join("reserved-ready.txt"),
            ),
            locking_server("plugin:cua-driver-extra:tools", &other_held, &other_ready),
        ];
        let launch = crate::plugin_process_policy::PluginProcessLaunch::new(
            crate::permissions::PermissionProfile::disabled(),
            None,
            None,
        );
        *runtime.state().mcp_join_handles.lock().await =
            crate::mcp::connect_mcp_servers(&servers, Some(&launch));
        wait_for_file(&ready).await;
        wait_for_file(&temp.path().join("reserved-ready.txt")).await;
        wait_for_file(&other_ready).await;
        assert!(std::fs::rename(&package, temp.path().join("before")).is_err());
        let backup = temp.path().join("backup");
        mutate_plugin_package(runtime.state(), "cua-driver", async {
            assert!(runtime.state().mcp_refresh_lock.try_lock().is_err());
            assert!(runtime.state().mcp_join_handles.try_lock().is_ok());
            assert!(std::fs::remove_file(&other_held).is_err());
            std::fs::rename(&package, &backup).map_err(|error| error.to_string())
        })
        .await
        .unwrap();
        assert!(backup.join("held.txt").exists());
        let mut connections = runtime.state().mcp_join_handles.lock().await;
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].server_id(), "plugin:cua-driver-extra:tools");
        connections.pop().unwrap().shutdown().await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn failed_update_preparation_preserves_the_running_package() {
        let temp = tempfile::tempdir().unwrap();
        let roots = agent_plugins::AgentPluginRoots::under(temp.path());
        let package = roots.packages.join("update-fixture");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("plugin.json"),
            r#"{"name":"update-fixture","version":"1.0.0"}"#,
        )
        .unwrap();
        let held = package.join("held.txt");
        let ready = temp.path().join("ready.txt");
        let server = locking_server("plugin:update-fixture:tools", &held, &ready);
        std::fs::write(package.join("mcp.json"), serde_json::json!({
            "$schema": agent_plugins::MCP_SCHEMA_1_0,
            "mcpServers": {"tools": {"type": "stdio", "command": server.command, "args": server.args}}
        }).to_string()).unwrap();
        let data = roots.data.join("update-fixture/state.txt");
        std::fs::create_dir_all(data.parent().unwrap()).unwrap();
        std::fs::write(&data, "keep me").unwrap();
        let mut config = Config::default();
        config.permission_profile = crate::permissions::PermissionProfile::disabled();
        let runtime = crate::OpenAgentRuntime::builder(config)
            .agent_plugin_roots(roots)
            .build()
            .unwrap()
            .runtime;
        let launch = runtime.state().plugin_process_launch().await;
        *runtime.state().mcp_join_handles.lock().await =
            crate::mcp::connect_mcp_servers(&[server], Some(&launch));
        wait_for_file(&ready).await;
        let started = std::fs::metadata(&ready).unwrap().modified().unwrap();
        let error = update_agent_plugin(runtime.state(), "update-fixture".into())
            .await
            .unwrap_err();
        assert_eq!(error, "Agent Plugin does not declare a GitHub repository");
        assert!(
            ready.exists(),
            "preparation must not restart the MCP process"
        );
        assert!(
            std::fs::remove_file(&held).is_err(),
            "old package must remain running"
        );
        assert_eq!(std::fs::read_to_string(data).unwrap(), "keep me");
        assert!(package.join("plugin.json").exists());
        let mut connections = runtime.state().mcp_join_handles.lock().await;
        assert_eq!(connections.len(), 1);
        connections.pop().unwrap().shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_daemon_resolution_requires_live_grant_and_enablement() {
        let temp = tempfile::tempdir().unwrap();
        let roots = agent_plugins::AgentPluginRoots::under(temp.path());
        let package = roots.packages.join("cua-driver");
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
            local_source: None,
            plugin_type: Default::default(),
            theme: None,
            configuration: None,
            ui_components: Vec::new(),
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
            category: None,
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
