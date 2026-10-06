//! Product policy: synchronize installed subscriptions before plugin processes
//! are mounted following a Runtime release change. RuntimeBuilder stays inert.
use openagent_runtime::agent_plugins::{self, AgentPluginRoots};
use std::time::Duration;

pub async fn synchronize_plugins_for_runtime(version: &str) -> Result<(), String> {
    let roots = AgentPluginRoots::under(openagent_runtime::config::config_dir());
    synchronize_plugins_at(roots, version).await
}

async fn synchronize_plugins_at(roots: AgentPluginRoots, version: &str) -> Result<(), String> {
    let marker = roots.cache.with_file_name("plugin-runtime-version.json");
    let identity = serde_json::json!({
        "schema_version": 1,
        "runtime_version": version,
        "plugin_protocol": openagent_runtime::plugin_compatibility::current_version(),
    });
    if tokio::fs::read(&marker)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .as_ref()
        == Some(&identity)
    {
        return Ok(());
    }
    // The primary desktop lock is held by the caller; no package processes or
    // agent execution have started. Keep offline startup bounded.
    let report = tokio::time::timeout(
        Duration::from_secs(8),
        agent_plugins::check_plugin_updates(
            roots.packages.clone(),
            roots.data.clone(),
            roots.cache.clone(),
        ),
    )
    .await
    .map_err(|_| "plugin update check timed out; retry on next startup".to_string())?;
    let mut failed = report
        .updates
        .iter()
        .any(|item| item.error.is_some() || item.stale);
    failed |= !matches!(
        report.check.status,
        agent_plugins::AgentPluginUpdateCheckStatus::Ok
    );
    let started = std::time::Instant::now();
    for update in report
        .updates
        .iter()
        .filter(|item| item.update_available && !item.stale && item.error.is_none())
    {
        if started.elapsed() > Duration::from_secs(25) {
            failed = true;
            break;
        }
        if let Err(error) = agent_plugins::update_plugin_with_timeout(
            update.id.clone(),
            roots.packages.clone(),
            roots.data.clone(),
            roots.cache.clone(),
            Duration::from_secs(5),
        )
        .await
        {
            eprintln!(
                "[openagent] Plugin '{}' update deferred: {error}",
                update.id
            );
            failed = true;
        }
    }
    if failed {
        return Err(
            "some plugin updates were deferred; existing packages and data were preserved".into(),
        );
    }
    tokio::fs::create_dir_all(marker.parent().ok_or("plugin update state has no parent")?)
        .await
        .map_err(|error| error.to_string())?;
    // A torn derived marker only repeats the check; package state is separate.
    tokio::fs::write(
        marker,
        serde_json::to_vec(&identity).map_err(|error| error.to_string())?,
    )
    .await
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn successful_identity_skips_and_changed_runtime_retries_without_losing_data() {
        let temp = tempfile::tempdir().unwrap();
        let roots = AgentPluginRoots::under(temp.path().to_path_buf());
        synchronize_plugins_at(roots.clone(), "1.0.0")
            .await
            .unwrap();
        let plugin = roots.packages.join("local-plugin");
        tokio::fs::create_dir_all(&plugin).await.unwrap();
        let manifest = br#"{"name":"local-plugin","version":"1.0.0","repository":"https://gitlab.com/example/plugin"}"#;
        tokio::fs::write(plugin.join("plugin.json"), manifest)
            .await
            .unwrap();
        tokio::fs::create_dir_all(&roots.data).await.unwrap();
        tokio::fs::write(roots.data.join("retained"), b"user data")
            .await
            .unwrap();
        synchronize_plugins_at(roots.clone(), "1.0.0")
            .await
            .unwrap();
        assert!(synchronize_plugins_at(roots.clone(), "1.1.0")
            .await
            .is_err());
        assert_eq!(
            tokio::fs::read(plugin.join("plugin.json")).await.unwrap(),
            manifest
        );
        assert_eq!(
            tokio::fs::read(roots.data.join("retained")).await.unwrap(),
            b"user data"
        );
        let marker: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(roots.cache.with_file_name("plugin-runtime-version.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(marker["runtime_version"], "1.0.0");
    }
}
