//! Trusted source associations live beside package data, never inside a plugin.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalPluginSource {
    pub version: u32,
    pub source: String,
    pub digest: String,
}

#[derive(Default, Debug, Serialize)]
pub struct LocalPluginRefreshReport {
    pub updated: Vec<String>,
    pub deferred: Vec<String>,
    pub errors: BTreeMap<String, String>,
}

fn registry(data: &Path) -> Result<PathBuf, String> {
    Ok(data
        .parent()
        .ok_or("Plugin data has no application root")?
        .join("plugin-local-sources"))
}

pub fn local_plugin_sources(data: &Path) -> Result<BTreeMap<String, LocalPluginSource>, String> {
    let mut sources = BTreeMap::new();
    let root = registry(data)?;
    if !root.exists() {
        return Ok(sources);
    }
    for entry in std::fs::read_dir(root).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or("Invalid local source registration")?;
        if !is_plugin_name(id) {
            return Err("Invalid local source plugin identity".into());
        }
        let record: LocalPluginSource = match std::fs::read(&path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
        {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(plugin = id, %error, "invalid local source association; reselect source to repair");
                continue;
            }
        };
        if record.version != 1 {
            tracing::warn!(
                plugin = id,
                "unsupported local source association; reselect source to repair"
            );
            continue;
        }
        sources.insert(id.into(), record);
    }
    Ok(sources)
}

pub fn save_local_plugin_source(
    data: &Path,
    id: &str,
    record: &LocalPluginSource,
) -> Result<(), String> {
    if !is_plugin_name(id) {
        return Err("Invalid local source plugin identity".into());
    }
    let root = registry(data)?;
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let temporary = root.join(format!(".{id}.{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(
        &temporary,
        serde_json::to_vec(record).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    std::fs::rename(temporary, root.join(format!("{id}.json"))).map_err(|error| error.to_string())
}

pub fn forget_local_plugin_source(data: &Path, id: &str) -> Result<(), String> {
    if !is_plugin_name(id) {
        return Err("Invalid local source plugin identity".into());
    }
    match std::fs::remove_file(registry(data)?.join(format!("{id}.json"))) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

pub fn local_plugin_digest(source: &Path) -> Result<String, String> {
    let source = std::fs::canonicalize(source)
        .map_err(|error| format!("Local source is unavailable: {error}"))?;
    let mut files = WalkDir::new(&source)
        .follow_links(true)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
        .take(20_001)
        .map(|entry| entry.map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    if files.len() > 20_000 {
        return Err("Local source exceeds 20,000 entries".into());
    }
    files.sort_by(|left, right| left.path().cmp(right.path()));
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    for entry in files {
        let resolved = std::fs::canonicalize(entry.path()).map_err(|error| error.to_string())?;
        if !resolved.starts_with(&source) {
            return Err("Local source link escapes the package root".into());
        }
        let relative = entry
            .path()
            .strip_prefix(&source)
            .map_err(|error| error.to_string())?;
        hash.update(
            serde_json::to_vec(&relative.to_string_lossy()).map_err(|error| error.to_string())?,
        );
        if entry.file_type().is_dir() {
            hash.update(b"directory");
            continue;
        }
        let metadata = std::fs::metadata(entry.path()).map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("Local source contains a nonregular file".into());
        }
        size += metadata.len();
        if size > 512 * 1024 * 1024 {
            return Err("Local source exceeds 512 MiB".into());
        }
        let bytes = std::fs::read(entry.path()).map_err(|error| error.to_string())?;
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub struct PreparedLocalPlugin {
    staging: tempfile::TempDir,
    pub record: LocalPluginSource,
    pub id: String,
    installed_digest: String,
    roots: AgentPluginRoots,
    _transaction: std::fs::File,
}

pub async fn prepare_local_plugin(
    roots: AgentPluginRoots,
    id: String,
    source: String,
) -> Result<PreparedLocalPlugin, String> {
    tokio::task::spawn_blocking(move || {
        if !is_plugin_name(&id) {
            return Err("Invalid local source plugin identity".into());
        }
        let source = std::fs::canonicalize(source)
            .map_err(|error| format!("Local source is unavailable: {error}"))?;
        let packages = std::fs::canonicalize(&roots.packages).map_err(|error| error.to_string())?;
        if source.starts_with(&packages) || packages.starts_with(&source) {
            return Err(
                "Local source must be separate from the installed package directory".into(),
            );
        }
        let digest = local_plugin_digest(&source)?;
        let validated = load_one(&source, &roots.data);
        if let Some(error) = validated.summary.error {
            return Err(error);
        }
        if validated.summary.id != id {
            return Err("Local source plugin identity changed".into());
        }
        let installed = packages.join(&id);
        let resolved = std::fs::canonicalize(&installed).map_err(|error| error.to_string())?;
        if resolved.parent() != Some(packages.as_path()) {
            return Err("Installed package escapes the package directory".into());
        }
        let installed_digest = local_plugin_digest(&installed)?;
        let transaction = installation::active_plugin_transaction(&packages)?;
        let staging = tempfile::Builder::new()
            .prefix(&format!(".{id}."))
            .suffix(".updating")
            .tempdir_in(&packages)
            .map_err(|error| error.to_string())?;
        archives::copy_package(&source, &staging.path().join("package"))?;
        if local_plugin_digest(&source)? != digest
            || local_plugin_digest(&staging.path().join("package"))? != digest
        {
            return Err("Local source changed while staging; retry after saving".into());
        }
        let candidate = load_one(&staging.path().join("package"), &roots.data);
        if let Some(error) = candidate.summary.error {
            return Err(error);
        }
        Ok(PreparedLocalPlugin {
            staging,
            record: LocalPluginSource {
                version: 1,
                source: source.to_string_lossy().into(),
                digest,
            },
            id,
            installed_digest,
            roots,
            _transaction: transaction,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

pub async fn activate_local_plugin(
    prepared: PreparedLocalPlugin,
) -> Result<AgentPluginSummary, String> {
    tokio::task::spawn_blocking(move || {
        let destination = prepared.roots.packages.join(&prepared.id);
        let _transaction = installation::active_plugin_transaction(&prepared.roots.packages)?;
        if local_plugin_digest(&destination)? != prepared.installed_digest {
            return Err("Installed plugin changed while staging its local refresh".into());
        }
        let backup = prepared.roots.packages.join(format!(
            ".{}.{}.backup",
            prepared.id,
            uuid::Uuid::new_v4()
        ));
        std::fs::rename(&destination, &backup)
            .map_err(|error| format!("Cannot release installed package: {error}"))?;
        let result = std::fs::rename(prepared.staging.path().join("package"), &destination)
            .map_err(|error| error.to_string())
            .and_then(|()| {
                save_local_plugin_source(&prepared.roots.data, &prepared.id, &prepared.record)
            });
        if let Err(error) = result {
            // A failed registration must restore the previous package as well.
            let _ = std::fs::remove_dir_all(&destination);
            std::fs::rename(&backup, &destination)
                .map_err(|rollback| format!("{error}; package rollback failed: {rollback}"))?;
            return Err(error);
        }
        let _ = std::fs::remove_dir_all(backup);
        Ok(load_one(&destination, &prepared.roots.data).summary)
    })
    .await
    .map_err(|error| error.to_string())?
}
