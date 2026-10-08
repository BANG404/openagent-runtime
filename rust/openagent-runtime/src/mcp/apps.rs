//! apps responsibilities for MCP connections and tool composition.

use super::*;

pub(super) fn mcp_apps_client_info() -> ClientInfo {
    let mut extensions = ExtensionCapabilities::new();
    extensions.insert(
        MCP_APPS_EXTENSION.to_string(),
        serde_json::json!({ "mimeTypes": [MCP_UI_RESOURCE_MIME] })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    let mut info = ClientInfo::default();
    info.capabilities = ClientCapabilities::builder()
        .enable_extensions_with(extensions)
        .build();
    info
}

pub fn app_state_key(conversation_id: Option<&str>, server_id: &str, resource_uri: &str) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        conversation_id.unwrap_or(""),
        server_id,
        resource_uri
    )
}

pub(super) fn ui_tool_visible_to_model(entry: &McpUiToolEntry) -> bool {
    entry
        .descriptor
        .visibility
        .iter()
        .any(|value| value == "model")
}

pub(super) fn ui_resource_uri(meta: &rmcp::model::Meta) -> Option<String> {
    let nested = meta
        .get("ui")
        .and_then(serde_json::Value::as_object)
        .and_then(|ui| ui.get("resourceUri"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            meta.get("ui/resourceUri")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            meta.get("openai/outputTemplate")
                .and_then(serde_json::Value::as_str)
        });
    nested
        .filter(|uri| uri.starts_with("ui://"))
        .map(ToOwned::to_owned)
}

pub(super) fn resource_to_ui(resource: ResourceContents) -> Result<McpUiResource, String> {
    match resource {
        ResourceContents::TextResourceContents {
            uri,
            mime_type,
            text,
            meta,
        } => {
            if text.len() > MCP_UI_MAX_RESOURCE_BYTES {
                return Err("MCP UI resource exceeds the 4 MiB limit".to_string());
            }
            let mime_type = mime_type.unwrap_or_else(|| MCP_UI_RESOURCE_MIME.to_string());
            if mime_type != MCP_UI_RESOURCE_MIME {
                return Err(format!(
                    "unsupported MCP UI resource MIME type: {mime_type}"
                ));
            }
            Ok(McpUiResource {
                uri,
                mime_type,
                text: Some(text),
                blob: None,
                meta: meta.map(|value| serde_json::to_value(value).unwrap_or_default()),
            })
        }
        ResourceContents::BlobResourceContents {
            uri,
            mime_type,
            blob,
            meta,
        } => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&blob)
                .map_err(|error| format!("invalid MCP UI resource base64: {error}"))?;
            if decoded.len() > MCP_UI_MAX_RESOURCE_BYTES {
                return Err("MCP UI resource exceeds the 4 MiB limit".to_string());
            }
            let mime_type = mime_type.unwrap_or_else(|| MCP_UI_RESOURCE_MIME.to_string());
            if mime_type != MCP_UI_RESOURCE_MIME {
                return Err(format!(
                    "unsupported MCP UI resource MIME type: {mime_type}"
                ));
            }
            Ok(McpUiResource {
                uri,
                mime_type,
                text: None,
                blob: Some(blob),
                meta: meta.map(|value| serde_json::to_value(value).unwrap_or_default()),
            })
        }
        _ => Err("unsupported MCP UI resource content variant".to_string()),
    }
}

pub(super) async fn read_ui_resource(entry: &McpUiToolEntry) -> Result<McpUiResource, String> {
    let peer = entry
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string())?;
    let result = peer
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            entry.descriptor.resource_uri.clone(),
        ))
        .await
        .map_err(|error| format!("failed to read MCP UI resource: {error}"))?;
    let content = result
        .contents
        .into_iter()
        .find(|content| match content {
            ResourceContents::TextResourceContents { uri, .. }
            | ResourceContents::BlobResourceContents { uri, .. } => {
                uri == &entry.descriptor.resource_uri
            }
            _ => false,
        })
        .ok_or_else(|| "MCP UI resource response did not contain the requested URI".to_string())?;
    resource_to_ui(content)
}

pub async fn ui_invocation_for_tool(
    connections: &[McpConnectionHandle],
    conversation_id: Option<&str>,
    tool_name: &str,
    arguments: serde_json::Value,
    content: Vec<serde_json::Value>,
    structured_content: Option<serde_json::Value>,
) -> Option<McpUiInvocation> {
    for connection in connections {
        let Some(entry) = connection.ui_tool(tool_name).await else {
            continue;
        };
        let resource = read_ui_resource(&entry).await.ok();
        let meta = entry.descriptor.meta.clone();
        let state_key = app_state_key(
            conversation_id,
            &entry.descriptor.server_id,
            &entry.descriptor.resource_uri,
        );
        return Some(McpUiInvocation {
            conversation_id: conversation_id.map(ToOwned::to_owned),
            descriptor: entry.descriptor,
            resource,
            arguments,
            content,
            structured_content,
            meta,
            result_meta: None,
            tool_result: None,
            is_error: false,
            state_key: Some(state_key),
        });
    }
    None
}

#[cfg(test)]
pub(crate) async fn call_ui_tool(
    connections: &[McpConnectionHandle],
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (peer, _) = ui_tool_peer(connections, server_id, tool_name).await?;
    execute_ui_tool(peer, tool_name, arguments).await
}

pub(crate) async fn ui_tool_peer(
    connections: &[McpConnectionHandle],
    server_id: &str,
    tool_name: &str,
) -> Result<(Peer<RoleClient>, McpAppConnection), String> {
    let Some(connection) = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
    else {
        return Err("unknown MCP server".to_string());
    };
    if !connection.tools_active().await {
        return Err("MCP tools are unmounted, expired or disabled".into());
    }
    if connection.tool_source.disabled_tools.contains(tool_name) {
        return Err("MCP tool is disabled".into());
    }
    let Some(entry) = connection.ui_tool(tool_name).await else {
        return Err("tool is not exposed to MCP Apps".to_string());
    };
    if !entry
        .descriptor
        .visibility
        .iter()
        .any(|value| value == "app")
    {
        return Err("tool is not app-callable".to_string());
    }
    let peer = entry
        .peer
        .lock()
        .await
        .clone()
        .ok_or_else(|| "MCP server is not connected".to_string());
    peer.map(|peer| (peer, connection.peer.clone()))
}

pub(crate) async fn execute_ui_tool(
    peer: Peer<RoleClient>,
    tool_name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "MCP Apps tool arguments must be an object".to_string())?;
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        peer.call_tool(
            rmcp::model::CallToolRequestParams::new(tool_name.to_string())
                .with_arguments(arguments),
        ),
    )
    .await
    .map_err(|_| "MCP Apps tool call timed out".to_string())?
    .map_err(|error| format!("MCP Apps tool call failed: {error}"))?;
    serde_json::to_value(result)
        .map_err(|error| format!("failed to serialize MCP Apps result: {error}"))
}

pub async fn read_ui_resource_for_server(
    connections: &[McpConnectionHandle],
    server_id: &str,
    uri: &str,
) -> Result<McpUiResource, String> {
    let Some(connection) = connections
        .iter()
        .find(|connection| connection.server_id == server_id)
    else {
        return Err("unknown MCP server".to_string());
    };
    let entry = connection
        .ui_tools
        .lock()
        .await
        .values()
        .find(|entry| entry.descriptor.resource_uri == uri)
        .cloned()
        .ok_or_else(|| "resource is not associated with an MCP App tool".to_string())?;
    read_ui_resource(&entry).await
}
