//! Bind product startup policy to engine package operations.
use openagent_app::plugin_updates::{
    PluginUpdateBackend, PluginUpdateCandidate, PluginUpdateReport,
};
use openagent_runtime::agent_plugins::{self, AgentPluginRoots};
use std::time::Duration;

struct EnginePluginUpdates(AgentPluginRoots);

impl PluginUpdateBackend for EnginePluginUpdates {
    async fn check(&self) -> PluginUpdateReport {
        let report = agent_plugins::check_plugin_updates(
            self.0.packages.clone(),
            self.0.data.clone(),
            self.0.cache.clone(),
        )
        .await;
        PluginUpdateReport {
            successful: matches!(
                report.check.status,
                agent_plugins::AgentPluginUpdateCheckStatus::Ok
            ),
            updates: report
                .updates
                .into_iter()
                .map(|update| PluginUpdateCandidate {
                    id: update.id,
                    available: update.update_available,
                    stale: update.stale,
                    failed: update.error.is_some(),
                })
                .collect(),
        }
    }

    async fn update(&self, id: &str, timeout: Duration) -> Result<(), String> {
        agent_plugins::update_plugin_with_timeout(
            id.to_string(),
            self.0.packages.clone(),
            self.0.data.clone(),
            self.0.cache.clone(),
            timeout,
        )
        .await
        .map(|_| ())
    }
}

pub(crate) async fn synchronize_plugins_for_runtime(version: &str) -> Result<(), String> {
    let roots = AgentPluginRoots::under(openagent_runtime::config::config_dir());
    let marker = roots.cache.with_file_name("plugin-runtime-version.json");
    openagent_app::plugin_updates::synchronize_plugins_for_runtime(
        version,
        &marker,
        &EnginePluginUpdates(roots),
    )
    .await
}
