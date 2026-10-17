//! loader ownership for installed Agent Plugins.

use super::*;

/// Resolve a portable plugin's audience policy through the validated manifest.
/// Callers pass the namespaced tag returned by `AgentPluginSummary`; raw or
/// cross-plugin tags are rejected before a package is loaded.
pub fn installed_plugin_message_policy(
    packages_root: &Path,
    data_root: &Path,
    plugin_id: &str,
    namespaced_tag: &str,
) -> Option<AgentPluginMessagePolicy> {
    if !is_plugin_name(plugin_id) || !namespaced_tag.starts_with(&format!("plugin:{plugin_id}:")) {
        return None;
    }
    load_one(&packages_root.join(plugin_id), data_root)
        .summary
        .message_policies
        .into_iter()
        .find(|policy| policy.tag == namespaced_tag)
}

pub(super) fn invalid_summary(root: &Path, error: impl Into<String>) -> LoadedAgentPlugin {
    let id = root
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("invalid-plugin")
        .to_string();
    LoadedAgentPlugin {
        summary: AgentPluginSummary {
            local_source: None,
            plugin_type: Default::default(),
            theme: None,
            configuration: None,
            ui_components: Vec::new(),
            mcp_tool_mode: McpToolMode::Direct,
            i18n: None,
            id: id.clone(),
            name: id,
            builtin: false,
            enabled: false,
            version: None,
            description: None,
            path: root.to_string_lossy().into_owned(),
            repository: None,
            homepage: None,
            license: None,
            author: None,
            category: None,
            keywords: Vec::new(),
            capabilities: Vec::new(),
            commands: Vec::new(),
            command_specs: Vec::new(),
            message_policies: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            sidebar_views: Vec::new(),
            automation_hooks: Vec::new(),
            daemon: None,
            openai: None,
            warnings: Vec::new(),
            error: Some(error.into()),
        },
        commands: Vec::new(),
        skills: Vec::new(),
        mcp_servers: Vec::new(),
    }
}

pub(super) fn load_one(root: &Path, data_root: &Path) -> LoadedAgentPlugin {
    let root = match std::fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) => {
            return invalid_summary(root, format!("failed to resolve plugin root: {error}"))
        }
    };
    let manifest = match validate_manifest(&root) {
        Ok(manifest) => manifest,
        Err(error) => return invalid_summary(&root, error),
    };
    if let Err(error) = crate::plugin_compatibility::check(manifest.plugin_protocol) {
        let mut invalid = invalid_summary(&root, error);
        // Keep update provenance so an incompatible package can be repaired.
        invalid.summary.id = manifest.name.clone();
        invalid.summary.name = manifest.name;
        invalid.summary.version = manifest.version;
        invalid.summary.repository = manifest.repository;
        invalid.summary.description = manifest.description;
        return invalid;
    }
    let mut warnings = manifest.warnings;
    let skills = discover_skills(&root, &manifest.name, &mut warnings);
    let mut mcp_servers = parse_mcp_servers(
        &root,
        data_root,
        &manifest.name,
        &manifest.capabilities,
        manifest.mcp_file.as_deref(),
        &mut warnings,
    );
    if let Some(schema) = &manifest.configuration {
        if let Err(error) =
            configuration::apply_mcp(data_root, &manifest.name, schema, &mut mcp_servers)
        {
            let mut invalid = invalid_summary(&root, error);
            invalid.summary.id = manifest.name.clone();
            invalid.summary.name = manifest.name;
            invalid.summary.version = manifest.version;
            invalid.summary.repository = manifest.repository;
            invalid.summary.description = manifest.description;
            invalid.summary.i18n = manifest.i18n;
            invalid.summary.configuration = manifest.configuration;
            return invalid;
        }
    }
    for server in &mut mcp_servers {
        server.tool_mode = Some(manifest.mcp_tool_mode);
    }
    for (name, mode) in &manifest.mcp_tool_modes {
        let id = format!("plugin:{}:{name}", manifest.name);
        if let Some(server) = mcp_servers.iter_mut().find(|server| server.id == id) {
            server.tool_mode = Some(*mode);
        } else {
            warnings.push(format!(
                "mcp_tool_modes.{name} does not name a loaded MCP server"
            ));
        }
    }
    let sidebar_views = manifest
        .sidebar_views
        .into_iter()
        .filter_map(|view| {
            if contained_file(&root, &root.join(&view.entry)) {
                Some(view)
            } else {
                warnings.push(format!(
                    "Skipped plugin sidebar '{}': entry is missing or outside the plugin root",
                    view.id
                ));
                None
            }
        })
        .collect::<Vec<_>>();
    let ui_components = manifest
        .ui_components
        .into_iter()
        .filter(|component| {
            let valid = contained_file(&root, &root.join(&component.entry));
            if !valid {
                warnings.push(format!(
                    "Skipped conversation UI '{}': entry missing or outside plugin root",
                    component.id
                ));
            }
            valid
        })
        .collect();
    let automation_hooks = manifest
        .automation_hooks
        .into_iter()
        .filter_map(|hook| {
            if contained_file(&root, &root.join(&hook.command)) {
                Some(hook)
            } else {
                warnings.push(format!(
                    "Skipped automation hook '{}': command is missing or outside the plugin root",
                    hook.id
                ));
                None
            }
        })
        .collect::<Vec<_>>();
    let commands = manifest
        .commands
        .into_iter()
        .filter_map(|summary| {
            let path = root.join(&summary.command);
            let valid = contained_existing(&root, &path)
                .ok()
                .is_some_and(|resolved| {
                    std::fs::metadata(resolved).is_ok_and(|meta| meta.is_file())
                });
            if !valid {
                warnings.push(format!(
                    "Skipped plugin command '{}': executable is missing or outside the plugin root",
                    summary.name
                ));
                return None;
            }
            Some(AgentPluginCommand { summary })
        })
        .collect::<Vec<_>>();
    let daemon = manifest.daemon.filter(|daemon| {
        if contained_file(&root, &root.join(&daemon.command)) {
            true
        } else {
            warnings.push(format!(
                "Disabled plugin daemon: command '{}' is missing or outside the plugin root",
                daemon.command
            ));
            false
        }
    });
    let summary = AgentPluginSummary {
        local_source: None,
        plugin_type: manifest.plugin_type,
        theme: manifest.theme,
        configuration: manifest.configuration,
        ui_components,
        mcp_tool_mode: manifest.mcp_tool_mode,
        i18n: manifest.i18n,
        id: manifest.name.clone(),
        name: manifest.name.clone(),
        builtin: false,
        enabled: true,
        version: manifest.version,
        description: manifest.description,
        path: root.to_string_lossy().into_owned(),
        repository: manifest.repository,
        homepage: manifest.homepage,
        license: manifest.license,
        author: manifest.author,
        category: manifest.category,
        keywords: manifest.keywords,
        capabilities: manifest.capabilities,
        commands: commands
            .iter()
            .map(|command| format!("/{}", command.summary.name))
            .collect(),
        command_specs: commands
            .iter()
            .map(|command| command.summary.clone())
            .collect(),
        message_policies: manifest.message_policies,
        skills: skills
            .iter()
            .map(|skill| AgentPluginSkillSummary {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect(),
        mcp_servers: mcp_servers
            .iter()
            .map(|server| AgentPluginMcpSummary {
                tool_mode: server.tool_mode.unwrap_or(McpToolMode::Direct),
                name: server
                    .name
                    .rsplit(" / ")
                    .next()
                    .unwrap_or(&server.name)
                    .to_string(),
                transport: match server.transport {
                    McpTransport::Http => "streamable-http",
                    McpTransport::Stdio => "stdio",
                }
                .to_string(),
            })
            .collect(),
        sidebar_views,
        automation_hooks,
        daemon,
        openai: manifest.openai,
        warnings,
        error: None,
    };
    LoadedAgentPlugin {
        summary,
        commands,
        skills,
        mcp_servers,
    }
}

pub(super) fn load_all_blocking(packages_root: &Path, data_root: &Path) -> Vec<LoadedAgentPlugin> {
    recover_plugin_transactions(packages_root);
    let entries = match std::fs::read_dir(packages_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => return Vec::new(),
    };
    let mut plugins = entries
        .flatten()
        // Transaction directories are never installed packages, including when
        // another process still owns them or cleanup could not remove them.
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter(|entry| std::fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir()))
        .map(|entry| load_one(&entry.path(), data_root))
        .collect::<Vec<_>>();
    plugins.sort_by(|left, right| left.summary.name.cmp(&right.summary.name));
    plugins
}

pub async fn load_installed_plugins(
    packages_root: &Path,
    data_root: &Path,
) -> Vec<LoadedAgentPlugin> {
    let packages_root = packages_root.to_path_buf();
    let data_root = data_root.to_path_buf();
    tokio::task::spawn_blocking(move || load_all_blocking(&packages_root, &data_root))
        .await
        .unwrap_or_default()
}

pub fn automation_hooks_from_installed_plugins(
    packages_root: &Path,
    data_root: &Path,
) -> Vec<AutomationHookConfig> {
    load_all_blocking(packages_root, data_root)
        .into_iter()
        .flat_map(|plugin| {
            let plugin_name = plugin.summary.name;
            let plugin_root = PathBuf::from(plugin.summary.path);
            plugin
                .summary
                .automation_hooks
                .into_iter()
                .filter_map(move |hook| {
                    let executable =
                        contained_existing(&plugin_root, &plugin_root.join(&hook.command)).ok()?;
                    if !std::fs::metadata(&executable).ok()?.is_file() {
                        return None;
                    }
                    let event = serde_json::from_value::<AutomationHookEvent>(Value::String(
                        hook.event.clone(),
                    ))
                    .ok()?;
                    Some(AutomationHookConfig {
                        id: hook.id,
                        plugin_id: Some(plugin_name.clone()),
                        name: format!("{} automation", plugin_name),
                        enabled: true,
                        event,
                        matcher: hook.matcher,
                        timeout_secs: hook.timeout_secs,
                        action: AutomationHookAction::Command {
                            command: plugin_process_path(&executable),
                        },
                    })
                })
        })
        .collect()
}

pub async fn read_plugin_asset(
    packages_root: PathBuf,
    plugin_id: String,
    entry: String,
) -> Result<AgentPluginAsset, String> {
    tokio::task::spawn_blocking(move || {
        if !is_plugin_name(&plugin_id) || !component_path(&entry) {
            return Err("Plugin asset entry must be a relative path".to_string());
        }
        let packages_root = std::fs::canonicalize(&packages_root)
            .map_err(|error| format!("plugins directory is unavailable: {error}"))?;
        let plugin_root = std::fs::canonicalize(packages_root.join(&plugin_id))
            .map_err(|error| format!("plugin is unavailable: {error}"))?;
        if plugin_root.parent() != Some(packages_root.as_path()) {
            return Err("plugin root resolves outside the plugins directory".to_string());
        }
        let target = plugin_root.join(&entry);
        let resolved = std::fs::canonicalize(&target)
            .map_err(|error| format!("plugin asset is unavailable: {error}"))?;
        if !resolved.starts_with(&plugin_root)
            || !std::fs::metadata(&resolved)
                .map_err(|error| format!("failed to inspect plugin asset: {error}"))?
                .is_file()
        {
            return Err("plugin asset resolves outside the plugin root".to_string());
        }
        if matches!(
            Path::new(&entry).extension().and_then(|v| v.to_str()),
            Some("woff2" | "woff" | "ttf" | "otf")
        ) {
            use base64::Engine;
            let bytes = presentation::read_font(&plugin_root, &entry)?;
            return Ok(AgentPluginAsset {
                mime: presentation::font_mime(&entry, &bytes)?.into(),
                content: base64::engine::general_purpose::STANDARD.encode(bytes),
                encoding: Some("base64".into()),
            });
        }
        let bytes = std::fs::read(&resolved)
            .map_err(|error| format!("failed to read plugin asset: {error}"))?;
        let content = String::from_utf8(bytes)
            .map_err(|_| "plugin sidebar entry must be UTF-8 HTML".to_string())?;
        let mime = match resolved.extension().and_then(|value| value.to_str()) {
            Some("htm") | Some("html") => "text/html; charset=utf-8",
            Some("css") => "text/css; charset=utf-8",
            Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
            _ => "text/plain; charset=utf-8",
        };
        Ok(AgentPluginAsset {
            content,
            mime: mime.to_string(),
            encoding: None,
        })
    })
    .await
    .map_err(|error| format!("plugin asset task failed: {error}"))?
}
