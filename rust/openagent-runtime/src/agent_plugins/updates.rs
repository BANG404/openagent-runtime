//! updates ownership for installed Agent Plugins.

use super::*;

pub(super) fn empty_update_summary(
    id: String,
    current_version: Option<String>,
) -> AgentPluginUpdateSummary {
    AgentPluginUpdateSummary {
        id,
        current_version,
        latest_version: None,
        release_url: None,
        asset_name: None,
        asset_url: None,
        asset_digest: None,
        update_available: false,
        error: None,
        error_kind: None,
        stale: false,
    }
}

pub(super) fn failed_update_summary(
    id: String,
    current_version: Option<String>,
    message: impl Into<String>,
    kind: AgentPluginUpdateErrorKind,
) -> AgentPluginUpdateSummary {
    AgentPluginUpdateSummary {
        error: Some(message.into()),
        error_kind: Some(kind),
        ..empty_update_summary(id, current_version)
    }
}

pub(super) fn update_summary(
    id: String,
    current_version: Option<String>,
    resolved: &ResolvedRelease,
) -> AgentPluginUpdateSummary {
    let Some(release) = resolved.release.as_ref() else {
        let Some(failure) = resolved.failure.as_ref() else {
            return empty_update_summary(id, current_version);
        };
        return failed_update_summary(id, current_version, failure.message.clone(), failure.kind);
    };
    let asset = select_plugin_asset(release);
    let update_available = current_version
        .as_deref()
        .is_some_and(|current| version_is_newer(current, &release.tag_name));
    // "The release cannot be installed" is its own reason even though metadata
    // was read successfully, and a failed refresh keeps its reason so the
    // surface can say the value may be out of date.
    let unavailable = update_available && asset.is_none();
    let (error, error_kind) = match (resolved.failure.as_ref(), unavailable) {
        (Some(failure), _) => (Some(failure.message.clone()), Some(failure.kind)),
        (None, true) => (
            Some("latest release has no verified .zip or .tar.gz asset".to_string()),
            Some(AgentPluginUpdateErrorKind::ReleaseUnavailable),
        ),
        (None, false) => (None, None),
    };
    AgentPluginUpdateSummary {
        id,
        current_version,
        latest_version: Some(release.tag_name.clone()),
        release_url: Some(release.html_url.clone()),
        asset_name: asset.as_ref().map(|value| value.name.clone()),
        asset_url: asset.as_ref().map(|value| value.url.clone()),
        asset_digest: asset.as_ref().map(|value| value.digest.clone()),
        update_available,
        error,
        error_kind,
        stale: resolved.stale,
    }
}

/// Machine-wide conditions outrank one unreadable plugin.
pub(super) fn update_check_rank(status: AgentPluginUpdateCheckStatus) -> u8 {
    match status {
        AgentPluginUpdateCheckStatus::RateLimited => 3,
        AgentPluginUpdateCheckStatus::NetworkFailed => 2,
        AgentPluginUpdateCheckStatus::Partial => 1,
        AgentPluginUpdateCheckStatus::Ok => 0,
    }
}

pub(super) fn worse_update_check_status(
    left: AgentPluginUpdateCheckStatus,
    right: AgentPluginUpdateCheckStatus,
) -> AgentPluginUpdateCheckStatus {
    if update_check_rank(left) >= update_check_rank(right) {
        left
    } else {
        right
    }
}

pub(super) fn update_check_status_for(
    kind: AgentPluginUpdateErrorKind,
) -> AgentPluginUpdateCheckStatus {
    match kind {
        AgentPluginUpdateErrorKind::RateLimited => AgentPluginUpdateCheckStatus::RateLimited,
        AgentPluginUpdateErrorKind::NetworkFailed => AgentPluginUpdateCheckStatus::NetworkFailed,
        AgentPluginUpdateErrorKind::RepositoryUnsupported
        | AgentPluginUpdateErrorKind::ReleaseUnavailable => AgentPluginUpdateCheckStatus::Partial,
    }
}

pub async fn check_plugin_updates(
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
) -> AgentPluginUpdateReport {
    check_plugin_updates_with_index_at(
        packages_root,
        data_root,
        cache_path,
        GITHUB_API_BASE,
        PLUGIN_UPDATE_FRESH_TTL,
        Some(PLUGIN_RELEASE_INDEX_URL),
    )
    .await
}

/// The check with its base URL and freshness window injected, so tests can aim
/// it at a loopback server and control the window. Classification, caching,
/// locking, and staleness all stay on the production path.
#[cfg(test)]
pub(super) async fn check_plugin_updates_at(
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
    api_base: &str,
    fresh_ttl: Duration,
) -> AgentPluginUpdateReport {
    check_plugin_updates_with_index_at(
        packages_root,
        data_root,
        cache_path,
        api_base,
        fresh_ttl,
        None,
    )
    .await
}

pub(super) async fn check_plugin_updates_with_index_at(
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
    api_base: &str,
    fresh_ttl: Duration,
    index_url: Option<&str>,
) -> AgentPluginUpdateReport {
    // One round of requests per Runtime, so overlapping triggers and the
    // window processes of one session do not each spend the same quota.
    let _fetch_guard = plugin_update_fetch_lock().lock().await;
    let installed = load_installed_plugins(&packages_root, &data_root).await;
    let local_sources = local_plugin_sources(&data_root).unwrap_or_default();
    let mut plugins = builtin_agent_plugin_catalog();
    for plugin in installed {
        if plugin.summary.id == MULTI_AGENT_V2_ID || local_sources.contains_key(&plugin.summary.id)
        {
            continue;
        }
        plugins.push(plugin.summary);
    }
    let client = match reqwest::Client::builder()
        .timeout(PLUGIN_UPDATE_REQUEST_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            let message = error.to_string();
            return AgentPluginUpdateReport {
                updates: plugins
                    .into_iter()
                    .map(|plugin| {
                        failed_update_summary(
                            plugin.id,
                            plugin.version,
                            message.clone(),
                            AgentPluginUpdateErrorKind::NetworkFailed,
                        )
                    })
                    .collect(),
                check: AgentPluginUpdateCheck {
                    status: AgentPluginUpdateCheckStatus::NetworkFailed,
                    checked: 0,
                    cached: 0,
                    rate_limit_reset: None,
                },
            };
        }
    };

    let remembered = load_update_cache(&cache_path);
    let static_source = if plugins.iter().any(|plugin| plugin.repository.is_some()) {
        if let Some(endpoint) = index_url {
            Some(load_static_release_source(&client, &cache_path, endpoint, fresh_ttl).await)
        } else {
            None
        }
    } else {
        None
    };
    // Repositories still worth remembering, so the cache does not accumulate
    // entries for plugins the user has removed.
    let live: BTreeSet<String> = plugins
        .iter()
        .filter_map(|plugin| plugin.repository.as_deref())
        .filter_map(github_repository_path)
        .collect();
    let mut results = Vec::with_capacity(plugins.len());
    let mut refreshed = HashMap::new();
    let mut status = AgentPluginUpdateCheckStatus::Ok;
    let mut checked = 0usize;
    let mut cached = 0usize;
    let mut rate_limit_reset = None;
    for plugin in plugins {
        let id = plugin.id;
        let current_version = plugin.version;
        let Some(repository) = plugin.repository.as_deref() else {
            results.push(empty_update_summary(id, current_version));
            continue;
        };
        let Some(repository_path) = github_repository_path(repository) else {
            // A malformed URL is a defect of this one plugin, so it is Partial
            // rather than a machine-wide condition.
            status = worse_update_check_status(status, AgentPluginUpdateCheckStatus::Partial);
            results.push(failed_update_summary(
                id,
                current_version,
                "repository is not a supported GitHub URL",
                AgentPluginUpdateErrorKind::RepositoryUnsupported,
            ));
            continue;
        };
        let resolved = resolve_plugin_release(
            &client,
            api_base,
            &repository_path,
            remembered.entries.get(&repository_path),
            fresh_ttl,
            static_source.as_ref(),
        )
        .await;
        checked += 1;
        if resolved.from_cache {
            cached += 1;
        }
        if let Some(entry) = resolved.refreshed.clone() {
            refreshed.insert(repository_path, entry);
        }
        if let Some(failure) = resolved.failure.as_ref() {
            rate_limit_reset = rate_limit_reset.or(failure.rate_limit_reset);
            status = worse_update_check_status(status, update_check_status_for(failure.kind));
        }
        results.push(update_summary(id, current_version, &resolved));
    }
    // A cache write failure costs one extra request next time and is never a
    // reason to report a failed check.
    let _ = store_update_cache(&cache_path, refreshed, &live);
    AgentPluginUpdateReport {
        updates: results,
        check: AgentPluginUpdateCheck {
            status,
            checked,
            cached,
            rate_limit_reset,
        },
    }
}

pub(super) async fn download_plugin_asset(
    client: &reqwest::Client,
    asset: &SelectedPluginAsset,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(&asset.url)
        .header(reqwest::header::USER_AGENT, "OpenAgent-AgentPlugin/1.0")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("plugin asset download failed: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PLUGIN_ASSET_BYTES as u64)
    {
        return Err("plugin asset exceeds the 50 MiB download limit".to_string());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read plugin asset: {error}"))?;
    if bytes.len() > MAX_PLUGIN_ASSET_BYTES {
        return Err("plugin asset exceeds the 50 MiB download limit".to_string());
    }
    let expected = asset
        .digest
        .strip_prefix("sha256:")
        .ok_or_else(|| "GitHub asset is missing a sha256 digest".to_string())?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("plugin asset sha256 digest did not match GitHub".to_string());
    }
    Ok(bytes.to_vec())
}

pub async fn update_plugin(
    id: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
) -> Result<AgentPluginSummary, String> {
    update_plugin_with_timeout(
        id,
        packages_root,
        data_root,
        cache_path,
        Duration::from_secs(30),
    )
    .await
}

pub async fn update_plugin_with_timeout(
    id: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
    download_timeout: Duration,
) -> Result<AgentPluginSummary, String> {
    let prepared =
        prepare_plugin_update(id, packages_root, data_root, cache_path, download_timeout).await?;
    activate_plugin_update(prepared).await
}

/// Download verified bytes before taking the MCP reload lock. File replacement
/// remains behind the command's process-shutdown boundary.
pub(crate) struct PreparedPluginUpdate {
    pub(super) id: String,
    pub(super) packages_root: PathBuf,
    pub(super) data_root: PathBuf,
    pub(super) current_version: Option<String>,
    pub(super) release: GitHubLatestRelease,
    pub(super) asset: SelectedPluginAsset,
    pub(super) bytes: Vec<u8>,
}

pub(crate) async fn prepare_plugin_update(
    id: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
    download_timeout: Duration,
) -> Result<PreparedPluginUpdate, String> {
    if !is_plugin_name(&id) {
        return Err("invalid Agent Plugin id".to_string());
    }
    if id == MULTI_AGENT_V2_ID {
        return Err(
            "Multi-Agent V2 is a built-in Runtime capability, not an Agent Plugin".to_string(),
        );
    }
    let installed = load_installed_plugins(&packages_root, &data_root)
        .await
        .into_iter()
        .find(|plugin| plugin.summary.id == id);
    if installed.is_none() {
        return Err(format!("Agent Plugin '{id}' is not installed"));
    }
    let repository = installed
        .as_ref()
        .and_then(|plugin| plugin.summary.repository.as_deref())
        .ok_or_else(|| "Agent Plugin does not declare a GitHub repository".to_string())?;
    let repository_path = github_repository_path(repository)
        .ok_or_else(|| "repository is not a supported GitHub URL".to_string())?;
    // Metadata goes through the same cached, classified path as the check, so
    // installing an update cannot bypass the freshness window, spend quota the
    // check just saved, or misreport a rate limit as a broken plugin.
    let metadata_client = reqwest::Client::builder()
        .timeout(PLUGIN_UPDATE_REQUEST_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let remembered = load_update_cache(&cache_path);
    let static_source = public_release_source(&metadata_client, &cache_path).await;
    let resolved = resolve_plugin_release(
        &metadata_client,
        GITHUB_API_BASE,
        &repository_path,
        remembered.entries.get(&repository_path),
        PLUGIN_UPDATE_FRESH_TTL,
        Some(&static_source),
    )
    .await;
    let ResolvedRelease {
        release,
        stale,
        failure,
        ..
    } = resolved;
    // Installing requires metadata known to be current: a release withdrawn
    // since the last successful check must not be offered out of the cache.
    let Some(release) = release.filter(|_| !stale) else {
        return Err(failure
            .map(|failure| failure.message)
            .unwrap_or_else(|| "latest release is unavailable".to_string()));
    };
    let client = reqwest::Client::builder()
        .timeout(download_timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let current_version = installed
        .as_ref()
        .and_then(|plugin| plugin.summary.version.as_deref())
        .unwrap_or("0.0.0");
    if !version_is_newer(current_version, &release.tag_name) {
        return Err("Agent Plugin is already up to date".to_string());
    }
    let asset = select_plugin_asset(&release)
        .ok_or_else(|| "latest release has no verified .zip or .tar.gz asset".to_string())?;
    let bytes = download_plugin_asset(&client, &asset).await?;
    Ok(PreparedPluginUpdate {
        id,
        packages_root,
        data_root,
        current_version: installed.and_then(|plugin| plugin.summary.version),
        release,
        asset,
        bytes,
    })
}

pub(crate) async fn activate_plugin_update(
    prepared: PreparedPluginUpdate,
) -> Result<AgentPluginSummary, String> {
    let PreparedPluginUpdate {
        id,
        packages_root,
        data_root,
        current_version,
        release,
        asset,
        bytes,
    } = prepared;
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&packages_root)
            .map_err(|error| format!("failed to create plugins directory: {error}"))?;
        let packages_root = std::fs::canonicalize(&packages_root)
            .map_err(|error| format!("failed to resolve plugins directory: {error}"))?;
        let _transaction = active_plugin_transaction(&packages_root)?;
        let destination = packages_root.join(&id);
        let installed = if destination.exists() {
            let installed = std::fs::canonicalize(&destination)
                .map_err(|error| format!("failed to resolve installed plugin: {error}"))?;
            if installed.parent() != Some(packages_root.as_path()) || !installed.is_dir() {
                return Err("plugin replacement target escapes the plugins directory".to_string());
            }
            Some(installed)
        } else {
            return Err(format!("Agent Plugin '{id}' is no longer installed"));
        };
        let active = validate_manifest(&destination)?;
        if active.name != id || active.version != current_version {
            return Err("installed plugin changed while downloading its update".to_string());
        }
        let staging = packages_root.join(format!(".{id}.{}.updating", uuid::Uuid::new_v4()));
        let extracted = staging.join("extracted");
        let normalized = staging.join("package");
        let result = (|| {
            extract_plugin_archive(&bytes, &asset.name, &extracted)?;
            let source = find_extracted_package(&extracted)?;
            copy_package(&source, &normalized)?;
            let validated = load_one(&normalized, &data_root);
            if validated.summary.error.is_some() {
                return Err(validated.summary.error.unwrap());
            }
            if validated.summary.id != id || validated.summary.name != id {
                return Err(
                    "updated plugin manifest name does not match installed plugin".to_string(),
                );
            }
            if validated.summary.repository != active.repository {
                return Err("updated plugin repository does not match its subscription".into());
            }
            let version = validated.summary.version.as_deref().unwrap_or_default();
            if plugin_release_version(version) != plugin_release_version(&release.tag_name) {
                return Err(
                    "updated plugin manifest version does not match its release tag".into(),
                );
            }
            let backup = packages_root.join(format!(".{id}.{}.backup", uuid::Uuid::new_v4()));
            if installed.is_some() {
                std::fs::rename(&destination, &backup).map_err(|error| {
                    format!("failed to stage current plugin for replacement: {error}")
                })?;
            }
            if let Err(error) = std::fs::rename(&normalized, &destination) {
                if installed.is_some() {
                    let _ = std::fs::rename(&backup, &destination);
                }
                return Err(format!("failed to activate updated plugin: {error}"));
            }
            if installed.is_some() {
                let _ = std::fs::remove_dir_all(&backup);
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result?;
        let _ = std::fs::remove_dir_all(&staging);
        let installed = load_one(&destination, &data_root);
        installed
            .summary
            .error
            .clone()
            .map_or(Ok(installed.summary), Err)
    })
    .await
    .map_err(|error| format!("plugin update task failed: {error}"))?
}
