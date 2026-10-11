use super::*;

#[test]
fn installed_presentation_packages_project_validated_type_and_tokens() {
    let temp = tempfile::tempdir().unwrap();
    for kind in ["theme", "integration"] {
        let root = temp.path().join(kind);
        let mut extension = serde_json::json!({"type":kind});
        if kind == "theme" {
            extension["theme"] = serde_json::json!({"version":1,
                "tokens":{"--app-radius":"20px"}, "dark":{"--primary":"#cc99ff"}});
        }
        write(
            &root.join("plugin.json"),
            &serde_json::json!({
                "$schema":PLUGIN_SCHEMA_1_0, "name":kind,
                "extensions":{"openagent":extension}
            })
            .to_string(),
        );
        let loaded = load_one(&root, &temp.path().join("data"));
        assert!(loaded.summary.error.is_none(), "{:?}", loaded.summary.error);
        let projected = serde_json::to_value(&loaded.summary).unwrap();
        assert_eq!(projected["plugin_type"], kind);
        if kind == "theme" {
            assert_eq!(projected["theme"]["tokens"]["--app-radius"], "20px");
        } else {
            assert!(projected["theme"].is_null());
        }
    }
}

#[test]
fn sidebar_activation_tools_are_bounded_and_isolated() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("conditional-sidebar");
    write(&root.join("ui/panel.html"), "<main>Panel</main>");
    for tools in [
        serde_json::json!([]),
        serde_json::json!(null),
        serde_json::json!("tool"),
        serde_json::json!(["*"]),
        serde_json::json!([1]),
        serde_json::json!(["x".repeat(129)]),
        serde_json::json!(vec!["tool"; 65]),
        serde_json::json!(["create_group", "read-group.v1"]),
    ] {
        write(&root.join("plugin.json"), &serde_json::json!({
            "$schema": PLUGIN_SCHEMA_1_0, "name": "conditional-sidebar",
            "extensions": {"openagent": {"sidebar": [
                {"id":"conditional", "title":"Conditional", "entry":"ui/panel.html", "activation_tools":tools},
                {"id":"ordinary", "title":"Ordinary", "entry":"ui/panel.html"}
            ]}}
        }).to_string());
        let loaded = load_one(&root, &temp.path().join("data"));
        let valid = tools == serde_json::json!(["create_group", "read-group.v1"]);
        assert!(loaded.summary.error.is_none());
        assert_eq!(
            loaded.summary.sidebar_views.len(),
            if valid { 2 } else { 1 }
        );
        let ordinary = loaded.summary.sidebar_views.last().unwrap();
        assert!(ordinary.activation_tools.is_none());
        if valid {
            assert_eq!(
                serde_json::to_value(&loaded.summary.sidebar_views[0]).unwrap()["activation_tools"],
                tools
            );
        } else {
            assert!(loaded
                .summary
                .warnings
                .iter()
                .any(|warning| warning.contains("activation_tools")));
        }
    }
}

#[test]
fn incompatible_package_preserves_provenance_but_loads_no_components() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("incompatible");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("plugin.json"),
        serde_json::to_vec(&serde_json::json!({
            "name":"incompatible", "version":"2.0.0",
            "repository":"https://github.com/example/plugin",
            "extensions":{"openagent":{"compatibility":{"plugin_protocol":{"min":2,"max":2}}}}
        }))
        .unwrap(),
    )
    .unwrap();
    let plugin = load_one(&root, &temp.path().join("data"));
    assert!(plugin
        .summary
        .error
        .unwrap()
        .contains("Plugin requires protocol"));
    assert_eq!(plugin.summary.version.as_deref(), Some("2.0.0"));
    assert_eq!(
        plugin.summary.repository.as_deref(),
        Some("https://github.com/example/plugin")
    );
    assert!(
        plugin.commands.is_empty() && plugin.skills.is_empty() && plugin.mcp_servers.is_empty()
    );
    assert!(plugin.summary.automation_hooks.is_empty() && plugin.summary.daemon.is_none());
}

#[test]
fn package_runtime_field_is_ignored_without_a_summary_binding() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("legacy-binding");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"legacy-binding","extensions":{{"openagent":{{"runtime":"graph","flows":{{"kind":"legacy"}},"capabilities":["mcp"]}}}}}}"#
        ),
    );
    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("field 'runtime'")));
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("field 'flows'")));
    let encoded = serde_json::to_value(&loaded.summary).unwrap();
    assert!(encoded.get("runtime").is_none());
}

#[test]
fn loads_openai_extension_metadata_and_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("openai-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"openai-plugin","version":"1.2.3","extensions":{{"com.openai":{{"hooks":"./hooks/hooks.json","interface":{{"displayName":"OpenAI Demo","category":"Productivity","capabilities":["Read"],"logo":"./assets/logo.txt"}}}}}}}}"#
        ),
    );
    write(&root.join("assets/logo.txt"), "logo");
    write(&root.join("hooks/tool.cmd"), "@echo off\necho hook\n");
    write(
        &root.join("hooks/hooks.json"),
        r#"{"hooks":{"PostToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"${PLUGIN_ROOT}/hooks/tool.cmd"}]}]}}"#,
    );

    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    let openai = loaded.summary.openai.as_ref().unwrap();
    assert_eq!(openai.display_name.as_deref(), Some("OpenAI Demo"));
    assert_eq!(openai.logo.as_deref(), Some("./assets/logo.txt"));
    assert_eq!(loaded.summary.automation_hooks.len(), 1);
    assert_eq!(loaded.summary.automation_hooks[0].event, "after_tool");
}

#[test]
fn loads_default_app_json_connector_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("openai-app-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"openai-app-plugin","extensions":{{"com.openai":{{"interface":{{"displayName":"Apps"}}}}}}}}"#
        ),
    );
    write(
        &root.join(".app.json"),
        r#"{"apps":{"calendar":{"id":"connector_calendar","category":"productivity"},"drive":{"id":"connector_drive"},"duplicate":{"id":"connector_calendar"},"empty":{"id":" "},"bad":{"id":42}}}"#,
    );

    let loaded = load_one(&root, &temp.path().join("data"));
    let openai = loaded.summary.openai.as_ref().unwrap();
    assert_eq!(
        openai.app_connectors,
        vec![
            AgentPluginAppConnectorSummary {
                name: "calendar".to_string(),
                connector_id: "connector_calendar".to_string(),
                category: Some("productivity".to_string()),
            },
            AgentPluginAppConnectorSummary {
                name: "drive".to_string(),
                connector_id: "connector_drive".to_string(),
                category: None,
            },
        ]
    );
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("duplicate connector id")));
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("'id' must be a string")));
}

#[test]
fn loads_explicit_app_json_path_and_rejects_outside_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("explicit-app-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"explicit-app-plugin","extensions":{{"com.openai":{{"apps":"./metadata/apps.json"}}}}}}"#
        ),
    );
    write(
        &root.join("metadata/apps.json"),
        r#"{"apps":{"mail":{"id":"connector_mail"}}}"#,
    );
    let loaded = load_one(&root, &temp.path().join("data"));
    assert_eq!(
        loaded.summary.openai.unwrap().app_connectors[0].connector_id,
        "connector_mail"
    );

    let outside = temp.path().join("outside.json");
    write(&outside, r#"{"apps":{"bad":{"id":"connector_bad"}}}"#);
    let root = temp.path().join("outside-app-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"outside-app-plugin","extensions":{{"com.openai":{{"apps":"../outside.json"}}}}}}"#
        ),
    );
    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.openai.unwrap().app_connectors.is_empty());
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("path must start with './'")));
}

#[test]
fn loads_codex_overlay_and_legacy_mcp_config() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("legacy-plugin");
    write(
        &root.join(".codex-plugin/plugin.json"),
        r#"{"name":"legacy-plugin","version":"0.1.0","mcpServers":"./.mcp.json","interface":{"displayName":"Legacy Plugin"}}"#,
    );
    write(
        &root.join(".mcp.json"),
        r#"{"mcpServers":{"notion":{"type":"http","url":"https://mcp.example.com/mcp","oauth_resource":"https://mcp.example.com"}}}"#,
    );

    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    assert_eq!(loaded.summary.name, "legacy-plugin");
    assert_eq!(
        loaded
            .summary
            .openai
            .as_ref()
            .unwrap()
            .display_name
            .as_deref(),
        Some("Legacy Plugin")
    );
    assert_eq!(loaded.mcp_servers.len(), 1);
    assert_eq!(loaded.mcp_servers[0].transport, McpTransport::Http);
    assert_eq!(loaded.mcp_servers[0].url, "https://mcp.example.com/mcp");
}

#[cfg(windows)]
#[test]
fn portable_mcp_paths_are_usable_by_windows_children() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("portable-plugin");
    write(
        &root.join("plugin.json"),
        &format!(r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin"}}"#),
    );
    write(
        &root.join("bin/report.mjs"),
        "console.log('plugin-started');\n",
    );
    write(
        &root.join("mcp.json"),
        &format!(
            r#"{{"$schema":"{MCP_SCHEMA_1_0}","mcpServers":{{"report":{{"type":"stdio","command":"node","args":["${{PLUGIN_ROOT}}/bin/report.mjs"],"env":{{"CACHE":"${{PLUGIN_DATA}}/cache"}},"cwd":"${{PLUGIN_DATA}}/cwd"}}}}}}"#
        ),
    );
    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    assert_eq!(loaded.mcp_servers.len(), 1, "{:?}", loaded.summary.warnings);
    let server = &loaded.mcp_servers[0];
    let identity = server.plugin_process.as_ref().unwrap();
    assert!(identity
        .package_root()
        .to_string_lossy()
        .starts_with(r"\\?\"));
    for value in server
        .args
        .iter()
        .chain(server.env.values())
        .chain([&server.cwd])
    {
        assert!(!value.starts_with(r"\\?\"), "{value}");
    }
    let output = std::process::Command::new(&server.command)
        .args(&server.args)
        .envs(&server.env)
        .current_dir(&server.cwd)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "plugin-started"
    );
}

#[test]
fn plugin_mcp_tool_modes_validate_and_project_transport_independently() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("mode-plugin");
    let mut manifest = serde_json::json!({
        "$schema": PLUGIN_SCHEMA_1_0, "name":"mode-plugin",
        "extensions":{"openagent":{"mcp_tool_mode":"relay","mcp_tool_modes":{"local":"direct"}}}
    });
    write(&root.join("plugin.json"), &manifest.to_string());
    write(
        &root.join("mcp.json"),
        &serde_json::json!({
            "$schema": MCP_SCHEMA_1_0, "mcpServers": {
                "local":{"type":"stdio","command":"node"},
                "remote":{"type":"streamable-http","url":"https://example.com/mcp"}
            }
        })
        .to_string(),
    );
    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none(), "{:?}", loaded.summary);
    assert!(
        loaded.summary.warnings.is_empty(),
        "{:?}",
        loaded.summary.warnings
    );
    assert_eq!(loaded.summary.mcp_tool_mode, McpToolMode::Relay);
    assert_eq!(loaded.mcp_servers[0].tool_mode, Some(McpToolMode::Direct));
    assert!(loaded.mcp_servers[0].plugin_owned);
    assert!(loaded.mcp_servers[0].plugin_process.is_some());
    assert_eq!(loaded.summary.mcp_servers[1].tool_mode, McpToolMode::Relay);
    manifest["extensions"]["openagent"]["mcp_tool_modes"] = serde_json::json!({"missing":"relay"});
    write(&root.join("plugin.json"), &manifest.to_string());
    assert!(load_one(&root, &temp.path().join("data"))
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("mcp_tool_modes.missing")));
    for invalid in [
        serde_json::json!(null),
        serde_json::json!(true),
        serde_json::json!("lazy"),
    ] {
        manifest["extensions"]["openagent"]["mcp_tool_mode"] = invalid;
        write(&root.join("plugin.json"), &manifest.to_string());
        assert!(load_one(&root, &temp.path().join("data"))
            .summary
            .error
            .unwrap()
            .contains("mcp_tool_mode"));
    }
}

#[test]
fn isolates_invalid_skills_and_mcp_entries() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("portable-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin","version":"1.0.0","repository":"https://github.com/example/portable-plugin","future":true,"extensions":{{"openagent":{{"capabilities":["sidebar","automation"],"message_policies":[{{"tag":"notice","user_visible":true,"model_visible":false}}],"sidebar":[{{"id":"dashboard","title":"Dashboard","icon":"panel","entry":"ui/dashboard.html","scope":"conversation","capabilities":["conversation","branch","files","theme"]}}],"automation":[{{"id":"after-tool","event":"after_tool","matcher":"*","timeout_secs":15,"command":"hooks/after-tool.cmd"}}]}}}}}}"#
        ),
    );
    write(
        &root.join("skills/good/SKILL.md"),
        "---\nname: good\ndescription: Use for good work.\n---\n",
    );
    write(
        &root.join("skills/bad/SKILL.md"),
        "---\nname: mismatch\ndescription: Invalid.\n---\n",
    );
    write(&root.join("ui/dashboard.html"), "<main>Dashboard</main>");
    write(&root.join("hooks/after-tool.cmd"), "@echo off\necho hook\n");
    write(
        &root.join("mcp.json"),
        &format!(
            r#"{{"$schema":"{MCP_SCHEMA_1_0}","mcpServers":{{"remote":{{"type":"streamable-http","url":"https://example.com/mcp"}},"legacy":{{"type":"sse","url":"https://example.com/sse"}}}}}}"#
        ),
    );

    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    assert_eq!(loaded.skills.len(), 1);
    assert!(loaded.summary.warnings.iter().any(|warning| {
        warning == "Skipped skill 'bad': name 'mismatch' must match its directory name 'bad'"
    }));
    assert_eq!(loaded.mcp_servers.len(), 1);
    assert_eq!(
        loaded.summary.repository.as_deref(),
        Some("https://github.com/example/portable-plugin")
    );
    assert_eq!(loaded.summary.capabilities, vec!["sidebar", "automation"]);
    assert_eq!(
        loaded.summary.message_policies,
        vec![AgentPluginMessagePolicy {
            tag: "plugin:portable-plugin:notice".to_string(),
            user_visible: true,
            model_visible: false,
        }]
    );
    assert_eq!(loaded.summary.sidebar_views.len(), 1);
    assert_eq!(
        loaded.summary.sidebar_views[0].id,
        "plugin:portable-plugin:dashboard"
    );
    assert_eq!(
        loaded.summary.sidebar_views[0].icon.as_deref(),
        Some("panel")
    );
    assert_eq!(
        loaded.summary.sidebar_views[0].capabilities,
        vec!["conversation", "branch", "files", "theme"]
    );
    assert_eq!(loaded.summary.automation_hooks.len(), 1);
    assert_eq!(loaded.summary.automation_hooks[0].event, "after_tool");
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("future")));
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("legacy")));
}

#[test]
fn names_the_agent_skills_rule_that_rejects_a_skill() {
    let skill = |name: &str, description: &str| PortableSkillFrontmatter {
        name: name.to_string(),
        description: description.to_string(),
        _license: None,
        compatibility: None,
        _metadata: None,
        _allowed_tools: None,
    };
    assert_eq!(
        skill_violation("good", &skill("good", "Use for good work.")),
        None
    );
    assert_eq!(
        skill_violation("bad", &skill("mismatch", "Invalid.")),
        Some("name 'mismatch' must match its directory name 'bad'".to_string())
    );
    assert_eq!(
        skill_violation("good", &skill("Good", "Invalid.")),
        Some("name 'Good' must be 1-64 lowercase letters, digits, or single hyphens".to_string())
    );
    assert_eq!(
        skill_violation("good", &skill("good", "   ")),
        Some("description must be 1-1024 characters but is 0".to_string())
    );
}

#[test]
fn rejects_path_traversal_in_plugin_components() {
    assert!(!component_path("../ui/index.html"));
    assert!(!component_path(r"ui\..\index.html"));
    assert!(!component_path("C:/outside.html"));
    assert!(!component_path("/outside.html"));
}

#[test]
fn skips_missing_sidebar_and_automation_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("portable-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin","extensions":{{"openagent":{{"sidebar":[{{"id":"panel","title":"Panel","entry":"ui/missing.html"}}],"automation":[{{"id":"hook","event":"after_tool","command":"hooks/missing.cmd"}}]}}}}}}"#
        ),
    );
    let loaded = load_one(&root, &temp.path().join("data"));
    assert!(loaded.summary.error.is_none());
    assert!(loaded.summary.sidebar_views.is_empty());
    assert!(loaded.summary.automation_hooks.is_empty());
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("sidebar")));
    assert!(loaded
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("automation hook")));
}

#[test]
fn runtime_owned_multi_agent_capability_is_not_a_plugin_catalog_entry() {
    let catalog = builtin_agent_plugin_catalog();
    assert!(!catalog.iter().any(|plugin| plugin.id == MULTI_AGENT_V2_ID));
    assert_eq!(
        builtin_plugin_for_tool("spawn_agent").map(|plugin| plugin.id),
        Some(MULTI_AGENT_V2_ID)
    );
}

#[test]
fn namespaces_and_filters_portable_message_policies() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("portable-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin","extensions":{{"openagent":{{"message_policies":[{{"tag":"notice","user_visible":true,"model_visible":false}},{{"tag":"bad tag","user_visible":true,"model_visible":true}},{{"tag":"silent","user_visible":false,"model_visible":false}},{{"tag":"extra","user_visible":true,"model_visible":true,"other":true}}]}}}}}}"#
        ),
    );

    let loaded = load_one(&root, &temp.path().join("data"));
    assert_eq!(
        loaded.summary.message_policies,
        vec![AgentPluginMessagePolicy {
            tag: "plugin:portable-plugin:notice".to_string(),
            user_visible: true,
            model_visible: false,
        }]
    );
    assert_eq!(loaded.summary.warnings.len(), 3);
}

#[test]
fn resolves_only_namespaced_installed_plugin_policies() {
    let temp = tempfile::tempdir().unwrap();
    let packages = temp.path().join("plugins");
    let data = temp.path().join("plugin-data");
    let root = packages.join("portable-plugin");
    write(
        &root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"portable-plugin","extensions":{{"openagent":{{"message_policies":[{{"tag":"notice","user_visible":true,"model_visible":false}}]}}}}}}"#
        ),
    );
    assert!(installed_plugin_message_policy(
        &packages,
        &data,
        "portable-plugin",
        "plugin:portable-plugin:notice"
    )
    .is_some());
    assert!(installed_plugin_message_policy(
        &packages,
        &data,
        "portable-plugin",
        "plugin:other:notice"
    )
    .is_none());
}

#[test]
fn plugin_categories_validate_and_reach_installed_summaries() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("categorized");
    for category in [
        "development",
        "productivity",
        "communication",
        "automation",
        "data",
        "design",
        "other",
    ] {
        write(
            &root.join("plugin.json"),
            &serde_json::json!({
                "$schema": PLUGIN_SCHEMA_1_0, "name": "categorized",
                "extensions": {"openagent": {"category": category}}
            })
            .to_string(),
        );
        let loaded = load_one(&root, &temp.path().join("data"));
        assert!(loaded.summary.error.is_none());
        assert_eq!(loaded.summary.category.as_deref(), Some(category));
        assert_eq!(
            serde_json::to_value(&loaded.summary).unwrap()["category"],
            category
        );
    }
    write(
        &root.join("plugin.json"),
        &serde_json::json!({
            "$schema": PLUGIN_SCHEMA_1_0, "name": "categorized"
        })
        .to_string(),
    );
    assert!(load_one(&root, &temp.path().join("data"))
        .summary
        .category
        .is_none());
    for category in [
        serde_json::json!(null),
        serde_json::json!("unknown"),
        serde_json::json!(["data"]),
        serde_json::json!(""),
    ] {
        write(
            &root.join("plugin.json"),
            &serde_json::json!({
                "$schema": PLUGIN_SCHEMA_1_0, "name": "categorized",
                "extensions": {"openagent": {"category": category}}
            })
            .to_string(),
        );
        let summary = load_one(&root, &temp.path().join("data")).summary;
        assert!(summary.error.unwrap().contains("category"));
        assert!(summary.category.is_none());
    }
}
