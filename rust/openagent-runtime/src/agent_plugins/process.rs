//! process ownership for installed Agent Plugins.

use super::*;

pub(super) fn expand_plugin_variables(
    value: &str,
    plugin_root: &Path,
    plugin_data: &Path,
) -> String {
    value
        .replace("${PLUGIN_ROOT}", &plugin_process_path(plugin_root))
        .replace("${PLUGIN_DATA}", &plugin_process_path(plugin_data))
}

/// Keep canonical paths for containment and render ordinary Windows paths at
/// the child-process boundary. Portable placeholders append slash-separated
/// suffixes, which are not valid separators in a Windows verbatim path.
pub(super) fn plugin_process_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    {
        strip_verbatim_prefix(&value).into_owned()
    }
    #[cfg(not(windows))]
    {
        value.into_owned()
    }
}

pub(super) fn path_from_portable_cwd(
    value: Option<&str>,
    plugin_root: &Path,
    plugin_data: &Path,
) -> Result<PathBuf, String> {
    let Some(value) = value else {
        return Ok(plugin_root.to_path_buf());
    };
    let (candidate, boundary, create) = if value.starts_with("./") {
        (plugin_root.join(&value[2..]), plugin_root, false)
    } else if value == "${PLUGIN_ROOT}" || value.starts_with("${PLUGIN_ROOT}/") {
        (
            PathBuf::from(expand_plugin_variables(value, plugin_root, plugin_data)),
            plugin_root,
            false,
        )
    } else if value == "${PLUGIN_DATA}" || value.starts_with("${PLUGIN_DATA}/") {
        (
            PathBuf::from(expand_plugin_variables(value, plugin_root, plugin_data)),
            plugin_data,
            true,
        )
    } else {
        return Err("cwd must be plugin-relative or rooted at PLUGIN_ROOT/PLUGIN_DATA".to_string());
    };
    if create {
        std::fs::create_dir_all(&candidate)
            .map_err(|error| format!("failed to create plugin data cwd: {error}"))?;
    }
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|error| format!("failed to resolve MCP cwd: {error}"))?;
    let resolved_boundary = std::fs::canonicalize(boundary)
        .map_err(|error| format!("failed to resolve MCP cwd boundary: {error}"))?;
    if !resolved.starts_with(resolved_boundary) || !resolved.is_dir() {
        return Err("MCP cwd escapes its permitted root or is not a directory".to_string());
    }
    Ok(resolved)
}

pub(super) fn string_map(
    value: Option<&Value>,
    field: &str,
) -> Result<HashMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(HashMap::new());
    };
    let object = value
        .as_object()
        .ok_or_else(|| format!("'{field}' must be an object"))?;
    object
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
                .ok_or_else(|| format!("'{field}' values must be strings"))
        })
        .collect()
}

pub(super) fn string_array(value: Option<&Value>, field: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or_else(|| format!("'{field}' must be an array"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("'{field}' must contain only strings"))
        })
        .collect()
}

pub(super) fn validate_remote_url(value: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(value).map_err(|error| format!("invalid MCP URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.username() != ""
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("MCP URL must be absolute HTTP(S) without user info or a fragment".to_string());
    }
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if url.scheme() == "http" && !loopback {
        return Err("non-loopback MCP endpoints must use HTTPS".to_string());
    }
    Ok(())
}

/// The plugin's own writable state root, `<data_root>/<plugin>`, created and
/// canonicalized.
///
/// `PLUGIN_DATA`, the writable root every derived process policy adds, and the
/// confined child's scratch directory all resolve from here, so every consumer
/// resolves one path instead of deriving its own.
pub(super) fn plugin_data_root(data_root: &Path, plugin_name: &str) -> Result<PathBuf, String> {
    let plugin_data = data_root.join(plugin_name);
    std::fs::create_dir_all(&plugin_data)
        .map_err(|error| format!("failed to create PLUGIN_DATA ({error})"))?;
    std::fs::canonicalize(&plugin_data)
        .map_err(|error| format!("failed to resolve PLUGIN_DATA ({error})"))
}

/// The identity a trusted package walk establishes for one plugin's processes.
///
/// MCP servers, daemons, and portable commands are all processes the same
/// package causes to run, so they share one identity rather than each deriving
/// a package root and data root of their own. The package's own capability
/// declarations travel with it so the resolved policy can report a declaration
/// it cannot honour; they never take part in the resolution itself.
pub(super) fn plugin_process_identity(
    plugin_id: &str,
    package_root: &Path,
    data_root: &Path,
    declared_capabilities: &[String],
) -> Result<PluginProcessIdentity, String> {
    Ok(PluginProcessIdentity::new(
        plugin_id.to_string(),
        package_root.to_path_buf(),
        plugin_data_root(data_root, plugin_id)?,
    )
    .with_declared_capabilities(declared_capabilities.iter().cloned()))
}

/// Environment a plugin-contributed process needs to locate itself and its own
/// writable state.
///
/// MCP servers and daemons get these from their declared entry; a portable
/// command is launched from a bare path, so the Runtime supplies
/// the same two names. Both values come from the trusted walk's identity, so a
/// package cannot influence either.
pub(crate) fn plugin_child_environment(
    identity: &PluginProcessIdentity,
    bridge: Option<&crate::plugin_bridge::PluginBridgeConfig>,
) -> Result<Vec<(String, String)>, String> {
    let mut environment = vec![
        (
            "PLUGIN_ROOT".to_string(),
            plugin_process_path(identity.package_root()),
        ),
        (
            "PLUGIN_DATA".to_string(),
            plugin_process_path(identity.data_root()),
        ),
    ];
    crate::plugin_bridge::append_environment(&mut environment, identity.plugin_id(), bridge);
    let manifest = validate_manifest(identity.package_root())?;
    if let Some(schema) = &manifest.configuration {
        environment.extend(configuration::environment(
            identity
                .data_root()
                .parent()
                .ok_or("Plugin data root unavailable")?,
            identity.plugin_id(),
            schema,
        )?);
    }
    Ok(environment)
}

/// Resolve the trusted process identity for one installed package hook. Hooks
/// are package processes just like MCP servers and slash commands, so callers
/// must resolve this identity before they can obtain either its environment or
/// its session-derived process policy.
pub(crate) fn plugin_hook_identity(
    roots: &AgentPluginRoots,
    plugin_id: &str,
) -> Option<PluginProcessIdentity> {
    if !is_plugin_name(plugin_id) {
        return None;
    }
    let packages_root = std::fs::canonicalize(&roots.packages).ok()?;
    let package_root = std::fs::canonicalize(packages_root.join(plugin_id)).ok()?;
    if package_root.parent() != Some(packages_root.as_path()) {
        return None;
    }
    plugin_process_identity(plugin_id, &package_root, &roots.data, &[]).ok()
}

/// Windows canonicalization returns verbatim (`\\?\`) paths. Neither
/// PowerShell nor process creation can execute them, so the prefix is removed
/// before the executable is handed to process creation.
#[cfg(windows)]
pub(super) fn strip_verbatim_prefix(value: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    match value.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => std::borrow::Cow::Borrowed(rest),
        _ => std::borrow::Cow::Borrowed(value),
    }
}
