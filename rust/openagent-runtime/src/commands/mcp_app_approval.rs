//! MCP Apps enter approval policy without starting or interrupting an Agent turn.
use super::*;
use crate::tool_approval::ApprovalDecision;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const APPROVAL_TTL: Duration = Duration::from_secs(300);
const MAX_PENDING: usize = 32;

pub(crate) struct PendingMcpAppCall {
    server_id: String,
    tool_name: String,
    arguments: serde_json::Value,
    created_at: Instant,
    connection: mcp::McpAppConnection,
}

#[derive(Default)]
pub(crate) struct McpAppApprovals(HashMap<String, PendingMcpAppCall>);

impl McpAppApprovals {
    fn insert(&mut self, call: PendingMcpAppCall) -> Result<String, String> {
        self.0
            .retain(|_, call| call.created_at.elapsed() < APPROVAL_TTL);
        if self.0.len() >= MAX_PENDING {
            return Err("Too many pending MCP App approvals".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.0.insert(id.clone(), call);
        Ok(id)
    }

    fn take(&mut self, id: &str) -> Result<PendingMcpAppCall, String> {
        let call = self
            .0
            .remove(id)
            .ok_or("Unknown or already resolved MCP App approval")?;
        if call.created_at.elapsed() >= APPROVAL_TTL {
            return Err("MCP App approval expired".into());
        }
        Ok(call)
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum McpAppToolResponse {
    Completed {
        result: serde_json::Value,
    },
    ApprovalRequired {
        request_id: String,
        server_id: String,
        tool_name: String,
        arguments: serde_json::Value,
        reason: String,
    },
}

pub async fn call_mcp_ui_tool(
    state: &AppState,
    server_id: String,
    tool_name: String,
    arguments: serde_json::Value,
) -> Result<McpAppToolResponse, String> {
    if !arguments.is_object() {
        return Err("MCP Apps tool arguments must be an object".into());
    }
    // Validate before classification, but never hold the connection registry
    // across model requests or package execution (packages can re-enter Runtime).
    let connection = {
        let connections = state.mcp_join_handles.lock().await;
        mcp::ui_tool_peer(&connections, &server_id, &tool_name)
            .await?
            .1
    };
    let config = state.config.lock().await.clone();
    // Qualify external names so a tool named ask_user, render_mermaid or
    // exec_command cannot inherit built-in approval exemptions/validation.
    let qualified_name = format!("mcp:{server_id}:{tool_name}");
    let args = arguments.to_string();
    let decision = crate::model::scope_model_backends(state.model_backends.clone(), async {
        tokio::time::timeout(
            Duration::from_secs(30),
            crate::tool_approval::classify(&config, &qualified_name, &args),
        )
        .await
        .unwrap_or_else(|_| {
            ApprovalDecision::Require("MCP App approval classification timed out".into())
        })
    })
    .await;
    match decision {
        ApprovalDecision::Allow => {
            execute(state, &server_id, &tool_name, arguments, &connection).await
        }
        ApprovalDecision::Deny(reason) => Err(format!("MCP App tool call denied: {reason}")),
        ApprovalDecision::Require(reason) => {
            let request_id = state
                .mcp_app_approvals
                .lock()
                .await
                .insert(PendingMcpAppCall {
                    server_id: server_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: arguments.clone(),
                    created_at: Instant::now(),
                    connection,
                })?;
            Ok(McpAppToolResponse::ApprovalRequired {
                request_id,
                server_id,
                tool_name,
                arguments,
                reason,
            })
        }
    }
}

/// Only the authenticated host can resolve an opaque, single-use request. The
/// iframe never receives the request ID and cannot replace approved arguments.
pub async fn resolve_mcp_tool_approval(
    state: &AppState,
    request_id: String,
    approved: bool,
) -> Result<McpAppToolResponse, String> {
    let call = state.mcp_app_approvals.lock().await.take(&request_id)?;
    if !approved {
        return Err("MCP App tool call denied by the user".into());
    }
    execute(
        state,
        &call.server_id,
        &call.tool_name,
        call.arguments,
        &call.connection,
    )
    .await
}

async fn execute(
    state: &AppState,
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
    expected_connection: &mcp::McpAppConnection,
) -> Result<McpAppToolResponse, String> {
    // Revalidate live visibility, mount and disabled state after approval.
    let peer = {
        let connections = state.mcp_join_handles.lock().await;
        let (peer, connection) = mcp::ui_tool_peer(&connections, server_id, tool_name).await?;
        if !Arc::ptr_eq(expected_connection, &connection) {
            return Err("MCP server connection changed; request approval again".into());
        }
        peer
    };
    let result = mcp::execute_ui_tool(peer, tool_name, arguments).await?;
    Ok(McpAppToolResponse::Completed { result })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_mcp_app_approvals_expire_and_are_bounded() {
        let call = || PendingMcpAppCall {
            server_id: "s".into(),
            tool_name: "t".into(),
            arguments: serde_json::json!({}),
            created_at: Instant::now(),
            connection: Arc::new(tokio::sync::Mutex::new(None)),
        };
        let mut pending = McpAppApprovals::default();
        let expired = pending
            .insert(PendingMcpAppCall {
                created_at: Instant::now() - APPROVAL_TTL,
                ..call()
            })
            .unwrap();
        assert!(pending.take(&expired).err().unwrap().contains("expired"));
        for _ in 0..MAX_PENDING {
            pending.insert(call()).unwrap();
        }
        assert!(pending.insert(call()).is_err());
        assert!(pending.take("forged").is_err());
    }
}
