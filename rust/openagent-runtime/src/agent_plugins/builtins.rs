//! builtins ownership for installed Agent Plugins.

use super::*;

pub(super) fn chat_groups_legacy_enabled(config: &crate::config::Config) -> bool {
    config.chat_groups_enabled
}

pub(super) fn multi_agent_v2_legacy_enabled(config: &crate::config::Config) -> bool {
    config.multi_agent_v2.enabled
}

/// The reserved Cua Driver client entry is the lifecycle switch for the driver
/// capability, so disabling that entry disables the package.
pub(super) fn cua_driver_legacy_enabled(config: &crate::config::Config) -> bool {
    config
        .mcp
        .servers
        .iter()
        .find(|server| server.id == CUA_DRIVER_ID)
        .is_some_and(|server| server.enabled)
}

pub fn builtin_plugin_registry() -> &'static [BuiltinAgentPluginRegistration] {
    &[BuiltinAgentPluginRegistration {
        id: MULTI_AGENT_V2_ID,
        name: "Multi-Agent V2",
        description: "Codex V2 child-agent delegation and coordination.",
        repository: "https://github.com/openai/codex",
        capabilities: &["multi-agent"],
        commands: &[],
        tools: &[
            "spawn_agent",
            "list_agents",
            "wait_agent",
            "interrupt_agent",
            "send_message",
            "followup_task",
        ],
        message_policies: &[],
        legacy_enabled: multi_agent_v2_legacy_enabled,
    }]
}

pub fn builtin_plugin(id: &str) -> Option<&'static BuiltinAgentPluginRegistration> {
    builtin_plugin_registry()
        .iter()
        .find(|plugin| plugin.id == id)
}

pub fn builtin_plugin_for_command(
    command: &str,
) -> Option<&'static BuiltinAgentPluginRegistration> {
    builtin_plugin_registry()
        .iter()
        .find(|plugin| plugin.commands.iter().any(|name| *name == command))
}

/// Resolve a builtin plugin from a shared command-spec name. The registry
/// stores slash-prefixed names while `CommandSpec::name` omits the slash, so
/// catalog consumers resolve ownership through the registry instead of
/// maintaining a second name-to-plugin table.
pub fn builtin_plugin_for_command_name(
    name: &str,
) -> Option<&'static BuiltinAgentPluginRegistration> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name.starts_with('/') {
        builtin_plugin_for_command(name)
    } else {
        builtin_plugin_for_command(&format!("/{name}"))
    }
}

pub fn builtin_plugin_for_tool(tool: &str) -> Option<&'static BuiltinAgentPluginRegistration> {
    builtin_plugin_registry()
        .iter()
        .find(|plugin| plugin.tools.iter().any(|name| *name == tool))
}

pub fn builtin_tool_enabled(config: &crate::config::Config, tool: &str) -> bool {
    let Some(plugin) = builtin_plugin_for_tool(tool) else {
        return true;
    };
    if plugin.id == MULTI_AGENT_V2_ID {
        // Multi-Agent V2 is a Runtime capability, not a user-manageable
        // plugin. Its dedicated Runtime switch is the only admission gate;
        // ignore stale entries left in the former plugin settings map.
        return config.multi_agent_v2.enabled;
    }
    crate::config::agent_plugin_enabled(config, plugin.id)
}

/// The admission rule for one Runtime command. Registry ownership wins over
/// descriptor metadata, so a stale or missing `plugin_id` on a builtin command
/// cannot keep a disabled capability visible.
pub fn builtin_command_enabled(config: &crate::config::Config, command: &str) -> bool {
    builtin_plugin_for_command_name(command)
        .is_none_or(|plugin| crate::config::agent_plugin_enabled(config, plugin.id))
}

/// Project the shared command catalog down to enabled owners. Every host and
/// Runtime adapter builds the catalog from `openagent_protocol::command_specs()`
/// plus portable plugin descriptors and then routes it through here, so a
/// disabled plugin contributes no command to any consumer.
pub fn retain_enabled_commands(commands: &mut Vec<CommandSpec>, config: &crate::config::Config) {
    commands.retain(|command| {
        builtin_command_enabled(config, &command.name)
            && command
                .plugin_id
                .as_deref()
                .is_none_or(|plugin_id| crate::config::agent_plugin_enabled(config, plugin_id))
    });
}

/// Merge live tool-server definitions into the advertised set for one model
/// request. `allows` carries consumer-specific narrowing such as run kind or
/// model vision support; the plugin switch is applied here so no consumer can
/// re-advertise a tool whose owning builtin is disabled while the Runtime tool
/// server keeps every builtin tool registered.
pub fn extend_advertised_tool_names(
    config: &crate::config::Config,
    names: &mut Vec<String>,
    definitions: impl IntoIterator<Item = String>,
    allows: impl Fn(&str) -> bool,
) {
    for name in definitions {
        if !allows(&name)
            || !builtin_tool_enabled(config, &name)
            || names.iter().any(|advertised| advertised == &name)
        {
            continue;
        }
        names.push(name);
    }
}

pub fn builtin_message_policy(tag: &str) -> Option<(bool, bool)> {
    // These names are retained only to read checkpoints written before
    // package-owned namespaced tags existed. New plugins declare their own
    // policies in the manifest and are resolved through
    // `installed_plugin_message_policy`.
    CHAT_GROUP_POLICIES
        .iter()
        .chain(GOAL_POLICIES)
        .chain(GRAPH_POLICIES)
        .find(|policy| policy.tag == tag)
        .map(|policy| (policy.user_visible, policy.model_visible))
}

/// Return the legacy package owner for a checkpoint tag. This mapping exists
/// only to read old Goal/Graph/Group checkpoints; new package messages use
/// namespaced manifest policies and never enter this table.
pub fn builtin_message_owner(tag: &str) -> Option<&'static str> {
    if CHAT_GROUP_POLICIES.iter().any(|policy| policy.tag == tag) {
        return Some(CHAT_GROUPS_ID);
    }
    if GOAL_POLICIES.iter().any(|policy| policy.tag == tag) {
        return Some(GOAL_ID);
    }
    if GRAPH_POLICIES.iter().any(|policy| policy.tag == tag) {
        return Some(GRAPH_ID);
    }
    None
}

pub fn builtin_agent_plugins() -> Vec<AgentPluginSummary> {
    builtin_plugin_registry()
        .iter()
        .map(|plugin| AgentPluginSummary {
            local_source: None,
            plugin_type: Default::default(),
            theme: None,
            configuration: None,
            ui_components: Vec::new(),
            mcp_tool_mode: McpToolMode::Direct,
            i18n: None,
            id: plugin.id.to_string(),
            name: plugin.name.to_string(),
            builtin: true,
            enabled: true,
            version: Some("1.0.0".to_string()),
            description: Some(plugin.description.to_string()),
            path: format!("builtin://{}", plugin.id),
            repository: Some(plugin.repository.to_string()),
            homepage: None,
            license: None,
            author: None,
            category: None,
            keywords: Vec::new(),
            capabilities: plugin
                .capabilities
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
            commands: plugin
                .commands
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
            command_specs: Vec::new(),
            message_policies: plugin
                .message_policies
                .iter()
                .map(|policy| AgentPluginMessagePolicy {
                    tag: policy.tag.to_string(),
                    user_visible: policy.user_visible,
                    model_visible: policy.model_visible,
                })
                .collect(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            sidebar_views: Vec::new(),
            automation_hooks: Vec::new(),
            daemon: None,
            openai: None,
            warnings: Vec::new(),
            error: None,
        })
        .collect()
}

/// No product domain package is synthesized by the Runtime. Runtime-owned
/// capabilities such as Multi-Agent V2 remain in `builtin_plugin_registry` for
/// tool ownership and admission, but ordinary plugin catalog entries always
/// come from installed package manifests.
pub fn builtin_agent_plugin_catalog() -> Vec<AgentPluginSummary> {
    Vec::new()
}
