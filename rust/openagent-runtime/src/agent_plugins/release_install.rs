//! First installation follows the same compatible release subscription as updates.

use super::*;

pub(crate) fn is_release_repository(source: &str) -> bool {
    github_repository_path(source).is_some()
}

pub(crate) async fn install_repository_plugin(
    id: String,
    repository: String,
    roots: AgentPluginRoots,
    progress: PluginInstallReporter,
) -> Result<AgentPluginSummary, String> {
    if !is_plugin_name(&id) {
        return Err("invalid Agent Plugin id".into());
    }
    progress(&id, PluginInstallStage::Preparing);
    let repository = github_repository_path(&repository)
        .ok_or("repository is not a supported GitHub URL")?
        .to_ascii_lowercase();
    let client = reqwest::Client::builder()
        .timeout(PLUGIN_UPDATE_REQUEST_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let source = public_release_source(&client, &roots.cache).await;
    let remembered = load_update_cache(&roots.cache);
    let resolved = resolve_plugin_release(
        &client,
        GITHUB_API_BASE,
        &repository,
        remembered.entries.get(&repository),
        PLUGIN_UPDATE_FRESH_TTL,
        Some(&source),
    )
    .await;
    let release = installable_release(resolved)?;
    let asset = select_plugin_asset(&release)
        .ok_or("latest compatible release has no verified plugin archive")?;
    progress(&id, PluginInstallStage::Downloading);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let bytes = updates::download_plugin_asset(&client, &asset).await?;
    progress(&id, PluginInstallStage::Validating);
    let data = roots.data.clone();
    let expected_id = id.clone();
    let package = tokio::task::spawn_blocking(move || {
        let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
        extract_plugin_archive(&bytes, &asset.name, staging.path())?;
        let package = find_extracted_package(staging.path())?;
        validate_release_package(
            &package,
            &data,
            &expected_id,
            &repository,
            &release.tag_name,
        )?;
        Ok::<_, String>((staging, package))
    })
    .await
    .map_err(|error| error.to_string())??;
    // Keep staging alive through the common atomic installer. Release installs
    // never acquire a local-source association to this temporary directory.
    install_plugin_with_progress(package.1, roots.packages, roots.data, progress).await
}

pub(super) fn installable_release(
    resolved: ResolvedRelease,
) -> Result<GitHubLatestRelease, String> {
    if resolved.stale || resolved.failure.is_some() {
        return Err(resolved
            .failure
            .map(|error| error.message)
            .unwrap_or_else(|| "plugin release metadata is stale".into()));
    }
    resolved
        .release
        .ok_or_else(|| "no compatible published plugin release is available".into())
}

pub(super) fn validate_release_package(
    package: &Path,
    data: &Path,
    id: &str,
    repository: &str,
    tag: &str,
) -> Result<(), String> {
    let validated = load_one(package, data).summary;
    if let Some(error) = validated.error {
        return Err(error);
    }
    if validated.id != id || validated.name != id {
        return Err("plugin manifest name does not match the catalog entry".into());
    }
    if validated
        .repository
        .as_deref()
        .and_then(github_repository_path)
        .map(|path| path.to_ascii_lowercase())
        .as_deref()
        != Some(repository)
    {
        return Err("plugin manifest repository does not match its subscription".into());
    }
    if plugin_release_version(validated.version.as_deref().unwrap_or_default())
        != plugin_release_version(tag)
    {
        return Err("plugin manifest version does not match its release tag".into());
    }
    Ok(())
}
