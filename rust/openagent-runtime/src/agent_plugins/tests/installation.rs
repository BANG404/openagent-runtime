use super::*;

#[test]
fn catalog_preserves_active_transactions_and_recovers_after_their_locks_release() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("data");
    std::fs::create_dir_all(&packages).unwrap();
    let first = active_plugin_transaction(&packages).unwrap();
    let second = active_plugin_transaction(&packages).unwrap();
    let staging = packages.join(".first.1234.installing");
    let updating = packages.join(".second.5678.updating");
    let backup = packages.join(".second.5678.backup");
    for (directory, name) in [
        (&staging, "first"),
        (&updating, "second"),
        (&backup, "second"),
    ] {
        write(
            &directory.join("plugin.json"),
            &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"{name}"}}"#),
        );
    }
    assert!(load_all_blocking(&packages, &data).is_empty());
    assert!(staging.exists());
    assert!(updating.exists());
    assert!(backup.exists());
    drop(second);
    assert!(load_all_blocking(&packages, &data).is_empty());
    assert!(
        staging.exists(),
        "one finished task must not expose the other's staging to recovery"
    );
    drop(first);
    let plugins = load_all_blocking(&packages, &data);
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].summary.id, "second");
    assert!(!staging.exists());
    assert!(!updating.exists());
    assert!(!backup.exists());
}

#[test]
fn recovers_interrupted_plugin_replacements() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    std::fs::create_dir_all(&packages).unwrap();
    let backup = packages.join(".portable-plugin.1234.backup");
    write(
        &backup.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin"}}"#),
    );
    std::fs::create_dir_all(packages.join(".portable-plugin.5678.updating")).unwrap();
    recover_plugin_transactions(&packages);
    assert!(packages.join("portable-plugin/plugin.json").is_file());
    assert!(!packages.join(".portable-plugin.5678.updating").exists());
}

#[tokio::test]
async fn installs_a_valid_package_and_preserves_data_on_uninstall() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    write(
        &source.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin"}}"#),
    );
    write(
        &source.join("mcp.json"),
        &format!(r#"{{"$schema":"{MCP_SCHEMA_1_0}","mcpServers":{{}}}}"#),
    );
    let summary = install_plugin(source, packages.clone(), data.clone())
        .await
        .unwrap();
    assert_eq!(summary.name, "portable-plugin");
    std::fs::create_dir_all(data.join("portable-plugin")).unwrap();
    std::fs::write(data.join("portable-plugin/state"), "saved").unwrap();

    uninstall_plugin("portable-plugin".to_string(), packages.clone())
        .await
        .unwrap();
    assert!(!packages.join("portable-plugin").exists());
    assert!(data.join("portable-plugin/state").exists());
}
