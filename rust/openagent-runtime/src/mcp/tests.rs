use super::*;
use super::{
    build_base_tool_server, compose_tool_server, compose_tool_server_for_role,
    compose_tool_server_for_role_with_embedding_and_mounts, discovery_fingerprint,
    load_tool_metadata_from_result, resolve_stdio_confinement, resolve_stdio_cwd,
    McpConnectionHandle, McpProbeOutcome, McpProbeResult, McpToolSource,
    EXECUTION_TIMEOUT_PARAMETER, TOOL_LOAD_NAME,
};
use crate::config::{Config, McpServerConfig, McpToolMode};
use crate::mcp_oauth::McpOAuthCapability;
use crate::plugin_process_policy::{PluginProcessIdentity, PluginProcessLaunch};
use crate::state::SharedRuntimeHandle;
use rig::tool::rmcp::McpClientHandler;
use rig::tool::server::ToolServer;
use rig::tool::{DynamicTool, ToolContext, ToolOutput};
use rmcp::model::{
    ClientConfig, Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
    ServerCapabilities, ServerConfig, Tool as McpTool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceExt};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

fn assert_portable_schema(schema: &serde_json::Value, path: &str) {
    if let Some(properties) = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
    {
        for (name, property) in properties {
            let property_path = format!("{path}.properties.{name}");
            assert!(
                property
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|schema_type| !schema_type.is_empty()),
                "{property_path} must declare a non-empty portable type"
            );
            assert_portable_schema(property, &property_path);
        }
    }
    if let Some(items) = schema.get("items") {
        assert_portable_schema(items, &format!("{path}.items"));
    }
}

fn assert_no_empty_provider_types(schema: &serde_json::Value, path: &str) {
    if schema.get("type").and_then(serde_json::Value::as_str) == Some("") {
        panic!("{path}.type must not be empty");
    }
    match schema {
        serde_json::Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                assert_no_empty_provider_types(value, &format!("{path}[{index}]"));
            }
        }
        serde_json::Value::Object(object) => {
            for (name, value) in object {
                assert_no_empty_provider_types(value, &format!("{path}.{name}"));
            }
        }
        _ => {}
    }
}

#[derive(Clone)]
struct SingleToolServer;

impl ServerHandler for SingleToolServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST)
            .with_server_info(Implementation::new("mirror-test", "0.1.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![McpTool::new(
            "mirrored_tool".to_string(),
            "Available through both tool servers".to_string(),
            Arc::new(serde_json::Map::new()),
        )]))
    }
}

fn stdio_entry(id: &str, plugin_owned: bool) -> McpServerConfig {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "name": id,
        "enabled": true,
        "transport": "stdio",
        "command": "bun",
        "plugin_owned": plugin_owned,
    }))
    .expect("a minimal stdio entry must deserialize")
}

fn plugin_identity(root: &std::path::Path) -> PluginProcessIdentity {
    PluginProcessIdentity::new(
        "example".to_string(),
        root.join("plugins").join("example"),
        root.join("plugin-data").join("example"),
    )
}

fn confinement_error(cfg: &McpServerConfig, launch: Option<&PluginProcessLaunch>) -> String {
    match resolve_stdio_confinement(cfg, launch) {
        Ok(_) => panic!("expected the plugin process to be refused"),
        Err(error) => error,
    }
}

struct RecordingSandbox;

#[async_trait::async_trait]
impl crate::process_sandbox::ProcessSandbox for RecordingSandbox {
    fn name(&self) -> &'static str {
        "recording"
    }

    fn capabilities(&self) -> crate::process_sandbox::ProcessSandboxCapabilities {
        crate::process_sandbox::ProcessSandboxCapabilities {
            managed_file_system: true,
            restricted_network: true,
        }
    }

    async fn prepare(
        &self,
        request: crate::process_sandbox::ProcessSandboxRequest,
    ) -> Result<tokio::process::Command, crate::process_sandbox::ProcessSandboxError> {
        Ok(request.command)
    }
}

mod apps;
mod composition;
mod context;
mod lifecycle;
mod probe;
mod stdio;
mod timeouts;
