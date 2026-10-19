//! releases ownership for installed Agent Plugins.

use super::*;

pub(super) fn select_plugin_asset(release: &GitHubLatestRelease) -> Option<SelectedPluginAsset> {
    release
        .assets
        .iter()
        .filter(|asset| {
            let name = asset.name.to_ascii_lowercase();
            (name.ends_with(".zip") || name.ends_with(".tar.gz") || name.ends_with(".tgz"))
                && asset
                    .browser_download_url
                    .starts_with("https://github.com/")
                && asset.digest.as_deref().is_some_and(|digest| {
                    digest.strip_prefix("sha256:").is_some_and(|value| {
                        value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
                    })
                })
        })
        .min_by_key(|asset| asset.name.len())
        .map(|asset| SelectedPluginAsset {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            digest: asset.digest.clone().unwrap(),
        })
}

/// Classify a non-success response using the rate-limit headers.
pub(super) fn classify_github_failure(
    status: reqwest::StatusCode,
    remaining: Option<&str>,
    reset: Option<&str>,
    retry_after: Option<&str>,
) -> ReleaseFetchError {
    let rate_limit_reset = reset.and_then(|value| value.trim().parse::<u64>().ok());
    let exhausted = remaining.is_some_and(|value| value.trim() == "0");
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN && (exhausted || retry_after.is_some()))
    {
        let mut error = ReleaseFetchError::new(
            AgentPluginUpdateErrorKind::RateLimited,
            "GitHub rate limit reached (anonymous requests allow 60 per hour per IP address)",
        );
        error.rate_limit_reset = rate_limit_reset;
        return error;
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return ReleaseFetchError::new(
            AgentPluginUpdateErrorKind::ReleaseUnavailable,
            "GitHub has no readable release for this repository (404 Not Found)",
        );
    }
    ReleaseFetchError::new(
        AgentPluginUpdateErrorKind::NetworkFailed,
        format!("GitHub update check failed: HTTP {status}"),
    )
}

/// Read the release metadata for one repository.
///
/// `etag` is the validator remembered from the previous successful fetch, so an
/// unchanged repository answers `304 Not Modified` and its stored bytes are
/// reused. All metadata is public and this request intentionally carries no
/// user credentials.
pub(super) async fn fetch_latest_release(
    client: &reqwest::Client,
    api_base: &str,
    repository_path: &str,
    etag: Option<&str>,
) -> Result<ReleaseFetch, ReleaseFetchError> {
    let endpoint = format!("{api_base}/repos/{repository_path}/releases/latest");
    let mut request = client
        .get(endpoint)
        .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json");
    if let Some(etag) = etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request.send().await.map_err(|error| {
        ReleaseFetchError::new(
            AgentPluginUpdateErrorKind::NetworkFailed,
            format!("GitHub update check failed: {error}"),
        )
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ReleaseFetch::NotModified);
    }
    if !status.is_success() {
        let headers = response.headers();
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        return Err(classify_github_failure(
            status,
            header("x-ratelimit-remaining"),
            header("x-ratelimit-reset"),
            header("retry-after"),
        ));
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut release = response
        .json::<GitHubLatestRelease>()
        .await
        .map_err(|error| {
            ReleaseFetchError::new(
                AgentPluginUpdateErrorKind::NetworkFailed,
                format!("invalid GitHub release response: {error}"),
            )
        })?;
    // Publisher metadata lets an older Runtime skip an incompatible latest
    // release without downloading or executing it. Legacy releases are still
    // validated from their complete manifest before activation.
    if !release_supports_plugin_protocol(&release) {
        let releases = client
            .get(format!(
                "{api_base}/repos/{repository_path}/releases?per_page=100"
            ))
            .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
            .send()
            .await
            .map_err(|error| {
                ReleaseFetchError::new(AgentPluginUpdateErrorKind::NetworkFailed, error.to_string())
            })?
            .error_for_status()
            .map_err(|error| {
                ReleaseFetchError::new(AgentPluginUpdateErrorKind::NetworkFailed, error.to_string())
            })?
            .json::<Vec<Value>>()
            .await
            .map_err(|error| {
                ReleaseFetchError::new(AgentPluginUpdateErrorKind::NetworkFailed, error.to_string())
            })?;
        release = releases
            .into_iter()
            .filter(|value| {
                value.get("draft").and_then(Value::as_bool) == Some(false)
                    && value.get("prerelease").and_then(Value::as_bool) == Some(false)
            })
            .filter_map(|value| serde_json::from_value::<GitHubLatestRelease>(value).ok())
            .filter(release_supports_plugin_protocol)
            .reduce(|selected, candidate| {
                if version_is_newer(&selected.tag_name, &candidate.tag_name) {
                    candidate
                } else {
                    selected
                }
            })
            .ok_or_else(|| {
                ReleaseFetchError::new(
                    AgentPluginUpdateErrorKind::ReleaseUnavailable,
                    "no compatible plugin release was found in the latest 100 releases",
                )
            })?;
        // The latest endpoint's ETag must not cache a fallback indefinitely.
        return Ok(ReleaseFetch::Modified {
            release,
            etag: None,
        });
    }
    Ok(ReleaseFetch::Modified { release, etag })
}

pub(super) fn release_supports_plugin_protocol(release: &GitHubLatestRelease) -> bool {
    let Some(body) = release.body.as_deref() else {
        return openagent_protocol::PLUGIN_PROTOCOL_VERSION == 1;
    };
    let Some(metadata) = body
        .split_once("<!-- openagent-plugin ")
        .map(|(_, tail)| tail)
    else {
        return openagent_protocol::PLUGIN_PROTOCOL_VERSION == 1;
    };
    let Some((metadata, _)) = metadata.split_once(" -->") else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(metadata) else {
        return false;
    };
    let declaration = serde_json::json!({"extensions":{"openagent":{"compatibility":{
        "plugin_protocol": value.get("plugin_protocol"),
        "features": value.get("features").cloned().unwrap_or_else(|| serde_json::json!([]))
    }}}});
    crate::plugin_compatibility::declared_compatibility(&declaration)
        .is_ok_and(|compatibility| compatibility.check().is_ok())
}

pub(super) fn github_repository_path(repository: &str) -> Option<String> {
    let url = reqwest::Url::parse(repository).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return None;
    }
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?.trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || segments.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

pub(super) fn version_parts(value: &str) -> Vec<u64> {
    value
        .trim_start_matches(['v', 'V'])
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Whether `latest` outranks `current` under SemVer precedence.
///
/// Comparing numeric components alone reports a prerelease as newer than the
/// release it precedes, so `1.0.0-beta.1` would be offered as an update to
/// `1.0.0` and accepted by the updater. A release outranks its own prerelease,
/// prerelease identifiers compare numerically then ASCII-lexically, and build
/// metadata is ignored. `Version`'s own `Ord` compares build metadata, so the
/// comparison goes through `cmp_precedence` to match the specification.
///
/// The plugin format leaves `version` free-form, so a value that is not SemVer
/// keeps the numeric-component comparison rather than being rejected or
/// silently treated as older.
pub(super) fn version_is_newer(current: &str, latest: &str) -> bool {
    if let (Ok(current), Ok(latest)) = (
        semver::Version::parse(plugin_release_version(current)),
        semver::Version::parse(plugin_release_version(latest)),
    ) {
        return latest.cmp_precedence(&current) == std::cmp::Ordering::Greater;
    }
    let mut current_parts = version_parts(current);
    let mut latest_parts = version_parts(latest);
    let width = current_parts.len().max(latest_parts.len());
    current_parts.resize(width, 0);
    latest_parts.resize(width, 0);
    latest_parts > current_parts
}

pub(super) fn plugin_release_version(value: &str) -> &str {
    value
        .strip_prefix("plugin-v")
        .unwrap_or(value)
        .trim_start_matches(['v', 'V'])
}
