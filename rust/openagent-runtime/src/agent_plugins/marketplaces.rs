//! marketplaces ownership for installed Agent Plugins.

use super::*;

pub(super) fn marketplace_source_from_value(
    value: &Value,
    entry_name: &str,
    warnings: &mut Vec<String>,
) -> Result<AgentPluginMarketplaceSource, String> {
    let (kind, object) = match value {
        Value::String(path) => {
            if !component_path(path) || !path.starts_with("./") {
                return Err("local source path must start with './' and stay relative".to_string());
            }
            return Ok(AgentPluginMarketplaceSource {
                kind: "local".to_string(),
                path: Some(path.clone()),
                url: None,
                reference: None,
                package: None,
                version: None,
                registry: None,
            });
        }
        Value::Object(object) => {
            let Some(kind) = object.get("source").and_then(Value::as_str) else {
                return Err("source object requires a string 'source' discriminator".to_string());
            };
            (kind, object)
        }
        _ => return Err("source must be a relative path or object".to_string()),
    };

    let allowed = match kind {
        "local" => ["source", "path"].as_slice(),
        "url" => ["source", "url"].as_slice(),
        "git-subdir" => ["source", "url", "path", "ref", "sha"].as_slice(),
        "npm" => ["source", "package", "version", "registry"].as_slice(),
        _ => return Err(format!("unsupported marketplace source '{kind}'")),
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            warnings.push(format!(
                "Marketplace entry '{entry_name}' ignored unknown source field '{key}'"
            ));
        }
    }
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string);
    if matches!(kind, "local" | "git-subdir") {
        let Some(path) = path.as_deref() else {
            return Err(format!("{kind} source requires a path"));
        };
        if !component_path(path) || (kind == "local" && !path.starts_with("./")) {
            return Err(if kind == "local" {
                "local source path must start with './' and stay relative".to_string()
            } else {
                "git-subdir source path must stay relative to the repository".to_string()
            });
        }
    }
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string);
    if matches!(kind, "url" | "git-subdir") {
        let Some(url) = url.as_deref() else {
            return Err(format!("{kind} source requires a URL"));
        };
        let parsed =
            reqwest::Url::parse(url).map_err(|error| format!("invalid source URL: {error}"))?;
        if parsed.scheme() != "https" || parsed.username() != "" || parsed.query().is_some() {
            return Err(
                "marketplace source URL must be HTTPS without credentials or a query".to_string(),
            );
        }
    }
    let package = object
        .get("package")
        .and_then(Value::as_str)
        .map(str::to_string);
    if kind == "npm"
        && package
            .as_deref()
            .is_none_or(|package| package.trim().is_empty())
    {
        return Err("npm source requires a package name".to_string());
    }
    let registry = object
        .get("registry")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(registry) = registry.as_deref() {
        let parsed = reqwest::Url::parse(registry)
            .map_err(|error| format!("invalid npm registry URL: {error}"))?;
        if parsed.scheme() != "https"
            || parsed.username() != ""
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(
                "npm registry must be HTTPS without credentials, query, or fragment".to_string(),
            );
        }
    }
    let reference = object
        .get("ref")
        .or_else(|| object.get("sha"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(reference) = reference.as_deref() {
        validate_git_selector(reference)?;
    }
    Ok(AgentPluginMarketplaceSource {
        kind: kind.to_string(),
        path,
        url,
        reference,
        package,
        version: object
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string),
        registry,
    })
}

pub(super) fn parse_marketplace_file(
    path: &Path,
    installed_ids: &std::collections::HashSet<String>,
) -> AgentPluginMarketplaceSummary {
    let path_string = path.to_string_lossy().into_owned();
    let source = if path_string.contains(".agents") {
        "local".to_string()
    } else {
        "compatibility".to_string()
    };
    let invalid = |error: String| AgentPluginMarketplaceSummary {
        name: path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("marketplace")
            .to_string(),
        display_name: None,
        path: path_string.clone(),
        source: source.clone(),
        plugins: Vec::new(),
        warnings: Vec::new(),
        error: Some(error),
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) if bytes.len() <= MARKETPLACE_MAX_BYTES => bytes,
        Ok(_) => return invalid("marketplace.json exceeds the 2 MiB limit".to_string()),
        Err(error) => return invalid(format!("failed to read marketplace.json: {error}")),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return invalid(format!("invalid marketplace JSON: {error}")),
    };
    let Some(object) = value.as_object() else {
        return invalid("marketplace root must be an object".to_string());
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return invalid("marketplace requires a string 'name'".to_string());
    };
    if !is_plugin_name(name) {
        return invalid("marketplace name must use the plugin identifier format".to_string());
    }
    let mut warnings = Vec::new();
    let display_name = object
        .get("interface")
        .and_then(Value::as_object)
        .and_then(|interface| interface.get("displayName"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let entries = match object.get("plugins").and_then(Value::as_array) {
        Some(entries) => entries,
        None => return invalid("marketplace requires a 'plugins' array".to_string()),
    };
    let marketplace_root = path
        .parent()
        .and_then(|root| std::fs::canonicalize(root).ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut plugins = Vec::new();
    let mut names = BTreeSet::new();
    for (index, value) in entries.iter().enumerate() {
        let Some(entry) = value.as_object() else {
            warnings.push(format!(
                "Skipped marketplace plugin {index}: entry must be an object"
            ));
            continue;
        };
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_plugin_name(name) || !names.insert(name.to_string()) {
            warnings.push(format!(
                "Skipped marketplace plugin {index}: invalid or duplicate name"
            ));
            continue;
        }
        let display_name = entry
            .get("interface")
            .and_then(Value::as_object)
            .and_then(|interface| interface.get("displayName"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let category = entry
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut entry_warnings = Vec::new();
        let source = match entry.get("source") {
            Some(value) => match marketplace_source_from_value(value, name, &mut entry_warnings) {
                Ok(source) => source,
                Err(error) => {
                    plugins.push(AgentPluginMarketplaceEntry {
                        name: name.to_string(),
                        display_name,
                        category,
                        installation: "AVAILABLE".to_string(),
                        authentication: "ON_INSTALL".to_string(),
                        products: Vec::new(),
                        source: AgentPluginMarketplaceSource {
                            kind: "invalid".to_string(),
                            path: None,
                            url: None,
                            reference: None,
                            package: None,
                            version: None,
                            registry: None,
                        },
                        installed: installed_ids.contains(name),
                        error: Some(error),
                    });
                    warnings.extend(entry_warnings);
                    continue;
                }
            },
            None => {
                plugins.push(AgentPluginMarketplaceEntry {
                    name: name.to_string(),
                    display_name,
                    category,
                    installation: "AVAILABLE".to_string(),
                    authentication: "ON_INSTALL".to_string(),
                    products: Vec::new(),
                    source: AgentPluginMarketplaceSource {
                        kind: "invalid".to_string(),
                        path: None,
                        url: None,
                        reference: None,
                        package: None,
                        version: None,
                        registry: None,
                    },
                    installed: installed_ids.contains(name),
                    error: Some("plugin entry requires a source".to_string()),
                });
                continue;
            }
        };
        let policy = entry.get("policy").and_then(Value::as_object);
        let installation = policy
            .and_then(|policy| policy.get("installation"))
            .and_then(Value::as_str)
            .unwrap_or("AVAILABLE")
            .to_string();
        let authentication = policy
            .and_then(|policy| policy.get("authentication"))
            .and_then(Value::as_str)
            .unwrap_or("ON_INSTALL")
            .to_string();
        let products = match policy.and_then(|policy| policy.get("products")) {
            None => Vec::new(),
            Some(Value::Array(values)) => values
                .iter()
                .filter_map(|value| match value.as_str() {
                    Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                    Some(_) => None,
                    None => {
                        entry_warnings.push(
                            "Marketplace policy products must contain only strings".to_string(),
                        );
                        None
                    }
                })
                .collect(),
            Some(_) => {
                entry_warnings
                    .push("Marketplace policy 'products' must be an array of strings".to_string());
                Vec::new()
            }
        };
        let error = if !matches!(
            installation.as_str(),
            "AVAILABLE" | "INSTALLED_BY_DEFAULT" | "NOT_AVAILABLE"
        ) {
            Some(
                "policy.installation must be AVAILABLE, INSTALLED_BY_DEFAULT, or NOT_AVAILABLE"
                    .to_string(),
            )
        } else if !matches!(
            authentication.as_str(),
            "ON_INSTALL" | "ON_USE" | "ON_FIRST_USE"
        ) {
            Some("policy.authentication must be ON_INSTALL or ON_USE".to_string())
        } else if !products.is_empty()
            && !products
                .iter()
                .any(|product| product.eq_ignore_ascii_case("CODEX"))
        {
            Some("Marketplace policy excludes the CODEX product".to_string())
        } else if source.kind == "local" {
            match source.path.as_deref() {
                Some(relative) => {
                    let candidate = marketplace_root.join(relative);
                    match contained_existing(&marketplace_root, &candidate) {
                        Ok(resolved)
                            if resolved.is_dir() && resolved.join("plugin.json").is_file() =>
                        {
                            None
                        }
                        Ok(_) => Some("local plugin source must contain plugin.json".to_string()),
                        Err(error) => Some(format!("local plugin source is unavailable: {error}")),
                    }
                }
                None => Some("local source requires a path".to_string()),
            }
        } else {
            None
        };
        warnings.extend(entry_warnings);
        plugins.push(AgentPluginMarketplaceEntry {
            name: name.to_string(),
            display_name,
            category,
            installation,
            authentication,
            products,
            source,
            installed: installed_ids.contains(name),
            error,
        });
    }
    AgentPluginMarketplaceSummary {
        name: name.to_string(),
        display_name,
        path: path_string,
        source,
        plugins,
        warnings,
        error: None,
    }
}

/// Discover repo and personal marketplaces using the paths specified by the
/// OpenAI plugin packaging contract. Invalid catalogs are returned with an
/// error so one broken source cannot hide valid marketplaces.
pub async fn discover_agent_plugin_marketplaces(
    workspace: Option<&Path>,
    home: Option<&Path>,
    packages_root: &Path,
    data_root: &Path,
) -> Vec<AgentPluginMarketplaceSummary> {
    let workspace = workspace.map(Path::to_path_buf);
    let home = home.map(Path::to_path_buf);
    let packages_root = packages_root.to_path_buf();
    let data_root = data_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut candidates = Vec::new();
        if let Some(workspace) = workspace {
            candidates.push(workspace.join(".agents/plugins/marketplace.json"));
            candidates.push(workspace.join(".claude-plugin/marketplace.json"));
        }
        if let Some(home) = home {
            candidates.push(home.join(".agents/plugins/marketplace.json"));
        }
        let installed_ids = load_all_blocking(&packages_root, &data_root)
            .into_iter()
            .map(|plugin| plugin.summary.id)
            .collect::<std::collections::HashSet<_>>();
        let mut seen = BTreeSet::new();
        candidates
            .into_iter()
            .filter_map(|candidate| {
                let resolved = std::fs::canonicalize(&candidate).ok()?;
                if !seen.insert(resolved.clone()) {
                    return None;
                }
                Some(parse_marketplace_file(&resolved, &installed_ids))
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Install one source from a discovered marketplace. Every source is staged
/// and then passed through the same manifest validation and atomic local
/// activation path used by direct plugin installs.
pub async fn install_marketplace_plugin(
    marketplace_path: PathBuf,
    plugin_name: String,
    packages_root: PathBuf,
    data_root: PathBuf,
) -> Result<AgentPluginSummary, String> {
    install_marketplace_plugin_with_progress(
        marketplace_path,
        plugin_name,
        packages_root,
        data_root,
        std::sync::Arc::new(|_, _| {}),
    )
    .await
}

pub async fn install_marketplace_plugin_with_progress(
    marketplace_path: PathBuf,
    plugin_name: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    progress: PluginInstallReporter,
) -> Result<AgentPluginSummary, String> {
    progress(&plugin_name, PluginInstallStage::Preparing);
    if !is_plugin_name(&plugin_name) {
        return Err("invalid marketplace plugin name".to_string());
    }
    let marketplace_root = marketplace_path
        .parent()
        .ok_or_else(|| "marketplace path has no parent".to_string())?
        .to_path_buf();
    let marketplace_root = std::fs::canonicalize(&marketplace_root)
        .map_err(|error| format!("failed to resolve marketplace root: {error}"))?;
    let installed_ids = load_installed_plugins(&packages_root, &data_root)
        .await
        .into_iter()
        .map(|plugin| plugin.summary.id)
        .collect::<std::collections::HashSet<_>>();
    if installed_ids.contains(&plugin_name) {
        return Err(format!("Agent Plugin '{plugin_name}' is already installed"));
    }
    let marketplace = parse_marketplace_file(&marketplace_path, &installed_ids);
    if let Some(error) = marketplace.error {
        return Err(error);
    }
    let entry = marketplace
        .plugins
        .into_iter()
        .find(|entry| entry.name == plugin_name)
        .ok_or_else(|| format!("Marketplace does not contain plugin '{plugin_name}'"))?;
    if let Some(error) = entry.error {
        return Err(error);
    }
    if entry.installation == "NOT_AVAILABLE" {
        return Err("Marketplace policy marks this plugin as unavailable".to_string());
    }
    let mut staging_guard = None;
    let source = if entry.source.kind == "local" {
        let relative = entry
            .source
            .path
            .ok_or_else(|| "local marketplace source is missing path".to_string())?;
        let source = contained_existing(&marketplace_root, &marketplace_root.join(relative))?;
        if !source.is_dir() {
            return Err("marketplace plugin source is not a directory".to_string());
        }
        source
    } else {
        progress(&plugin_name, PluginInstallStage::Downloading);
        let (staging, source) = materialize_marketplace_source(&entry.source).await?;
        staging_guard = Some(staging);
        source
    };
    progress(&plugin_name, PluginInstallStage::Validating);
    let validated = load_one(&source, &data_root);
    if let Some(error) = validated.summary.error {
        return Err(error);
    }
    if validated.summary.name != plugin_name {
        return Err(format!(
            "Marketplace plugin manifest name '{}' does not match entry '{plugin_name}'",
            validated.summary.name
        ));
    }
    let local_source =
        (entry.source.kind == "local").then(|| source.to_string_lossy().into_owned());
    let result =
        install_plugin_with_progress(source, packages_root.clone(), data_root.clone(), progress)
            .await;
    if let (Ok(summary), Some(source)) = (&result, local_source) {
        save_local_plugin_source(
            &data_root,
            &summary.id,
            &LocalPluginSource {
                version: 1,
                source,
                digest: local_plugin_digest(&packages_root.join(&summary.id))?,
            },
        )?;
    }
    drop(staging_guard);
    result
}
