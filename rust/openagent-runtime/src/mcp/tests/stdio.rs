use super::*;

#[cfg(windows)]
#[tokio::test]
async fn shutdown_reaps_a_process_during_the_mcp_handshake() {
    let temp = tempfile::tempdir().unwrap();
    let held = temp.path().join("held.txt");
    let ready = temp.path().join("ready.txt");
    let script = format!(
        "$f=[IO.File]::Open('{}', 'Create', 'Write', 'None'); \
         [IO.File]::WriteAllText('{}', 'ready'); Start-Sleep -Seconds 60",
        held.display(),
        ready.display()
    );
    let cfg: McpServerConfig = serde_json::from_value(serde_json::json!({
        "id": "handshake-fixture", "name": "handshake-fixture",
        "command": "powershell.exe", "args": ["-NoProfile", "-Command", script],
        "enabled": true, "transport": "stdio"
    }))
    .unwrap();
    let mut connections = super::connect_mcp_servers(&[cfg], None);
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        std::fs::remove_file(&held).is_err(),
        "fixture must hold a Windows file lock"
    );
    connections.pop().unwrap().shutdown().await.unwrap();
    std::fs::remove_file(held).expect("shutdown must release the process's file locks");
}

#[test]
fn a_plugin_identity_is_never_persisted_with_the_entry() {
    let temp = tempfile::tempdir().unwrap();
    let mut cfg = stdio_entry("plugin:example:tools", true);
    cfg.plugin_process = Some(plugin_identity(temp.path()));

    let persisted = serde_json::to_value(&cfg).expect("an entry must serialize");
    assert!(persisted.get("plugin_process").is_none());

    let restored: McpServerConfig =
        serde_json::from_value(persisted).expect("a persisted entry must deserialize");
    assert!(
        restored.plugin_process.is_none(),
        "identity comes from the package loader, never from stored configuration"
    );
}

#[test]
fn a_plugin_owned_entry_without_an_identity_is_refused() {
    let cfg = stdio_entry("plugin:example:tools", true);

    let error = confinement_error(&cfg, None);

    assert!(error.contains("no kernel process identity"), "{error}");
}

#[test]
fn user_authored_entries_are_unmanaged_but_reserved_plugin_entries_require_identity() {
    let user = stdio_entry("user-server", false);
    assert!(resolve_stdio_confinement(&user, None)
        .expect("a user-authored entry is not a plugin process")
        .is_none());

    // The persisted Cua entry is plugin-owned. Its package mount supplies
    // the identity at launch; a bare stored entry must fail closed like any
    // other plugin process rather than start without a policy.
    let reserved = stdio_entry("cua-driver", true);
    let error = confinement_error(&reserved, None);
    assert!(error.contains("no kernel process identity"), "{error}");
}

#[test]
fn a_confined_plugin_entry_carries_the_plugin_data_write_grant() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let identity = plugin_identity(temp.path());
    let mut cfg = stdio_entry("plugin:example:tools", true);
    cfg.plugin_process = Some(identity.clone());
    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::workspace_write(),
        Some(workspace.clone()),
        Some(Arc::new(RecordingSandbox)),
    );

    let confinement = resolve_stdio_confinement(&cfg, Some(&launch))
        .expect("a managed session must confine the plugin process")
        .expect("a plugin-owned entry is confined rather than exempt");

    assert_eq!(confinement.identity.plugin_id(), "example");
    assert_eq!(confinement.policy.policy_root(), workspace.as_path());
    let crate::permissions::PermissionProfile::Managed { file_system, .. } =
        confinement.policy.profile()
    else {
        panic!("a confined policy must have a managed profile");
    };
    assert!(file_system.entries.iter().any(|entry| {
        entry.access == crate::permissions::FileSystemAccess::Write
            && matches!(&entry.path,
                crate::permissions::FileSystemPermissionPath::Absolute { path }
                    if std::path::Path::new(path) == identity.data_root())
    }));
    assert_eq!(
        resolve_stdio_cwd(&cfg, Some(&confinement)),
        Some(identity.package_root().to_path_buf()),
        "a confined plugin server must not inherit the application working directory"
    );
}

#[test]
fn a_runtime_without_a_sandbox_refuses_to_start_a_plugin_process() {
    let temp = tempfile::tempdir().unwrap();
    let mut cfg = stdio_entry("plugin:example:tools", true);
    cfg.plugin_process = Some(plugin_identity(temp.path()));
    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::workspace_write(),
        Some(temp.path().to_path_buf()),
        None,
    );

    let error = confinement_error(&cfg, Some(&launch));

    assert!(error.contains("no process sandbox"), "{error}");
}
