//! launch ownership for installed Agent Plugins.

use super::*;

/// Read one enabled installed package's daemon contract.
///
/// This is the only place a declared daemon command becomes a path, so package
/// containment is decided once: the file must canonicalize inside the package
/// root and be a file. Everything else a launch needs is derived from the result
/// rather than from the manifest again.
pub(super) async fn load_installed_plugin_daemon(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    plugin_id: &str,
) -> Result<InstalledPluginDaemon, String> {
    let installed = load_installed_plugins(packages_root, data_root).await;
    let plugin = installed
        .iter()
        .find(|plugin| {
            plugin.summary.id == plugin_id
                && enabled_plugins.get(plugin_id).copied().unwrap_or(true)
                && plugin.summary.error.is_none()
        })
        .ok_or_else(|| format!("Agent Plugin '{plugin_id}' is not installed or enabled"))?;
    let (root, executable) = package_executable(plugin, data_root)?;
    let daemon = plugin
        .summary
        .daemon
        .clone()
        .ok_or_else(|| format!("Agent Plugin '{plugin_id}' does not declare a daemon"))?;
    Ok(InstalledPluginDaemon {
        plugin_id: plugin.summary.id.clone(),
        root,
        capabilities: plugin.summary.capabilities.clone(),
        daemon,
        executable,
    })
}

/// Resolve the executable of the daemon contract an installed package declares,
/// from a package list the caller has already loaded.
///
/// A reserved product capability runs a second process from the same package as
/// the daemon — the Cua client attaches to the daemon the host supervises — so
/// its mount point needs the package's executable without the daemon's
/// arguments. Reading it out of the caller's snapshot keeps one walk of the
/// packages root for the package's own MCP servers and for this entry, so the
/// two cannot disagree about which file the package ships.
///
/// The executable belongs to the package: a reserved capability starts the file
/// the manifest names or it does not start, whatever configuration holds.
pub fn resolve_plugin_executable(
    installed: &[LoadedAgentPlugin],
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    plugin_id: &str,
    data_root: &Path,
) -> Result<AgentPluginExecutable, String> {
    let plugin = installed
        .iter()
        .find(|plugin| {
            plugin.summary.id == plugin_id
                && enabled_plugins.get(plugin_id).copied().unwrap_or(true)
                && plugin.summary.error.is_none()
        })
        .ok_or_else(|| format!("Agent Plugin '{plugin_id}' is not installed or enabled"))?;
    package_executable(plugin, data_root).map(|(_, executable)| executable)
}

/// The canonical package root paired with the executable the package declares.
///
/// This is the only place a declared command becomes a path, so package
/// containment is decided once: the file must canonicalize inside the package
/// root and be a file. Consumers derive everything else from the result rather
/// than reading the manifest again.
pub(super) fn package_executable(
    plugin: &LoadedAgentPlugin,
    data_root: &Path,
) -> Result<(PathBuf, AgentPluginExecutable), String> {
    let daemon = plugin.summary.daemon.as_ref().ok_or_else(|| {
        format!(
            "Agent Plugin '{}' does not declare a daemon",
            plugin.summary.id
        )
    })?;
    let root = std::fs::canonicalize(&plugin.summary.path)
        .map_err(|error| format!("failed to resolve plugin root: {error}"))?;
    let command = std::fs::canonicalize(root.join(&daemon.command)).map_err(|error| {
        format!(
            "failed to resolve daemon command '{}': {error}",
            daemon.command
        )
    })?;
    if !command.starts_with(&root) || !command.is_file() {
        return Err("plugin daemon command escapes the package root or is not a file".to_string());
    }
    let executable = executable_launch(
        &root,
        &command,
        &plugin_data_root(data_root, &plugin.summary.id)?,
    );
    Ok((root, executable))
}

/// Turn a resolved package file into the program an operating system will run.
///
/// The interpreter rule is a heuristic on the file extension, because that is
/// the only signal the portable manifest format carries: it declares a path, and
/// there is no field in which a package could name its runtime. The rule matches
/// what a standalone installation of these launchers already is — a JavaScript
/// entry point run by the user's own `node` — so a package and a hand-installed
/// driver are the same thing, and no package can reach a different interpreter by
/// naming one.
pub(crate) fn executable_launch(
    root: &Path,
    command: &Path,
    data_root: &Path,
) -> AgentPluginExecutable {
    let command = plugin_process_path(command);
    let scripted = scripted_entry(Path::new(&command));
    let batch = cfg!(windows)
        && Path::new(&command).extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
        });
    AgentPluginExecutable {
        program: if scripted {
            "node".to_string()
        } else if batch {
            "cmd.exe".to_string()
        } else {
            command.clone()
        },
        args: if scripted {
            vec![command]
        } else if batch {
            vec!["/d".into(), "/c".into(), command]
        } else {
            Vec::new()
        },
        root: plugin_process_path(root),
        data_root: plugin_process_path(data_root),
    }
}

/// Whether a declared entry point is a JavaScript file the user's `node` runs.
pub(super) fn scripted_entry(command: &Path) -> bool {
    let command = command.to_string_lossy();
    command.ends_with(".mjs") || command.ends_with(".js")
}

/// Resolve one enabled installed plugin daemon for a host supervisor.
///
/// The returned launch carries the kernel process policy resolved for the
/// running session, so a supervisor consumes the decision instead of deciding
/// whether to confine the process itself.
pub async fn resolve_installed_plugin_daemon(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    launch: &PluginProcessLaunch,
    plugin_id: &str,
) -> Result<AgentPluginDaemonLaunch, String> {
    let resolved =
        load_installed_plugin_daemon(packages_root, data_root, enabled_plugins, plugin_id).await?;
    let process_identity = plugin_process_identity(
        &resolved.plugin_id,
        &resolved.root,
        data_root,
        &resolved.capabilities,
    )?;
    Ok(AgentPluginDaemonLaunch {
        plugin_id: resolved.plugin_id,
        root: resolved.executable.root.clone(),
        command: resolved.executable.program.clone(),
        launcher_args: resolved.executable.args.clone(),
        args: resolved
            .executable
            .args
            .iter()
            .cloned()
            .chain(resolved.daemon.args)
            .collect(),
        transport: resolved.daemon.transport,
        capabilities: resolved.daemon.capabilities,
        data_root: resolved.executable.data_root.clone(),
        environment: plugin_child_environment(&process_identity, launch.plugin_bridge_config())?,
        process_policy: launch.resolve(&process_identity),
    })
}

/// Build the Runtime command projection for enabled portable plugins. A
/// command whose id matches its package id gets the same generic short alias
/// as every other package entry point, so `/plugin` and `/plugin:plugin` route
/// to one package command while the catalog exposes only `/plugin`.
pub async fn installed_plugin_command_specs(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
) -> Vec<CommandSpec> {
    load_installed_plugins(packages_root, data_root)
        .await
        .into_iter()
        .filter(|plugin| {
            enabled_plugins
                .get(&plugin.summary.id)
                .copied()
                .unwrap_or(true)
                && plugin.summary.error.is_none()
        })
        .flat_map(|plugin| {
            let plugin_id = plugin.summary.id.clone();
            let plugin_i18n = plugin.summary.i18n.clone();
            let entries = plugin
                .summary
                .command_specs
                .into_iter()
                .map(|command| {
                    let name = command_catalog_name(&plugin_id, &command.name);
                    (name, command.argument, command.label, command.description)
                })
                .collect::<Vec<_>>();
            let mut names = BTreeSet::new();
            entries
                .into_iter()
                .filter(|(name, _, _, _)| names.insert(name.clone()))
                .map(move |(name, argument, label, description)| CommandSpec {
                    plugin_i18n: plugin_i18n.clone(),
                    name,
                    owner: CommandOwner::Runtime,
                    argument: match argument.as_str() {
                        "required_text" => CommandArgument::RequiredText,
                        "optional_text" => CommandArgument::OptionalText,
                        _ => CommandArgument::None,
                    },
                    label_key: String::new(),
                    description_key: String::new(),
                    plugin_id: Some(plugin_id.clone()),
                    label: Some(label),
                    description: Some(description),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Return the one catalog spelling for a package command. The parser emits
/// `<plugin>:<command>`, but old installed manifests may have persisted the
/// package id alone. Both forms are normalized before they reach any catalog
/// consumer; the resolver still accepts the fully-qualified route.
pub(super) fn command_catalog_name(plugin_id: &str, command_name: &str) -> String {
    let command_name = command_name.trim_start_matches('/');
    if command_name == plugin_id || command_name == format!("{plugin_id}:{plugin_id}") {
        plugin_id.to_string()
    } else {
        command_name.to_string()
    }
}

pub(super) fn command_matches_name(plugin_id: &str, command_name: &str, requested: &str) -> bool {
    let requested = requested.trim_start_matches('/');
    let command_name = command_name.trim_start_matches('/');
    command_name == requested
        || command_catalog_name(plugin_id, command_name) == requested
        || (command_catalog_name(plugin_id, command_name) == plugin_id
            && requested == format!("{plugin_id}:{plugin_id}"))
}

/// Resolve one user-facing namespaced command to a contained executable.
/// Symlinks are canonicalized again at dispatch time so an installed package
/// cannot redirect command execution outside its package root.
///
/// The resolved command carries the kernel process policy for the running
/// session, exactly as the package's MCP servers and daemon do. A package whose
/// data root cannot be resolved yields no command: without one there is no
/// policy to hand the terminal.
pub async fn resolve_installed_plugin_command(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    launch: &PluginProcessLaunch,
    name: &str,
) -> Option<InstalledPluginCommand> {
    let plugins = load_installed_plugins(packages_root, data_root).await;
    let plugin = plugins.into_iter().find(|plugin| {
        enabled_plugins
            .get(&plugin.summary.id)
            .copied()
            .unwrap_or(true)
            && plugin.summary.error.is_none()
            && plugin.commands.iter().any(|command| {
                command_matches_name(&plugin.summary.id, &command.summary.name, name)
            })
    })?;
    let command = plugin
        .commands
        .into_iter()
        .find(|command| command_matches_name(&plugin.summary.id, &command.summary.name, name))?;
    let root = std::fs::canonicalize(&plugin.summary.path).ok()?;
    let executable = std::fs::canonicalize(root.join(&command.summary.command)).ok()?;
    if !executable.starts_with(&root) || !std::fs::metadata(&executable).ok()?.is_file() {
        return None;
    }
    let Some(process_identity) = plugin_process_identity(
        &plugin.summary.id,
        &root,
        data_root,
        &plugin.summary.capabilities,
    )
    .map_err(|error| {
        tracing::warn!(
            plugin = %plugin.summary.id,
            %error,
            "plugin command cannot run because its process policy cannot be resolved"
        );
    })
    .ok() else {
        return None;
    };
    Some(InstalledPluginCommand {
        plugin_id: plugin.summary.id,
        name: command.summary.name,
        argument: command.summary.argument,
        command: plugin_process_path(&executable),
        timeout_secs: command.summary.timeout_secs,
        env: plugin_child_environment(&process_identity, launch.plugin_bridge_config()).ok()?,
        process_policy: launch.resolve(&process_identity),
    })
}
