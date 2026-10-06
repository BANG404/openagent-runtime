//! sources ownership for installed Agent Plugins.

use super::*;

pub(super) fn marketplace_archive_name(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let path = parsed.path();
    let lower = path.to_ascii_lowercase();
    [".zip", ".tar.gz", ".tgz"]
        .iter()
        .find(|suffix| lower.ends_with(**suffix))
        .map(|suffix| {
            let name = path
                .rsplit('/')
                .next()
                .filter(|value| !value.is_empty())
                .unwrap_or("plugin.archive");
            if name.to_ascii_lowercase().ends_with(suffix) {
                name.to_string()
            } else {
                format!("plugin{suffix}")
            }
        })
}

pub(super) async fn download_marketplace_archive(
    client: &reqwest::Client,
    url: &str,
    name: &str,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "OpenAgent-AgentPlugin/1.0")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("Marketplace source download failed: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MARKETPLACE_DOWNLOAD_BYTES as u64)
    {
        return Err("Marketplace source exceeds the 50 MiB download limit".to_string());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read Marketplace source: {error}"))?;
    if bytes.len() > MAX_MARKETPLACE_DOWNLOAD_BYTES {
        return Err("Marketplace source exceeds the 50 MiB download limit".to_string());
    }
    if bytes.is_empty() {
        return Err(format!("Marketplace source '{name}' is empty"));
    }
    Ok(bytes.to_vec())
}

pub(super) fn git_selector_is_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|character| character.is_ascii_hexdigit())
}

pub(super) fn validate_git_selector(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || value.starts_with('-')
        || value.contains("..")
        || value.contains("@{")
        || value.chars().any(char::is_control)
    {
        return Err("Marketplace Git ref is invalid".to_string());
    }
    Ok(())
}

pub(super) fn marketplace_git_command() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

pub(super) async fn clone_marketplace_repository(
    url: &str,
    reference: Option<&str>,
    root: &Path,
) -> Result<PathBuf, String> {
    let repository = root.join("repository");
    let mut command = marketplace_git_command();
    command
        .arg("-c")
        .arg("protocol.file.allow=never")
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg("--no-tags")
        .arg("--single-branch");
    if let Some(reference) = reference.filter(|value| !git_selector_is_sha(value)) {
        command.arg("--branch").arg(reference);
    }
    command.arg(url).arg(&repository);
    let output = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "Marketplace Git clone timed out".to_string())?
        .map_err(|error| format!("failed to start Git for Marketplace source: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Marketplace Git clone failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if let Some(reference) = reference.filter(|value| git_selector_is_sha(value)) {
        let fetch = marketplace_git_command()
            .arg("-c")
            .arg("protocol.file.allow=never")
            .arg("-C")
            .arg(&repository)
            .arg("fetch")
            .arg("--depth")
            .arg("1")
            .arg("origin")
            .arg(reference)
            .output();
        let fetch = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, fetch)
            .await
            .map_err(|_| "Marketplace Git ref fetch timed out".to_string())?
            .map_err(|error| format!("failed to fetch Marketplace Git ref: {error}"))?;
        if !fetch.status.success() {
            return Err(format!(
                "Marketplace Git ref fetch failed: {}",
                String::from_utf8_lossy(&fetch.stderr).trim()
            ));
        }
        let checkout = marketplace_git_command()
            .arg("-C")
            .arg(&repository)
            .arg("checkout")
            .arg("--detach")
            .arg("FETCH_HEAD")
            .output();
        let checkout = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, checkout)
            .await
            .map_err(|_| "Marketplace Git checkout timed out".to_string())?
            .map_err(|error| format!("failed to checkout Marketplace Git ref: {error}"))?;
        if !checkout.status.success() {
            return Err(format!(
                "Marketplace Git checkout failed: {}",
                String::from_utf8_lossy(&checkout.stderr).trim()
            ));
        }
    }
    Ok(repository)
}

pub(super) async fn materialize_npm_marketplace_source(
    source: &AgentPluginMarketplaceSource,
    root: &Path,
) -> Result<PathBuf, String> {
    let package = source
        .package
        .as_deref()
        .filter(|value| {
            !value.trim().is_empty()
                && value.len() <= 214
                && !value
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
        })
        .ok_or_else(|| "npm Marketplace source has an invalid package name".to_string())?;
    let selector = source
        .version
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|version| format!("{package}@{version}"))
        .unwrap_or_else(|| package.to_string());
    let destination = root.join("npm");
    std::fs::create_dir_all(&destination)
        .map_err(|error| format!("failed to create npm staging directory: {error}"))?;
    let mut command = Command::new("npm");
    command
        .arg("pack")
        .arg("--ignore-scripts")
        .arg("--json")
        .arg("--pack-destination")
        .arg(&destination);
    if let Some(registry) = source.registry.as_deref() {
        command.arg("--registry").arg(registry);
    }
    command.arg(selector);
    command.env("npm_config_ignore_scripts", "true");
    let output = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "npm Marketplace install timed out".to_string())?
        .map_err(|error| format!("failed to start npm for Marketplace source: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "npm Marketplace install failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        format!(
            "npm returned invalid package metadata: {error}: {}",
            String::from_utf8_lossy(&output.stdout).trim()
        )
    })?;
    let filename = value
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| entry.get("filename"))
        .and_then(Value::as_str)
        .ok_or_else(|| "npm did not report a packed plugin archive".to_string())?;
    let archive = destination.join(filename);
    let resolved = std::fs::canonicalize(&archive)
        .map_err(|error| format!("npm package archive is unavailable: {error}"))?;
    if resolved.parent() != Some(destination.as_path()) || !resolved.is_file() {
        return Err("npm package archive escaped its staging directory".to_string());
    }
    let bytes = std::fs::read(&resolved)
        .map_err(|error| format!("failed to read npm package archive: {error}"))?;
    let extracted = root.join("npm-extracted");
    extract_plugin_archive(&bytes, filename, &extracted)?;
    find_extracted_package(&extracted)
}

pub(super) async fn materialize_marketplace_source(
    source: &AgentPluginMarketplaceSource,
) -> Result<(tempfile::TempDir, PathBuf), String> {
    let root = tempfile::tempdir()
        .map_err(|error| format!("failed to create Marketplace staging directory: {error}"))?;
    let client = reqwest::Client::builder()
        .timeout(MARKETPLACE_COMMAND_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("failed to build Marketplace HTTP client: {error}"))?;
    let package = match source.kind.as_str() {
        "url" => {
            let url = source
                .url
                .as_deref()
                .ok_or_else(|| "url Marketplace source is missing a URL".to_string())?;
            if let Some(name) = marketplace_archive_name(url) {
                let bytes = download_marketplace_archive(&client, url, &name).await?;
                let extracted = root.path().join("url-extracted");
                extract_plugin_archive(&bytes, &name, &extracted)?;
                find_extracted_package(&extracted)?
            } else {
                clone_marketplace_repository(url, source.reference.as_deref(), root.path()).await?
            }
        }
        "git-subdir" => {
            let url = source
                .url
                .as_deref()
                .ok_or_else(|| "git-subdir Marketplace source is missing a URL".to_string())?;
            let repository =
                clone_marketplace_repository(url, source.reference.as_deref(), root.path()).await?;
            let relative = source
                .path
                .as_deref()
                .ok_or_else(|| "git-subdir Marketplace source is missing a path".to_string())?;
            let relative = relative.strip_prefix("./").unwrap_or(relative);
            let candidate = repository.join(relative);
            let resolved = contained_existing(&repository, &candidate)?;
            if !resolved.is_dir() {
                return Err("git-subdir Marketplace source path is not a directory".to_string());
            }
            resolved
        }
        "npm" => materialize_npm_marketplace_source(source, root.path()).await?,
        other => return Err(format!("unsupported Marketplace source '{other}'")),
    };
    Ok((root, package))
}
