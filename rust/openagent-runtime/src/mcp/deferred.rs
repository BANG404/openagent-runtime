//! deferred responsibilities for MCP connections and tool composition.

use super::*;

/// Decode the durable result produced by `load_tool` into checkpoint metadata.
/// The result remains ordinary model-facing text; this projection is only for
/// rebuilding the next turn's in-memory tool registry.
pub fn load_tool_metadata_from_result(text: &str) -> Option<crate::checkpoint::ToolResultMeta> {
    #[derive(serde::Deserialize)]
    struct LoadResult {
        #[serde(default)]
        servers: Vec<ServerResult>,
    }
    #[derive(serde::Deserialize)]
    struct ServerResult {
        server_id: String,
        #[serde(default)]
        tools: Vec<String>,
    }

    let result = serde_json::from_str::<LoadResult>(text).ok()?;
    if result.servers.is_empty() {
        return None;
    }
    Some(crate::checkpoint::ToolResultMeta {
        is_error: false,
        image_attachments: Vec::new(),
        load_tool: Some(crate::checkpoint::ToolLoadMetadata {
            servers: result
                .servers
                .into_iter()
                .filter(|server| !server.server_id.trim().is_empty())
                .map(|server| crate::checkpoint::ToolLoadServerMetadata {
                    server_id: server.server_id,
                    tools: server.tools,
                })
                .collect(),
        }),
        ..Default::default()
    })
}

pub(super) fn disambiguated_tool_name(
    name: &str,
    server_id: &str,
    exposed: &HashSet<String>,
) -> String {
    if !exposed.contains(name) {
        return name.to_string();
    }
    let server_prefix = server_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let base = format!("{server_prefix}__{name}");
    if !exposed.contains(&base) {
        return base;
    }
    (2..)
        .map(|index| format!("{base}_{index}"))
        .find(|candidate| !exposed.contains(candidate))
        .unwrap_or_else(|| format!("{base}_{}", exposed.len()))
}

/// Mount selected deferred tools into a freshly composed ToolServer. Every
/// request is resolved against the current catalog, so disconnected servers,
/// role-disallowed servers, disabled tools, and removed tools are ignored.
pub(super) async fn mount_deferred_tools(
    catalog: &DeferredToolCatalog,
    state: &ToolLoadState,
    server: &ToolServerHandle,
    requests: &[DeferredMountRequest],
) -> Vec<crate::checkpoint::ToolLoadServerMetadata> {
    let mut exposed = server
        .tool_defs(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect::<HashSet<_>>();
    let mut mounted = state.mounted.lock().await;
    let mut result = Vec::new();

    for request in requests {
        let requested = request
            .tools
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let mut server_tools = Vec::new();
        for tool in catalog.tools.iter().filter(|tool| {
            tool.server_id == request.server_id
                && tool.lease.active()
                && tool.mount_gate.active()
                && (requested.is_empty() || requested.contains(tool.definition.name.as_str()))
        }) {
            let key = format!("{}\0{}", tool.server_id, tool.definition.name);
            let source_name = tool.definition.name.to_string();
            let mounted_name = disambiguated_tool_name(&source_name, &tool.server_id, &exposed);
            if !mounted.contains(&key) {
                let mut definition = tool.definition.clone();
                definition.name = rig::message::ToolName::new(mounted_name.clone())
                    .expect("disambiguated tool name is nonempty");
                if mounted_name != source_name {
                    definition.description = format!(
                        "MCP server `{}` tool `{}`. {}",
                        tool.server_id, source_name, definition.description
                    );
                }
                match proxy_tool_with_source_name(
                    definition,
                    tool.source.clone(),
                    Some(source_name.clone()),
                    true,
                    ToolProxyContext::Mcp {
                        lease: tool.lease.clone(),
                        connection_id: tool.connection_id.clone(),
                        locale_config: tool.locale_config.clone(),
                        mount_gate: tool.mount_gate.clone(),
                        server_id: tool.server_id.clone(),
                    },
                ) {
                    Ok(dynamic_tool) => {
                        server.add_dynamic_tool(dynamic_tool);
                        if let Some(ui_entry) =
                            tool.ui_tools.lock().await.get(&source_name).cloned()
                        {
                            tool.ui_tools
                                .lock()
                                .await
                                .insert(mounted_name.clone(), ui_entry);
                        }
                        mounted.insert(key);
                        exposed.insert(mounted_name);
                    }
                    Err(error) => {
                        tracing::warn!(error, "skipping invalid loaded MCP tool")
                    }
                }
            }
            server_tools.push(source_name);
        }
        if !server_tools.is_empty() {
            result.push(crate::checkpoint::ToolLoadServerMetadata {
                server_id: request.server_id.clone(),
                tools: server_tools,
            });
        }
    }
    result
}

pub(super) fn load_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "query": {
                "type": "string",
                "description": "Describe the capability you need, not the final answer. Examples: `search today's technology news`, `read this webpage`, `query GitHub issues`, or `send a Slack message`."
            },
            "server_id": {
                "type": "string",
                "description": "Optional exact MCP server id filter."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_TOOL_LOAD_LIMIT,
                "default": DEFAULT_TOOL_LOAD_LIMIT,
                "description": "Maximum number of matching MCP servers to mount."
            },
            "semantic": {
                "type": "boolean",
                "description": "Use the bundled embedding model when available (default true)."
            }
        }
    })
}

pub(super) fn search_text(definition: &rig::completion::ToolDefinition, server_id: &str) -> String {
    format!(
        "{} {} {} {}",
        server_id,
        definition.name,
        definition.name.replace('_', " "),
        definition.description,
    )
    .to_lowercase()
}

pub(super) fn lexical_score(query: &str, text: &str) -> f32 {
    let terms = query
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return 0.0;
    }
    terms
        .iter()
        .filter(|term| text.contains(&term.to_lowercase()))
        .count() as f32
        / terms.len() as f32
}

pub(super) fn cosine_similarity(left: &[f32], right: &[f32]) -> f32 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let (mut dot, mut left_norm, mut right_norm) = (0.0, 0.0, 0.0);
    for (&a, &b) in left.iter().zip(right) {
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        0.0
    } else {
        (dot / (left_norm.sqrt() * right_norm.sqrt())).max(0.0)
    }
}

pub(super) async fn embed_text(embedding_model: &EmbeddingModel, text: &str) -> Option<Vec<f32>> {
    let model = embedding_model.lock().await.clone()?;
    let text = text.to_string();
    tokio::task::spawn_blocking(move || {
        model
            .embed(vec![text.as_str()], None)
            .ok()
            .and_then(|mut embeddings| embeddings.pop())
    })
    .await
    .ok()
    .flatten()
}

pub(super) async fn build_deferred_catalog(
    connections: &[McpConnectionHandle],
    allowed_server_ids: Option<&[String]>,
    embedding_model: &EmbeddingModel,
) -> DeferredToolCatalog {
    let mut tools = Vec::new();
    for connection in connections {
        if !connection.tools_active().await
            || connection.mounts_directly().await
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
            let search_text = search_text(&definition, &connection.server_id);
            let embedding = embed_text(embedding_model, &search_text).await;
            tools.push(DeferredTool {
                lease: connection.lease.clone(),
                connection_id: connection.connection_id.clone(),
                mount_gate: connection.tool_source.mount_gate.clone(),
                locale_config: connection.tool_source.locale_config.clone(),
                definition,
                source: connection.tool_source.tool_server.clone(),
                server_id: connection.server_id.clone(),
                ui_tools: connection.ui_tools.clone(),
                search_text,
                embedding,
            });
        }
    }
    DeferredToolCatalog {
        tools: Arc::new(tools),
    }
}

pub(super) fn build_tool_load_tool(
    catalog: DeferredToolCatalog,
    embedding_model: EmbeddingModel,
    state: ToolLoadState,
) -> DynamicTool {
    DynamicTool::new_with_context(
        rig::message::ToolName::new(TOOL_LOAD_NAME).expect("static tool name"),
        "MCP capability loader. Describe the web search, webpage content, external data, or other connected MCP capability you need in natural language. Matching MCP server tools are mounted into the active tool set, and the result contains their exact names and schemas for direct use in subsequent requests.",
        load_schema(),
        move |context, arguments| {
            let catalog = catalog.clone();
            let embedding_model = embedding_model.clone();
            let state = state.clone();
            Box::pin(async move {
                let args: ToolLoadArgs = serde_json::from_value(arguments).map_err(|error| {
                    ToolExecutionError::invalid_args(format!("invalid load arguments: {error}"))
                })?;
                let query = args.query.unwrap_or_default().trim().to_string();
                let server_id = args
                    .server_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                if query.is_empty() && server_id.is_none() {
                    return Err(ToolExecutionError::invalid_args(
                        "load_tool requires query or server_id".to_string(),
                    ));
                }
                let limit = args.limit.unwrap_or(DEFAULT_TOOL_LOAD_LIMIT);
                if !(1..=MAX_TOOL_LOAD_LIMIT).contains(&limit) {
                    return Err(ToolExecutionError::invalid_args(format!(
                        "limit must be between 1 and {MAX_TOOL_LOAD_LIMIT}"
                    )));
                }
                let query_lower = query.to_lowercase();
                let query_embedding = if !query.is_empty() && args.semantic.unwrap_or(true) {
                    embed_text(&embedding_model, &query).await
                } else {
                    None
                };
                let mut matches = catalog
                    .tools
                    .iter()
                    .filter(|tool| server_id.as_deref().is_none_or(|id| id == tool.server_id))
                    .map(|tool| {
                        let score = if query.is_empty() {
                            1.0
                        } else {
                            let lexical = lexical_score(&query_lower, &tool.search_text);
                            let semantic = query_embedding
                                .as_deref()
                                .zip(tool.embedding.as_deref())
                                .map_or(0.0, |(left, right)| cosine_similarity(left, right));
                            (0.4 * lexical + 0.6 * semantic).max(lexical)
                        };
                        (score, tool)
                    })
                    .filter(|(score, _)| server_id.is_some() || *score >= MIN_TOOL_LOAD_SCORE)
                    .collect::<Vec<_>>();
                matches.sort_by(|(left_score, left), (right_score, right)| {
                    right_score
                        .partial_cmp(left_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| left.server_id.cmp(&right.server_id))
                        .then_with(|| left.definition.name.cmp(&right.definition.name))
                });
                let mut servers = HashMap::<String, f32>::new();
                for (score, tool) in matches {
                    servers
                        .entry(tool.server_id.clone())
                        .and_modify(|current| *current = current.max(score))
                        .or_insert(score);
                }
                let mut servers = servers.into_iter().collect::<Vec<_>>();
                servers.sort_by(|(left_id, left_score), (right_id, right_score)| {
                    right_score
                        .partial_cmp(left_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| left_id.cmp(right_id))
                });

                let Some(server) = context.scope::<ToolServerHandle>() else {
                    return Err(ToolExecutionError::new(
                        rig::tool::ToolErrorKind::Other,
                        "load tool server is not ready".to_string(),
                    ));
                };
                let requests = servers
                    .into_iter()
                    .take(limit)
                    .map(|(server_id, score)| DeferredMountRequest {
                        server_id,
                        score: Some(score),
                        tools: Vec::new(),
                    })
                    .collect::<Vec<_>>();
                let loaded_servers = mount_deferred_tools(&catalog, &state, &server, &requests).await;
                let loaded_tool_count = loaded_servers
                    .iter()
                    .map(|server| server.tools.len())
                    .sum::<usize>();
                Ok(ToolOutput::text(
                    serde_json::json!({
                        "servers": loaded_servers.iter().map(|server| serde_json::json!({
                            "server_id": server.server_id,
                            "score": requests.iter().find(|request| request.server_id == server.server_id).and_then(|request| request.score),
                            "tool_count": server.tools.len(),
                            "tools": server.tools,
                        })).collect::<Vec<_>>(),
                        "loaded_server_count": loaded_servers.len(),
                        "loaded_tool_count": loaded_tool_count,
                    })
                    .to_string(),
                ))
            })
        },
    )
}
