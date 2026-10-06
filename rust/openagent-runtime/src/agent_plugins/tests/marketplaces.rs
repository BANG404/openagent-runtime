use super::*;

#[tokio::test]
async fn marketplace_progress_precedes_package_activation() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let packages = temp.path().join("installed");
    let manifest = temp.path().join("marketplace.json");
    write(
        &source.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"progress-demo"}}"#,),
    );
    write(
        &manifest,
        r#"{"name":"test","plugins":[{"name":"progress-demo","source":"./source"}]}"#,
    );
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = events.clone();
    let destination = packages.join("progress-demo");
    let progress: PluginInstallReporter = std::sync::Arc::new(move |id, stage| {
        recorded
            .lock()
            .unwrap()
            .push((id.to_string(), stage, destination.exists()));
    });
    let installed = install_marketplace_plugin_with_progress(
        manifest,
        "progress-demo".into(),
        packages.clone(),
        temp.path().join("data"),
        progress,
    )
    .await
    .unwrap();
    assert_eq!(installed.id, "progress-demo");
    assert!(packages.join("progress-demo/plugin.json").is_file());
    let events = events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|(_, phase, _)| *phase)
            .collect::<Vec<_>>(),
        vec![
            PluginInstallStage::Preparing,
            PluginInstallStage::Validating,
            PluginInstallStage::Installing,
        ]
    );
    assert!(events
        .iter()
        .all(|(id, _, active)| id == "progress-demo" && !active));
}

#[test]
fn parses_marketplace_sources_and_rejects_escapes() {
    let temp = tempfile::tempdir().unwrap();
    let marketplace_root = temp.path().join(".agents/plugins");
    let plugin_root = temp.path().join(".agents/plugins/plugins/demo-plugin");
    write(
        &plugin_root.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"demo-plugin"}}"#),
    );
    let marketplace = marketplace_root.join("marketplace.json");
    write(
        &marketplace,
        r#"{
          "name":"local-marketplace",
          "interface":{"displayName":"Local Plugins"},
          "plugins":[
            {"name":"demo-plugin","source":{"source":"local","path":"./plugins/demo-plugin"},"policy":{"installation":"AVAILABLE","authentication":"ON_INSTALL"}},
            {"name":"escape-plugin","source":{"source":"local","path":"./../../../outside"}}
          ]
        }"#,
    );
    let installed = std::collections::HashSet::new();
    let parsed = parse_marketplace_file(&marketplace, &installed);
    assert_eq!(parsed.name, "local-marketplace");
    assert_eq!(parsed.display_name.as_deref(), Some("Local Plugins"));
    assert_eq!(parsed.plugins.len(), 2);
    assert!(parsed.plugins[0].error.is_none());
    assert!(parsed.plugins[1].error.is_some());
}

#[test]
fn accepts_official_marketplace_policy_and_git_subdir_paths() {
    let temp = tempfile::tempdir().unwrap();
    let marketplace = temp.path().join("marketplace.json");
    write(
        &marketplace,
        r#"{
          "name":"remote-marketplace",
          "plugins":[
            {"name":"qodo","source":{"source":"git-subdir","url":"https://github.com/example/plugins.git","path":"codex-packages/qodo","ref":"main"},"policy":{"installation":"AVAILABLE","authentication":"ON_USE","products":["CODEX"]}},
            {"name":"chat-only","source":{"source":"url","url":"https://github.com/example/chat.git"},"policy":{"installation":"AVAILABLE","authentication":"ON_INSTALL","products":["CHATGPT"]}}
          ]
        }"#,
    );
    let parsed = parse_marketplace_file(&marketplace, &std::collections::HashSet::new());
    assert_eq!(
        parsed.plugins[0].source.path.as_deref(),
        Some("codex-packages/qodo")
    );
    assert_eq!(parsed.plugins[0].authentication, "ON_USE");
    assert_eq!(parsed.plugins[0].products, vec!["CODEX"]);
    assert!(parsed.plugins[0].error.is_none());
    assert_eq!(
        parsed.plugins[1].error.as_deref(),
        Some("Marketplace policy excludes the CODEX product")
    );
}

#[tokio::test]
async fn discovers_repo_and_personal_marketplaces_and_installs_local_source() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    let plugin = workspace.join(".agents/plugins/plugins/demo-plugin");
    write(
        &plugin.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"demo-plugin","version":"1.0.0"}}"#),
    );
    let marketplace = workspace.join(".agents/plugins/marketplace.json");
    write(
        &marketplace,
        r#"{"name":"repo-marketplace","plugins":[{"name":"demo-plugin","source":"./plugins/demo-plugin","policy":{"installation":"AVAILABLE","authentication":"ON_INSTALL"}}]}"#,
    );
    let personal = home.join(".agents/plugins/marketplace.json");
    write(&personal, r#"{"name":"personal-marketplace","plugins":[]}"#);
    let packages = temp.path().join("installed");
    let data = temp.path().join("plugin-data");
    let discovered =
        discover_agent_plugin_marketplaces(Some(&workspace), Some(&home), &packages, &data).await;
    assert_eq!(discovered.len(), 2);
    let summary = install_marketplace_plugin(
        marketplace,
        "demo-plugin".to_string(),
        packages.clone(),
        data,
    )
    .await
    .unwrap();
    assert_eq!(summary.id, "demo-plugin");
    assert!(packages.join("demo-plugin/plugin.json").is_file());
}

#[test]
fn rejects_insecure_marketplace_sources() {
    let temp = tempfile::tempdir().unwrap();
    let marketplace = temp.path().join("marketplace.json");
    write(
        &marketplace,
        r#"{
          "name":"boundary-marketplace",
          "plugins":[
            {"name":"plaintext","source":{"source":"url","url":"http://example.com/plugin.zip"}},
            {"name":"credentials","source":{"source":"url","url":"https://user:pass@example.com/plugin.zip"}},
            {"name":"escaping","source":{"source":"git-subdir","url":"https://example.com/repo.git","path":"./../../outside"}},
            {"name":"bad-registry","source":{"source":"npm","package":"demo","registry":"http://registry.example.com"}},
            {"name":"no-package","source":{"source":"npm"}},
            {"name":"good","source":{"source":"npm","package":"@scope/demo","version":"^1.2.0","registry":"https://registry.example.com"}}
          ]
        }"#,
    );
    let parsed = parse_marketplace_file(&marketplace, &std::collections::HashSet::new());
    let entry = |name: &str| {
        parsed
            .plugins
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
    };
    for name in [
        "plaintext",
        "credentials",
        "escaping",
        "bad-registry",
        "no-package",
    ] {
        assert!(entry(name).error.is_some(), "{name} should be rejected");
    }
    assert!(entry("good").error.is_none());
    assert_eq!(entry("good").source.version.as_deref(), Some("^1.2.0"));
    assert_eq!(entry("good").source.package.as_deref(), Some("@scope/demo"));
}
