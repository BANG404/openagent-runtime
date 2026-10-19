//! installation ownership for installed Agent Plugins.

use super::*;

pub(super) fn plugin_transaction_lock(packages_root: &Path) -> Result<std::fs::File, String> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(packages_root.join(".transactions.lock"))
        .map_err(|error| format!("failed to open plugin transaction lock: {error}"))
}

/// Shared across installers and processes; only orphan recovery is exclusive.
/// Dropping the file releases the OS lock, including after a crash.
pub(super) fn active_plugin_transaction(packages_root: &Path) -> Result<std::fs::File, String> {
    let home = packages_root
        .parent()
        .ok_or("Plugin directory has no application root")?;
    if runtime_update::pending(&AgentPluginRoots::under(home))? {
        return Err(
            "A Runtime/plugin update is pending; finish or recover it before changing plugins"
                .into(),
        );
    }
    let lock = plugin_transaction_lock(packages_root)?;
    FileExt::lock_shared(&lock)
        .map_err(|error| format!("failed to lock plugin transaction: {error}"))?;
    Ok(lock)
}

pub(super) fn recover_plugin_transactions(packages_root: &Path) {
    // A catalog read must never delete a concurrent install/update's staging
    // directory or restore its backup. Do not wait for downloads or copies.
    let Ok(lock) = plugin_transaction_lock(packages_root) else {
        return;
    };
    if FileExt::try_lock_exclusive(&lock).is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(packages_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(core) = name.strip_prefix('.') else {
            continue;
        };
        if let Some(core) = core.strip_suffix(".backup") {
            let Some((plugin_id, _transaction_id)) = core.rsplit_once('.') else {
                continue;
            };
            if !is_plugin_name(plugin_id) {
                continue;
            }
            let destination = packages_root.join(plugin_id);
            if destination.exists() {
                let _ = std::fs::remove_dir_all(&path);
            } else if let Err(error) = std::fs::rename(&path, &destination) {
                tracing::warn!(
                    plugin_id,
                    error = %error,
                    "failed to recover interrupted Agent Plugin update"
                );
            }
        } else if core.ends_with(".installing") || core.ends_with(".updating") {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

pub async fn install_plugin(
    source: PathBuf,
    packages_root: PathBuf,
    data_root: PathBuf,
) -> Result<AgentPluginSummary, String> {
    install_plugin_with_progress(
        source,
        packages_root,
        data_root,
        std::sync::Arc::new(|_, _| {}),
    )
    .await
}

pub async fn install_plugin_with_progress(
    source: PathBuf,
    packages_root: PathBuf,
    data_root: PathBuf,
    progress: PluginInstallReporter,
) -> Result<AgentPluginSummary, String> {
    tokio::task::spawn_blocking(move || {
        if !std::fs::metadata(&source).is_ok_and(|metadata| metadata.is_dir()) {
            return Err("Agent Plugin source must be a directory".to_string());
        }
        let source = std::fs::canonicalize(&source)
            .map_err(|error| format!("failed to resolve plugin source: {error}"))?;
        let validated = load_one(&source, &data_root);
        if let Some(error) = validated.summary.error {
            return Err(error);
        }
        std::fs::create_dir_all(&packages_root)
            .map_err(|error| format!("failed to create plugins directory: {error}"))?;
        std::fs::create_dir_all(&data_root)
            .map_err(|error| format!("failed to create plugin data directory: {error}"))?;
        let _transaction = active_plugin_transaction(&packages_root)?;
        progress(&validated.summary.id, PluginInstallStage::Installing);
        let destination = packages_root.join(&validated.summary.name);
        if destination.exists() {
            return Err(format!(
                "Agent Plugin '{}' is already installed",
                validated.summary.name
            ));
        }
        let staging = packages_root.join(format!(
            ".{}.{}.installing",
            validated.summary.name,
            uuid::Uuid::new_v4()
        ));
        let result = copy_package(&source, &staging).and_then(|_| {
            std::fs::rename(&staging, &destination)
                .map_err(|error| format!("failed to activate plugin: {error}"))
        });
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result?;
        let installed = load_one(&destination, &data_root);
        installed
            .summary
            .error
            .clone()
            .map_or(Ok(installed.summary), Err)
    })
    .await
    .map_err(|error| format!("plugin installation task failed: {error}"))?
}

pub async fn uninstall_plugin(id: String, packages_root: PathBuf) -> Result<(), String> {
    if id == MULTI_AGENT_V2_ID {
        return Err(
            "Multi-Agent V2 is a built-in Runtime capability, not an Agent Plugin".to_string(),
        );
    }
    tokio::task::spawn_blocking(move || {
        if !is_plugin_name(&id) {
            return Err("invalid Agent Plugin id".to_string());
        }
        let packages_root = std::fs::canonicalize(&packages_root)
            .map_err(|error| format!("failed to resolve plugins directory: {error}"))?;
        let target = std::fs::canonicalize(packages_root.join(&id))
            .map_err(|error| format!("Agent Plugin '{id}' is not installed: {error}"))?;
        if target.parent() != Some(packages_root.as_path()) || !target.is_dir() {
            return Err("plugin removal target escapes the plugins directory".to_string());
        }
        std::fs::remove_dir_all(&target)
            .map_err(|error| format!("failed to uninstall Agent Plugin '{id}': {error}"))
    })
    .await
    .map_err(|error| format!("plugin removal task failed: {error}"))?
}
