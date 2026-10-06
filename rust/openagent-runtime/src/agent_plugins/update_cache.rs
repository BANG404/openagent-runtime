//! update cache ownership for installed Agent Plugins.

use super::*;

pub(super) fn plugin_update_fetch_lock() -> &'static tokio::sync::Mutex<()> {
    PLUGIN_UPDATE_FETCH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Wall-clock seconds for cache freshness. A clock before the epoch reads as
/// zero, which makes every entry look old and simply refetches.
pub(super) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Reading the cache is a total function. A missing, unreadable, malformed, or
/// unknown-version file is simply an empty cache: a miss costs one request, and
/// it must never surface to the user as an error.
pub(super) fn load_update_cache(path: &Path) -> PluginUpdateCacheFile {
    let Ok(bytes) = std::fs::read(path) else {
        return PluginUpdateCacheFile::default();
    };
    let Ok(cache) = serde_json::from_slice::<PluginUpdateCacheFile>(&bytes) else {
        return PluginUpdateCacheFile::default();
    };
    if cache.version != PLUGIN_UPDATE_CACHE_VERSION {
        return PluginUpdateCacheFile::default();
    }
    cache
}

/// Merge refreshed entries into the cache file under its own lock, so the
/// window processes of one desktop session combine their findings instead of
/// overwriting one another, and prune repositories that are no longer
/// installed. The lock is a synchronization inode only.
pub(super) fn store_update_cache(
    path: &Path,
    refreshed: HashMap<String, PluginUpdateCacheEntry>,
    live: &BTreeSet<String>,
) -> Result<(), String> {
    if refreshed.is_empty() && !path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        // Opening the lock must not mutate bytes another process still holds.
        .truncate(false)
        .open(path.with_extension("json.lock"))
        .map_err(|error| error.to_string())?;
    lock.lock_exclusive().map_err(|error| error.to_string())?;

    let mut cache = load_update_cache(path);
    cache.version = PLUGIN_UPDATE_CACHE_VERSION;
    for (repository_path, entry) in refreshed {
        cache.entries.insert(repository_path, entry);
    }
    cache.entries.retain(|key, _| live.contains(key));

    let content = serde_json::to_vec_pretty(&cache).map_err(|error| error.to_string())?;
    let written = crate::config::atomic_write(path, &content).map_err(|error| error.to_string());
    let _ = FileExt::unlock(&lock);
    written
}

/// The single path both the check and the updater use to read release metadata,
/// so a rate limit is classified once and neither caller can bypass the cache.
pub(super) async fn resolve_release(
    client: &reqwest::Client,
    api_base: &str,
    repository_path: &str,
    remembered: Option<&PluginUpdateCacheEntry>,
    fresh_ttl: Duration,
) -> ResolvedRelease {
    let remembered = remembered.filter(|entry| release_supports_plugin_protocol(&entry.release));
    let now = unix_now();
    if let Some(entry) = remembered {
        // Inside the freshness window no request is made at all. That is what
        // protects the anonymous quota, and it is not a stale fallback: nothing
        // was attempted, so nothing failed.
        if now.saturating_sub(entry.fetched_at) < fresh_ttl.as_secs() {
            return ResolvedRelease {
                release: Some(entry.release.clone()),
                refreshed: None,
                from_cache: true,
                stale: false,
                failure: None,
            };
        }
    }
    match fetch_latest_release(
        client,
        api_base,
        repository_path,
        remembered.and_then(|entry| entry.etag.as_deref()),
    )
    .await
    {
        Ok(ReleaseFetch::Modified { release, etag }) => ResolvedRelease {
            refreshed: Some(PluginUpdateCacheEntry {
                etag,
                fetched_at: now,
                release: release.clone(),
            }),
            release: Some(release),
            from_cache: false,
            stale: false,
            failure: None,
        },
        Ok(ReleaseFetch::NotModified) => {
            // The remembered bytes are still current, so the freshness window
            // restarts from this confirmation.
            let refreshed = remembered.map(|entry| PluginUpdateCacheEntry {
                etag: entry.etag.clone(),
                fetched_at: now,
                release: entry.release.clone(),
            });
            ResolvedRelease {
                release: refreshed.as_ref().map(|entry| entry.release.clone()),
                refreshed,
                from_cache: false,
                stale: false,
                failure: None,
            }
        }
        Err(failure) => {
            // A remembered release may stand in, but only with its failure
            // still attached and only within the bounded window, so a withdrawn
            // release cannot be offered indefinitely.
            let usable = remembered.filter(|entry| {
                now.saturating_sub(entry.fetched_at) <= PLUGIN_UPDATE_STALE_MAX_AGE.as_secs()
            });
            ResolvedRelease {
                release: usable.map(|entry| entry.release.clone()),
                refreshed: None,
                from_cache: false,
                stale: usable.is_some(),
                failure: Some(failure),
            }
        }
    }
}
