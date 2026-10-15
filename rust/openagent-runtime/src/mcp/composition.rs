//! composition responsibilities for MCP connections and tool composition.

use super::*;

/// Build a turn-scoped tool registry. Ordinary MCP tools stay in a deferred
/// catalog until `load_tool` selects a matching server. Plugin declarations can
/// choose relay or direct mounting without changing ownership or permissions.
pub async fn compose_tool_server(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
) -> ToolServerHandle {
    compose_tool_server_for_role_with_embedding(base, connections, None, Arc::new(Mutex::new(None)))
        .await
}

pub async fn compose_tool_server_for_role(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
) -> ToolServerHandle {
    compose_tool_server_for_role_with_embedding(
        base,
        connections,
        allowed_server_ids,
        Arc::new(Mutex::new(None)),
    )
    .await
}

pub async fn compose_tool_server_for_role_with_embedding(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
    embedding_model: EmbeddingModel,
) -> ToolServerHandle {
    compose_tool_server_for_role_with_embedding_and_mounts(
        base,
        connections,
        allowed_server_ids,
        embedding_model,
        &[],
    )
    .await
}

/// Compose a role-scoped tool server and restore the deferred MCP tools saved
/// in prior checkpoint messages. Requests are revalidated against the current
/// connection catalog before anything is exposed to the provider.
pub async fn compose_tool_server_for_role_with_embedding_and_mounts(
    base: ToolServerHandle,
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
    embedding_model: EmbeddingModel,
    restored_mounts: &[crate::checkpoint::ToolLoadServerMetadata],
) -> ToolServerHandle {
    futures::future::join_all(
        connections
            .iter()
            .map(|connection| connection.lease.ready()),
    )
    .await;
    let catalog = build_deferred_catalog(connections, allowed_server_ids, &embedding_model).await;
    let load_state = ToolLoadState {
        mounted: Arc::new(Mutex::new(HashSet::new())),
    };
    // A published product package is the owner of its declared MCP names. A
    // matching built-in descriptor may still be present for compatibility, but
    // it must not win the name collision or make the package implementation
    // unreachable. Collect the enabled plugin names before composing the base
    // registry so the package tool is mounted directly below.
    let mut plugin_owned_names = HashSet::new();
    for connection in connections {
        if !connection.tools_active().await
            || !connection.is_plugin_owned()
            || !connection.mounts_directly().await
        {
            continue;
        }
        let definitions = connection
            .tool_source
            .tool_server
            .tool_defs(None)
            .await
            .unwrap_or_default();
        plugin_owned_names.extend(
            definitions
                .into_iter()
                .filter(|definition| {
                    definition.name != TOOL_LOAD_NAME
                        && !connection
                            .tool_source
                            .disabled_tools
                            .contains(definition.name.as_str())
                })
                .map(|definition| definition.name.to_string()),
        );
    }
    let mut composed = ToolServer::new();
    for definition in base.tool_defs(None).await.unwrap_or_default() {
        if plugin_owned_names.contains(definition.name.as_str()) {
            continue;
        }
        match proxy_tool(definition, base.clone()) {
            Ok(tool) => composed = composed.dynamic_tool(tool),
            Err(error) => tracing::warn!(error, "skipping invalid built-in tool definition"),
        }
    }
    let composed = composed.run();
    let mut exposed = composed
        .tool_defs(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect::<HashSet<_>>();
    for connection in connections {
        if !connection.tools_active().await
            || !connection.mounts_directly().await
            || !connection.allowed_for_role(allowed_server_ids)
        {
            continue;
        }
        let definitions = connection
            .tool_source
            .tool_server
            .tool_defs(None)
            .await
            .unwrap_or_default();
        for definition in definitions {
            if definition.name == TOOL_LOAD_NAME
                || connection
                    .tool_source
                    .disabled_tools
                    .contains(definition.name.as_str())
            {
                continue;
            }
            if let Some(ui_entry) = connection.ui_tool(&definition.name).await {
                if !ui_tool_visible_to_model(&ui_entry) {
                    continue;
                }
            }
            if !exposed.insert(definition.name.to_string()) {
                continue;
            }
            match proxy_tool_with_source_name(
                definition,
                connection.tool_source.tool_server.clone(),
                None,
                false,
                ToolProxyContext::Mcp {
                    lease: connection.lease.clone(),
                    connection_id: connection.connection_id.clone(),
                    locale_config: connection.tool_source.locale_config.clone(),
                    mount_gate: connection.tool_source.mount_gate.clone(),
                    server_id: connection.server_id.clone(),
                },
            ) {
                Ok(tool) => composed.add_dynamic_tool(tool),
                Err(error) => tracing::warn!(error, "skipping invalid plugin tool definition"),
            }
        }
    }
    let restored_requests = restored_mounts
        .iter()
        .map(|mount| DeferredMountRequest {
            server_id: mount.server_id.clone(),
            score: None,
            tools: mount.tools.clone(),
        })
        .collect::<Vec<_>>();
    if !restored_requests.is_empty() {
        let _ = mount_deferred_tools(&catalog, &load_state, &composed, &restored_requests).await;
    }
    composed.add_dynamic_tool(build_tool_load_tool(catalog, embedding_model, load_state));
    composed
}
