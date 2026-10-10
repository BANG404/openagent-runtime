//! Public, scheduled release metadata. The same source serves checks and activation.

use super::*;

pub(super) const PLUGIN_RELEASE_INDEX_URL: &str =
    "https://github.com/BANG404/openagent/releases/download/plugin-index/plugin-releases.json";
const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;
const INDEX_MAX_AGE: u64 = 48 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PluginReleaseIndex {
    schema_version: u32,
    generated_at: u64,
    repositories: BTreeMap<String, Vec<GitHubLatestRelease>>,
}

#[derive(Serialize, Deserialize)]
struct CachedIndex {
    fetched_at: u64,
    index: PluginReleaseIndex,
}

pub(super) struct StaticReleaseSource {
    index: Option<PluginReleaseIndex>,
    from_cache: bool,
    failure: Option<ReleaseFetchError>,
}

impl PluginReleaseIndex {
    fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 || self.generated_at > unix_now().saturating_add(300) {
            return Err("unsupported or invalid plugin release index".into());
        }
        for (repository, releases) in &self.repositories {
            if github_repository_path(&format!("https://github.com/{repository}")).as_deref()
                != Some(repository.as_str())
                || releases.len() > 100
            {
                return Err("invalid release index repository".into());
            }
            for release in releases {
                let valid_url = |value: &str, section: &str| {
                    reqwest::Url::parse(value).is_ok_and(|url| {
                        url.scheme() == "https"
                            && url.host_str() == Some("github.com")
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.port().is_none()
                            && url.query().is_none()
                            && url.fragment().is_none()
                            && url.path().to_ascii_lowercase().starts_with(&format!(
                                "/{}/releases/{section}/",
                                repository.to_ascii_lowercase()
                            ))
                    })
                };
                if release.tag_name.is_empty()
                    || !valid_url(&release.html_url, "tag")
                    || release.assets.iter().any(|asset| {
                        !valid_url(&asset.browser_download_url, "download")
                            || !asset.digest.as_deref().is_some_and(|digest| {
                                digest.strip_prefix("sha256:").is_some_and(|value| {
                                    value.len() == 64
                                        && value.chars().all(|c| c.is_ascii_hexdigit())
                                })
                            })
                    })
                {
                    return Err("invalid release index archive or release URL".into());
                }
            }
        }
        Ok(())
    }
}

pub(super) async fn load_static_release_source(
    client: &reqwest::Client,
    cache_path: &Path,
    endpoint: &str,
    fresh_ttl: Duration,
) -> StaticReleaseSource {
    let path = cache_path.with_file_name("plugin-release-index-cache.json");
    let remembered = tokio::fs::read(&path)
        .await
        .ok()
        .filter(|bytes| bytes.len() <= MAX_INDEX_BYTES)
        .and_then(|bytes| serde_json::from_slice::<CachedIndex>(&bytes).ok())
        .filter(|cache| cache.index.validate().is_ok());
    let now = unix_now();
    if let Some(cache) = remembered.as_ref().filter(|cache| {
        now.saturating_sub(cache.fetched_at) < fresh_ttl.as_secs()
            && now.saturating_sub(cache.index.generated_at) <= INDEX_MAX_AGE
    }) {
        return StaticReleaseSource {
            index: Some(cache.index.clone()),
            from_cache: true,
            failure: None,
        };
    }
    let fetched = async {
        let mut response = client
            .get(endpoint)
            .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| format!("plugin release index unavailable: {error}"))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if bytes.len() + chunk.len() > MAX_INDEX_BYTES {
                return Err("plugin release index exceeds the 4 MiB limit".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let index: PluginReleaseIndex =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        index.validate()?;
        if now.saturating_sub(index.generated_at) > INDEX_MAX_AGE {
            return Err("plugin release index has not refreshed within 48 hours".into());
        }
        Ok::<_, String>(index)
    }
    .await;
    match fetched {
        Ok(index) => {
            let cache = CachedIndex {
                fetched_at: now,
                index: index.clone(),
            };
            // Derived metadata only. Atomic replacement preserves the last complete snapshot.
            if let Ok(bytes) = serde_json::to_vec(&cache) {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    crate::config::atomic_write(&path, &bytes).map_err(std::io::Error::other)
                })
                .await;
            }
            StaticReleaseSource {
                index: Some(index),
                from_cache: false,
                failure: None,
            }
        }
        Err(message) => StaticReleaseSource {
            index: remembered
                .filter(|cache| {
                    now.saturating_sub(cache.index.generated_at)
                        <= PLUGIN_UPDATE_STALE_MAX_AGE.as_secs()
                })
                .map(|cache| cache.index),
            from_cache: false,
            failure: Some(ReleaseFetchError::new(
                AgentPluginUpdateErrorKind::NetworkFailed,
                message,
            )),
        },
    }
}

/// An index failure never turns one shared fetch into a per-repository API storm.
/// Only repositories absent from a successfully refreshed index use direct GitHub checks.
pub(super) async fn resolve_plugin_release(
    client: &reqwest::Client,
    api_base: &str,
    repository: &str,
    remembered: Option<&PluginUpdateCacheEntry>,
    fresh_ttl: Duration,
    source: Option<&StaticReleaseSource>,
) -> ResolvedRelease {
    if let Some(source) = source {
        let releases = source
            .index
            .as_ref()
            .and_then(|index| index.repositories.get(&repository.to_ascii_lowercase()));
        if releases.is_some() || source.failure.is_some() {
            let release = releases
                .and_then(|releases| {
                    releases
                        .iter()
                        .filter(|release| release_supports_plugin_protocol(release))
                        .reduce(|selected, candidate| {
                            if version_is_newer(&selected.tag_name, &candidate.tag_name) {
                                candidate
                            } else {
                                selected
                            }
                        })
                        .cloned()
                })
                .or_else(|| {
                    if source.failure.is_some() && releases.is_none() {
                        remembered
                            .filter(|entry| {
                                release_supports_plugin_protocol(&entry.release)
                                    && unix_now().saturating_sub(entry.fetched_at)
                                        <= PLUGIN_UPDATE_STALE_MAX_AGE.as_secs()
                            })
                            .map(|entry| entry.release.clone())
                    } else {
                        None
                    }
                });
            let failure = source.failure.clone().or_else(|| {
                release.is_none().then(|| {
                    ReleaseFetchError::new(
                        AgentPluginUpdateErrorKind::ReleaseUnavailable,
                        "no compatible stable plugin release is published in the release index",
                    )
                })
            });
            return ResolvedRelease {
                stale: source.failure.is_some() && release.is_some(),
                release,
                refreshed: None,
                from_cache: source.from_cache,
                failure,
            };
        }
    }
    resolve_release(client, api_base, repository, remembered, fresh_ttl).await
}

pub(super) async fn public_release_source(
    client: &reqwest::Client,
    cache_path: &Path,
) -> StaticReleaseSource {
    load_static_release_source(
        client,
        cache_path,
        PLUGIN_RELEASE_INDEX_URL,
        PLUGIN_UPDATE_FRESH_TTL,
    )
    .await
}
