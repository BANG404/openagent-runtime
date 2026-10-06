use super::*;

#[test]
fn package_command_aliases_share_one_catalog_key_but_keep_both_routes() {
    assert_eq!(command_catalog_name("goal", "goal"), "goal");
    assert_eq!(command_catalog_name("goal", "goal:goal"), "goal");
    assert_eq!(command_catalog_name("goal", "/goal:goal"), "goal");
    assert_eq!(command_catalog_name("goal", "goal:run"), "goal:run");
    assert!(command_matches_name("goal", "goal:goal", "goal"));
    assert!(command_matches_name("goal", "goal:goal", "goal:goal"));
    assert!(command_matches_name("goal", "goal", "goal:goal"));
    assert!(!command_matches_name("goal", "goal:run", "goal"));
}

#[tokio::test]
async fn loads_and_filters_portable_commands() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let root = packages.join("command-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"command-plugin","extensions":{{"openagent":{{"commands":[{{"id":"summarize","label":"Summarize","description":"Summarize the conversation","argument":"required_text","command":"bin/run.cmd","timeout_secs":12}}]}}}}}}"#
        ),
    );
    write(&root.join("bin/run.cmd"), "@echo off\necho prompt\n");

    let loaded = load_one(&root, &data);
    assert!(loaded.summary.error.is_none());
    assert_eq!(loaded.summary.commands, vec!["/command-plugin:summarize"]);
    assert_eq!(loaded.summary.command_specs.len(), 1);
    assert_eq!(
        loaded.summary.command_specs[0].id,
        "plugin:command-plugin:summarize"
    );
    assert_eq!(loaded.summary.command_specs[0].argument, "required_text");

    let enabled = std::collections::BTreeMap::from([("command-plugin".to_string(), true)]);
    let specs = installed_plugin_command_specs(&packages, &data, &enabled).await;
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "command-plugin:summarize");
    assert_eq!(specs[0].plugin_id.as_deref(), Some("command-plugin"));
    assert_eq!(specs[0].label.as_deref(), Some("Summarize"));

    let disabled = std::collections::BTreeMap::from([("command-plugin".to_string(), false)]);
    assert!(installed_plugin_command_specs(&packages, &data, &disabled)
        .await
        .is_empty());

    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::workspace_write(),
        Some(workspace.clone()),
        None,
    );
    let resolved = resolve_installed_plugin_command(
        &packages,
        &data,
        &enabled,
        &launch,
        "command-plugin:summarize",
    )
    .await
    .expect("valid command should resolve");
    assert_eq!(resolved.plugin_id, "command-plugin");
    assert_eq!(resolved.timeout_secs, 12);
    assert!(resolved.command.contains("run.cmd"));

    let policy = resolved
        .process_policy
        .managed()
        .expect("a managed session must confine the plugin command");
    assert_eq!(policy.plugin_id(), "command-plugin");
    assert_eq!(
        policy.data_root(),
        std::fs::canonicalize(data.join("command-plugin")).unwrap(),
        "the command must share the package's own data root"
    );
    assert_eq!(
        policy.policy_root(),
        workspace,
        "the command is confined under the workspace active at launch"
    );

    let disabled_session = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::disabled(),
        None,
        None,
    );
    let resolved = resolve_installed_plugin_command(
        &packages,
        &data,
        &enabled,
        &disabled_session,
        "command-plugin:summarize",
    )
    .await
    .expect("a disabled session profile still resolves the command");
    assert_eq!(resolved.process_policy.managed(), None);
    assert_eq!(
        resolved.process_policy.exemption_reason(),
        Some(crate::plugin_process_policy::SESSION_PROFILE_DISABLED_REASON),
        "a disabled session profile is an exemption with a recorded reason"
    );
}

#[tokio::test]
async fn package_id_command_has_one_short_catalog_entry_and_two_routes() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let root = packages.join("goal");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"goal","extensions":{{"openagent":{{"commands":[{{"id":"goal","label":"Goal","description":"Run a package-owned goal","argument":"optional_text","command":"bin/goal.mjs"}}]}}}}}}"#
        ),
    );
    write(
        &root.join("bin/goal.mjs"),
        "process.stdout.write('prompt');\n",
    );

    let enabled = std::collections::BTreeMap::from([("goal".to_string(), true)]);
    let specs = installed_plugin_command_specs(&packages, &data, &enabled).await;
    assert_eq!(
        specs.len(),
        1,
        "the short alias must not duplicate the command"
    );
    assert_eq!(specs[0].name, "goal");
    assert_eq!(specs[0].argument, CommandArgument::OptionalText);
    assert_eq!(specs[0].plugin_id.as_deref(), Some("goal"));

    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let launch = PluginProcessLaunch::new(
        crate::permissions::PermissionProfile::workspace_write(),
        Some(workspace),
        None,
    );
    for route in ["goal", "goal:goal"] {
        let resolved = resolve_installed_plugin_command(&packages, &data, &enabled, &launch, route)
            .await
            .expect("both the short and namespaced route should resolve");
        assert_eq!(resolved.plugin_id, "goal");
        assert_eq!(resolved.name, "goal:goal");
    }
}

#[test]
fn rejects_invalid_portable_command_descriptors() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("command-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"command-plugin","extensions":{{"openagent":{{"commands":[{{"id":"bad-path","command":"../outside","argument":"none"}},{{"id":"bad-argument","command":"bin/run","argument":"optional"}},{{"id":"bad-timeout","command":"bin/run","timeout_secs":0}},{{"id":"unknown-field","command":"bin/run","extra":true}}]}}}}}}"#
        ),
    );

    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    assert!(loaded.summary.command_specs.is_empty());
    assert_eq!(loaded.summary.warnings.len(), 4);
}
