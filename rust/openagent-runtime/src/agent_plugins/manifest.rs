//! manifest ownership for installed Agent Plugins.

use super::*;

pub(super) fn validate_manifest(root: &Path) -> Result<Manifest, String> {
    let root = std::fs::canonicalize(root)
        .map_err(|error| format!("failed to resolve plugin root: {error}"))?;
    let portable_manifest = root.join("plugin.json");
    let legacy_manifest = root.join(".codex-plugin").join("plugin.json");
    let (manifest_path, manifest_is_root) = if portable_manifest.exists() {
        (portable_manifest, true)
    } else if legacy_manifest.exists() {
        (legacy_manifest, false)
    } else {
        return Err(
            "plugin package is missing plugin.json or .codex-plugin/plugin.json".to_string(),
        );
    };
    let resolved_manifest = std::fs::canonicalize(&manifest_path)
        .map_err(|error| format!("plugin manifest is missing or unreadable: {error}"))?;
    if !resolved_manifest.starts_with(&root) {
        return Err("plugin.json resolves outside the plugin root".to_string());
    }
    if !std::fs::metadata(&resolved_manifest)
        .map_err(|error| format!("failed to inspect plugin manifest: {error}"))?
        .is_file()
    {
        return Err("plugin.json must be a regular file".to_string());
    }
    let value: Value = serde_json::from_slice(
        &std::fs::read(&resolved_manifest)
            .map_err(|error| format!("failed to read plugin manifest: {error}"))?,
    )
    .map_err(|error| format!("plugin manifest is not valid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "plugin manifest must contain a JSON object".to_string())?;
    let compatibility = crate::plugin_compatibility::declared_compatibility(&value)?;
    // OpenAI also publishes legacy root manifests without an Agent Plugins
    // schema. A schema-bearing root manifest remains the portable format.
    let is_portable = manifest_is_root && object.get("$schema").is_some();
    if is_portable {
        let schema = string_field(object, "$schema")?
            .ok_or_else(|| "plugin.json is missing required '$schema'".to_string())?;
        if schema != PLUGIN_SCHEMA_1_0 {
            return Err(format!("unsupported Agent Plugins schema: {schema}"));
        }
    }
    let name = string_field(object, "name")?
        .ok_or_else(|| "plugin.json is missing required 'name'".to_string())?;
    if !is_plugin_name(&name) {
        return Err("plugin name must follow the Agent Plugins 1.0 naming rules".to_string());
    }

    for key in [
        "version",
        "description",
        "homepage",
        "repository",
        "license",
    ] {
        string_field(object, key)?;
    }
    if let Some(author) = object.get("author") {
        let author = author
            .as_object()
            .ok_or_else(|| "plugin.json field 'author' must be an object".to_string())?;
        if author
            .keys()
            .any(|key| !matches!(key.as_str(), "name" | "email" | "url"))
            || author.values().any(|value| !value.is_string())
        {
            return Err("plugin.json field 'author' contains an invalid member".to_string());
        }
    }
    if let Some(keywords) = object.get("keywords") {
        let keywords = keywords
            .as_array()
            .ok_or_else(|| "plugin.json field 'keywords' must be an array".to_string())?;
        if keywords.iter().any(|value| !value.is_string()) {
            return Err("plugin.json field 'keywords' must contain only strings".to_string());
        }
    }

    let mut warnings = object
        .keys()
        .filter(|key| {
            if is_portable {
                !MANIFEST_FIELDS.contains(&key.as_str())
            } else {
                !matches!(
                    key.as_str(),
                    "name"
                        | "version"
                        | "description"
                        | "author"
                        | "homepage"
                        | "repository"
                        | "license"
                        | "keywords"
                        | "skills"
                        | "apps"
                        | "mcpServers"
                        | "interface"
                        | "hooks"
                )
            }
        })
        .map(|key| format!("Ignored unknown plugin.json field '{key}'"))
        .collect::<Vec<_>>();
    if object
        .get("extensions")
        .is_some_and(|extensions| !extensions.is_object())
    {
        warnings.push("Ignored non-object plugin.json field 'extensions'".to_string());
    }

    let mut extension_warnings = Vec::new();
    let OpenAgentExtensions {
        ui_components,
        capabilities,
        commands,
        message_policies,
        sidebar_views,
        mut automation_hooks,
        daemon,
    } = parse_openagent_extensions(object, &name, &mut extension_warnings);
    warnings.extend(extension_warnings);
    let openai_inline = object
        .get("extensions")
        .and_then(Value::as_object)
        .and_then(|extensions| extensions.get("com.openai"));
    let legacy_overlay = if is_portable {
        let overlay_path = root.join(".codex-plugin").join("plugin.json");
        if openai_inline.is_none() && overlay_path.is_file() {
            std::fs::read(&overlay_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        } else {
            None
        }
    } else {
        Some(Value::Object(object.clone()))
    };
    let openai_value = openai_inline.or_else(|| legacy_overlay.as_ref());
    let openai = parse_openai_extension(openai_value, &root, &mut warnings);
    if let Some(openai) = openai.as_ref() {
        automation_hooks.extend(parse_openai_hooks(
            &root,
            &name,
            openai.hooks.as_deref(),
            &mut warnings,
        ));
    }
    let mcp_file = if root.join("mcp.json").is_file() {
        None
    } else if let Some(value) = legacy_overlay.as_ref() {
        value
            .as_object()
            .and_then(|object| object.get("mcpServers"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else if !is_portable {
        object
            .get("mcpServers")
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    let (plugin_type, theme) = presentation::parse_presentation(&value)?;
    if let Some(theme) = &theme {
        presentation::validate_fonts(&root, &value, theme)?;
    }
    let configuration = configuration::parse(&value)?;
    let conversation_observations = observations::parse(&value, configuration.as_ref())?;
    let model_observations = observations::parse_kind(
        &value,
        configuration.as_ref(),
        "model_observations",
        "model-observations-v1",
    )?;
    Ok(Manifest {
        plugin_type,
        theme,
        category: parse_category(&value)?,
        configuration,
        conversation_observations,
        model_observations,
        ui_components,
        compatibility,
        mcp_tool_mode: value
            .pointer("/extensions/openagent/mcp_tool_mode")
            .map(|mode| parse_mcp_tool_mode(mode, "mcp_tool_mode"))
            .transpose()?
            .unwrap_or(McpToolMode::Direct),
        mcp_tool_modes: parse_mcp_tool_modes(&value)?,
        i18n: crate::plugin_i18n::parse_manifest_i18n(&value)?,
        name,
        version: string_field(object, "version")?,
        description: string_field(object, "description")?,
        repository: string_field(object, "repository")?,
        homepage: string_field(object, "homepage")?,
        license: string_field(object, "license")?,
        author: object
            .get("author")
            .and_then(Value::as_object)
            .map(|author| AgentPluginAuthorSummary {
                name: author
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                email: author
                    .get("email")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                url: author
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }),
        keywords: object
            .get("keywords")
            .and_then(Value::as_array)
            .map(|keywords| {
                keywords
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        warnings,
        capabilities,
        commands,
        message_policies,
        sidebar_views,
        automation_hooks,
        daemon,
        openai,
        mcp_file,
    })
}

pub(super) fn parse_mcp_tool_modes(value: &Value) -> Result<BTreeMap<String, McpToolMode>, String> {
    let Some(modes) = value.pointer("/extensions/openagent/mcp_tool_modes") else {
        return Ok(BTreeMap::new());
    };
    let modes = modes.as_object().ok_or_else(|| {
        "extensions.openagent.mcp_tool_modes must be a server-name object".to_string()
    })?;
    modes
        .iter()
        .map(|(name, mode)| {
            if name.is_empty() {
                return Err("mcp_tool_modes server name must not be empty".to_string());
            }
            let mode = parse_mcp_tool_mode(mode, &format!("mcp_tool_modes.{name}"))?;
            Ok((name.clone(), mode))
        })
        .collect()
}

pub(super) fn parse_mcp_tool_mode(value: &Value, field: &str) -> Result<McpToolMode, String> {
    match value.as_str() {
        Some("direct") => Ok(McpToolMode::Direct),
        Some("relay") => Ok(McpToolMode::Relay),
        _ => Err(format!(
            "extensions.openagent.{field} must be 'direct' or 'relay'"
        )),
    }
}

/// Categories are optional discovery metadata, independent of trust and execution.
fn parse_category(value: &Value) -> Result<Option<String>, String> {
    let Some(category) = value.pointer("/extensions/openagent/category") else {
        return Ok(None);
    };
    match category.as_str() {
        Some(
            category @ ("development" | "productivity" | "communication" | "automation" | "data"
            | "design" | "other"),
        ) => Ok(Some(category.to_string())),
        _ => Err("extensions.openagent.category must be a recognized category ID".to_string()),
    }
}
