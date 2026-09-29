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
    let builtins = agent_plugins::builtin_agent_plugins();
    let installed = agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .map(|plugin| plugin.summary)
        .collect::<Vec<_>>();
    Ok(merge_builtin_and_installed_plugins(
        builtins, installed, &config,
    ))
}

/// Merge the builtin registry projection with the installed packages.
///
/// Every builtin claims an installed overlay: a package whose id and declared
/// runtime both name that builtin. The overlay supplies the package's own
/// skills, MCP servers, commands, and daemon while the Runtime keeps owning
/// durable state, permissions, and execution, and `builtin` stays true so the
/// card keeps its product identity. Installed packages without a claim follow
/// the builtins, sorted by name.
///
/// `builtins` is the registry projection, so claiming overlays by walking it
/// covers every product capability. A second hardcoded id list would silently
/// drop a newly registered builtin instead.
fn merge_builtin_and_installed_plugins(
    mut builtins: Vec<AgentPluginSummary>,
    mut installed: Vec<AgentPluginSummary>,
    config: &Config,
) -> Vec<AgentPluginSummary> {
    for plugin in &mut builtins {
        plugin.enabled = crate::config::agent_plugin_enabled(config, &plugin.id);
    }
    for plugin in &mut installed {
        plugin.enabled = config
            .agent_plugins_enabled
            .get(&plugin.id)
            .copied()
            .unwrap_or(true);
    }
    installed.sort_by(|left, right| left.name.cmp(&right.name));

    let mut plugins = Vec::with_capacity(builtins.len() + installed.len());
    for mut builtin in builtins {
        let claimed = installed.iter().position(|plugin| {
            plugin.id == builtin.id && plugin.runtime.as_deref() == Some(builtin.id.as_str())
        });
        if let Some(index) = claimed {
            let overlay = installed.remove(index);
            builtin.path = overlay.path;
            builtin.version = overlay.version.or(builtin.version);
            builtin.repository = overlay.repository.or(builtin.repository);
            builtin.homepage = overlay.homepage.or(builtin.homepage);
            builtin.license = overlay.license.or(builtin.license);
            builtin.author = overlay.author.or(builtin.author);
            builtin.keywords = overlay.keywords;
            // Capabilities are a union rather than a concatenation. The builtin
            // names what the Runtime owns for that product capability and the
            // package names what it ships, so a package that restates a product
            // token is saying something true, and the merged declaration should
            // read as the set it means. Today's consumers match with `any` and
            // the plugin card does not render this list, so the repetition was
            // inert; the exposed summary is what would have carried it forward.
            for capability in overlay.capabilities {
                if !builtin.capabilities.contains(&capability) {
                    builtin.capabilities.push(capability);
                }
            }
            builtin.commands.extend(overlay.commands);
            builtin.command_specs.extend(overlay.command_specs);
            // Flows are package behavior rather than product identity: the
            // Runtime owns the loop and the package owns every decision inside
            // it, so an overlay's list replaces the builtin's instead of
            // extending it, exactly like its skills and MCP servers.
            builtin.flows = overlay.flows;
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
            .get(&builtin.id)
            .copied()
            .unwrap_or(builtin.enabled);
        plugins.push(builtin);
    }
    plugins.append(&mut installed);
    plugins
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An installed package summary. Runtime-bound packages declare the builtin
    /// id they overlay; ordinary packages declare no runtime binding.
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
            flows: Vec::new(),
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
    fn every_runtime_bound_builtin_claims_its_overlay_once() {
        // Each of the four product capabilities ships a published package. The
        // merge must claim all four overlays, not just the first.
        let ids = ["chat-groups", "goal", "graph", "cua-driver"];
        let overlays = ids
            .iter()
            .map(|id| installed_plugin(id, Some(id)))
            .collect::<Vec<_>>();
        let plugins = merged(overlays, &Config::default());

        assert_eq!(plugins.len(), ids.len());
        for (index, id) in ids.iter().enumerate() {
            let plugin = &plugins[index];
            assert_eq!(plugin.id, *id, "registry order is the card order");
            assert!(plugin.builtin, "the card keeps its product identity");
            assert_eq!(plugin.path, format!("package://{id}"), "the package wins");
            assert!(
                plugin
                    .capabilities
                    .iter()
                    .any(|value| value == &format!("{id}-overlay")),
                "overlay capabilities extend the builtin's"
            );
            assert!(
                plugin
                    .commands
                    .iter()
                    .any(|value| value == &format!("{id}:portable")),
                "overlay commands extend the builtin's"
            );
            assert!(
                plugins.iter().filter(|entry| entry.id == *id).count() == 1,
                "a claimed overlay must not also appear as a standalone package"
            );
        }
    }

    #[test]
    fn a_claimed_overlay_unions_capabilities_without_repeating_them() {
        // The product packages may name their own components beside the product
        // capability the builtin already names, so the merged list is a set with
        // the builtin's tokens first.
        let mut overlay = installed_plugin("chat-groups", Some("chat-groups"));
        overlay.capabilities = vec!["chat-groups".to_string(), "skills".to_string()];
        let plugins = merged(vec![overlay], &Config::default());
        let chat_groups = plugins
            .iter()
            .find(|plugin| plugin.id == "chat-groups")
            .expect("the builtin stays present");
        assert_eq!(
            chat_groups.capabilities,
            vec!["chat-groups".to_string(), "skills".to_string()]
        );
    }

    #[test]
    fn a_claimed_overlay_replaces_rather_than_extends_package_lists() {
        // The builtin cua-driver card carries its own MCP entry. An installed
        // overlay owns that list, so an empty overlay list must clear it.
        let plugins = merged(
            vec![installed_plugin("cua-driver", Some("cua-driver"))],
            &Config::default(),
        );
        let cua = plugins
            .iter()
            .find(|plugin| plugin.id == "cua-driver")
            .expect("the builtin stays present");
        assert!(
            cua.mcp_servers.is_empty(),
            "package-owned component lists replace the builtin's"
        );
    }

    #[test]
    fn a_claimed_overlay_supplies_the_package_provenance() {
        // The builtin registration is product code with no manifest of its own,
        // so an installed overlay is the only source of published provenance:
        // the card must show the package's homepage, license, author, and
        // keywords rather than losing them at the merge.
        let plugins = merged(
            vec![installed_plugin("goal", Some("goal"))],
            &Config::default(),
        );
        let goal = plugins
            .iter()
            .find(|plugin| plugin.id == "goal")
            .expect("the builtin stays present");
        assert_eq!(
            goal.homepage.as_deref(),
            Some("https://example.invalid/goal")
        );
        assert_eq!(goal.license.as_deref(), Some("MIT"));
        assert_eq!(
            goal.author
                .as_ref()
                .and_then(|author| author.name.as_deref()),
            Some("goal maintainers")
        );
        assert_eq!(goal.keywords, vec!["goal".to_string()]);
    }

    #[test]
    fn an_installed_package_without_a_runtime_binding_stays_separate() {
        // A package that only shares the builtin id is an ordinary plugin: it
        // must remain its own card instead of being absorbed or dropped.
        let plugins = merged(vec![installed_plugin("goal", None)], &Config::default());
        assert_eq!(
            plugins.iter().filter(|plugin| plugin.id == "goal").count(),
            2
        );
        let package = plugins
            .iter()
            .find(|plugin| plugin.path == "package://goal")
            .expect("the package keeps its own card");
        assert!(!package.builtin);

        // The runtime binding, not the id, is what claims an overlay.
        let mismatched = merged(
            vec![installed_plugin("goal-tools", Some("goal"))],
            &Config::default(),
        );
        assert!(mismatched.iter().any(|plugin| plugin.id == "goal-tools"));
    }

    #[test]
    fn product_settings_and_the_shared_map_resolve_lifecycle_separately() {
        let mut config = Config::default();
        config.chat_groups_enabled = false;
        let plugins = merged(Vec::new(), &config);
        let enabled = |id: &str| {
            plugins
                .iter()
                .find(|plugin| plugin.id == id)
                .is_some_and(|plugin| plugin.enabled)
        };
        assert!(
            !enabled("chat-groups"),
            "the legacy product setting applies"
        );
        assert!(enabled("goal"), "other builtins stay enabled");

        config
            .agent_plugins_enabled
            .insert("chat-groups".to_string(), true);
        let plugins = merged(Vec::new(), &config);
        assert!(
            plugins
                .iter()
                .find(|plugin| plugin.id == "chat-groups")
                .is_some_and(|plugin| plugin.enabled),
            "the shared map overrides the legacy product setting"
        );

        let mut config = Config::default();
        config
            .agent_plugins_enabled
            .insert("demo-plugin".to_string(), false);
        let plugins = merged(vec![installed_plugin("demo-plugin", None)], &config);
        let demo = plugins
            .iter()
            .find(|plugin| plugin.id == "demo-plugin")
            .expect("installed packages keep their own card");
        assert!(!demo.enabled);
    }

    #[test]
    fn installed_packages_sort_after_the_builtin_cards() {
        let plugins = merged(
            vec![
                installed_plugin("zeta", None),
                installed_plugin("alpha", None),
            ],
            &Config::default(),
        );
        let ids = plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(&ids[..4], &["chat-groups", "goal", "graph", "cua-driver"]);
        assert_eq!(&ids[4..], &["alpha", "zeta"]);
    }
}
