//! probe responsibilities for MCP connections and tool composition.

use super::*;

pub(super) fn discovery_fingerprint(tools: &[String], resources: &[String]) -> String {
    let mut tools = tools.to_vec();
    let mut resources = resources.to_vec();
    tools.sort();
    resources.sort();
    let payload = serde_json::to_vec(&(tools, resources)).unwrap_or_default();
    format!("sha256:{:x}", Sha256::digest(payload))
}

/// Probe one server through the same launch path the connection uses, so a
/// reported result cannot disagree with what the runtime will actually start.
pub async fn probe_mcp_server(
    cfg: &McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
) -> Result<McpProbeResult, String> {
    let cleanup = StdioCleanup::default();
    let service = match cfg.transport {
        McpTransport::Http => {
            if cfg.url.trim().is_empty() {
                return Err("URL is empty".to_string());
            }
            let http_cfg = prepare_oauth_http_config(cfg).await?;
            let transport = StreamableHttpClientTransport::with_client(
                build_same_origin_http_client()?,
                build_http_transport_config(&http_cfg),
            );
            mcp_apps_client_info()
                .serve(transport)
                .await
                .map_err(|e| format!("Connection failed: {e}"))?
        }
        McpTransport::Stdio => {
            let transport = build_stdio_transport(cfg, launch, &cleanup).await?;
            mcp_apps_client_info()
                .serve(transport)
                .await
                .map_err(|e| format!("Connection failed: {e}"))?
        }
    };

    let capabilities = &service
        .peer_info()
        .ok_or_else(|| "MCP server did not return initialization information".to_string())?
        .capabilities;
    let tools = if capabilities.tools.is_some() {
        service
            .list_all_tools()
            .await
            .map_err(|e| format!("Failed to list tools: {e}"))?
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let resources = if capabilities.resources.is_some() {
        service
            .list_all_resources()
            .await
            .map_err(|e| format!("Failed to list resources: {e}"))?
            .into_iter()
            .map(|resource| resource.uri.clone())
            .collect()
    } else {
        Vec::new()
    };
    let _ = service.cancel().await;
    cleanup.wait().await?;
    let fingerprint = discovery_fingerprint(&tools, &resources);
    Ok(McpProbeResult {
        tools,
        resources,
        fingerprint,
    })
}

/// Probe one server and report the OAuth capability the attempt revealed.
///
/// Classification happens here rather than inside the connection path, so tool
/// mounting and the authorization-required message stay byte-identical for
/// every existing caller of [`probe_mcp_server`].
pub async fn probe_mcp_server_outcome(
    cfg: &McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
) -> McpProbeOutcome {
    match probe_mcp_server(cfg, launch).await {
        Ok(probe) => McpProbeOutcome {
            probe: Some(probe),
            error: None,
            oauth: if oauth_is_engaged(cfg).await {
                McpOAuthCapability::Required
            } else {
                // An anonymous handshake that completed is proof that this
                // endpoint needs no OAuth, which is the keyless case.
                McpOAuthCapability::NotRequired
            },
            oauth_detail: None,
        },
        Err(error) => {
            let (oauth, oauth_detail) = failed_oauth_capability(cfg).await;
            McpProbeOutcome {
                probe: None,
                error: Some(error),
                oauth,
                oauth_detail,
            }
        }
    }
}
