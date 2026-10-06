use super::*;

#[test]
fn shared_enablement_map_projects_legacy_switches() {
    let mut config = crate::config::Config::default();
    config.chat_groups_enabled = false;
    config
        .agent_plugins_enabled
        .insert(GOAL_ID.to_string(), false);

    let enabled = enabled_plugin_map(&config);
    assert_eq!(enabled.get(CHAT_GROUPS_ID), Some(&false));
    assert_eq!(enabled.get(GOAL_ID), Some(&false));
    assert_eq!(enabled.get(GRAPH_ID), None);
}

#[test]
fn runtime_registry_is_limited_to_runtime_owned_capabilities() {
    let cards = builtin_agent_plugins();
    let mut ids = builtin_plugin_registry()
        .iter()
        .map(|plugin| plugin.id)
        .collect::<Vec<_>>();
    let registered = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), registered, "capability ids are unique");

    for plugin in builtin_plugin_registry() {
        let card = cards
            .iter()
            .find(|card| card.id == plugin.id)
            .expect("every registration projects a card");
        assert!(card.builtin);
    }
}

#[test]
fn runtime_registry_does_not_project_product_plugin_cards() {
    let plugins = builtin_agent_plugins();
    assert_eq!(
        plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect::<Vec<_>>(),
        vec!["multi-agent-v2"]
    );
    assert!(plugins.iter().all(|plugin| plugin.builtin));
    assert_eq!(
        plugins
            .iter()
            .map(|plugin| plugin.repository.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("https://github.com/openai/codex")]
    );
    assert!(builtin_plugin_for_command("/goal").is_none());
    assert!(builtin_plugin_for_command("/graph").is_none());
    assert!(builtin_plugin_for_tool("create_goal").is_none());
    assert!(builtin_plugin_for_tool("chat_group_send_message").is_none());
    assert_eq!(
        builtin_plugin_for_tool("spawn_agent").map(|plugin| plugin.id),
        Some("multi-agent-v2")
    );
    let mut config = crate::config::Config::default();
    config
        .agent_plugins_enabled
        .insert("goal".to_string(), false);
    config
        .agent_plugins_enabled
        .insert(MULTI_AGENT_V2_ID.to_string(), false);
    assert!(builtin_tool_enabled(&config, "create_goal"));
    assert!(builtin_tool_enabled(&config, "chat_group_send_message"));
    assert!(builtin_tool_enabled(&config, "exec_command"));
    assert!(builtin_tool_enabled(&config, "spawn_agent"));
    config.multi_agent_v2.enabled = false;
    assert!(!builtin_tool_enabled(&config, "spawn_agent"));
    assert!(builtin_plugin("missing").is_none());
    assert_eq!(
        builtin_message_policy("goal_continuation"),
        Some((false, true))
    );
    assert_eq!(builtin_message_policy("unknown"), None);
}

#[test]
fn command_catalog_projection_follows_registry_ownership() {
    let mut config = crate::config::Config::default();
    config
        .agent_plugins_enabled
        .insert("goal".to_string(), false);
    assert!(builtin_command_enabled(&config, "goal"));
    assert!(builtin_command_enabled(&config, "/goal"));
    assert!(builtin_command_enabled(&config, "graph"));
    assert!(builtin_command_enabled(&config, "compact"));

    let mut commands = openagent_protocol::command_specs();
    retain_enabled_commands(&mut commands, &config);
    assert!(!commands.iter().any(|command| command.name == "goal"));
    assert!(!commands.iter().any(|command| command.name == "graph"));

    // Portable specs keep their own owner tag and are filtered by the same
    // projection so every catalog consumer shares one admission rule.
    let portable_spec = || CommandSpec {
        plugin_i18n: None,
        name: "summarize".to_string(),
        owner: CommandOwner::Runtime,
        argument: CommandArgument::None,
        label_key: String::new(),
        description_key: String::new(),
        plugin_id: Some("demo-plugin".to_string()),
        label: Some("Summarize".to_string()),
        description: None,
    };
    let mut portable = vec![portable_spec()];
    retain_enabled_commands(&mut portable, &config);
    assert_eq!(portable.len(), 1);
    config
        .agent_plugins_enabled
        .insert("demo-plugin".to_string(), false);
    let mut disabled_portable = vec![portable_spec()];
    retain_enabled_commands(&mut disabled_portable, &config);
    assert!(disabled_portable.is_empty());
}

#[test]
fn advertised_tool_projection_does_not_claim_plugin_tools() {
    let mut config = crate::config::Config::default();
    config
        .agent_plugins_enabled
        .insert("goal".to_string(), false);
    let mut names = vec!["exec_command".to_string()];
    extend_advertised_tool_names(
        &config,
        &mut names,
        [
            "update_goal",
            "create_goal",
            "graph_read",
            "exec_command",
            "exec_command",
        ]
        .map(str::to_string),
        |_| true,
    );
    assert_eq!(
        names,
        vec!["exec_command", "update_goal", "create_goal", "graph_read"]
    );

    // Consumer-specific narrowing stays in the caller's predicate.
    let mut narrowed = vec!["exec_command".to_string()];
    extend_advertised_tool_names(
        &config,
        &mut narrowed,
        ["view_image", "graph_read"].map(str::to_string),
        |name| name != "view_image",
    );
    assert_eq!(narrowed, vec!["exec_command", "graph_read"]);
}
