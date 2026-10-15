//! paths ownership for installed Agent Plugins.

use super::*;

pub(crate) use openagent_config::plugins::is_plugin_name;

pub(super) fn string_field(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    object
        .get(key)
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("plugin.json field '{key}' must be a string"))
        })
        .transpose()
}

pub(crate) fn component_path(value: &str) -> bool {
    let path = Path::new(value);
    !value.is_empty()
        && !value.contains(':')
        && !value.starts_with(['/', '\\'])
        && !value.split(['/', '\\']).any(|part| part == "..")
        && !path.is_absolute()
        && path
            .components()
            .all(|component| !matches!(component, std::path::Component::ParentDir))
}

pub(super) fn contained_file(root: &Path, path: &Path) -> bool {
    contained_existing(root, path).ok().is_some_and(|resolved| {
        std::fs::metadata(resolved).is_ok_and(|metadata| metadata.is_file())
    })
}

pub(super) fn contained_existing(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let resolved = std::fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "{} resolves outside the plugin root",
            path.display()
        ));
    }
    Ok(resolved)
}
