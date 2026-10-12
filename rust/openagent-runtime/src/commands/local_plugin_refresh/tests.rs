use super::*;
use crate::{agent_plugins::AgentPluginRoots, config::Config, OpenAgentRuntime};

async fn fixture() -> (
    tempfile::TempDir,
    std::sync::Arc<OpenAgentRuntime>,
    std::path::PathBuf,
) {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("plugin.json"), r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"local-fixture","version":"1.0.0"}"#).unwrap();
    std::fs::write(source.join("code.mjs"), "original").unwrap();
    let roots = AgentPluginRoots::under(directory.path());
    let runtime = OpenAgentRuntime::builder(Config::default())
        .agent_plugin_roots(roots)
        .build()
        .unwrap()
        .runtime;
    crate::commands::install_agent_plugin(runtime.state(), source.to_string_lossy().into())
        .await
        .unwrap();
    start_local_plugin_source_watcher(&runtime);
    (directory, runtime, source)
}

#[tokio::test]
async fn local_refresh_preserves_data_and_defers_across_runtime_processes() {
    let (directory, runtime, source) = fixture().await;
    let roots = AgentPluginRoots::under(directory.path());
    let installed = roots.packages.join("local-fixture");
    std::fs::create_dir_all(roots.data.join("local-fixture")).unwrap();
    std::fs::write(roots.data.join("local-fixture/state"), "retained").unwrap();
    let peer = OpenAgentRuntime::builder(Config::default())
        .agent_plugin_roots(roots.clone())
        .build()
        .unwrap()
        .runtime;
    start_local_plugin_source_watcher(&peer);
    let mut peer_events = peer.subscribe();
    let guard = peer
        .state()
        .conversation_run_locks
        .try_acquire("active")
        .await
        .unwrap();
    std::fs::write(source.join("code.mjs"), "changed without version bump").unwrap();
    let report = refresh_local_agent_plugins(runtime.state(), None)
        .await
        .unwrap();
    assert_eq!(report.deferred, ["local-fixture"]);
    assert_eq!(
        std::fs::read_to_string(installed.join("code.mjs")).unwrap(),
        "original"
    );
    drop(guard);
    let report = refresh_local_agent_plugins(runtime.state(), None)
        .await
        .unwrap();
    assert_eq!(report.updated, ["local-fixture"]);
    assert!(report.errors.is_empty());
    assert_eq!(
        std::fs::read_to_string(installed.join("code.mjs")).unwrap(),
        "changed without version bump"
    );
    assert_eq!(
        std::fs::read_to_string(roots.data.join("local-fixture/state")).unwrap(),
        "retained"
    );
    assert!(refresh_local_agent_plugins(runtime.state(), None)
        .await
        .unwrap()
        .updated
        .is_empty());
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if peer_events.recv().await.unwrap().name == "agent-plugins-changed" {
                break;
            }
        }
    })
    .await
    .expect("peer must reload connections after another Runtime activates the package");
    let _update = runtime
        .state()
        .conversation_run_locks
        .try_package_update()
        .unwrap();
    assert!(peer
        .state()
        .conversation_run_locks
        .try_acquire("new turn")
        .await
        .is_err());
}

#[tokio::test]
async fn invalid_or_missing_sources_preserve_package_and_association_and_recover() {
    let (directory, runtime, source) = fixture().await;
    let roots = AgentPluginRoots::under(directory.path());
    std::fs::write(
        directory
            .path()
            .join("plugin-local-sources/broken-fixture.json"),
        "{",
    )
    .unwrap();
    let before = agent_plugins::local_plugin_sources(&roots.data).unwrap()["local-fixture"]
        .digest
        .clone();
    std::fs::write(source.join("plugin.json"), "{").unwrap();
    let report = refresh_local_agent_plugins(runtime.state(), None)
        .await
        .unwrap();
    assert!(report.errors.contains_key("local-fixture"));
    assert_eq!(
        agent_plugins::local_plugin_sources(&roots.data).unwrap()["local-fixture"].digest,
        before
    );
    assert_eq!(
        std::fs::read_to_string(roots.packages.join("local-fixture/code.mjs")).unwrap(),
        "original"
    );
    std::fs::rename(&source, directory.path().join("gone")).unwrap();
    assert!(refresh_local_agent_plugins(runtime.state(), None)
        .await
        .unwrap()
        .errors
        .contains_key("local-fixture"));
    std::fs::rename(directory.path().join("gone"), &source).unwrap();
    std::fs::write(source.join("plugin.json"), r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"local-fixture","version":"2.0.0"}"#).unwrap();
    assert_eq!(
        refresh_local_agent_plugins(runtime.state(), None)
            .await
            .unwrap()
            .updated,
        ["local-fixture"]
    );
}

#[tokio::test]
async fn daemon_refresh_requires_native_release_and_resume_and_consumes_tokens_once() {
    let (directory, runtime, source) = fixture().await;
    let roots = AgentPluginRoots::under(directory.path());
    let manifest = serde_json::json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json", "name":"local-fixture", "version":"1.0.0", "extensions":{"openagent":{"daemon":{"command":"code.mjs","transport":"stdio","args":[],"capabilities":[]}}}});
    std::fs::write(
        roots.packages.join("local-fixture/plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(source.join("code.mjs"), "updated and daemon removed").unwrap();
    let mut events = runtime.subscribe();
    let responding = runtime.clone();
    let host = tokio::spawn(async move {
        for expected in [
            "agent-plugin-refresh-prepare",
            "agent-plugin-refresh-resume",
        ] {
            loop {
                let event = events.recv().await.unwrap();
                if event.name != expected {
                    continue;
                }
                let token = event.payload["token"].as_str().unwrap().to_owned();
                if expected.ends_with("resume") {
                    assert_eq!(event.payload["restart"], false);
                }
                complete_local_plugin_refresh_preparation(responding.state(), token.clone(), None)
                    .await
                    .unwrap();
                assert!(
                    complete_local_plugin_refresh_preparation(responding.state(), token, None)
                        .await
                        .is_err()
                );
                break;
            }
        }
    });
    let report = refresh_local_agent_plugins(runtime.state(), None)
        .await
        .unwrap();
    assert_eq!(report.updated, ["local-fixture"]);
    assert!(report.errors.is_empty());
    host.await.unwrap();
}

#[tokio::test]
async fn source_watcher_detects_assets_and_manual_reinstall_associates_legacy_package() {
    let (directory, runtime, source) = fixture().await;
    let roots = AgentPluginRoots::under(directory.path());
    agent_plugins::forget_local_plugin_source(&roots.data, "local-fixture").unwrap();
    assert!(crate::commands::list_agent_plugins(runtime.state())
        .await
        .unwrap()[0]
        .local_source
        .is_none());
    let installed =
        crate::commands::install_agent_plugin(runtime.state(), source.to_string_lossy().into())
            .await
            .unwrap();
    assert!(installed.local_source.is_some());
    std::fs::write(source.join("new-asset.txt"), "new").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            if roots.packages.join("local-fixture/new-asset.txt").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    crate::commands::uninstall_agent_plugin(runtime.state(), "local-fixture".into())
        .await
        .unwrap();
    assert!(agent_plugins::local_plugin_sources(&roots.data)
        .unwrap()
        .is_empty());
}
