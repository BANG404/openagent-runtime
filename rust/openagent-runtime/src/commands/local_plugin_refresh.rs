//! One mutation path for automatic source watching and explicit refresh.
use crate::{agent_plugins, state::AppState};
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

pub(crate) async fn prepare_host_plugin_refresh(
    state: &AppState,
    id: &str,
    daemon: bool,
) -> Result<(), String> {
    host_plugin_refresh_phase(state, id, daemon, "agent-plugin-refresh-prepare", true).await
}

async fn host_plugin_refresh_phase(
    state: &AppState,
    id: &str,
    daemon: bool,
    event: &str,
    restart: bool,
) -> Result<(), String> {
    if !daemon {
        return Ok(());
    }
    let token = uuid::Uuid::new_v4().to_string();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    state
        .plugin_refresh_ready
        .lock()
        .await
        .insert(token.clone(), sender);
    let result = state.events.emit(
        event,
        serde_json::json!({"id": id, "token": token, "restart": restart}),
    );
    let result = match result {
        Ok(()) => match tokio::time::timeout(std::time::Duration::from_secs(30), receiver).await {
            Ok(Ok(result)) => result,
            _ => Err(
                "Local refresh is waiting for the desktop to release its plugin daemon".to_string(),
            ),
        },
        Err(error) => Err(error.to_string()),
    };
    state.plugin_refresh_ready.lock().await.remove(&token);
    result
}

pub(super) async fn activate_prepared_local_plugin(
    state: &AppState,
    prepared: agent_plugins::PreparedLocalPlugin,
) -> Result<agent_plugins::AgentPluginSummary, String> {
    let roots = state
        .agent_plugin_roots
        .as_ref()
        .ok_or("Agent Plugin support is not configured")?;
    let id = prepared.id.clone();
    let previous = agent_plugins::local_plugin_sources(&roots.data)?.remove(&id);
    let active = agent_plugins::inspect_plugin_source(&roots.packages.join(&id), &roots.data);
    let daemon = active.daemon.is_some();
    if let Err(error) = prepare_host_plugin_refresh(state, &id, daemon).await {
        let _ =
            host_plugin_refresh_phase(state, &id, daemon, "agent-plugin-refresh-resume", daemon)
                .await;
        return Err(error);
    }
    let result = super::agent_plugins::mutate_plugin_package(
        state,
        &id,
        agent_plugins::activate_local_plugin(prepared),
    )
    .await;
    let current = agent_plugins::inspect_plugin_source(&roots.packages.join(&id), &roots.data);
    if let Err(error) = host_plugin_refresh_phase(
        state,
        &id,
        daemon,
        "agent-plugin-refresh-resume",
        current.daemon.is_some(),
    )
    .await
    {
        // Keep the source pending so a failed native restart is retried, even
        // though package replacement itself completed successfully.
        if let Some(previous) = previous {
            agent_plugins::save_local_plugin_source(&roots.data, &id, &previous)?;
        }
        return Err(error);
    }
    result
}

pub async fn complete_local_plugin_refresh_preparation(
    state: &AppState,
    token: String,
    error: Option<String>,
) -> Result<(), String> {
    let sender = state
        .plugin_refresh_ready
        .lock()
        .await
        .remove(&token)
        .ok_or("Unknown plugin refresh preparation")?;
    sender
        .send(error.map_or(Ok(()), Err))
        .map_err(|_| "Plugin refresh preparation expired".to_string())
}

pub async fn refresh_local_agent_plugins(
    state: &AppState,
    id: Option<String>,
) -> Result<agent_plugins::LocalPluginRefreshReport, String> {
    let _serial = state.local_plugin_refresh_lock.lock().await;
    let roots = state
        .agent_plugin_roots
        .clone()
        .ok_or("Agent Plugin support is not configured")?;
    let sources = agent_plugins::local_plugin_sources(&roots.data)?;
    let mut report = agent_plugins::LocalPluginRefreshReport::default();
    for (plugin_id, record) in sources {
        if id.as_ref().is_some_and(|id| id != &plugin_id) {
            continue;
        }
        if !roots.packages.join(&plugin_id).exists() {
            continue;
        }
        let source = record.source.clone();
        let digest = tokio::task::spawn_blocking(move || {
            agent_plugins::local_plugin_digest(std::path::Path::new(&source))
        })
        .await
        .map_err(|error| error.to_string())?;
        match digest {
            Ok(digest) if digest == record.digest => continue,
            Err(error) => {
                report.errors.insert(plugin_id, error);
                continue;
            }
            _ => {}
        }
        if !state
            .conversation_run_locks
            .active_conversations()
            .await
            .is_empty()
        {
            report.deferred.push(plugin_id);
            continue;
        }
        let prepared = match agent_plugins::prepare_local_plugin(
            roots.clone(),
            plugin_id.clone(),
            record.source,
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                report.errors.insert(plugin_id, error);
                continue;
            }
        };
        let Some(_maintenance) = state.conversation_run_locks.try_package_update() else {
            report.deferred.push(plugin_id);
            continue;
        };
        match activate_prepared_local_plugin(state, prepared).await {
            Ok(_) => {
                super::skills_files_mcp::refresh_mcp_servers(state, "local_plugin_refresh").await?;
                super::agent_plugins::refresh_plugin_automation_hooks(state).await?;
                report.updated.push(plugin_id);
            }
            Err(error) => {
                report.errors.insert(plugin_id, error);
            }
        }
    }
    if !report.updated.is_empty() {
        state
            .events
            .emit(
                "agent-plugins-changed",
                serde_json::json!({"ids": report.updated}),
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(report)
}

pub fn start_local_plugin_source_watcher(runtime: &std::sync::Arc<crate::state::OpenAgentRuntime>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = std::sync::Arc::downgrade(runtime);
    let data = runtime
        .state()
        .agent_plugin_roots
        .as_ref()
        .map(|roots| roots.data.clone());
    let Some(data) = data else {
        return;
    };
    let mut observed = agent_plugins::local_plugin_sources(&data)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, source)| (id, source.digest))
        .collect::<BTreeMap<_, _>>();
    handle.spawn(async move {
        let mut previous_errors = BTreeMap::new();
        let mut previous_deferred = Vec::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let Some(runtime) = weak.upgrade() else {
                break;
            };
            match refresh_local_agent_plugins(runtime.state(), None).await {
                Ok(report) => {
                    // A peer Runtime can activate the shared package. Reload this
                    // Runtime's connections too, without copying the package again.
                    let current = agent_plugins::local_plugin_sources(&data).unwrap_or_default().into_iter().map(|(id, source)| (id, source.digest)).collect::<BTreeMap<_, _>>();
                    let changed = current.iter().filter(|(id, digest)| observed.get(*id) != Some(*digest) && !report.updated.contains(id)).map(|(id, _)| id.clone()).collect::<Vec<_>>();
                    if changed.is_empty() {
                        observed = current;
                    } else if let Some(_maintenance) = runtime.state().conversation_run_locks.try_package_update() {
                        if super::skills_files_mcp::refresh_mcp_servers(runtime.state(), "local_plugin_peer_update").await.is_ok() && super::agent_plugins::refresh_plugin_automation_hooks(runtime.state()).await.is_ok() {
                            observed = current;
                            let _ = runtime.state().events.emit("agent-plugins-changed", serde_json::json!({"ids": changed}));
                        }
                    }
                    if report.errors != previous_errors || report.deferred != previous_deferred {
                        let _ = runtime.state().events.emit("agent-plugin-local-refresh-status", serde_json::json!({"errors": report.errors, "deferred": report.deferred}));
                        previous_errors = report.errors;
                        previous_deferred = report.deferred;
                    }
                }
                Err(error) => tracing::warn!(%error, "local plugin source scan failed"),
            }
        }
    });
}
