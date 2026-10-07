//! extensions ownership for installed Agent Plugins.

use super::*;

pub(super) fn sidebar_capability(value: &str) -> bool {
    matches!(
        value,
        "workspace" | "conversation" | "branch" | "files" | "locale" | "theme"
    )
}

pub(super) fn is_message_tag(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        })
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("--")
        && !value.contains("__")
        && !value.contains("..")
}

pub(super) fn parse_openagent_extensions(
    object: &Map<String, Value>,
    plugin_name: &str,
    warnings: &mut Vec<String>,
) -> OpenAgentExtensions {
    let Some(extensions) = object.get("extensions") else {
        return OpenAgentExtensions::default();
    };
    let Some(extensions) = extensions.as_object() else {
        return OpenAgentExtensions::default();
    };
    let Some(openagent) = extensions.get("openagent") else {
        return OpenAgentExtensions::default();
    };
    let Some(openagent) = openagent.as_object() else {
        warnings.push("Ignored non-object extensions.openagent".to_string());
        return OpenAgentExtensions::default();
    };
    if openagent.contains_key("runtime") {
        warnings.push(
            "Ignored extensions.openagent field 'runtime'; packages do not bind Runtime implementations"
                .to_string(),
        );
    }
    if openagent.contains_key("flows") {
        warnings.push(
            "Ignored extensions.openagent field 'flows'; package workflows must use generic host capabilities"
                .to_string(),
        );
    }

    let capabilities = match string_array(openagent.get("capabilities"), "capabilities") {
        Ok(values) => values,
        Err(error) => {
            warnings.push(format!("Ignored plugin capabilities: {error}"));
            Vec::new()
        }
    };
    let mut commands = Vec::new();
    if let Some(value) = openagent.get("commands") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings.push("Disabled plugin commands: 'commands' must be an array".to_string());
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped plugin command {index}: entry must be an object"
                ));
                continue;
            };
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let label = entry
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let argument = entry
                .get("argument")
                .and_then(Value::as_str)
                .unwrap_or("none");
            let command = entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let timeout_secs = entry
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(30);
            let unknown = entry.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "id" | "label" | "description" | "argument" | "command" | "timeout_secs"
                )
            });
            if unknown
                || !is_plugin_name(id)
                || label.trim().is_empty()
                || description.trim().is_empty()
                || !matches!(argument, "none" | "required_text" | "optional_text")
                || !component_path(command)
                || !(1..=300).contains(&timeout_secs)
            {
                warnings.push(format!(
                    "Skipped plugin command {index}: invalid id, argument, command, or timeout"
                ));
                continue;
            }
            commands.push(AgentPluginCommandSummary {
                id: format!("plugin:{plugin_name}:{id}"),
                name: format!("{plugin_name}:{id}"),
                argument: argument.to_string(),
                label: label.to_string(),
                description: description.to_string(),
                command: command.to_string(),
                timeout_secs,
            });
        }
    }
    let mut message_policies = Vec::new();
    if let Some(value) = openagent.get("message_policies") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings.push(
                    "Disabled plugin message policies: 'message_policies' must be an array"
                        .to_string(),
                );
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped message policy {index}: entry must be an object"
                ));
                continue;
            };
            let tag = entry.get("tag").and_then(Value::as_str).unwrap_or_default();
            let user_visible = entry.get("user_visible").and_then(Value::as_bool);
            let model_visible = entry.get("model_visible").and_then(Value::as_bool);
            let unknown = entry
                .keys()
                .any(|key| !matches!(key.as_str(), "tag" | "user_visible" | "model_visible"));
            if unknown
                || !is_message_tag(tag)
                || user_visible.is_none()
                || model_visible.is_none()
                || !user_visible.unwrap_or(false) && !model_visible.unwrap_or(false)
            {
                warnings.push(format!(
                    "Skipped message policy {index}: expected tag and at least one audience"
                ));
                continue;
            }
            message_policies.push(AgentPluginMessagePolicy {
                tag: format!("plugin:{plugin_name}:{tag}"),
                user_visible: user_visible.unwrap_or(false),
                model_visible: model_visible.unwrap_or(false),
            });
        }
    }
    let mut sidebar_views = Vec::new();
    let ui_components = crate::conversation_ui::parse_components(
        openagent.get("ui_components"),
        plugin_name,
        warnings,
    );
    if let Some(value) = openagent.get("sidebar") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings.push("Disabled plugin sidebar: 'sidebar' must be an array".to_string());
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped sidebar view {index}: entry must be an object"
                ));
                continue;
            };
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path = entry
                .get("entry")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let scope = entry
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("global");
            let icon = entry.get("icon").and_then(Value::as_str);
            let activation_tools = match entry.get("activation_tools") {
                None => None,
                Some(value) => match string_array(Some(value), "sidebar activation_tools") {
                    Ok(tools)
                        if (1..=64).contains(&tools.len())
                            && tools.iter().all(|tool| {
                                (1..=128).contains(&tool.len())
                                    && tool.bytes().all(|byte| {
                                        byte.is_ascii_alphanumeric()
                                            || matches!(byte, b'_' | b'-' | b'.')
                                    })
                            }) =>
                    {
                        Some(tools)
                    }
                    _ => {
                        warnings.push(format!(
                            "Skipped sidebar view '{id}': activation_tools must contain 1-64 exact tool names"
                        ));
                        continue;
                    }
                },
            };
            let capabilities = match string_array(entry.get("capabilities"), "sidebar capabilities")
            {
                Ok(values) => values,
                Err(error) => {
                    warnings.push(format!("Skipped sidebar view '{id}': {error}"));
                    continue;
                }
            };
            let unknown = entry.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "id" | "title"
                        | "entry"
                        | "scope"
                        | "icon"
                        | "capabilities"
                        | "activation_tools"
                )
            });
            if unknown
                || !is_plugin_name(id)
                || title.trim().is_empty()
                || icon.is_some_and(|value| value.trim().is_empty())
                || !component_path(path)
                || capabilities.iter().any(|value| !sidebar_capability(value))
            {
                warnings.push(format!(
                    "Skipped sidebar view {index}: invalid id, title, entry, icon, or capability"
                ));
                continue;
            }
            if !matches!(scope, "global" | "workspace" | "conversation") {
                warnings.push(format!(
                    "Skipped sidebar view '{id}': unsupported scope '{scope}'"
                ));
                continue;
            }
            sidebar_views.push(AgentPluginSidebarViewSummary {
                id: format!("plugin:{plugin_name}:{id}"),
                title: title.to_string(),
                entry: path.to_string(),
                scope: scope.to_string(),
                icon: icon.map(str::to_string),
                capabilities,
                activation_tools,
            });
        }
    }

    let mut automation_hooks = Vec::new();
    if let Some(value) = openagent.get("automation") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings
                    .push("Disabled plugin automation: 'automation' must be an array".to_string());
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped automation hook {index}: entry must be an object"
                ));
                continue;
            };
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let event = entry
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let matcher = entry
                .get("matcher")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let command = entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let timeout_secs = entry
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(30);
            let valid_event = matches!(
                event,
                "session_start"
                    | "session_end"
                    | "user_prompt_submit"
                    | "subagent_start"
                    | "subagent_stop"
                    | "permission_request"
                    | "pre_compact"
                    | "post_compact"
                    | "stop"
                    | "interrupt"
                    | "before_model"
                    | "after_model"
                    | "before_tool"
                    | "after_tool"
            );
            if !is_plugin_name(id)
                || !valid_event
                || !(1..=300).contains(&timeout_secs)
                || !component_path(command)
            {
                warnings.push(format!(
                    "Skipped automation hook {index}: invalid id, event, or timeout"
                ));
                continue;
            }
            automation_hooks.push(AgentPluginAutomationHookSummary {
                id: format!("plugin:{plugin_name}:{id}"),
                event: event.to_string(),
                matcher: matcher.to_string(),
                timeout_secs,
                command: command.to_string(),
            });
        }
    }
    let daemon = match openagent.get("daemon") {
        None => None,
        Some(value) => {
            let Some(entry) = value.as_object() else {
                warnings.push("Disabled plugin daemon: expected an object".to_string());
                return OpenAgentExtensions {
                    ui_components,
                    capabilities,
                    commands,
                    message_policies,
                    sidebar_views,
                    automation_hooks,
                    daemon: None,
                };
            };
            let command = entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = entry.get("args").and_then(|value| {
                value.as_array().and_then(|values| {
                    values
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|values| values.into_iter().map(str::to_string).collect::<Vec<_>>())
                })
            });
            let transport = entry
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("stdio");
            let capabilities = entry.get("capabilities").and_then(|value| {
                value.as_array().and_then(|values| {
                    values
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|values| values.into_iter().map(str::to_string).collect::<Vec<_>>())
                })
            });
            let unknown = entry.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "command" | "args" | "transport" | "capabilities"
                )
            });
            if unknown
                || !component_path(command)
                || args.is_none()
                || capabilities.is_none()
                || !matches!(transport, "stdio" | "socket")
            {
                warnings.push(
                    "Disabled plugin daemon: expected command, string args/capabilities, and stdio or socket transport"
                        .to_string(),
                );
                None
            } else {
                Some(AgentPluginDaemonSummary {
                    command: command.to_string(),
                    args: args.unwrap_or_default(),
                    transport: transport.to_string(),
                    capabilities: capabilities.unwrap_or_default(),
                })
            }
        }
    };
    OpenAgentExtensions {
        ui_components,
        capabilities,
        commands,
        message_policies,
        sidebar_views,
        automation_hooks,
        daemon,
    }
}
