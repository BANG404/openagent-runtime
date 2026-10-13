//! Publish only changed connections; old turn bindings own their generation.
use super::*;

#[derive(Clone)]
pub(super) struct ConnectionRegistryContext {
    pub(super) refresh: Arc<Mutex<()>>,
    pub(super) retired: Arc<Mutex<Vec<RetiredConnection>>>,
}

#[derive(Clone)]
pub(super) struct ConnectionSpecification {
    config: McpServerConfig,
    launch: Option<PluginProcessLaunch>,
    wire: serde_json::Value,
    policy: Option<PluginProcessPolicy>,
}

impl ConnectionSpecification {
    pub(super) fn new(config: &McpServerConfig, launch: Option<&PluginProcessLaunch>) -> Self {
        let mut wire = serde_json::to_value(config).expect("MCP config serializes");
        for key in ["name", "catalog", "tool_mode"] {
            wire.as_object_mut()
                .expect("MCP config is an object")
                .remove(key);
        }
        Self {
            config: config.clone(),
            launch: launch.cloned(),
            wire,
            policy: config
                .plugin_process
                .as_ref()
                .zip(launch)
                .map(|(identity, launch)| launch.resolve(identity)),
        }
    }

    fn matches(&self, next: &Self) -> bool {
        self.wire == next.wire
            && self.config.plugin_process == next.config.plugin_process
            && self.policy == next.policy
    }

    fn requires_revocation(&self, next: &Self) -> bool {
        self.policy != next.policy
            || self.config.plugin_process != next.config.plugin_process
            || [
                "bearer_token",
                "headers",
                "oauth_resource",
                "oauth_authorization_server",
                "oauth_client_id",
                "oauth_scope",
                "env",
                "disabled_tools",
            ]
            .iter()
            .any(|key| self.wire.get(*key) != next.wire.get(*key))
    }
}

pub(crate) async fn revoke_retired_connections(
    retired: &mut Vec<RetiredConnection>,
    server_ids: &[String],
) -> Result<(), String> {
    let mut result = Ok(());
    for connection in retired
        .iter()
        .filter(|connection| server_ids.contains(&connection.server_id))
    {
        if let Err(error) = connection.shutdown().await {
            result = Err(error);
        }
    }
    retired.retain(|connection| connection.alive() && !server_ids.contains(&connection.server_id));
    result
}

pub(crate) async fn reconcile_connections(
    current: Vec<McpConnectionHandle>,
    servers: &[McpServerConfig],
    launch: Option<&PluginProcessLaunch>,
    force_reconnect: bool,
    forced_revocations: &[String],
    retired: &mut Vec<RetiredConnection>,
) -> Vec<McpConnectionHandle> {
    let mut remaining = current;
    let mut next = Vec::new();
    let mut rollback = HashMap::new();
    let mut revoke = forced_revocations.to_vec();
    revoke.extend(
        retired
            .iter()
            .filter(|connection| {
                !servers
                    .iter()
                    .any(|server| server.enabled && server.id == connection.server_id)
            })
            .map(|connection| connection.server_id.clone()),
    );
    for config in servers.iter().filter(|server| server.enabled) {
        let specification = ConnectionSpecification::new(config, launch);
        let previous = remaining
            .iter()
            .position(|handle| handle.server_id == config.id)
            .map(|index| remaining.swap_remove(index));
        if let Some(mut previous) = previous {
            let unchanged = previous
                .specification
                .as_ref()
                .is_some_and(|old| old.matches(&specification));
            if unchanged
                && !force_reconnect
                && !forced_revocations.contains(&config.id)
                && !previous.lease.closed()
            {
                previous.tool_mode = config.tool_mode;
                previous.specification = Some(specification);
                next.push(previous);
                continue;
            }
            let revoked = forced_revocations.contains(&config.id)
                || previous
                    .specification
                    .as_ref()
                    .is_some_and(|old| old.requires_revocation(&specification));
            if revoked {
                revoke.push(config.id.clone());
                if let Err(error) = previous.shutdown().await {
                    tracing::error!(%error, "MCP revoked connection cleanup failed");
                }
            } else {
                rollback.insert(config.id.clone(), previous);
            }
        }
        next.extend(connect_mcp_servers(std::slice::from_ref(config), launch));
    }
    for previous in remaining {
        revoke.push(previous.server_id.clone());
        if let Err(error) = previous.shutdown().await {
            tracing::error!(%error, "MCP removed connection cleanup failed");
        }
    }
    if let Err(error) = revoke_retired_connections(retired, &revoke).await {
        tracing::error!(%error, "MCP retired connection revocation failed");
    }
    // All new servers initialize concurrently. Bound the whole wait, not N times
    // a per-server deadline. Never hold the publication registry during IO.
    let waits = next.iter().map(|connection| connection.lease.ready());
    let readiness = futures::future::join_all(waits).await;
    let mut published = Vec::new();
    for (connection, ready) in next.into_iter().zip(readiness) {
        let previous = rollback.remove(&connection.server_id);
        if let Err(error) = ready {
            tracing::warn!(server_id = %connection.server_id, connection_id = %connection.connection_id, %error, "MCP publication readiness failed");
            // A failed ordinary replacement must not make an otherwise healthy
            // server disappear. Revoked generations are never rollback sources.
            let _ = connection.lease.disconnect().await;
            if let Some(previous) = previous.filter(|previous| previous.lease.available()) {
                published.push(previous);
                continue;
            }
        } else if let Some(previous) = previous {
            tracing::info!(server_id = %previous.server_id, connection_id = %previous.connection_id, "MCP connection retired; existing bindings retained");
            retired.push(previous.lease.downgrade(previous.server_id.clone()));
        }
        published.push(connection);
    }
    published
}

/// First use after a dead transport coalesces reconnection under the registry
/// lock. Waiters receive the same connecting handle and wait outside the lock.
/// This never retries a dispatched tool call.
pub(crate) async fn connection_snapshot(
    registry: &Mutex<Vec<McpConnectionHandle>>,
) -> Vec<McpConnectionHandle> {
    let context = {
        let connections = registry.lock().await;
        if !connections
            .iter()
            .any(|connection| connection.lease.closed())
        {
            return connections.clone();
        }
        connections
            .iter()
            .find(|connection| connection.lease.closed())
            .and_then(|connection| connection.registry_context.clone())
    };
    // A repair must not create an untracked generation while refresh/package
    // mutation publishes another generation. Healthy snapshots remain immediate.
    let _refresh = match &context {
        Some(context) => Some(context.refresh.lock().await),
        None => None,
    };
    let mut connections = registry.lock().await;
    for connection in connections.iter_mut() {
        if !connection.lease.closed() {
            continue;
        }
        let Some(specification) = connection.specification.as_ref() else {
            continue;
        };
        if !connection.lease.active() {
            continue;
        }
        if let Some(mut replacement) = connect_mcp_servers(
            std::slice::from_ref(&specification.config),
            specification.launch.as_ref(),
        )
        .pop()
        {
            replacement.tool_source.mount_gate = connection.tool_source.mount_gate.clone();
            replacement.tool_source.locale_config = connection.tool_source.locale_config.clone();
            replacement.registry_context = connection.registry_context.clone();
            if let Some(context) = &connection.registry_context {
                let mut retired = context.retired.lock().await;
                retired.retain(RetiredConnection::alive);
                retired.push(connection.lease.downgrade(connection.server_id.clone()));
            }
            *connection = replacement;
        }
    }
    connections.clone()
}
