//! proxy responsibilities for MCP connections and tool composition.

use super::*;

pub(super) fn tool_uses_runtime_execution_timeout(name: &str) -> bool {
    !name.starts_with("terminal_")
        && !matches!(
            name,
            "ask_user" | "render_mermaid" | "exec_command" | "write_stdin"
        )
}

pub(super) fn add_execution_timeout_parameter(
    definition: &mut rig::completion::ToolDefinition,
) -> Result<(), String> {
    if !tool_uses_runtime_execution_timeout(&definition.name) {
        return Ok(());
    }
    let parameters = definition
        .parameters
        .as_object_mut()
        .ok_or_else(|| format!("tool '{}' parameters must be an object", definition.name))?;
    let properties = parameters
        .entry("properties")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("tool '{}' properties must be an object", definition.name))?;
    properties.insert(
        EXECUTION_TIMEOUT_PARAMETER.to_string(),
        serde_json::json!({
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_TOOL_EXECUTION_TIMEOUT_SECS,
            "description": format!(
                "Stop this tool if it has not completed after this many seconds (default {DEFAULT_TOOL_EXECUTION_TIMEOUT_SECS}, max {MAX_TOOL_EXECUTION_TIMEOUT_SECS})."
            )
        }),
    );
    Ok(())
}

pub(super) fn take_execution_timeout(
    arguments: &mut serde_json::Value,
) -> Result<Duration, ToolExecutionError> {
    let value = arguments
        .as_object_mut()
        .and_then(|arguments| arguments.remove(EXECUTION_TIMEOUT_PARAMETER));
    let seconds = match value {
        None => DEFAULT_TOOL_EXECUTION_TIMEOUT_SECS,
        Some(serde_json::Value::Number(value)) => value.as_u64().ok_or_else(|| {
            ToolExecutionError::invalid_args(format!(
                "{EXECUTION_TIMEOUT_PARAMETER} must be an integer between 1 and {MAX_TOOL_EXECUTION_TIMEOUT_SECS}"
            ))
        })?,
        Some(_) => {
            return Err(ToolExecutionError::invalid_args(format!(
                "{EXECUTION_TIMEOUT_PARAMETER} must be an integer between 1 and {MAX_TOOL_EXECUTION_TIMEOUT_SECS}"
            )))
        }
    };
    if !(1..=MAX_TOOL_EXECUTION_TIMEOUT_SECS).contains(&seconds) {
        return Err(ToolExecutionError::invalid_args(format!(
            "{EXECUTION_TIMEOUT_PARAMETER} must be between 1 and {MAX_TOOL_EXECUTION_TIMEOUT_SECS}"
        )));
    }
    Ok(Duration::from_secs(seconds))
}

pub(super) fn proxy_tool(
    definition: rig::completion::ToolDefinition,
    source: ToolServerHandle,
) -> Result<DynamicTool, String> {
    proxy_tool_with_source_name(definition, source, None, false, ToolProxyContext::BuiltIn)
}

pub(super) fn proxy_tool_with_source_name(
    mut definition: rig::completion::ToolDefinition,
    source: ToolServerHandle,
    source_name: Option<String>,
    validate_arguments: bool,
    proxy_context: ToolProxyContext,
) -> Result<DynamicTool, String> {
    add_execution_timeout_parameter(&mut definition)?;
    let exposed_name = definition.name.clone();
    let source_name = source_name.unwrap_or_else(|| exposed_name.clone());
    let uses_runtime_timeout = tool_uses_runtime_execution_timeout(&exposed_name);
    let parameters = definition.parameters.clone();
    Ok(DynamicTool::new(
        definition.name,
        definition.description,
        definition.parameters,
        move |context, mut arguments| {
            let source = source.clone();
            let exposed_name = exposed_name.clone();
            let source_name = source_name.clone();
            let parameters = parameters.clone();
            let proxy_context = proxy_context.clone();
            Box::pin(async move {
                if let ToolProxyContext::Mcp {
                    locale_config,
                    mount_gate,
                    server_id,
                } = &proxy_context
                {
                    if !mount_gate.active() {
                        return Err(ToolExecutionError::invalid_args(
                            "MCP tools are unmounted or expired",
                        ));
                    }
                    if let Some(config) = locale_config {
                        let plugin = server_id
                            .strip_prefix("plugin:")
                            .and_then(|id| id.split(':').next())
                            .unwrap_or(server_id);
                        if !crate::config::agent_plugin_enabled(&*config.lock().await, plugin) {
                            return Err(ToolExecutionError::invalid_args(
                                "Agent Plugin is disabled",
                            ));
                        }
                    }
                }
                if validate_arguments {
                    validate_tool_arguments(&parameters, &arguments)?;
                }
                // MCP servers are shared across conversations, while the
                // Runtime's task-local execution identity is per turn. Pass
                // that identity in a reserved envelope after provider
                // validation so a standard plugin can scope its own state
                // without learning any Runtime-internal task locals.
                if let (ToolProxyContext::Mcp { locale_config, .. }, Some(object)) =
                    (proxy_context, arguments.as_object_mut())
                {
                    let conversation_id = crate::tools::ACTIVE_CONV_ID.try_with(Clone::clone).ok();
                    let branch_id = crate::tools::ACTIVE_BRANCH_ID
                        .try_with(Clone::clone)
                        .ok()
                        .flatten();
                    let workspace = crate::tools::ACTIVE_WORKSPACE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten();
                    let locale = match locale_config {
                        Some(config) => Some(crate::plugin_i18n::application_locale(
                            &config.lock().await.language,
                        )),
                        None => None,
                    };
                    if conversation_id.is_some()
                        || branch_id.is_some()
                        || workspace.is_some()
                        || locale.is_some()
                    {
                        object.insert(
                            "_openagent".to_string(),
                            serde_json::json!({
                                "conversation_id": conversation_id,
                                "branch_id": branch_id,
                                "workspace": workspace,
                                "locale": locale,
                            }),
                        );
                    }
                }
                let timeout = uses_runtime_timeout
                    .then(|| take_execution_timeout(&mut arguments))
                    .transpose()?;
                let observation = crate::replay::session::active()
                    .filter(|session| session.effects_enabled())
                    .map(|session| (session, arguments.clone()));
                let arguments = serde_json::to_string(&arguments).map_err(|error| {
                    ToolExecutionError::invalid_args(format!(
                        "failed to serialize MCP tool arguments: {error}"
                    ))
                    .with_source(error)
                })?;
                let execute = source.execute(&source_name, &arguments, context);
                if let Some((session, effect_arguments)) = observation {
                    // The existing timeout still surrounds capture execution.
                    // Replay releases outcomes explicitly and never polls execute.
                    let replaying = session.replaying();
                    let observed = crate::replay::effect::observe(
                        session,
                        &exposed_name,
                        effect_arguments,
                        execute,
                    );
                    if replaying {
                        return observed.await;
                    }
                    return if let Some(timeout) = timeout {
                        tokio::time::timeout(timeout, observed).await.map_err(|_| {
                            ToolExecutionError::timeout(format!(
                                "Tool '{exposed_name}' timed out after {} seconds",
                                timeout.as_secs()
                            ))
                        })?
                    } else {
                        observed.await
                    };
                }
                let result = if let Some(timeout) = timeout {
                    tokio::time::timeout(timeout, execute).await.map_err(|_| {
                        ToolExecutionError::timeout(format!(
                            "Tool '{exposed_name}' timed out after {} seconds",
                            timeout.as_secs()
                        ))
                    })?
                } else {
                    execute.await
                };
                if let Some(error) = result.error().or_else(|| result.refusal()) {
                    Err(error.clone())
                } else {
                    Ok(result.output().clone())
                }
            })
        },
    ))
}
