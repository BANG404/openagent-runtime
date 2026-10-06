//! openai ownership for installed Agent Plugins.

use super::*;

pub(super) fn optional_string_field(
    object: &Map<String, Value>,
    key: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    match object.get(key) {
        None => None,
        Some(value) => match value.as_str() {
            Some(value) if !value.trim().is_empty() => Some(value.to_string()),
            Some(_) => None,
            None => {
                warnings.push(format!(
                    "Ignored OpenAI plugin field '{key}': expected a string"
                ));
                None
            }
        },
    }
}

pub(super) fn optional_string_array(
    object: &Map<String, Value>,
    key: &str,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    match object.get(key) {
        None => Vec::new(),
        Some(value) => match value.as_array() {
            Some(values) => values
                .iter()
                .filter_map(|value| match value.as_str() {
                    Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                    Some(_) => None,
                    None => {
                        warnings.push(format!(
                            "Ignored non-string value in OpenAI plugin field '{key}'"
                        ));
                        None
                    }
                })
                .collect(),
            None => {
                warnings.push(format!(
                    "Ignored OpenAI plugin field '{key}': expected an array"
                ));
                Vec::new()
            }
        },
    }
}

pub(super) fn openai_path_field(
    value: Option<&String>,
    root: &Path,
    field: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let Some(value) = value else { return None };
    if !component_path(value) || !value.starts_with("./") {
        warnings.push(format!("Ignored OpenAI plugin field '{field}': path must start with './' and stay inside the package"));
        return None;
    }
    if !contained_file(root, &root.join(value)) && !root.join(value).is_file() {
        warnings.push(format!("Ignored OpenAI plugin field '{field}': referenced asset is missing or outside the package"));
        return None;
    }
    Some(value.clone())
}

pub(super) fn parse_openai_extension(
    value: Option<&Value>,
    root: &Path,
    warnings: &mut Vec<String>,
) -> Option<AgentPluginOpenAiSummary> {
    let Some(value) = value else { return None };
    let Some(object) = value.as_object() else {
        warnings.push("Ignored non-object OpenAI plugin extension".to_string());
        return None;
    };
    let interface = match object.get("interface") {
        None => Map::new(),
        Some(value) => match value.as_object() {
            Some(value) => value.clone(),
            None => {
                warnings.push("Ignored non-object OpenAI plugin field 'interface'".to_string());
                Map::new()
            }
        },
    };
    let mut unknown = object
        .keys()
        .filter(|key| !matches!(key.as_str(), "apps" | "hooks" | "interface"))
        .cloned()
        .collect::<Vec<_>>();
    unknown.sort();
    for key in unknown {
        warnings.push(format!("Ignored unknown OpenAI plugin field '{key}'"));
    }
    let display_name = optional_string_field(&interface, "displayName", warnings);
    let short_description = optional_string_field(&interface, "shortDescription", warnings);
    let long_description = optional_string_field(&interface, "longDescription", warnings);
    let developer_name = optional_string_field(&interface, "developerName", warnings);
    let category = optional_string_field(&interface, "category", warnings);
    let capabilities = optional_string_array(&interface, "capabilities", warnings);
    let website_url = optional_string_field(&interface, "websiteURL", warnings);
    let privacy_policy_url = optional_string_field(&interface, "privacyPolicyURL", warnings);
    let terms_of_service_url = optional_string_field(&interface, "termsOfServiceURL", warnings);
    let default_prompt = optional_string_array(&interface, "defaultPrompt", warnings);
    let brand_color = optional_string_field(&interface, "brandColor", warnings);
    let composer_icon = openai_path_field(
        optional_string_field(&interface, "composerIcon", warnings).as_ref(),
        root,
        "interface.composerIcon",
        warnings,
    );
    let logo = openai_path_field(
        optional_string_field(&interface, "logo", warnings).as_ref(),
        root,
        "interface.logo",
        warnings,
    );
    let logo_dark = openai_path_field(
        optional_string_field(&interface, "logoDark", warnings).as_ref(),
        root,
        "interface.logoDark",
        warnings,
    );
    let screenshots = optional_string_array(&interface, "screenshots", warnings)
        .into_iter()
        .filter_map(|path| openai_path_field(Some(&path), root, "interface.screenshots", warnings))
        .collect();
    let apps = optional_string_field(object, "apps", warnings);
    let hooks = optional_string_field(object, "hooks", warnings);
    if let Some(path) = apps.as_ref() {
        if !component_path(path) || !path.starts_with("./") {
            warnings
                .push("Ignored OpenAI plugin field 'apps': path must start with './'".to_string());
        }
    }
    if let Some(path) = hooks.as_ref() {
        if !component_path(path) || !path.starts_with("./") {
            warnings
                .push("Ignored OpenAI plugin field 'hooks': path must start with './'".to_string());
        }
    }
    let app_connectors = parse_openai_app_connectors(root, apps.as_deref(), warnings);
    Some(AgentPluginOpenAiSummary {
        display_name,
        short_description,
        long_description,
        developer_name,
        category,
        capabilities,
        website_url,
        privacy_policy_url,
        terms_of_service_url,
        default_prompt,
        brand_color,
        composer_icon,
        logo,
        logo_dark,
        screenshots,
        apps,
        app_connectors,
        hooks,
    })
}

pub(super) fn parse_openai_app_connectors(
    root: &Path,
    configured_path: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<AgentPluginAppConnectorSummary> {
    let relative = configured_path.unwrap_or("./.app.json");
    if !component_path(relative) || !relative.starts_with("./") {
        warnings.push(
            "Ignored OpenAI apps manifest: path must start with './' and stay inside the package"
                .to_string(),
        );
        return Vec::new();
    }
    let path = root.join(relative);
    if !path.is_file() {
        if configured_path.is_some() {
            warnings.push(format!(
                "Ignored OpenAI apps manifest: file '{}' is missing",
                relative
            ));
        }
        return Vec::new();
    }
    let resolved = match contained_existing(root, &path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
        Ok(_) => {
            warnings.push("Ignored OpenAI apps manifest: path is not a regular file".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Ignored OpenAI apps manifest: {error}"));
            return Vec::new();
        }
    };
    let bytes = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(error) => {
            warnings.push(format!(
                "Ignored OpenAI apps manifest: failed to read file: {error}"
            ));
            return Vec::new();
        }
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            warnings.push(format!(
                "Ignored OpenAI apps manifest: invalid JSON: {error}"
            ));
            return Vec::new();
        }
    };
    let Some(apps) = value.get("apps").and_then(Value::as_object) else {
        warnings.push("Ignored OpenAI apps manifest: 'apps' must be an object".to_string());
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut connector_ids = std::collections::HashSet::new();
    for (name, app) in apps {
        let Some(app) = app.as_object() else {
            warnings.push(format!(
                "Ignored OpenAI app '{name}': value must be an object"
            ));
            continue;
        };
        let Some(connector_id) = app.get("id").and_then(Value::as_str) else {
            warnings.push(format!(
                "Ignored OpenAI app '{name}': 'id' must be a string"
            ));
            continue;
        };
        let connector_id = connector_id.trim();
        if connector_id.is_empty() {
            continue;
        }
        if !connector_ids.insert(connector_id.to_string()) {
            warnings.push(format!(
                "Ignored OpenAI app '{name}': duplicate connector id '{connector_id}'"
            ));
            continue;
        }
        let category = match app.get("category") {
            None => None,
            Some(value) => match value.as_str() {
                Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                Some(_) => None,
                None => {
                    warnings.push(format!(
                        "Ignored OpenAI app '{name}': 'category' must be a string"
                    ));
                    None
                }
            },
        };
        result.push(AgentPluginAppConnectorSummary {
            name: name.clone(),
            connector_id: connector_id.to_string(),
            category,
        });
    }
    result
}

pub(super) fn openai_event_name(value: &str) -> Option<&'static str> {
    Some(match value {
        "SessionStart" => "session_start",
        "SessionEnd" => "session_end",
        "UserPromptSubmit" => "user_prompt_submit",
        "SubagentStart" => "subagent_start",
        "SubagentStop" => "subagent_stop",
        "PermissionRequest" => "permission_request",
        "PreCompact" => "pre_compact",
        "PostCompact" => "post_compact",
        "Stop" => "stop",
        "Interrupt" => "interrupt",
        "BeforeModel" => "before_model",
        "AfterModel" => "after_model",
        "PreToolUse" => "before_tool",
        "PostToolUse" => "after_tool",
        _ => return None,
    })
}

pub(super) fn parse_openai_hooks(
    root: &Path,
    plugin_name: &str,
    configured_path: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<AgentPluginAutomationHookSummary> {
    let relative = configured_path.unwrap_or("./hooks/hooks.json");
    if !component_path(relative) || !relative.starts_with("./") {
        warnings.push(
            "Disabled OpenAI hooks: path must start with './' and stay inside the package"
                .to_string(),
        );
        return Vec::new();
    }
    let path = root.join(relative);
    if configured_path.is_none() && !path.exists() {
        return Vec::new();
    }
    let resolved = match contained_existing(root, &path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
        Ok(_) => {
            warnings.push("Disabled OpenAI hooks: hook file is not a regular file".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Disabled OpenAI hooks: {error}"));
            return Vec::new();
        }
    };
    let document: Value = match std::fs::read(&resolved)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
    {
        Ok(value) => value,
        Err(error) => {
            warnings.push(format!(
                "Disabled OpenAI hooks: invalid hook file ({error})"
            ));
            return Vec::new();
        }
    };
    let Some(events) = document.get("hooks").and_then(Value::as_object) else {
        warnings.push("Disabled OpenAI hooks: missing object field 'hooks'".to_string());
        return Vec::new();
    };
    let mut result = Vec::new();
    for (event_name, groups) in events {
        let Some(event) = openai_event_name(event_name) else {
            warnings.push(format!(
                "Skipped OpenAI hook event '{event_name}': unsupported event"
            ));
            continue;
        };
        let Some(groups) = groups.as_array() else {
            warnings.push(format!(
                "Skipped OpenAI hook event '{event_name}': expected an array"
            ));
            continue;
        };
        for (group_index, group) in groups.iter().enumerate() {
            let Some(group) = group.as_object() else {
                continue;
            };
            let matcher = group
                .get("matcher")
                .or_else(|| group.get("matchers"))
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_string();
            let Some(hooks) = group.get("hooks").and_then(Value::as_array) else {
                warnings.push(format!(
                    "Skipped OpenAI hook group {event_name}[{group_index}]: missing hooks array"
                ));
                continue;
            };
            for (hook_index, hook) in hooks.iter().enumerate() {
                let Some(hook) = hook.as_object() else {
                    continue;
                };
                if hook.get("type").and_then(Value::as_str) != Some("command") {
                    warnings.push(format!("Skipped OpenAI hook {event_name}[{group_index}][{hook_index}]: only command hooks are supported"));
                    continue;
                }
                let command = hook
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let relative_command = command
                    .strip_prefix("${PLUGIN_ROOT}/")
                    .or_else(|| command.strip_prefix("${PLUGIN_ROOT}\\"))
                    .or_else(|| command.strip_prefix("./"));
                let Some(relative_command) = relative_command else {
                    warnings.push(format!("Skipped OpenAI hook {event_name}[{group_index}][{hook_index}]: command must target ${{PLUGIN_ROOT}}"));
                    continue;
                };
                if !component_path(relative_command)
                    || !contained_file(root, &root.join(relative_command))
                {
                    warnings.push(format!("Skipped OpenAI hook {event_name}[{group_index}][{hook_index}]: command is missing or outside the package"));
                    continue;
                }
                result.push(AgentPluginAutomationHookSummary {
                    id: format!(
                        "plugin:{plugin_name}:openai-{event_name}-{group_index}-{hook_index}"
                    ),
                    event: event.to_string(),
                    matcher: matcher.clone(),
                    timeout_secs: 30,
                    command: relative_command.replace('\\', "/"),
                });
            }
        }
    }
    result
}
