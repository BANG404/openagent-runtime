//! operations responsibilities for MCP connections and tool composition.

use super::*;

/// Call a tool supplied by an installed Agent Plugin. This is the generic
/// application/plugin boundary; unlike `call_ui_tool` it does not require an
/// MCP Apps resource declaration, so a native frontend panel can use the same
/// package-owned tools as the model.
pub async fn server_for_plugin_tool(
    connections: &Mutex<Vec<McpConnectionHandle>>,
    plugin_id: &str,
    tool_name: &str,
) -> Result<String, String> {
    let prefix = format!("plugin:{plugin_id}:");
    let sources = {
        let connections = connection_snapshot(connections).await;
        connections
            .iter()
            .filter(|connection| {
                connection.server_id.starts_with(&prefix)
                    || (plugin_id == crate::agent_plugins::CUA_DRIVER_ID
                        && connection.server_id == plugin_id)
            })
            .map(|connection| {
                (
                    connection.server_id.clone(),
                    connection.tool_source.tool_server.clone(),
                    connection.lease.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let mut matching = Vec::new();
    for (server_id, source, lease) in sources {
        lease.ready().await?;
        let tools = source
            .get_tool_defs(None)
            .await
            .map_err(|error| format!("plugin tool discovery failed: {error}"))?;
        if tools.iter().any(|tool| tool.name == tool_name) {
            matching.push(server_id);
        }
    }
    match matching.as_slice() {
        [server] => Ok(server.clone()),
        [] => Err("plugin tool is not connected or not declared".into()),
        _ => Err("plugin tool name is ambiguous across declared servers".into()),
    }
}

pub async fn call_tool_for_server(
    connections: &Mutex<Vec<McpConnectionHandle>>,
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Clone the live peer while holding the registry, then release the registry
    // before calling package code. A tool may submit an Agent through the Host
    // Bridge, which needs the same registry to assemble that Agent's tools.
    let (peer, _binding) = {
        let connections = connection_snapshot(connections).await;
        let connection = connections
            .iter()
            .find(|connection| connection.server_id == server_id)
            .ok_or_else(|| "unknown MCP server".to_string())?;
        connection.lease.ready().await?;
        if !connection.tools_active().await {
            return Err("MCP tools are unmounted, expired or disabled".into());
        }
        if connection.tool_source.disabled_tools.contains(tool_name) {
            return Err("MCP tool is disabled".into());
        }
        if !connection.plugin_owned && !server_id.starts_with("plugin:") {
            return Err("application plugin calls require a plugin-owned MCP server".to_string());
        }
        let peer = connection.peer.lock().await.clone();
        (
            peer.ok_or_else(|| "MCP server is not connected".to_string())?,
            connection.lease.clone(),
        )
    };
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "plugin tool arguments must be an object".to_string())?;
    let result = peer
        .call_tool(
            rmcp::model::CallToolRequestParams::new(tool_name.to_string())
                .with_arguments(arguments),
        )
        .await
        .map_err(|error| format!("plugin tool call failed: {error}"))?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize plugin result: {error}"))
}

/// Forward the standard MCP discovery methods to a connected server. These
/// helpers deliberately return the rmcp result envelope unchanged so clients
/// can consume pagination, `_meta`, and future fields without a lossy projection.
pub async fn list_prompts_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let prompts = peer
        .list_all_prompts()
        .await
        .map_err(|error| format!("failed to list MCP prompts: {error}"))?;
    serde_json::to_value(serde_json::json!({ "prompts": prompts }))
        .map_err(|error| format!("failed to serialize MCP prompts: {error}"))
}

pub async fn get_prompt_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let params = if let Some(arguments) = arguments.as_object() {
        rmcp::model::GetPromptRequestParams::new(name).with_arguments(arguments.clone())
    } else {
        rmcp::model::GetPromptRequestParams::new(name)
    };
    let result = peer
        .get_prompt(params)
        .await
        .map_err(|error| format!("failed to get MCP prompt: {error}"))?;
    serde_json::to_value(result).map_err(|error| format!("failed to serialize MCP prompt: {error}"))
}

pub async fn list_resources_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let resources = peer
        .list_all_resources()
        .await
        .map_err(|error| format!("failed to list MCP resources: {error}"))?;
    serde_json::to_value(serde_json::json!({ "resources": resources }))
        .map_err(|error| format!("failed to serialize MCP resources: {error}"))
}

pub async fn list_resource_templates_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let resource_templates = peer
        .list_all_resource_templates()
        .await
        .map_err(|error| format!("failed to list MCP resource templates: {error}"))?;
    serde_json::to_value(serde_json::json!({ "resourceTemplates": resource_templates }))
        .map_err(|error| format!("failed to serialize MCP resource templates: {error}"))
}

pub async fn read_resource_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
    uri: &str,
) -> Result<serde_json::Value, String> {
    let connection = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
        .ok_or_else(|| "unknown MCP server".to_string())?;
    let peer = connection
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let result = peer
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.to_string()))
        .await
        .map_err(|error| format!("failed to read MCP resource: {error}"))?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize MCP resource: {error}"))
}
