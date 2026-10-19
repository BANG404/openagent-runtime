//! Version-based plugin admission and recoverable Runtime/package replacement.
//! Preparation never runs package code or changes installed packages or data.
use super::*;
use crate::plugin_compatibility::PluginCompatibility;
use std::fs;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginVersion {
    pub id: String,
    pub version: Option<String>,
    pub enabled: bool,
    pub local: bool,
    pub compatibility: PluginCompatibility,
}

#[derive(Debug, Serialize)]
pub struct PluginConflict {
    pub id: String,
    pub version: Option<String>,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Applying,
    Applied,
    Committed,
    RollingBack,
    RolledBack,
}

#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    schema_version: u32,
    source_runtime: String,
    target_runtime: String,
    phase: Phase,
    inventory: Vec<PluginVersion>,
    replacements: BTreeMap<String, String>,
    data_present: BTreeSet<String>,
    settings_present: BTreeSet<String>,
}

fn transaction_root(roots: &AgentPluginRoots) -> Result<PathBuf, String> {
    let root = roots
        .packages
        .parent()
        .ok_or("plugin packages have no application root")?
        .join("resources/runtime-plugin-update");
    crate::secret_store::reject_link(&root)?;
    Ok(root)
}

fn transaction_lock(root: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    crate::secret_store::reject_link(&root.join("transaction.lock"))?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("transaction.lock"))
        .map_err(|e| e.to_string())?;
    FileExt::try_lock_exclusive(&file).map_err(|_| "Another Runtime/plugin update is active")?;
    Ok(file)
}

fn write_plan(root: &Path, plan: &Plan) -> Result<(), String> {
    let mut file = tempfile::NamedTempFile::new_in(root).map_err(|e| e.to_string())?;
    use std::io::Write;
    file.write_all(&serde_json::to_vec(plan).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist(root.join("plan.json"))
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn read_plan(root: &Path) -> Result<Option<Plan>, String> {
    crate::secret_store::reject_link(&root.join("plan.json"))?;
    let bytes = match fs::read(root.join("plan.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let plan: Plan = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if plan.schema_version != 1
        || semver::Version::parse(&plan.source_runtime).is_err()
        || semver::Version::parse(&plan.target_runtime).is_err()
        || plan.inventory.iter().any(|v| !is_plugin_name(&v.id))
        || plan.replacements.iter().any(|(id, version)| {
            !is_plugin_name(id)
                || semver::Version::parse(version).is_err()
                || !plan.inventory.iter().any(|v| &v.id == id)
        })
    {
        return Err("Invalid Runtime/plugin update journal; preserve it for recovery".into());
    }
    Ok(Some(plan))
}

pub fn inventory(
    roots: &AgentPluginRoots,
    enabled: &BTreeMap<String, bool>,
) -> Result<Vec<PluginVersion>, String> {
    let locals = local_plugin_sources(&roots.data)?;
    if !roots.packages.exists() {
        return Ok(Vec::new());
    }
    let mut inventory = Vec::new();
    let packages = fs::canonicalize(&roots.packages).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(&packages).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let id = entry.file_name().to_string_lossy().to_string();
        if !is_plugin_name(&id) || id.starts_with('.') {
            continue;
        }
        let path = fs::canonicalize(entry.path()).map_err(|e| e.to_string())?;
        if path.parent() != Some(packages.as_path()) || !path.is_dir() {
            return Err(format!("Plugin {id} escapes the package directory"));
        }
        let manifest = match validate_manifest(&path) {
            Ok(manifest) => manifest,
            Err(_) if enabled.get(&id) == Some(&false) => continue,
            Err(error) => return Err(format!("Plugin {id}: {error}")),
        };
        if manifest.name != id {
            return Err(format!(
                "Installed plugin {id} has a different manifest identity"
            ));
        }
        inventory.push(PluginVersion {
            enabled: enabled.get(&id).copied().unwrap_or(true),
            local: locals.contains_key(&id),
            id,
            version: manifest.version,
            compatibility: manifest.compatibility,
        });
    }
    inventory.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(inventory)
}

pub fn conflicts(inventory: &[PluginVersion]) -> Vec<PluginConflict> {
    inventory
        .iter()
        .filter(|v| v.enabled)
        .filter_map(|v| {
            v.compatibility.check().err().map(|reason| PluginConflict {
                id: v.id.clone(),
                version: v.version.clone(),
                reason,
            })
        })
        .collect()
}

/// Prepared replacements count only while both the inventory and staged
/// manifests still agree with the candidate Runtime's actual implementation.
pub fn inspect(
    roots: &AgentPluginRoots,
    enabled: &BTreeMap<String, bool>,
    runtime: &str,
) -> Result<Vec<PluginConflict>, String> {
    let installed = inventory(roots, enabled)?;
    let root = transaction_root(roots)?;
    let Some(plan) = read_plan(&root)? else {
        return Ok(conflicts(&installed));
    };
    if plan.target_runtime != runtime || plan.phase != Phase::Prepared {
        return Ok(conflicts(&installed));
    }
    if plan.inventory != installed {
        return Err(
            "Plugins or enablement changed after Runtime update preparation; prepare again".into(),
        );
    }
    let mut effective = installed;
    for plugin in &mut effective {
        if let Some(version) = plan.replacements.get(&plugin.id) {
            let manifest = validate_manifest(&root.join("staged").join(&plugin.id))?;
            manifest.compatibility.check()?;
            if manifest.name != plugin.id || manifest.version.as_ref() != Some(version) {
                return Err("Prepared plugin identity changed".into());
            }
            plugin.compatibility = manifest.compatibility;
        }
    }
    Ok(conflicts(&effective))
}

pub async fn prepare(
    roots: AgentPluginRoots,
    enabled: BTreeMap<String, bool>,
    source: String,
    target: String,
) -> Result<(), String> {
    semver::Version::parse(&source).map_err(|e| e.to_string())?;
    semver::Version::parse(&target).map_err(|e| e.to_string())?;
    let setup_roots = roots.clone();
    let setup_enabled = enabled.clone();
    let (root, _lock, mut plan) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let root = transaction_root(&setup_roots)?;
        let _lock = transaction_lock(&root)?;
        if read_plan(&root)?.is_some_and(|p| {
            !matches!(
                p.phase,
                Phase::Prepared | Phase::Committed | Phase::RolledBack
            )
        }) {
            return Err("An interrupted Runtime/plugin update requires recovery first".into());
        }
        let installed = inventory(&setup_roots, &setup_enabled)?;
        // Staging is task-owned derived data. Never remove installed bytes or data.
        for directory in ["staged", "extracted", "backup", "discarded"] {
            remove_tree(&root.join(directory))?;
        }
        let plan = Plan {
            schema_version: 1,
            source_runtime: source,
            target_runtime: target,
            phase: Phase::Prepared,
            inventory: installed,
            replacements: BTreeMap::new(),
            data_present: BTreeSet::new(),
            settings_present: BTreeSet::new(),
        };
        // Invalidate any older plan before entering a fallible download.
        if root.join("plan.json").exists() {
            fs::remove_file(root.join("plan.json")).map_err(|e| e.to_string())?;
        }
        Ok((root, _lock, plan))
    })
    .await
    .map_err(|e| e.to_string())??;
    for plugin in plan
        .inventory
        .iter()
        .filter(|v| v.enabled && v.compatibility.check().is_err())
    {
        if plugin.local {
            return Err(format!("Local plugin {} is incompatible; refresh its source or disable it before upgrading Runtime", plugin.id));
        }
        let prepared = updates::prepare_plugin_update(
            plugin.id.clone(),
            roots.packages.clone(),
            roots.data.clone(),
            roots.cache.clone(),
            Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("Plugin {} blocks the Runtime update: {e}", plugin.id))?;
        let stage_root = root.clone();
        let stage_roots = roots.clone();
        let plugin_id = plugin.id.clone();
        let version = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let root = stage_root;
            let roots = stage_roots;
            let extracted = root.join("extracted").join(&plugin_id);
            extract_plugin_archive(&prepared.bytes, &prepared.asset.name, &extracted)?;
            let source = find_extracted_package(&extracted)?;
            let staged = root.join("staged").join(&plugin_id);
            copy_package(&source, &staged)?;
            let candidate = load_one(&staged, &roots.data);
            if let Some(error) = candidate.summary.error {
                return Err(format!("Plugin {}: {error}", plugin_id));
            }
            let manifest = validate_manifest(&staged)?;
            let original = validate_manifest(&roots.packages.join(&plugin_id))?;
            let version = manifest
                .version
                .as_deref()
                .ok_or("Replacement plugin needs a release version")?;
            semver::Version::parse(version)
                .map_err(|_| "Replacement plugin needs a valid SemVer release version")?;
            if manifest.name != plugin_id
                || manifest.repository != original.repository
                || plugin_release_version(version)
                    != plugin_release_version(&prepared.release.tag_name)
            {
                return Err("Prepared plugin does not match its release subscription".into());
            }
            Ok(version.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
        plan.replacements
            .insert(plugin.id.clone(), version.to_string());
    }
    tokio::task::spawn_blocking(move || {
        // Keep the transaction lease through the final durable write.
        let _lock = _lock;
        if inventory(&roots, &enabled)? != plan.inventory {
            return Err("Plugins changed while preparing Runtime update; retry".into());
        }
        write_plan(&root, &plan)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn remove_tree(path: &Path) -> Result<(), String> {
    crate::secret_store::reject_link(path)?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err("Runtime/plugin update refuses linked directories".into())
        }
        Ok(_) => fs::remove_dir_all(path).map_err(|e| e.to_string()),
    }
}

/// Data snapshots reject links and keep the original backup until the durable
/// commit/rollback decision, making repeated crash recovery idempotent.
fn copy_data(source: &Path, destination: &Path) -> Result<(), String> {
    crate::secret_store::reject_link(source)?;
    crate::secret_store::reject_link(destination)?;
    fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    if !source.exists() {
        return Ok(());
    }
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry.map_err(|e| e.to_string())?;
        crate::secret_store::reject_link(entry.path())?;
        if entry.file_type().is_symlink() {
            return Err("Plugin data snapshot refuses symbolic links".into());
        }
        let path = destination.join(
            entry
                .path()
                .strip_prefix(source)
                .map_err(|e| e.to_string())?,
        );
        if entry.file_type().is_dir() {
            fs::create_dir_all(path).map_err(|e| e.to_string())?;
        } else if entry.file_type().is_file() {
            fs::copy(entry.path(), &path).map_err(|e| e.to_string())?;
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|file| file.sync_all())
                .map_err(|e| e.to_string())?;
        } else {
            return Err("Plugin data snapshot contains an unsupported file".into());
        }
    }
    Ok(())
}

pub fn process_lease(roots: &AgentPluginRoots) -> Result<fs::File, String> {
    fs::create_dir_all(&roots.packages).map_err(|e| e.to_string())?;
    let path = roots.packages.join(".runtime-process.lock");
    crate::secret_store::reject_link(&path)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    FileExt::try_lock_shared(&file)
        .map_err(|_| "Plugin packages are undergoing Runtime maintenance")?;
    Ok(file)
}

struct PackageMaintenance {
    _activity: fs::File,
    _process: fs::File,
}

fn package_maintenance(roots: &AgentPluginRoots) -> Result<PackageMaintenance, String> {
    fs::create_dir_all(&roots.packages).map_err(|e| e.to_string())?;
    crate::secret_store::reject_link(&roots.packages.join(".package-activity.lock"))?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(roots.packages.join(".package-activity.lock"))
        .map_err(|e| e.to_string())?;
    FileExt::try_lock_exclusive(&file)
        .map_err(|_| "Another Runtime still has active plugin work; defer the update")?;
    let process = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(roots.packages.join(".runtime-process.lock"))
        .map_err(|e| e.to_string())?;
    FileExt::try_lock_exclusive(&process)
        .map_err(|_| "Other workspace Runtimes must close before replacing plugin packages")?;
    Ok(PackageMaintenance {
        _activity: file,
        _process: process,
    })
}

pub fn apply(
    roots: &AgentPluginRoots,
    enabled: &BTreeMap<String, bool>,
    target: &str,
) -> Result<(), String> {
    let root = transaction_root(roots)?;
    let _lock = transaction_lock(&root)?;
    let Some(mut plan) = read_plan(&root)? else {
        return Ok(());
    };
    if plan.target_runtime != target || plan.phase != Phase::Prepared {
        return Err("Runtime/plugin update plan does not match candidate".into());
    }
    if inventory(roots, enabled)? != plan.inventory {
        return Err("Installed plugin versions changed; prepare Runtime update again".into());
    }
    let _activity = package_maintenance(roots)?;
    // A failed snapshot leaves phase Prepared. Rebuild it from scratch on a
    // retry so files removed since the earlier attempt cannot reappear later.
    remove_tree(&root.join("backup"))?;
    plan.data_present.clear();
    plan.settings_present.clear();
    // Complete every snapshot before moving any installed package.
    for (id, version) in &plan.replacements {
        let staged = validate_manifest(&root.join("staged").join(id))?;
        staged.compatibility.check()?;
        if staged.name != *id || staged.version.as_ref() != Some(version) {
            return Err("Prepared plugin identity changed".into());
        }
        copy_data(
            &roots.packages.join(id),
            &root.join("backup/packages").join(id),
        )?;
        if roots.data.join(id).exists() {
            plan.data_present.insert(id.clone());
        }
        copy_data(&roots.data.join(id), &root.join("backup/data").join(id))?;
        let settings = roots
            .data
            .parent()
            .ok_or("Plugin settings have no root")?
            .join("plugin-settings")
            .join(format!("{id}.json"));
        crate::secret_store::reject_link(&settings)?;
        if settings.exists() {
            plan.settings_present.insert(id.clone());
            let destination = root.join("backup/settings").join(format!("{id}.json"));
            fs::create_dir_all(destination.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::copy(&settings, &destination).map_err(|e| e.to_string())?;
            fs::OpenOptions::new()
                .write(true)
                .open(destination)
                .and_then(|file| file.sync_all())
                .map_err(|e| e.to_string())?;
        }
    }
    plan.phase = Phase::Applying;
    write_plan(&root, &plan)?;
    for id in plan.replacements.keys() {
        let discarded = root.join("discarded").join(id);
        fs::create_dir_all(discarded.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::rename(roots.packages.join(id), &discarded).map_err(|e| e.to_string())?;
        fs::rename(root.join("staged").join(id), roots.packages.join(id))
            .map_err(|e| e.to_string())?;
    }
    plan.phase = Phase::Applied;
    write_plan(&root, &plan)
}

pub fn rollback(roots: &AgentPluginRoots) -> Result<(), String> {
    let root = transaction_root(roots)?;
    let _lock = transaction_lock(&root)?;
    let Some(mut plan) = read_plan(&root)? else {
        return Ok(());
    };
    if matches!(plan.phase, Phase::Committed | Phase::RolledBack) {
        return Ok(());
    }
    if plan.phase == Phase::Prepared {
        plan.phase = Phase::RolledBack;
        return write_plan(&root, &plan);
    }
    let _activity = package_maintenance(roots)?;
    for id in plan.replacements.keys() {
        let backup = root.join("backup/packages").join(id);
        let original = plan
            .inventory
            .iter()
            .find(|v| &v.id == id)
            .ok_or("Invalid plugin backup inventory")?;
        let manifest = validate_manifest(&backup)?;
        if manifest.name != *id
            || manifest.version != original.version
            || manifest.compatibility != original.compatibility
            || !root.join("backup/data").join(id).is_dir()
            || (plan.settings_present.contains(id)
                && !root
                    .join("backup/settings")
                    .join(format!("{id}.json"))
                    .is_file())
        {
            return Err(
                "Plugin rollback snapshot is incomplete; preserve the transaction for recovery"
                    .into(),
            );
        }
    }
    plan.phase = Phase::RollingBack;
    write_plan(&root, &plan)?;
    for id in plan.replacements.keys() {
        let package = roots.packages.join(id);
        // Backups remain intact until all restores have completed.
        remove_tree(&package)?;
        copy_data(&root.join("backup/packages").join(id), &package)?;
        let data = roots.data.join(id);
        remove_tree(&data)?;
        if plan.data_present.contains(id) {
            copy_data(&root.join("backup/data").join(id), &data)?;
        }
        let settings = roots
            .data
            .parent()
            .ok_or("Plugin settings have no root")?
            .join("plugin-settings")
            .join(format!("{id}.json"));
        crate::secret_store::reject_link(&settings)?;
        if plan.settings_present.contains(id) {
            let backup = root.join("backup/settings").join(format!("{id}.json"));
            let bytes = fs::read(backup).map_err(|e| e.to_string())?;
            fs::create_dir_all(settings.parent().unwrap()).map_err(|e| e.to_string())?;
            let mut temporary = tempfile::NamedTempFile::new_in(settings.parent().unwrap())
                .map_err(|e| e.to_string())?;
            use std::io::Write;
            temporary.write_all(&bytes).map_err(|e| e.to_string())?;
            temporary.as_file().sync_all().map_err(|e| e.to_string())?;
            temporary.persist(&settings).map_err(|e| e.to_string())?;
        } else if settings.exists() {
            fs::remove_file(settings).map_err(|e| e.to_string())?;
        }
    }
    plan.phase = Phase::RolledBack;
    write_plan(&root, &plan)
}

pub fn commit(roots: &AgentPluginRoots, target: &str) -> Result<(), String> {
    let root = transaction_root(roots)?;
    let _lock = transaction_lock(&root)?;
    let Some(mut plan) = read_plan(&root)? else {
        return Err("Runtime/plugin commit requires its durable preparation journal".into());
    };
    if plan.target_runtime != target || !matches!(plan.phase, Phase::Applied | Phase::Committed) {
        return Err("Runtime/plugin update cannot commit an unactivated candidate".into());
    }
    for (id, version) in &plan.replacements {
        let manifest = validate_manifest(&roots.packages.join(id))?;
        manifest.compatibility.check()?;
        if manifest.name != *id || manifest.version.as_ref() != Some(version) {
            return Err("Activated plugin versions changed before Runtime commit".into());
        }
    }
    plan.phase = Phase::Committed;
    write_plan(&root, &plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(path: &Path, version: &str, protocol: u32) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("plugin.json"), serde_json::json!({
            "name":"example", "version":version,
            "extensions":{"openagent":{"compatibility":{"plugin_protocol":{"min":protocol,"max":protocol}}}}
        }).to_string()).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, AgentPluginRoots, BTreeMap<String, bool>) {
        let home = tempfile::tempdir().unwrap();
        let roots = AgentPluginRoots::under(home.path());
        let enabled = BTreeMap::new();
        package(&roots.packages.join("example"), "1.0.0", 2);
        fs::create_dir_all(roots.data.join("example")).unwrap();
        fs::write(roots.data.join("example/state.json"), b"old data").unwrap();
        fs::create_dir_all(home.path().join("plugin-settings")).unwrap();
        fs::write(
            home.path().join("plugin-settings/example.json"),
            b"old settings",
        )
        .unwrap();
        let root = transaction_root(&roots).unwrap();
        package(&root.join("staged/example"), "2.0.0", 1);
        let plan = Plan {
            schema_version: 1,
            source_runtime: "4.0.0".into(),
            target_runtime: "4.1.0".into(),
            phase: Phase::Prepared,
            inventory: inventory(&roots, &enabled).unwrap(),
            replacements: BTreeMap::from([("example".into(), "2.0.0".into())]),
            data_present: BTreeSet::new(),
            settings_present: BTreeSet::new(),
        };
        write_plan(&root, &plan).unwrap();
        (home, roots, enabled)
    }

    #[test]
    fn candidate_failure_restores_package_data_and_settings_idempotently() {
        let (home, roots, enabled) = fixture();
        assert_eq!(conflicts(&inventory(&roots, &enabled).unwrap()).len(), 1);
        assert!(inspect(&roots, &enabled, "4.1.0").unwrap().is_empty());
        apply(&roots, &enabled, "4.1.0").unwrap();
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );
        fs::write(roots.data.join("example/state.json"), b"migrated").unwrap();
        fs::write(
            home.path().join("plugin-settings/example.json"),
            b"new settings",
        )
        .unwrap();
        rollback(&roots).unwrap();
        rollback(&roots).unwrap();
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            fs::read(roots.data.join("example/state.json")).unwrap(),
            b"old data"
        );
        assert_eq!(
            fs::read(home.path().join("plugin-settings/example.json")).unwrap(),
            b"old settings"
        );
        assert!(!pending(&roots).unwrap());
    }

    #[test]
    fn changed_versions_and_live_workspace_processes_block_before_replacement() {
        let (_home, roots, enabled) = fixture();
        let lease = process_lease(&roots).unwrap();
        assert!(apply(&roots, &enabled, "4.1.0")
            .unwrap_err()
            .contains("workspace"));
        drop(lease);
        package(&roots.packages.join("example"), "1.0.1", 2);
        assert!(apply(&roots, &enabled, "4.1.0")
            .unwrap_err()
            .contains("versions changed"));
        assert_eq!(
            fs::read(roots.data.join("example/state.json")).unwrap(),
            b"old data"
        );
        rollback(&roots).unwrap();
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("1.0.1")
        );
    }

    #[test]
    fn commit_keeps_new_versions_and_incomplete_backups_never_delete_current_packages() {
        let (_home, roots, enabled) = fixture();
        apply(&roots, &enabled, "4.1.0").unwrap();
        let root = transaction_root(&roots).unwrap();
        fs::remove_file(root.join("backup/packages/example/plugin.json")).unwrap();
        assert!(rollback(&roots).is_err());
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );
        assert!(commit(&roots, "4.0.0").is_err());
        commit(&roots, "4.1.0").unwrap();
        rollback(&roots).unwrap();
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn interrupted_replacement_recovers_from_the_durable_snapshot() {
        let (_home, roots, enabled) = fixture();
        apply(&roots, &enabled, "4.1.0").unwrap();
        let root = transaction_root(&roots).unwrap();
        let mut plan = read_plan(&root).unwrap().unwrap();
        plan.phase = Phase::Applying;
        write_plan(&root, &plan).unwrap();
        fs::remove_dir_all(roots.packages.join("example")).unwrap();
        assert!(activate_on_startup(&roots, &enabled, "4.1.0").is_err());
        rollback(&roots).unwrap();
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("1.0.0")
        );
    }

    #[test]
    fn missing_settings_snapshot_preserves_the_current_package_and_data() {
        let (_home, roots, enabled) = fixture();
        apply(&roots, &enabled, "4.1.0").unwrap();
        fs::write(roots.data.join("example/state.json"), b"candidate data").unwrap();
        fs::remove_file(
            transaction_root(&roots)
                .unwrap()
                .join("backup/settings/example.json"),
        )
        .unwrap();
        assert!(rollback(&roots).unwrap_err().contains("incomplete"));
        assert_eq!(
            validate_manifest(&roots.packages.join("example"))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );
        assert_eq!(
            fs::read(roots.data.join("example/state.json")).unwrap(),
            b"candidate data"
        );
    }
}

pub fn pending(roots: &AgentPluginRoots) -> Result<bool, String> {
    Ok(read_plan(&transaction_root(roots)?)?
        .is_some_and(|p| !matches!(p.phase, Phase::Committed | Phase::RolledBack)))
}

pub fn rollback_requires_stopped_runtime(roots: &AgentPluginRoots) -> Result<bool, String> {
    Ok(read_plan(&transaction_root(roots)?)?.is_some_and(|p| {
        matches!(
            p.phase,
            Phase::Applying | Phase::Applied | Phase::RollingBack
        )
    }))
}

pub fn activate_on_startup(
    roots: &AgentPluginRoots,
    enabled: &BTreeMap<String, bool>,
    runtime: &str,
) -> Result<(), String> {
    let Some(plan) = read_plan(&transaction_root(roots)?)? else {
        return Ok(());
    };
    match plan.phase {
        Phase::Committed | Phase::RolledBack => Ok(()),
        Phase::Prepared if plan.target_runtime == runtime => apply(roots, enabled, runtime),
        Phase::Applied if plan.target_runtime == runtime => Ok(()),
        _ => Err(
            "An interrupted Runtime/plugin update must be recovered by the desktop before startup"
                .into(),
        ),
    }
}
