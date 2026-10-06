use super::*;

#[tokio::test]
async fn a_daemon_launch_carries_the_policy_resolved_for_the_running_session() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let root = packages.join("cua-driver");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"cua-driver","extensions":{{"openagent":{{"daemon":{{"command":"bin/driver.cmd","args":[],"capabilities":[],"transport":"stdio"}}}}}}}}"#
        ),
    );
    write(&root.join("bin/driver.cmd"), "@echo off\necho driver\n");
    let enabled = std::collections::BTreeMap::from([("cua-driver".to_string(), true)]);
    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::workspace_write(),
        Some(temp.path().to_path_buf()),
        None,
    );

    let resolved =
        resolve_installed_plugin_daemon(&packages, &data, &enabled, &launch, "cua-driver")
            .await
            .expect("the reserved daemon must resolve");
    assert_eq!(resolved.plugin_id, "cua-driver");
    #[cfg(windows)]
    {
        assert_eq!(resolved.command, "cmd.exe");
        assert_eq!(&resolved.args[..2], &["/d", "/c"]);
        assert!(resolved.args[2].ends_with("driver.cmd"));
    }
    #[cfg(not(windows))]
    assert!(resolved.command.ends_with("driver.cmd"));
    assert!(resolved
        .environment
        .iter()
        .any(|(name, _)| name == "PLUGIN_ROOT"));
    assert!(resolved
        .environment
        .iter()
        .any(|(name, value)| name == "PLUGIN_DATA" && value.ends_with("cua-driver")));

    assert_eq!(resolved.process_policy.exemption_reason(), None);
    let managed = resolved
        .process_policy
        .managed()
        .expect("a daemon without an explicit host-access grant remains confined");
    assert_eq!(managed.plugin_id(), "cua-driver");
    assert_eq!(managed.policy_root(), temp.path());
    assert!(managed
        .data_root()
        .ends_with(std::path::Path::new("plugin-data").join("cua-driver")));
    assert!(
        serde_json::to_value(&resolved)
            .unwrap()
            .get("process_policy")
            .is_none(),
        "a resolved policy is a runtime decision, not part of the launch contract"
    );
    assert!(serde_json::to_value(&resolved)
        .unwrap()
        .get("environment")
        .is_none());
}

#[tokio::test]
async fn a_scripted_package_launcher_reaches_the_host_as_a_node_program() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let root = packages.join("cua-driver");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"cua-driver","extensions":{{"openagent":{{"daemon":{{"command":"bin/cua-driver.mjs","args":["serve","--embedded"],"capabilities":["desktop-control"],"transport":"socket"}}}}}}}}"#
        ),
    );
    write(&root.join("bin/cua-driver.mjs"), "export {};\n");
    let enabled = std::collections::BTreeMap::from([("cua-driver".to_string(), true)]);

    let executable = resolve_plugin_executable(
        &load_installed_plugins(&packages, &data).await,
        &enabled,
        "cua-driver",
        &data,
    )
    .expect("the installed package supplies its own launcher");

    assert_eq!(
        executable.program, "node",
        "no supported platform executes a .mjs file, so the interpreter is part of the shape"
    );
    assert_eq!(executable.args.len(), 1);
    assert!(executable.args[0].ends_with("cua-driver.mjs"));
    assert!(Path::new(&executable.args[0]).is_absolute());
    assert!(
        Path::new(&executable.data_root).ends_with(Path::new("plugin-data").join("cua-driver")),
        "the package's writable root is the one every other plugin process uses: {}",
        executable.data_root
    );

    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::workspace_write(),
        Some(temp.path().to_path_buf()),
        None,
    );
    let daemon = resolve_installed_plugin_daemon(&packages, &data, &enabled, &launch, "cua-driver")
        .await
        .expect("the reserved daemon resolves through the same launcher");
    assert_eq!(daemon.command, "node");
    assert_eq!(
        daemon.args.len(),
        3,
        "the launcher precedes the arguments the package declared: {:?}",
        daemon.args
    );
    assert!(daemon.args[0].ends_with("cua-driver.mjs"));
    assert_eq!(
        daemon.args[1..],
        ["serve".to_string(), "--embedded".to_string()]
    );
    // A caller that starts the same package for another purpose — the host
    // stops the daemon through the launcher it started — takes the launcher's
    // own arguments from the descriptor instead of re-deriving `node` from a
    // file extension it no longer sees.
    assert_eq!(daemon.launcher_args, executable.args);
    assert_eq!(daemon.data_root, executable.data_root);
}

#[tokio::test]
async fn a_reserved_capability_without_its_package_names_what_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let enabled = std::collections::BTreeMap::from([("cua-driver".to_string(), true)]);

    let absent = resolve_plugin_executable(
        &load_installed_plugins(&packages, &data).await,
        &enabled,
        "cua-driver",
        &data,
    )
    .expect_err("an uninstalled package resolves to nothing");
    assert!(absent.contains("cua-driver"), "{absent}");
    assert!(absent.contains("not installed"), "{absent}");

    let root = packages.join("cua-driver");
    write(
        &root.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"cua-driver"}}"#),
    );
    let installed = load_installed_plugins(&packages, &data).await;
    let no_daemon = resolve_plugin_executable(&installed, &enabled, "cua-driver", &data)
        .expect_err("a package that declares no executable cannot supply one");
    assert!(
        no_daemon.contains("does not declare a daemon"),
        "{no_daemon}"
    );

    let disabled = std::collections::BTreeMap::from([("cua-driver".to_string(), false)]);
    let off = resolve_plugin_executable(&installed, &disabled, "cua-driver", &data)
        .expect_err("a disabled package does not start a reserved capability");
    assert!(off.contains("not installed or enabled"), "{off}");
}

#[test]
fn executable_launch_keeps_paths_as_arguments() {
    #[cfg(windows)]
    {
        assert_eq!(
            plugin_process_path(Path::new(r"\\?\C:\plugins\it's demo\step.mjs")),
            r"C:\plugins\it's demo\step.mjs"
        );
        assert_eq!(
            plugin_process_path(Path::new(r"\\?\UNC\server\share\step.mjs")),
            r"\\server\share\step.mjs"
        );
        assert_eq!(
            plugin_process_path(Path::new(r"\\?\Volume{9f}\step.mjs")),
            r"\\?\Volume{9f}\step.mjs"
        );
    }
    let root = Path::new("/plugins/it's demo");
    let script = root.join("bin/step.mjs");
    let launch = executable_launch(root, &script, Path::new("/data"));
    assert_eq!(launch.program, "node");
    assert_eq!(launch.args, vec![plugin_process_path(&script)]);
    let native = root.join("bin/tool.exe");
    let launch = executable_launch(root, &native, Path::new("/data"));
    assert_eq!(launch.program, plugin_process_path(&native));
    assert!(launch.args.is_empty());
}

#[test]
fn plugin_hooks_invoke_the_contained_executable() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let root = packages.join("hook-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"hook-plugin","version":"1.0.0","extensions":{{"openagent":{{"capabilities":["automation"],"automation":[{{"id":"after-tool","event":"after_tool","matcher":"*","timeout_secs":15,"command":"hooks/after-tool.cmd"}}]}}}}}}"#
        ),
    );
    write(&root.join("hooks/after-tool.cmd"), "@echo off\necho hook\n");

    let hooks = automation_hooks_from_installed_plugins(&packages, &data);
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0].id, "plugin:hook-plugin:after-tool");
    let AutomationHookAction::Command { command } = &hooks[0].action else {
        panic!("plugin automation must stay a command action");
    };
    assert!(command.contains("after-tool.cmd"));
    assert!(
        !command.contains(r"\\?\"),
        "a verbatim path cannot be executed: {command}"
    );
    assert!(Path::new(command).is_absolute());
}
