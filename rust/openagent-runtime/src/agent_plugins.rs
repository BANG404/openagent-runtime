use crate::config::{
    AutomationHookAction, AutomationHookConfig, AutomationHookEvent, McpServerConfig, McpToolMode,
    McpTransport,
};
use crate::plugin_process_policy::{
    PluginProcessIdentity, PluginProcessLaunch, PluginProcessPolicy,
};
use crate::skills::SkillMetadata;
use fs2::FileExt;
use http::{HeaderName, HeaderValue};
use openagent_protocol::{CommandArgument, CommandOwner, CommandSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use tokio::process::Command;
use walkdir::WalkDir;

pub const PLUGIN_SCHEMA_1_0: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA_1_0: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

/// Stable ids retained for host compatibility. Goal, Graph, and Chat Groups
/// are ordinary installed plugins; they are deliberately absent from the
/// Runtime registry below. Cua remains a host-reserved MCP id until its
/// native desktop integration is fully package-owned.
pub const CHAT_GROUPS_ID: &str = "chat-groups";
pub const GOAL_ID: &str = "goal";
pub const GRAPH_ID: &str = "graph";
pub const MULTI_AGENT_V2_ID: &str = "multi-agent-v2";
pub const CUA_DRIVER_ID: &str = "cua-driver";

/// Installation phases describe work actually entered, not estimated download
/// percentages. The reporter is shared with blocking package validation/copy.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginInstallStage {
    Preparing,
    Downloading,
    Validating,
    Installing,
    Connecting,
    Complete,
}

pub type PluginInstallReporter = std::sync::Arc<dyn Fn(&str, PluginInstallStage) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPluginRoots {
    pub packages: PathBuf,
    pub data: PathBuf,
    /// GitHub release metadata remembered between checks. This is a derived
    /// cache rather than durable state: every value in it is one request away
    /// from being rebuilt, so it is never migrated and may always be deleted.
    pub cache: PathBuf,
}

/// Project legacy product switches into the shared plugin enablement map.
/// These two entries are migration compatibility for older settings. New
/// plugin ids come from the installed package manifest and default to enabled.
pub fn enabled_plugin_map(config: &crate::config::Config) -> BTreeMap<String, bool> {
    let mut enabled = config.agent_plugins_enabled.clone();
    enabled
        .entry(CHAT_GROUPS_ID.to_string())
        .or_insert_with(|| chat_groups_legacy_enabled(config));
    enabled
        .entry(CUA_DRIVER_ID.to_string())
        .or_insert_with(|| cua_driver_legacy_enabled(config));
    for plugin in builtin_plugin_registry() {
        enabled
            .entry(plugin.id.to_string())
            .or_insert_with(|| (plugin.legacy_enabled)(config));
    }
    enabled
}

impl AgentPluginRoots {
    pub fn under(application_data_root: impl AsRef<Path>) -> Self {
        let root = application_data_root.as_ref();
        Self {
            packages: root.join("plugins"),
            data: root.join("plugin-data"),
            cache: root.join("plugin-update-cache.json"),
        }
    }
}

const MANIFEST_FIELDS: &[&str] = &[
    "$schema",
    "name",
    "version",
    "description",
    "author",
    "homepage",
    "repository",
    "license",
    "keywords",
    "extensions",
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginSkillSummary {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginMcpSummary {
    pub name: String,
    pub transport: String,
    pub tool_mode: McpToolMode,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginSidebarViewSummary {
    pub id: String,
    pub title: String,
    pub entry: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginAutomationHookSummary {
    pub id: String,
    pub event: String,
    pub matcher: String,
    pub timeout_secs: u64,
    pub command: String,
}

/// A long-lived plugin process that can own a capability daemon (for example
/// a desktop-control bridge). The Runtime validates and reports this contract
/// alongside the portable package; hosts decide how to supervise the process.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginDaemonSummary {
    pub command: String,
    pub args: Vec<String>,
    pub transport: String,
    pub capabilities: Vec<String>,
}

/// The OS-ready launch shape of an executable an installed package declares.
///
/// A manifest names a file inside the package, not a runnable program, and a
/// JavaScript launcher is where that distinction becomes real: no platform this
/// product ships on executes a `.mjs` file, so the interpreter that runs it is
/// part of the shape. Resolving it here, once, is what the daemon supervisor and
/// the reserved MCP client both consume, so neither re-derives the rule and
/// neither can start something the package did not declare.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginExecutable {
    /// The program to start: the package's own file, or its interpreter.
    pub program: String,
    /// Arguments the caller's own arguments follow.
    pub args: Vec<String>,
    /// Canonical package root the program resolves inside.
    pub root: String,
    /// `<OPENAGENT_HOME>/plugin-data/<plugin>`, the package's writable state.
    pub data_root: String,
}

/// Resolved launch information for a daemon declared by an installed plugin.
/// The executable path is canonicalized inside the package root so hosts can
/// supervise the process without interpreting untrusted manifest paths.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginDaemonLaunch {
    pub plugin_id: String,
    pub root: String,
    pub command: String,
    /// The launcher's own arguments, which `args` already carries ahead of the
    /// daemon's: a caller that starts the same package for something other than
    /// this daemon substitutes its subcommand between these and its own, instead
    /// of re-deriving the interpreter the kernel resolved. A host that re-derives
    /// it is how `node` ends up being started as if it were the package file.
    pub launcher_args: Vec<String>,
    pub args: Vec<String>,
    pub transport: String,
    pub capabilities: Vec<String>,
    /// The package's own writable directory, so the daemon can keep durable
    /// state without writing into the immutable package it was loaded from.
    pub data_root: String,
    /// The package environment resolved by the trusted loader, including the
    /// authenticated Host Bridge variables when the bridge is available.
    /// Daemon supervisors must pass this through unchanged alongside their
    /// daemon-specific variables.
    #[serde(skip_serializing)]
    pub environment: Vec<(String, String)>,
    /// The kernel policy resolved for this daemon at launch time. Serialization
    /// deliberately omits it: the policy is a runtime decision, and a consumer
    /// that only read a serialized launch would not have resolved one.
    #[serde(skip)]
    pub process_policy: PluginProcessPolicy,
}

/// OpenAI install-surface metadata. These fields are presentation-only; the
/// Runtime never treats them as authority for capabilities or trust.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginOpenAiSummary {
    pub display_name: Option<String>,
    pub short_description: Option<String>,
    pub long_description: Option<String>,
    pub developer_name: Option<String>,
    pub category: Option<String>,
    pub capabilities: Vec<String>,
    pub website_url: Option<String>,
    pub privacy_policy_url: Option<String>,
    pub terms_of_service_url: Option<String>,
    pub default_prompt: Vec<String>,
    pub brand_color: Option<String>,
    pub composer_icon: Option<String>,
    pub logo: Option<String>,
    pub logo_dark: Option<String>,
    pub screenshots: Vec<String>,
    pub apps: Option<String>,
    pub app_connectors: Vec<AgentPluginAppConnectorSummary>,
    pub hooks: Option<String>,
}

/// Author contact metadata from a portable manifest. Presentation only, like
/// the OpenAI install-surface fields: it names who published a package and
/// grants nothing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginAuthorSummary {
    pub name: Option<String>,
    pub email: Option<String>,
    pub url: Option<String>,
}

/// Connector presentation metadata declared by an OpenAI `.app.json` file.
/// The connector id is resolved by the host; this file does not grant MCP
/// transport authority or capabilities.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginAppConnectorSummary {
    pub name: String,
    pub connector_id: String,
    pub category: Option<String>,
}

/// A portable plugin command exposed through the shared slash-command catalog.
/// The executable path and timeout are retained only inside the Runtime
/// loader; frontend descriptors never receive package filesystem details.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginCommandSummary {
    pub id: String,
    pub name: String,
    pub argument: String,
    pub label: String,
    pub description: String,
    #[serde(skip_serializing)]
    pub command: String,
    #[serde(skip_serializing)]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct AgentPluginCommand {
    pub summary: AgentPluginCommandSummary,
}

/// The parsed `extensions.openagent` object. A struct rather than a tuple
/// because every projection field the Runtime exposes is one more component
/// type here, and a positional list stops being readable at this length.
#[derive(Debug, Default)]
struct OpenAgentExtensions {
    ui_components: Vec<crate::conversation_ui::ConversationUiComponent>,
    capabilities: Vec<String>,
    commands: Vec<AgentPluginCommandSummary>,
    message_policies: Vec<AgentPluginMessagePolicy>,
    sidebar_views: Vec<AgentPluginSidebarViewSummary>,
    automation_hooks: Vec<AgentPluginAutomationHookSummary>,
    daemon: Option<AgentPluginDaemonSummary>,
}

#[derive(Debug, Clone)]
pub struct InstalledPluginCommand {
    pub plugin_id: String,
    pub name: String,
    pub argument: String,
    pub command: String,
    pub timeout_secs: u64,
    /// `PLUGIN_ROOT` and `PLUGIN_DATA` for the child, from the trusted walk's
    /// identity rather than from package content.
    pub env: Vec<(String, String)>,
    /// The kernel policy resolved for this package at launch time. A command is
    /// a process the plugin causes to run, so it carries the same policy its
    /// other processes get rather than re-deriving one at the terminal.
    pub process_policy: PluginProcessPolicy,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginMessagePolicy {
    pub tag: String,
    pub user_visible: bool,
    pub model_visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinMessagePolicy {
    pub tag: &'static str,
    pub user_visible: bool,
    pub model_visible: bool,
}

// No `PartialEq`: a registration holds a function pointer, and Rust does not
// guarantee that two references to the same function item share an address, so
// a derived comparison would be unpredictably wrong rather than merely unused.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinAgentPluginRegistration {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub repository: &'static str,
    pub capabilities: &'static [&'static str],
    pub commands: &'static [&'static str],
    pub tools: &'static [&'static str],
    pub message_policies: &'static [BuiltinMessagePolicy],
    /// Resolves this capability's lifecycle switch in a configuration that has
    /// no shared `agent_plugins_enabled` entry. Product settings predate that
    /// map and remain the fallback, so existing configs keep working.
    pub legacy_enabled: fn(&crate::config::Config) -> bool,
}

fn chat_groups_legacy_enabled(config: &crate::config::Config) -> bool {
    config.chat_groups_enabled
}

fn multi_agent_v2_legacy_enabled(config: &crate::config::Config) -> bool {
    config.multi_agent_v2.enabled
}

/// The reserved Cua Driver client entry is the lifecycle switch for the driver
/// capability, so disabling that entry disables the package.
fn cua_driver_legacy_enabled(config: &crate::config::Config) -> bool {
    config
        .mcp
        .servers
        .iter()
        .find(|server| server.id == CUA_DRIVER_ID)
        .is_some_and(|server| server.enabled)
}

const CHAT_GROUP_POLICIES: &[BuiltinMessagePolicy] = &[BuiltinMessagePolicy {
    tag: "chat_group_mention",
    user_visible: false,
    model_visible: true,
}];
const GOAL_POLICIES: &[BuiltinMessagePolicy] = &[
    BuiltinMessagePolicy {
        tag: "goal_bootstrap",
        user_visible: true,
        model_visible: true,
    },
    BuiltinMessagePolicy {
        tag: "goal_continuation",
        user_visible: false,
        model_visible: true,
    },
];
const GRAPH_POLICIES: &[BuiltinMessagePolicy] = &[
    BuiltinMessagePolicy {
        tag: "graph_bootstrap",
        user_visible: true,
        model_visible: true,
    },
    BuiltinMessagePolicy {
        tag: "graph_continuation",
        user_visible: false,
        model_visible: true,
    },
    BuiltinMessagePolicy {
        tag: "graph_node_bootstrap",
        user_visible: false,
        model_visible: true,
    },
    BuiltinMessagePolicy {
        tag: "graph_node_continuation",
        user_visible: false,
        model_visible: true,
    },
];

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

/// Resolve a portable plugin's audience policy through the validated manifest.
/// Callers pass the namespaced tag returned by `AgentPluginSummary`; raw or
/// cross-plugin tags are rejected before a package is loaded.
pub fn installed_plugin_message_policy(
    packages_root: &Path,
    data_root: &Path,
    plugin_id: &str,
    namespaced_tag: &str,
) -> Option<AgentPluginMessagePolicy> {
    if !is_plugin_name(plugin_id) || !namespaced_tag.starts_with(&format!("plugin:{plugin_id}:")) {
        return None;
    }
    load_one(&packages_root.join(plugin_id), data_root)
        .summary
        .message_policies
        .into_iter()
        .find(|policy| policy.tag == namespaced_tag)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginUpdateSummary {
    pub id: String,
    pub current_version: Option<String>,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_digest: Option<String>,
    pub update_available: bool,
    pub error: Option<String>,
    /// Why this plugin has no release metadata, so the surface can show the
    /// reason instead of counting every failure as a broken plugin.
    pub error_kind: Option<AgentPluginUpdateErrorKind>,
    /// True only when a refresh attempt failed and the metadata shown is the
    /// last successfully fetched value. A freshness-window cache hit is not
    /// stale: no request was made, so nothing failed.
    pub stale: bool,
}

/// Why one plugin produced no release metadata. GitHub reports a rate limit and
/// a rejected token as ordinary HTTP responses, so the transport has to keep
/// those apart from a repository that genuinely has no readable release.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPluginUpdateErrorKind {
    /// The machine's IP address exhausted its GitHub request quota.
    RateLimited,
    /// Transport, DNS, timeout, or an unexpected status.
    NetworkFailed,
    /// The manifest repository is not an HTTPS `github.com/owner/repo` URL.
    RepositoryUnsupported,
    /// The repository or its latest release could not be read.
    ReleaseUnavailable,
}

/// The outcome of the check as a whole. A rate limit belongs to the machine
/// rather than to any one plugin, so it is reported once here instead of being
/// inferred by counting per-plugin failures.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPluginUpdateCheckStatus {
    Ok,
    /// Some plugins could not be read; the rest were checked.
    Partial,
    RateLimited,
    NetworkFailed,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginUpdateCheck {
    pub status: AgentPluginUpdateCheckStatus,
    /// Plugins whose metadata came from GitHub on this run.
    pub checked: usize,
    /// Plugins answered from the local freshness cache without any request.
    pub cached: usize,
    /// Unix seconds at which the GitHub quota resets, when GitHub said so.
    pub rate_limit_reset: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginUpdateReport {
    pub updates: Vec<AgentPluginUpdateSummary>,
    pub check: AgentPluginUpdateCheck,
}

/// A local or repository marketplace catalog discovered from the standard
/// `.agents/plugins/marketplace.json` location. Marketplace metadata controls
/// discovery and installation policy only; plugin manifests remain the source
/// of truth for capabilities and trust.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginMarketplaceSummary {
    pub name: String,
    pub display_name: Option<String>,
    pub path: String,
    pub source: String,
    pub plugins: Vec<AgentPluginMarketplaceEntry>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginMarketplaceEntry {
    pub name: String,
    pub display_name: Option<String>,
    pub category: Option<String>,
    pub installation: String,
    pub authentication: String,
    pub products: Vec<String>,
    pub source: AgentPluginMarketplaceSource,
    pub installed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginMarketplaceSource {
    pub kind: String,
    pub path: Option<String>,
    pub url: Option<String>,
    pub reference: Option<String>,
    pub package: Option<String>,
    pub version: Option<String>,
    pub registry: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginAsset {
    pub content: String,
    pub mime: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentPluginSummary {
    pub ui_components: Vec<crate::conversation_ui::ConversationUiComponent>,
    pub mcp_tool_mode: McpToolMode,
    pub i18n: Option<crate::plugin_i18n::AgentPluginI18n>,
    pub id: String,
    pub name: String,
    pub builtin: bool,
    pub enabled: bool,
    pub version: Option<String>,
    pub description: Option<String>,
    pub path: String,
    pub repository: Option<String>,
    pub homepage: Option<String>,
    pub license: Option<String>,
    pub author: Option<AgentPluginAuthorSummary>,
    pub keywords: Vec<String>,
    pub capabilities: Vec<String>,
    pub commands: Vec<String>,
    pub command_specs: Vec<AgentPluginCommandSummary>,
    pub message_policies: Vec<AgentPluginMessagePolicy>,
    pub skills: Vec<AgentPluginSkillSummary>,
    pub mcp_servers: Vec<AgentPluginMcpSummary>,
    pub sidebar_views: Vec<AgentPluginSidebarViewSummary>,
    pub automation_hooks: Vec<AgentPluginAutomationHookSummary>,
    pub daemon: Option<AgentPluginDaemonSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openai: Option<AgentPluginOpenAiSummary>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedAgentPlugin {
    pub summary: AgentPluginSummary,
    pub commands: Vec<AgentPluginCommand>,
    pub skills: Vec<SkillMetadata>,
    pub mcp_servers: Vec<McpServerConfig>,
}

#[derive(Debug)]
struct Manifest {
    ui_components: Vec<crate::conversation_ui::ConversationUiComponent>,
    plugin_protocol: Option<crate::plugin_compatibility::PluginProtocolRange>,
    mcp_tool_mode: McpToolMode,
    mcp_tool_modes: BTreeMap<String, McpToolMode>,
    i18n: Option<crate::plugin_i18n::AgentPluginI18n>,
    name: String,
    version: Option<String>,
    description: Option<String>,
    repository: Option<String>,
    homepage: Option<String>,
    license: Option<String>,
    author: Option<AgentPluginAuthorSummary>,
    keywords: Vec<String>,
    warnings: Vec<String>,
    capabilities: Vec<String>,
    commands: Vec<AgentPluginCommandSummary>,
    message_policies: Vec<AgentPluginMessagePolicy>,
    sidebar_views: Vec<AgentPluginSidebarViewSummary>,
    automation_hooks: Vec<AgentPluginAutomationHookSummary>,
    daemon: Option<AgentPluginDaemonSummary>,
    openai: Option<AgentPluginOpenAiSummary>,
    mcp_file: Option<String>,
}

fn invalid_summary(root: &Path, error: impl Into<String>) -> LoadedAgentPlugin {
    let id = root
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("invalid-plugin")
        .to_string();
    LoadedAgentPlugin {
        summary: AgentPluginSummary {
            ui_components: Vec::new(),
            mcp_tool_mode: McpToolMode::Direct,
            i18n: None,
            id: id.clone(),
            name: id,
            builtin: false,
            enabled: false,
            version: None,
            description: None,
            path: root.to_string_lossy().into_owned(),
            repository: None,
            homepage: None,
            license: None,
            author: None,
            keywords: Vec::new(),
            capabilities: Vec::new(),
            commands: Vec::new(),
            command_specs: Vec::new(),
            message_policies: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            sidebar_views: Vec::new(),
            automation_hooks: Vec::new(),
            daemon: None,
            openai: None,
            warnings: Vec::new(),
            error: Some(error.into()),
        },
        commands: Vec::new(),
        skills: Vec::new(),
        mcp_servers: Vec::new(),
    }
}

pub(crate) fn is_plugin_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("--")
        && !value.contains("..")
}

fn string_field(object: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    object
        .get(key)
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("plugin.json field '{key}' must be a string"))
        })
        .transpose()
}

pub(crate) fn component_path(value: &str) -> bool {
    let path = Path::new(value);
    !value.is_empty()
        && !value.contains(':')
        && !value.starts_with(['/', '\\'])
        && !value.split(['/', '\\']).any(|part| part == "..")
        && !path.is_absolute()
        && path
            .components()
            .all(|component| !matches!(component, std::path::Component::ParentDir))
}

fn contained_file(root: &Path, path: &Path) -> bool {
    contained_existing(root, path).ok().is_some_and(|resolved| {
        std::fs::metadata(resolved).is_ok_and(|metadata| metadata.is_file())
    })
}

fn sidebar_capability(value: &str) -> bool {
    matches!(
        value,
        "workspace" | "conversation" | "branch" | "files" | "locale" | "theme"
    )
}

fn is_message_tag(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        })
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("--")
        && !value.contains("__")
        && !value.contains("..")
}

fn parse_openagent_extensions(
    object: &Map<String, Value>,
    plugin_name: &str,
    warnings: &mut Vec<String>,
) -> OpenAgentExtensions {
    let Some(extensions) = object.get("extensions") else {
        return OpenAgentExtensions::default();
    };
    let Some(extensions) = extensions.as_object() else {
        return OpenAgentExtensions::default();
    };
    let Some(openagent) = extensions.get("openagent") else {
        return OpenAgentExtensions::default();
    };
    let Some(openagent) = openagent.as_object() else {
        warnings.push("Ignored non-object extensions.openagent".to_string());
        return OpenAgentExtensions::default();
    };
    if openagent.contains_key("runtime") {
        warnings.push(
            "Ignored extensions.openagent field 'runtime'; packages do not bind Runtime implementations"
                .to_string(),
        );
    }
    if openagent.contains_key("flows") {
        warnings.push(
            "Ignored extensions.openagent field 'flows'; package workflows must use generic host capabilities"
                .to_string(),
        );
    }

    let capabilities = match string_array(openagent.get("capabilities"), "capabilities") {
        Ok(values) => values,
        Err(error) => {
            warnings.push(format!("Ignored plugin capabilities: {error}"));
            Vec::new()
        }
    };
    let mut commands = Vec::new();
    if let Some(value) = openagent.get("commands") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings.push("Disabled plugin commands: 'commands' must be an array".to_string());
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped plugin command {index}: entry must be an object"
                ));
                continue;
            };
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let label = entry
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let argument = entry
                .get("argument")
                .and_then(Value::as_str)
                .unwrap_or("none");
            let command = entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let timeout_secs = entry
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(30);
            let unknown = entry.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "id" | "label" | "description" | "argument" | "command" | "timeout_secs"
                )
            });
            if unknown
                || !is_plugin_name(id)
                || label.trim().is_empty()
                || description.trim().is_empty()
                || !matches!(argument, "none" | "required_text" | "optional_text")
                || !component_path(command)
                || !(1..=300).contains(&timeout_secs)
            {
                warnings.push(format!(
                    "Skipped plugin command {index}: invalid id, argument, command, or timeout"
                ));
                continue;
            }
            commands.push(AgentPluginCommandSummary {
                id: format!("plugin:{plugin_name}:{id}"),
                name: format!("{plugin_name}:{id}"),
                argument: argument.to_string(),
                label: label.to_string(),
                description: description.to_string(),
                command: command.to_string(),
                timeout_secs,
            });
        }
    }
    let mut message_policies = Vec::new();
    if let Some(value) = openagent.get("message_policies") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings.push(
                    "Disabled plugin message policies: 'message_policies' must be an array"
                        .to_string(),
                );
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped message policy {index}: entry must be an object"
                ));
                continue;
            };
            let tag = entry.get("tag").and_then(Value::as_str).unwrap_or_default();
            let user_visible = entry.get("user_visible").and_then(Value::as_bool);
            let model_visible = entry.get("model_visible").and_then(Value::as_bool);
            let unknown = entry
                .keys()
                .any(|key| !matches!(key.as_str(), "tag" | "user_visible" | "model_visible"));
            if unknown
                || !is_message_tag(tag)
                || user_visible.is_none()
                || model_visible.is_none()
                || !user_visible.unwrap_or(false) && !model_visible.unwrap_or(false)
            {
                warnings.push(format!(
                    "Skipped message policy {index}: expected tag and at least one audience"
                ));
                continue;
            }
            message_policies.push(AgentPluginMessagePolicy {
                tag: format!("plugin:{plugin_name}:{tag}"),
                user_visible: user_visible.unwrap_or(false),
                model_visible: model_visible.unwrap_or(false),
            });
        }
    }
    let mut sidebar_views = Vec::new();
    let ui_components = crate::conversation_ui::parse_components(
        openagent.get("ui_components"),
        plugin_name,
        warnings,
    );
    if let Some(value) = openagent.get("sidebar") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings.push("Disabled plugin sidebar: 'sidebar' must be an array".to_string());
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped sidebar view {index}: entry must be an object"
                ));
                continue;
            };
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path = entry
                .get("entry")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let scope = entry
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("global");
            let icon = entry.get("icon").and_then(Value::as_str);
            let capabilities = match string_array(entry.get("capabilities"), "sidebar capabilities")
            {
                Ok(values) => values,
                Err(error) => {
                    warnings.push(format!("Skipped sidebar view '{id}': {error}"));
                    continue;
                }
            };
            let unknown = entry.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "id" | "title" | "entry" | "scope" | "icon" | "capabilities"
                )
            });
            if unknown
                || !is_plugin_name(id)
                || title.trim().is_empty()
                || icon.is_some_and(|value| value.trim().is_empty())
                || !component_path(path)
                || capabilities.iter().any(|value| !sidebar_capability(value))
            {
                warnings.push(format!(
                    "Skipped sidebar view {index}: invalid id, title, entry, icon, or capability"
                ));
                continue;
            }
            if !matches!(scope, "global" | "workspace" | "conversation") {
                warnings.push(format!(
                    "Skipped sidebar view '{id}': unsupported scope '{scope}'"
                ));
                continue;
            }
            sidebar_views.push(AgentPluginSidebarViewSummary {
                id: format!("plugin:{plugin_name}:{id}"),
                title: title.to_string(),
                entry: path.to_string(),
                scope: scope.to_string(),
                icon: icon.map(str::to_string),
                capabilities,
            });
        }
    }

    let mut automation_hooks = Vec::new();
    if let Some(value) = openagent.get("automation") {
        let entries = match value.as_array() {
            Some(entries) => entries.as_slice(),
            None => {
                warnings
                    .push("Disabled plugin automation: 'automation' must be an array".to_string());
                &[]
            }
        };
        for (index, value) in entries.iter().enumerate() {
            let Some(entry) = value.as_object() else {
                warnings.push(format!(
                    "Skipped automation hook {index}: entry must be an object"
                ));
                continue;
            };
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let event = entry
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let matcher = entry
                .get("matcher")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let command = entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let timeout_secs = entry
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(30);
            let valid_event = matches!(
                event,
                "session_start"
                    | "session_end"
                    | "user_prompt_submit"
                    | "subagent_start"
                    | "subagent_stop"
                    | "permission_request"
                    | "pre_compact"
                    | "post_compact"
                    | "stop"
                    | "interrupt"
                    | "before_model"
                    | "after_model"
                    | "before_tool"
                    | "after_tool"
            );
            if !is_plugin_name(id)
                || !valid_event
                || !(1..=300).contains(&timeout_secs)
                || !component_path(command)
            {
                warnings.push(format!(
                    "Skipped automation hook {index}: invalid id, event, or timeout"
                ));
                continue;
            }
            automation_hooks.push(AgentPluginAutomationHookSummary {
                id: format!("plugin:{plugin_name}:{id}"),
                event: event.to_string(),
                matcher: matcher.to_string(),
                timeout_secs,
                command: command.to_string(),
            });
        }
    }
    let daemon = match openagent.get("daemon") {
        None => None,
        Some(value) => {
            let Some(entry) = value.as_object() else {
                warnings.push("Disabled plugin daemon: expected an object".to_string());
                return OpenAgentExtensions {
                    ui_components,
                    capabilities,
                    commands,
                    message_policies,
                    sidebar_views,
                    automation_hooks,
                    daemon: None,
                };
            };
            let command = entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = entry.get("args").and_then(|value| {
                value.as_array().and_then(|values| {
                    values
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|values| values.into_iter().map(str::to_string).collect::<Vec<_>>())
                })
            });
            let transport = entry
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("stdio");
            let capabilities = entry.get("capabilities").and_then(|value| {
                value.as_array().and_then(|values| {
                    values
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|values| values.into_iter().map(str::to_string).collect::<Vec<_>>())
                })
            });
            let unknown = entry.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "command" | "args" | "transport" | "capabilities"
                )
            });
            if unknown
                || !component_path(command)
                || args.is_none()
                || capabilities.is_none()
                || !matches!(transport, "stdio" | "socket")
            {
                warnings.push(
                    "Disabled plugin daemon: expected command, string args/capabilities, and stdio or socket transport"
                        .to_string(),
                );
                None
            } else {
                Some(AgentPluginDaemonSummary {
                    command: command.to_string(),
                    args: args.unwrap_or_default(),
                    transport: transport.to_string(),
                    capabilities: capabilities.unwrap_or_default(),
                })
            }
        }
    };
    OpenAgentExtensions {
        ui_components,
        capabilities,
        commands,
        message_policies,
        sidebar_views,
        automation_hooks,
        daemon,
    }
}

fn optional_string_field(
    object: &Map<String, Value>,
    key: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    match object.get(key) {
        None => None,
        Some(value) => match value.as_str() {
            Some(value) if !value.trim().is_empty() => Some(value.to_string()),
            Some(_) => None,
            None => {
                warnings.push(format!(
                    "Ignored OpenAI plugin field '{key}': expected a string"
                ));
                None
            }
        },
    }
}

fn optional_string_array(
    object: &Map<String, Value>,
    key: &str,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    match object.get(key) {
        None => Vec::new(),
        Some(value) => match value.as_array() {
            Some(values) => values
                .iter()
                .filter_map(|value| match value.as_str() {
                    Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                    Some(_) => None,
                    None => {
                        warnings.push(format!(
                            "Ignored non-string value in OpenAI plugin field '{key}'"
                        ));
                        None
                    }
                })
                .collect(),
            None => {
                warnings.push(format!(
                    "Ignored OpenAI plugin field '{key}': expected an array"
                ));
                Vec::new()
            }
        },
    }
}

fn openai_path_field(
    value: Option<&String>,
    root: &Path,
    field: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let Some(value) = value else { return None };
    if !component_path(value) || !value.starts_with("./") {
        warnings.push(format!("Ignored OpenAI plugin field '{field}': path must start with './' and stay inside the package"));
        return None;
    }
    if !contained_file(root, &root.join(value)) && !root.join(value).is_file() {
        warnings.push(format!("Ignored OpenAI plugin field '{field}': referenced asset is missing or outside the package"));
        return None;
    }
    Some(value.clone())
}

fn parse_openai_extension(
    value: Option<&Value>,
    root: &Path,
    warnings: &mut Vec<String>,
) -> Option<AgentPluginOpenAiSummary> {
    let Some(value) = value else { return None };
    let Some(object) = value.as_object() else {
        warnings.push("Ignored non-object OpenAI plugin extension".to_string());
        return None;
    };
    let interface = match object.get("interface") {
        None => Map::new(),
        Some(value) => match value.as_object() {
            Some(value) => value.clone(),
            None => {
                warnings.push("Ignored non-object OpenAI plugin field 'interface'".to_string());
                Map::new()
            }
        },
    };
    let mut unknown = object
        .keys()
        .filter(|key| !matches!(key.as_str(), "apps" | "hooks" | "interface"))
        .cloned()
        .collect::<Vec<_>>();
    unknown.sort();
    for key in unknown {
        warnings.push(format!("Ignored unknown OpenAI plugin field '{key}'"));
    }
    let display_name = optional_string_field(&interface, "displayName", warnings);
    let short_description = optional_string_field(&interface, "shortDescription", warnings);
    let long_description = optional_string_field(&interface, "longDescription", warnings);
    let developer_name = optional_string_field(&interface, "developerName", warnings);
    let category = optional_string_field(&interface, "category", warnings);
    let capabilities = optional_string_array(&interface, "capabilities", warnings);
    let website_url = optional_string_field(&interface, "websiteURL", warnings);
    let privacy_policy_url = optional_string_field(&interface, "privacyPolicyURL", warnings);
    let terms_of_service_url = optional_string_field(&interface, "termsOfServiceURL", warnings);
    let default_prompt = optional_string_array(&interface, "defaultPrompt", warnings);
    let brand_color = optional_string_field(&interface, "brandColor", warnings);
    let composer_icon = openai_path_field(
        optional_string_field(&interface, "composerIcon", warnings).as_ref(),
        root,
        "interface.composerIcon",
        warnings,
    );
    let logo = openai_path_field(
        optional_string_field(&interface, "logo", warnings).as_ref(),
        root,
        "interface.logo",
        warnings,
    );
    let logo_dark = openai_path_field(
        optional_string_field(&interface, "logoDark", warnings).as_ref(),
        root,
        "interface.logoDark",
        warnings,
    );
    let screenshots = optional_string_array(&interface, "screenshots", warnings)
        .into_iter()
        .filter_map(|path| openai_path_field(Some(&path), root, "interface.screenshots", warnings))
        .collect();
    let apps = optional_string_field(object, "apps", warnings);
    let hooks = optional_string_field(object, "hooks", warnings);
    if let Some(path) = apps.as_ref() {
        if !component_path(path) || !path.starts_with("./") {
            warnings
                .push("Ignored OpenAI plugin field 'apps': path must start with './'".to_string());
        }
    }
    if let Some(path) = hooks.as_ref() {
        if !component_path(path) || !path.starts_with("./") {
            warnings
                .push("Ignored OpenAI plugin field 'hooks': path must start with './'".to_string());
        }
    }
    let app_connectors = parse_openai_app_connectors(root, apps.as_deref(), warnings);
    Some(AgentPluginOpenAiSummary {
        display_name,
        short_description,
        long_description,
        developer_name,
        category,
        capabilities,
        website_url,
        privacy_policy_url,
        terms_of_service_url,
        default_prompt,
        brand_color,
        composer_icon,
        logo,
        logo_dark,
        screenshots,
        apps,
        app_connectors,
        hooks,
    })
}

fn parse_openai_app_connectors(
    root: &Path,
    configured_path: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<AgentPluginAppConnectorSummary> {
    let relative = configured_path.unwrap_or("./.app.json");
    if !component_path(relative) || !relative.starts_with("./") {
        warnings.push(
            "Ignored OpenAI apps manifest: path must start with './' and stay inside the package"
                .to_string(),
        );
        return Vec::new();
    }
    let path = root.join(relative);
    if !path.is_file() {
        if configured_path.is_some() {
            warnings.push(format!(
                "Ignored OpenAI apps manifest: file '{}' is missing",
                relative
            ));
        }
        return Vec::new();
    }
    let resolved = match contained_existing(root, &path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
        Ok(_) => {
            warnings.push("Ignored OpenAI apps manifest: path is not a regular file".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Ignored OpenAI apps manifest: {error}"));
            return Vec::new();
        }
    };
    let bytes = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(error) => {
            warnings.push(format!(
                "Ignored OpenAI apps manifest: failed to read file: {error}"
            ));
            return Vec::new();
        }
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            warnings.push(format!(
                "Ignored OpenAI apps manifest: invalid JSON: {error}"
            ));
            return Vec::new();
        }
    };
    let Some(apps) = value.get("apps").and_then(Value::as_object) else {
        warnings.push("Ignored OpenAI apps manifest: 'apps' must be an object".to_string());
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut connector_ids = std::collections::HashSet::new();
    for (name, app) in apps {
        let Some(app) = app.as_object() else {
            warnings.push(format!(
                "Ignored OpenAI app '{name}': value must be an object"
            ));
            continue;
        };
        let Some(connector_id) = app.get("id").and_then(Value::as_str) else {
            warnings.push(format!(
                "Ignored OpenAI app '{name}': 'id' must be a string"
            ));
            continue;
        };
        let connector_id = connector_id.trim();
        if connector_id.is_empty() {
            continue;
        }
        if !connector_ids.insert(connector_id.to_string()) {
            warnings.push(format!(
                "Ignored OpenAI app '{name}': duplicate connector id '{connector_id}'"
            ));
            continue;
        }
        let category = match app.get("category") {
            None => None,
            Some(value) => match value.as_str() {
                Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                Some(_) => None,
                None => {
                    warnings.push(format!(
                        "Ignored OpenAI app '{name}': 'category' must be a string"
                    ));
                    None
                }
            },
        };
        result.push(AgentPluginAppConnectorSummary {
            name: name.clone(),
            connector_id: connector_id.to_string(),
            category,
        });
    }
    result
}

fn openai_event_name(value: &str) -> Option<&'static str> {
    Some(match value {
        "SessionStart" => "session_start",
        "SessionEnd" => "session_end",
        "UserPromptSubmit" => "user_prompt_submit",
        "SubagentStart" => "subagent_start",
        "SubagentStop" => "subagent_stop",
        "PermissionRequest" => "permission_request",
        "PreCompact" => "pre_compact",
        "PostCompact" => "post_compact",
        "Stop" => "stop",
        "Interrupt" => "interrupt",
        "BeforeModel" => "before_model",
        "AfterModel" => "after_model",
        "PreToolUse" => "before_tool",
        "PostToolUse" => "after_tool",
        _ => return None,
    })
}

fn parse_openai_hooks(
    root: &Path,
    plugin_name: &str,
    configured_path: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<AgentPluginAutomationHookSummary> {
    let relative = configured_path.unwrap_or("./hooks/hooks.json");
    if !component_path(relative) || !relative.starts_with("./") {
        warnings.push(
            "Disabled OpenAI hooks: path must start with './' and stay inside the package"
                .to_string(),
        );
        return Vec::new();
    }
    let path = root.join(relative);
    if configured_path.is_none() && !path.exists() {
        return Vec::new();
    }
    let resolved = match contained_existing(root, &path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
        Ok(_) => {
            warnings.push("Disabled OpenAI hooks: hook file is not a regular file".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Disabled OpenAI hooks: {error}"));
            return Vec::new();
        }
    };
    let document: Value = match std::fs::read(&resolved)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
    {
        Ok(value) => value,
        Err(error) => {
            warnings.push(format!(
                "Disabled OpenAI hooks: invalid hook file ({error})"
            ));
            return Vec::new();
        }
    };
    let Some(events) = document.get("hooks").and_then(Value::as_object) else {
        warnings.push("Disabled OpenAI hooks: missing object field 'hooks'".to_string());
        return Vec::new();
    };
    let mut result = Vec::new();
    for (event_name, groups) in events {
        let Some(event) = openai_event_name(event_name) else {
            warnings.push(format!(
                "Skipped OpenAI hook event '{event_name}': unsupported event"
            ));
            continue;
        };
        let Some(groups) = groups.as_array() else {
            warnings.push(format!(
                "Skipped OpenAI hook event '{event_name}': expected an array"
            ));
            continue;
        };
        for (group_index, group) in groups.iter().enumerate() {
            let Some(group) = group.as_object() else {
                continue;
            };
            let matcher = group
                .get("matcher")
                .or_else(|| group.get("matchers"))
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_string();
            let Some(hooks) = group.get("hooks").and_then(Value::as_array) else {
                warnings.push(format!(
                    "Skipped OpenAI hook group {event_name}[{group_index}]: missing hooks array"
                ));
                continue;
            };
            for (hook_index, hook) in hooks.iter().enumerate() {
                let Some(hook) = hook.as_object() else {
                    continue;
                };
                if hook.get("type").and_then(Value::as_str) != Some("command") {
                    warnings.push(format!("Skipped OpenAI hook {event_name}[{group_index}][{hook_index}]: only command hooks are supported"));
                    continue;
                }
                let command = hook
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let relative_command = command
                    .strip_prefix("${PLUGIN_ROOT}/")
                    .or_else(|| command.strip_prefix("${PLUGIN_ROOT}\\"))
                    .or_else(|| command.strip_prefix("./"));
                let Some(relative_command) = relative_command else {
                    warnings.push(format!("Skipped OpenAI hook {event_name}[{group_index}][{hook_index}]: command must target ${{PLUGIN_ROOT}}"));
                    continue;
                };
                if !component_path(relative_command)
                    || !contained_file(root, &root.join(relative_command))
                {
                    warnings.push(format!("Skipped OpenAI hook {event_name}[{group_index}][{hook_index}]: command is missing or outside the package"));
                    continue;
                }
                result.push(AgentPluginAutomationHookSummary {
                    id: format!(
                        "plugin:{plugin_name}:openai-{event_name}-{group_index}-{hook_index}"
                    ),
                    event: event.to_string(),
                    matcher: matcher.clone(),
                    timeout_secs: 30,
                    command: relative_command.replace('\\', "/"),
                });
            }
        }
    }
    result
}

fn validate_manifest(root: &Path) -> Result<Manifest, String> {
    let root = std::fs::canonicalize(root)
        .map_err(|error| format!("failed to resolve plugin root: {error}"))?;
    let portable_manifest = root.join("plugin.json");
    let legacy_manifest = root.join(".codex-plugin").join("plugin.json");
    let (manifest_path, manifest_is_root) = if portable_manifest.exists() {
        (portable_manifest, true)
    } else if legacy_manifest.exists() {
        (legacy_manifest, false)
    } else {
        return Err(
            "plugin package is missing plugin.json or .codex-plugin/plugin.json".to_string(),
        );
    };
    let resolved_manifest = std::fs::canonicalize(&manifest_path)
        .map_err(|error| format!("plugin manifest is missing or unreadable: {error}"))?;
    if !resolved_manifest.starts_with(&root) {
        return Err("plugin.json resolves outside the plugin root".to_string());
    }
    if !std::fs::metadata(&resolved_manifest)
        .map_err(|error| format!("failed to inspect plugin manifest: {error}"))?
        .is_file()
    {
        return Err("plugin.json must be a regular file".to_string());
    }
    let value: Value = serde_json::from_slice(
        &std::fs::read(&resolved_manifest)
            .map_err(|error| format!("failed to read plugin manifest: {error}"))?,
    )
    .map_err(|error| format!("plugin manifest is not valid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "plugin manifest must contain a JSON object".to_string())?;
    let plugin_protocol = crate::plugin_compatibility::declared_range(&value)?;
    // OpenAI also publishes legacy root manifests without an Agent Plugins
    // schema. A schema-bearing root manifest remains the portable format.
    let is_portable = manifest_is_root && object.get("$schema").is_some();
    if is_portable {
        let schema = string_field(object, "$schema")?
            .ok_or_else(|| "plugin.json is missing required '$schema'".to_string())?;
        if schema != PLUGIN_SCHEMA_1_0 {
            return Err(format!("unsupported Agent Plugins schema: {schema}"));
        }
    }
    let name = string_field(object, "name")?
        .ok_or_else(|| "plugin.json is missing required 'name'".to_string())?;
    if !is_plugin_name(&name) {
        return Err("plugin name must follow the Agent Plugins 1.0 naming rules".to_string());
    }

    for key in [
        "version",
        "description",
        "homepage",
        "repository",
        "license",
    ] {
        string_field(object, key)?;
    }
    if let Some(author) = object.get("author") {
        let author = author
            .as_object()
            .ok_or_else(|| "plugin.json field 'author' must be an object".to_string())?;
        if author
            .keys()
            .any(|key| !matches!(key.as_str(), "name" | "email" | "url"))
            || author.values().any(|value| !value.is_string())
        {
            return Err("plugin.json field 'author' contains an invalid member".to_string());
        }
    }
    if let Some(keywords) = object.get("keywords") {
        let keywords = keywords
            .as_array()
            .ok_or_else(|| "plugin.json field 'keywords' must be an array".to_string())?;
        if keywords.iter().any(|value| !value.is_string()) {
            return Err("plugin.json field 'keywords' must contain only strings".to_string());
        }
    }

    let mut warnings = object
        .keys()
        .filter(|key| {
            if is_portable {
                !MANIFEST_FIELDS.contains(&key.as_str())
            } else {
                !matches!(
                    key.as_str(),
                    "name"
                        | "version"
                        | "description"
                        | "author"
                        | "homepage"
                        | "repository"
                        | "license"
                        | "keywords"
                        | "skills"
                        | "apps"
                        | "mcpServers"
                        | "interface"
                        | "hooks"
                )
            }
        })
        .map(|key| format!("Ignored unknown plugin.json field '{key}'"))
        .collect::<Vec<_>>();
    if object
        .get("extensions")
        .is_some_and(|extensions| !extensions.is_object())
    {
        warnings.push("Ignored non-object plugin.json field 'extensions'".to_string());
    }

    let mut extension_warnings = Vec::new();
    let OpenAgentExtensions {
        ui_components,
        capabilities,
        commands,
        message_policies,
        sidebar_views,
        mut automation_hooks,
        daemon,
    } = parse_openagent_extensions(object, &name, &mut extension_warnings);
    warnings.extend(extension_warnings);
    let openai_inline = object
        .get("extensions")
        .and_then(Value::as_object)
        .and_then(|extensions| extensions.get("com.openai"));
    let legacy_overlay = if is_portable {
        let overlay_path = root.join(".codex-plugin").join("plugin.json");
        if openai_inline.is_none() && overlay_path.is_file() {
            std::fs::read(&overlay_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        } else {
            None
        }
    } else {
        Some(Value::Object(object.clone()))
    };
    let openai_value = openai_inline.or_else(|| legacy_overlay.as_ref());
    let openai = parse_openai_extension(openai_value, &root, &mut warnings);
    if let Some(openai) = openai.as_ref() {
        automation_hooks.extend(parse_openai_hooks(
            &root,
            &name,
            openai.hooks.as_deref(),
            &mut warnings,
        ));
    }
    let mcp_file = if root.join("mcp.json").is_file() {
        None
    } else if let Some(value) = legacy_overlay.as_ref() {
        value
            .as_object()
            .and_then(|object| object.get("mcpServers"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else if !is_portable {
        object
            .get("mcpServers")
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    Ok(Manifest {
        ui_components,
        plugin_protocol,
        mcp_tool_mode: value
            .pointer("/extensions/openagent/mcp_tool_mode")
            .map(|mode| parse_mcp_tool_mode(mode, "mcp_tool_mode"))
            .transpose()?
            .unwrap_or(McpToolMode::Direct),
        mcp_tool_modes: parse_mcp_tool_modes(&value)?,
        i18n: crate::plugin_i18n::parse_manifest_i18n(&value)?,
        name,
        version: string_field(object, "version")?,
        description: string_field(object, "description")?,
        repository: string_field(object, "repository")?,
        homepage: string_field(object, "homepage")?,
        license: string_field(object, "license")?,
        author: object
            .get("author")
            .and_then(Value::as_object)
            .map(|author| AgentPluginAuthorSummary {
                name: author
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                email: author
                    .get("email")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                url: author
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }),
        keywords: object
            .get("keywords")
            .and_then(Value::as_array)
            .map(|keywords| {
                keywords
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        warnings,
        capabilities,
        commands,
        message_policies,
        sidebar_views,
        automation_hooks,
        daemon,
        openai,
        mcp_file,
    })
}

fn parse_mcp_tool_modes(value: &Value) -> Result<BTreeMap<String, McpToolMode>, String> {
    let Some(modes) = value.pointer("/extensions/openagent/mcp_tool_modes") else {
        return Ok(BTreeMap::new());
    };
    let modes = modes.as_object().ok_or_else(|| {
        "extensions.openagent.mcp_tool_modes must be a server-name object".to_string()
    })?;
    modes
        .iter()
        .map(|(name, mode)| {
            if name.is_empty() {
                return Err("mcp_tool_modes server name must not be empty".to_string());
            }
            let mode = parse_mcp_tool_mode(mode, &format!("mcp_tool_modes.{name}"))?;
            Ok((name.clone(), mode))
        })
        .collect()
}

fn parse_mcp_tool_mode(value: &Value, field: &str) -> Result<McpToolMode, String> {
    match value.as_str() {
        Some("direct") => Ok(McpToolMode::Direct),
        Some("relay") => Ok(McpToolMode::Relay),
        _ => Err(format!(
            "extensions.openagent.{field} must be 'direct' or 'relay'"
        )),
    }
}

fn contained_existing(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let resolved = std::fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "{} resolves outside the plugin root",
            path.display()
        ));
    }
    Ok(resolved)
}

#[derive(Debug, serde::Deserialize)]
struct PortableSkillFrontmatter {
    name: String,
    description: String,
    #[serde(default)]
    #[serde(rename = "license")]
    _license: Option<String>,
    #[serde(default)]
    compatibility: Option<String>,
    #[serde(default)]
    #[serde(rename = "metadata")]
    _metadata: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, rename = "allowed-tools")]
    _allowed_tools: Option<String>,
}

fn skill_frontmatter(content: &str) -> Result<PortableSkillFrontmatter, String> {
    let normalized = content.trim_start_matches('\u{feff}').trim_start();
    let mut lines = normalized.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err("SKILL.md must begin with YAML frontmatter".to_string());
    }
    let mut yaml = String::new();
    for line in lines {
        if matches!(line.trim(), "---" | "...") {
            return serde_yaml::from_str(&yaml)
                .map_err(|error| format!("invalid SKILL.md frontmatter: {error}"));
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    Err("SKILL.md frontmatter is not closed".to_string())
}

fn is_skill_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("--")
}

/// Returns the Agent Skills rule a discovered Skill violates, or `None` when the
/// Skill may be loaded. Each message names the offending rule so an installed
/// plugin card reports an actionable reason instead of a generic specification
/// error.
fn skill_violation(dir_name: &str, frontmatter: &PortableSkillFrontmatter) -> Option<String> {
    let name = frontmatter.name.trim();
    if !is_skill_name(name) {
        return Some(format!(
            "name '{name}' must be 1-64 lowercase letters, digits, or single hyphens"
        ));
    }
    if name != dir_name {
        return Some(format!(
            "name '{name}' must match its directory name '{dir_name}'"
        ));
    }
    let description_length = frontmatter.description.trim().chars().count();
    if !(1..=1024).contains(&description_length) {
        return Some(format!(
            "description must be 1-1024 characters but is {description_length}"
        ));
    }
    if let Some(compatibility) = frontmatter.compatibility.as_ref() {
        let compatibility_length = compatibility.trim().chars().count();
        if !(1..=500).contains(&compatibility_length) {
            return Some(format!(
                "compatibility must be 1-500 characters but is {compatibility_length}"
            ));
        }
    }
    None
}

fn discover_skills(
    root: &Path,
    plugin_name: &str,
    warnings: &mut Vec<String>,
) -> Vec<SkillMetadata> {
    let skills_path = root.join("skills");
    if !skills_path.exists() {
        return Vec::new();
    }
    let resolved = match contained_existing(root, &skills_path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) => path,
        Ok(_) => {
            warnings.push("Disabled skills because 'skills/' is not a directory".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Disabled skills: {error}"));
            return Vec::new();
        }
    };
    let mut skills = Vec::new();
    let entries = match std::fs::read_dir(&resolved) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("Disabled skills: failed to read skills/: {error}"));
            return skills;
        }
    };
    for entry in entries.flatten() {
        let directory_name = entry.file_name().to_string_lossy().into_owned();
        if !std::fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let skill_md = entry.path().join("SKILL.md");
        let resolved_skill = match contained_existing(root, &skill_md) {
            Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
            Ok(_) => continue,
            Err(error) => {
                warnings.push(format!("Skipped skill '{directory_name}': {error}"));
                continue;
            }
        };
        let content = match std::fs::read_to_string(&resolved_skill) {
            Ok(content) => content,
            Err(error) => {
                warnings.push(format!("Skipped skill '{directory_name}': {error}"));
                continue;
            }
        };
        let frontmatter = match skill_frontmatter(&content) {
            Err(error) => {
                warnings.push(format!("Skipped skill '{directory_name}': {error}"));
                continue;
            }
            Ok(frontmatter) => {
                if let Some(violation) = skill_violation(&directory_name, &frontmatter) {
                    warnings.push(format!("Skipped skill '{directory_name}': {violation}"));
                    continue;
                }
                frontmatter
            }
        };
        skills.push(SkillMetadata {
            name: frontmatter.name,
            description: frontmatter.description,
            category: None,
            dir_name: directory_name,
            path: entry.path().to_string_lossy().into_owned(),
            scope: format!("plugin:{plugin_name}"),
        });
    }
    skills.sort_by(|left, right| left.name.cmp(&right.name));
    skills
}

fn expand_plugin_variables(value: &str, plugin_root: &Path, plugin_data: &Path) -> String {
    value
        .replace("${PLUGIN_ROOT}", &plugin_process_path(plugin_root))
        .replace("${PLUGIN_DATA}", &plugin_process_path(plugin_data))
}

/// Keep canonical paths for containment and render ordinary Windows paths at
/// the child-process boundary. Portable placeholders append slash-separated
/// suffixes, which are not valid separators in a Windows verbatim path.
fn plugin_process_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    {
        strip_verbatim_prefix(&value).into_owned()
    }
    #[cfg(not(windows))]
    {
        value.into_owned()
    }
}

fn path_from_portable_cwd(
    value: Option<&str>,
    plugin_root: &Path,
    plugin_data: &Path,
) -> Result<PathBuf, String> {
    let Some(value) = value else {
        return Ok(plugin_root.to_path_buf());
    };
    let (candidate, boundary, create) = if value.starts_with("./") {
        (plugin_root.join(&value[2..]), plugin_root, false)
    } else if value == "${PLUGIN_ROOT}" || value.starts_with("${PLUGIN_ROOT}/") {
        (
            PathBuf::from(expand_plugin_variables(value, plugin_root, plugin_data)),
            plugin_root,
            false,
        )
    } else if value == "${PLUGIN_DATA}" || value.starts_with("${PLUGIN_DATA}/") {
        (
            PathBuf::from(expand_plugin_variables(value, plugin_root, plugin_data)),
            plugin_data,
            true,
        )
    } else {
        return Err("cwd must be plugin-relative or rooted at PLUGIN_ROOT/PLUGIN_DATA".to_string());
    };
    if create {
        std::fs::create_dir_all(&candidate)
            .map_err(|error| format!("failed to create plugin data cwd: {error}"))?;
    }
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|error| format!("failed to resolve MCP cwd: {error}"))?;
    let resolved_boundary = std::fs::canonicalize(boundary)
        .map_err(|error| format!("failed to resolve MCP cwd boundary: {error}"))?;
    if !resolved.starts_with(resolved_boundary) || !resolved.is_dir() {
        return Err("MCP cwd escapes its permitted root or is not a directory".to_string());
    }
    Ok(resolved)
}

fn string_map(value: Option<&Value>, field: &str) -> Result<HashMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(HashMap::new());
    };
    let object = value
        .as_object()
        .ok_or_else(|| format!("'{field}' must be an object"))?;
    object
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
                .ok_or_else(|| format!("'{field}' values must be strings"))
        })
        .collect()
}

fn string_array(value: Option<&Value>, field: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or_else(|| format!("'{field}' must be an array"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("'{field}' must contain only strings"))
        })
        .collect()
}

fn validate_remote_url(value: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(value).map_err(|error| format!("invalid MCP URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.username() != ""
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("MCP URL must be absolute HTTP(S) without user info or a fragment".to_string());
    }
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if url.scheme() == "http" && !loopback {
        return Err("non-loopback MCP endpoints must use HTTPS".to_string());
    }
    Ok(())
}

/// The plugin's own writable state root, `<data_root>/<plugin>`, created and
/// canonicalized.
///
/// `PLUGIN_DATA`, the writable root every derived process policy adds, and the
/// confined child's scratch directory all resolve from here, so every consumer
/// resolves one path instead of deriving its own.
fn plugin_data_root(data_root: &Path, plugin_name: &str) -> Result<PathBuf, String> {
    let plugin_data = data_root.join(plugin_name);
    std::fs::create_dir_all(&plugin_data)
        .map_err(|error| format!("failed to create PLUGIN_DATA ({error})"))?;
    std::fs::canonicalize(&plugin_data)
        .map_err(|error| format!("failed to resolve PLUGIN_DATA ({error})"))
}

/// The identity a trusted package walk establishes for one plugin's processes.
///
/// MCP servers, daemons, and portable commands are all processes the same
/// package causes to run, so they share one identity rather than each deriving
/// a package root and data root of their own. The package's own capability
/// declarations travel with it so the resolved policy can report a declaration
/// it cannot honour; they never take part in the resolution itself.
fn plugin_process_identity(
    plugin_id: &str,
    package_root: &Path,
    data_root: &Path,
    declared_capabilities: &[String],
) -> Result<PluginProcessIdentity, String> {
    Ok(PluginProcessIdentity::new(
        plugin_id.to_string(),
        package_root.to_path_buf(),
        plugin_data_root(data_root, plugin_id)?,
    )
    .with_declared_capabilities(declared_capabilities.iter().cloned()))
}

/// Environment a plugin-contributed process needs to locate itself and its own
/// writable state.
///
/// MCP servers and daemons get these from their declared entry; a portable
/// command is launched from a bare path, so the Runtime supplies
/// the same two names. Both values come from the trusted walk's identity, so a
/// package cannot influence either.
pub(crate) fn plugin_child_environment(
    identity: &PluginProcessIdentity,
    bridge: Option<&crate::plugin_bridge::PluginBridgeConfig>,
) -> Vec<(String, String)> {
    let mut environment = vec![
        (
            "PLUGIN_ROOT".to_string(),
            plugin_process_path(identity.package_root()),
        ),
        (
            "PLUGIN_DATA".to_string(),
            plugin_process_path(identity.data_root()),
        ),
    ];
    crate::plugin_bridge::append_environment(&mut environment, identity.plugin_id(), bridge);
    environment
}

/// Resolve the trusted process identity for one installed package hook. Hooks
/// are package processes just like MCP servers and slash commands, so callers
/// must resolve this identity before they can obtain either its environment or
/// its session-derived process policy.
pub(crate) fn plugin_hook_identity(
    roots: &AgentPluginRoots,
    plugin_id: &str,
) -> Option<PluginProcessIdentity> {
    if !is_plugin_name(plugin_id) {
        return None;
    }
    let packages_root = std::fs::canonicalize(&roots.packages).ok()?;
    let package_root = std::fs::canonicalize(packages_root.join(plugin_id)).ok()?;
    if package_root.parent() != Some(packages_root.as_path()) {
        return None;
    }
    plugin_process_identity(plugin_id, &package_root, &roots.data, &[]).ok()
}

fn parse_mcp_servers(
    root: &Path,
    data_root: &Path,
    plugin_name: &str,
    declared_capabilities: &[String],
    mcp_file: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<McpServerConfig> {
    let (path, portable_schema) = if root.join("mcp.json").is_file() {
        (root.join("mcp.json"), true)
    } else if let Some(relative) = mcp_file {
        if !component_path(relative) || !relative.starts_with("./") {
            warnings.push("Disabled MCP: configured mcpServers path must start with './' and stay inside the package".to_string());
            return Vec::new();
        }
        (root.join(relative), false)
    } else if root.join(".mcp.json").is_file() {
        (root.join(".mcp.json"), false)
    } else {
        return Vec::new();
    };
    let path = match contained_existing(root, &path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
        Ok(_) => {
            warnings.push("Disabled MCP because mcp.json is not a regular file".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Disabled MCP: {error}"));
            return Vec::new();
        }
    };
    let document: Value = match std::fs::read(&path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
    {
        Ok(value) => value,
        Err(error) => {
            warnings.push(format!("Disabled MCP: invalid mcp.json ({error})"));
            return Vec::new();
        }
    };
    let Some(document) = document.as_object() else {
        warnings.push("Disabled MCP: mcp.json must contain an object".to_string());
        return Vec::new();
    };
    if portable_schema
        && (document
            .keys()
            .any(|key| !matches!(key.as_str(), "$schema" | "mcpServers"))
            || document.get("$schema").and_then(Value::as_str) != Some(MCP_SCHEMA_1_0))
    {
        warnings.push("Disabled MCP: invalid or unsupported top-level mcp.json".to_string());
        return Vec::new();
    }
    if !portable_schema && document.keys().any(|key| key != "mcpServers") {
        warnings
            .push("Disabled MCP: legacy MCP config contains unknown top-level fields".to_string());
        return Vec::new();
    }
    let Some(entries) = document.get("mcpServers").and_then(Value::as_object) else {
        warnings.push("Disabled MCP: missing object field 'mcpServers'".to_string());
        return Vec::new();
    };
    // The identity is stamped here, where the trusted loader has already
    // canonicalized the package and containment-checked it, so a launch site
    // never has to derive the package location from package content. The data
    // root the rest of this file injects as PLUGIN_DATA is the identity's own,
    // so the contract and the writable grant can never disagree.
    let process_identity =
        match plugin_process_identity(plugin_name, root, data_root, declared_capabilities) {
            Ok(identity) => identity,
            Err(error) => {
                warnings.push(format!("Disabled MCP: {error}"));
                return Vec::new();
            }
        };
    let plugin_data = process_identity.data_root().to_path_buf();

    let mut result = Vec::new();
    for (server_name, value) in entries {
        let parsed = (|| -> Result<McpServerConfig, String> {
            let entry = value
                .as_object()
                .ok_or_else(|| "server entry must be an object".to_string())?;
            let transport = entry
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "server entry is missing string field 'type'".to_string())?;
            match transport {
                "stdio" => {
                    if entry.keys().any(|key| {
                        !matches!(key.as_str(), "type" | "command" | "args" | "env" | "cwd")
                    }) {
                        return Err("stdio entry contains an unknown field".to_string());
                    }
                    let command =
                        entry
                            .get("command")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                "stdio entry is missing string field 'command'".to_string()
                            })?;
                    if command.is_empty() || command.chars().any(char::is_whitespace) {
                        return Err("stdio command must be one executable token".to_string());
                    }
                    let command = if let Some(relative) = command.strip_prefix("./") {
                        let resolved = contained_existing(root, &root.join(relative))?;
                        if !std::fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file()) {
                            return Err(
                                "plugin-relative command must resolve to a file".to_string()
                            );
                        }
                        plugin_process_path(&resolved)
                    } else {
                        if Path::new(command).components().count() != 1 {
                            return Err("command must be bare or begin with './'".to_string());
                        }
                        command.to_string()
                    };
                    let mut env = string_map(entry.get("env"), "env")?;
                    if env.keys().any(|key| {
                        key.eq_ignore_ascii_case("PLUGIN_ROOT")
                            || key.eq_ignore_ascii_case("PLUGIN_DATA")
                    }) {
                        return Err("env must not override PLUGIN_ROOT or PLUGIN_DATA".to_string());
                    }
                    for value in env.values_mut() {
                        *value = expand_plugin_variables(value, root, &plugin_data);
                    }
                    env.insert("PLUGIN_ROOT".to_string(), plugin_process_path(root));
                    env.insert("PLUGIN_DATA".to_string(), plugin_process_path(&plugin_data));
                    let args = string_array(entry.get("args"), "args")?
                        .into_iter()
                        .map(|value| expand_plugin_variables(&value, root, &plugin_data))
                        .collect();
                    let cwd = path_from_portable_cwd(
                        entry.get("cwd").and_then(Value::as_str),
                        root,
                        &plugin_data,
                    )?;
                    Ok(McpServerConfig {
                        id: format!("plugin:{plugin_name}:{server_name}"),
                        name: format!("{plugin_name} / {server_name}"),
                        enabled: true,
                        transport: McpTransport::Stdio,
                        url: String::new(),
                        bearer_token: String::new(),
                        headers: HashMap::new(),
                        oauth_resource: String::new(),
                        oauth_authorization_server: String::new(),
                        oauth_client_id: String::new(),
                        oauth_scope: String::new(),
                        command,
                        args,
                        env,
                        cwd: plugin_process_path(&cwd),
                        disabled_tools: Vec::new(),
                        plugin_owned: true,
                        tool_mode: Some(McpToolMode::Direct),
                        plugin_process: Some(process_identity.clone()),
                        catalog: None,
                    })
                }
                "streamable-http" | "http" => {
                    if entry.keys().any(|key| {
                        !matches!(
                            key.as_str(),
                            "type"
                                | "url"
                                | "headers"
                                | "oauth_resource"
                                | "oauth_authorization_server"
                                | "oauth_client_id"
                                | "oauth_scope"
                        )
                    }) {
                        return Err("streamable-http entry contains an unknown field".to_string());
                    }
                    let url = entry.get("url").and_then(Value::as_str).ok_or_else(|| {
                        "streamable-http entry is missing string field 'url'".to_string()
                    })?;
                    validate_remote_url(url)?;
                    let headers = string_map(entry.get("headers"), "headers")?;
                    let mut names = BTreeSet::new();
                    for (name, value) in &headers {
                        if !names.insert(name.to_ascii_lowercase())
                            || HeaderName::from_str(name).is_err()
                            || HeaderValue::from_str(value).is_err()
                        {
                            return Err("headers contain an invalid or duplicate field".to_string());
                        }
                    }
                    Ok(McpServerConfig {
                        id: format!("plugin:{plugin_name}:{server_name}"),
                        name: format!("{plugin_name} / {server_name}"),
                        enabled: true,
                        transport: McpTransport::Http,
                        url: url.to_string(),
                        bearer_token: String::new(),
                        headers,
                        oauth_resource: entry
                            .get("oauth_resource")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        oauth_authorization_server: entry
                            .get("oauth_authorization_server")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        oauth_client_id: entry
                            .get("oauth_client_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        oauth_scope: entry
                            .get("oauth_scope")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        command: String::new(),
                        args: Vec::new(),
                        env: HashMap::new(),
                        cwd: String::new(),
                        disabled_tools: Vec::new(),
                        plugin_owned: true,
                        tool_mode: Some(McpToolMode::Direct),
                        // An HTTP entry starts no process, so it carries no identity.
                        plugin_process: None,
                        catalog: None,
                    })
                }
                "sse" => Err("legacy SSE transport is not supported".to_string()),
                _ => Err(format!("unsupported transport '{transport}'")),
            }
        })();
        match parsed {
            Ok(server) => result.push(server),
            Err(error) => warnings.push(format!("Skipped MCP server '{server_name}': {error}")),
        }
    }
    result
}

fn load_one(root: &Path, data_root: &Path) -> LoadedAgentPlugin {
    let root = match std::fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) => {
            return invalid_summary(root, format!("failed to resolve plugin root: {error}"))
        }
    };
    let manifest = match validate_manifest(&root) {
        Ok(manifest) => manifest,
        Err(error) => return invalid_summary(&root, error),
    };
    if let Err(error) = crate::plugin_compatibility::check(manifest.plugin_protocol) {
        let mut invalid = invalid_summary(&root, error);
        // Keep update provenance so an incompatible package can be repaired.
        invalid.summary.id = manifest.name.clone();
        invalid.summary.name = manifest.name;
        invalid.summary.version = manifest.version;
        invalid.summary.repository = manifest.repository;
        invalid.summary.description = manifest.description;
        return invalid;
    }
    let mut warnings = manifest.warnings;
    let skills = discover_skills(&root, &manifest.name, &mut warnings);
    let mut mcp_servers = parse_mcp_servers(
        &root,
        data_root,
        &manifest.name,
        &manifest.capabilities,
        manifest.mcp_file.as_deref(),
        &mut warnings,
    );
    for server in &mut mcp_servers {
        server.tool_mode = Some(manifest.mcp_tool_mode);
    }
    for (name, mode) in &manifest.mcp_tool_modes {
        let id = format!("plugin:{}:{name}", manifest.name);
        if let Some(server) = mcp_servers.iter_mut().find(|server| server.id == id) {
            server.tool_mode = Some(*mode);
        } else {
            warnings.push(format!(
                "mcp_tool_modes.{name} does not name a loaded MCP server"
            ));
        }
    }
    let sidebar_views = manifest
        .sidebar_views
        .into_iter()
        .filter_map(|view| {
            if contained_file(&root, &root.join(&view.entry)) {
                Some(view)
            } else {
                warnings.push(format!(
                    "Skipped plugin sidebar '{}': entry is missing or outside the plugin root",
                    view.id
                ));
                None
            }
        })
        .collect::<Vec<_>>();
    let ui_components = manifest
        .ui_components
        .into_iter()
        .filter(|component| {
            let valid = contained_file(&root, &root.join(&component.entry));
            if !valid {
                warnings.push(format!(
                    "Skipped conversation UI '{}': entry missing or outside plugin root",
                    component.id
                ));
            }
            valid
        })
        .collect();
    let automation_hooks = manifest
        .automation_hooks
        .into_iter()
        .filter_map(|hook| {
            if contained_file(&root, &root.join(&hook.command)) {
                Some(hook)
            } else {
                warnings.push(format!(
                    "Skipped automation hook '{}': command is missing or outside the plugin root",
                    hook.id
                ));
                None
            }
        })
        .collect::<Vec<_>>();
    let commands = manifest
        .commands
        .into_iter()
        .filter_map(|summary| {
            let path = root.join(&summary.command);
            let valid = contained_existing(&root, &path)
                .ok()
                .is_some_and(|resolved| {
                    std::fs::metadata(resolved).is_ok_and(|meta| meta.is_file())
                });
            if !valid {
                warnings.push(format!(
                    "Skipped plugin command '{}': executable is missing or outside the plugin root",
                    summary.name
                ));
                return None;
            }
            Some(AgentPluginCommand { summary })
        })
        .collect::<Vec<_>>();
    let daemon = manifest.daemon.filter(|daemon| {
        if contained_file(&root, &root.join(&daemon.command)) {
            true
        } else {
            warnings.push(format!(
                "Disabled plugin daemon: command '{}' is missing or outside the plugin root",
                daemon.command
            ));
            false
        }
    });
    let summary = AgentPluginSummary {
        ui_components,
        mcp_tool_mode: manifest.mcp_tool_mode,
        i18n: manifest.i18n,
        id: manifest.name.clone(),
        name: manifest.name.clone(),
        builtin: false,
        enabled: true,
        version: manifest.version,
        description: manifest.description,
        path: root.to_string_lossy().into_owned(),
        repository: manifest.repository,
        homepage: manifest.homepage,
        license: manifest.license,
        author: manifest.author,
        keywords: manifest.keywords,
        capabilities: manifest.capabilities,
        commands: commands
            .iter()
            .map(|command| format!("/{}", command.summary.name))
            .collect(),
        command_specs: commands
            .iter()
            .map(|command| command.summary.clone())
            .collect(),
        message_policies: manifest.message_policies,
        skills: skills
            .iter()
            .map(|skill| AgentPluginSkillSummary {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect(),
        mcp_servers: mcp_servers
            .iter()
            .map(|server| AgentPluginMcpSummary {
                tool_mode: server.tool_mode.unwrap_or(McpToolMode::Direct),
                name: server
                    .name
                    .rsplit(" / ")
                    .next()
                    .unwrap_or(&server.name)
                    .to_string(),
                transport: match server.transport {
                    McpTransport::Http => "streamable-http",
                    McpTransport::Stdio => "stdio",
                }
                .to_string(),
            })
            .collect(),
        sidebar_views,
        automation_hooks,
        daemon,
        openai: manifest.openai,
        warnings,
        error: None,
    };
    LoadedAgentPlugin {
        summary,
        commands,
        skills,
        mcp_servers,
    }
}

pub fn builtin_agent_plugins() -> Vec<AgentPluginSummary> {
    builtin_plugin_registry()
        .iter()
        .map(|plugin| AgentPluginSummary {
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

fn load_all_blocking(packages_root: &Path, data_root: &Path) -> Vec<LoadedAgentPlugin> {
    recover_plugin_transactions(packages_root);
    let entries = match std::fs::read_dir(packages_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => return Vec::new(),
    };
    let mut plugins = entries
        .flatten()
        // Transaction directories are never installed packages, including when
        // another process still owns them or cleanup could not remove them.
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter(|entry| std::fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir()))
        .map(|entry| load_one(&entry.path(), data_root))
        .collect::<Vec<_>>();
    plugins.sort_by(|left, right| left.summary.name.cmp(&right.summary.name));
    plugins
}

fn plugin_transaction_lock(packages_root: &Path) -> Result<std::fs::File, String> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(packages_root.join(".transactions.lock"))
        .map_err(|error| format!("failed to open plugin transaction lock: {error}"))
}

/// Shared across installers and processes; only orphan recovery is exclusive.
/// Dropping the file releases the OS lock, including after a crash.
fn active_plugin_transaction(packages_root: &Path) -> Result<std::fs::File, String> {
    let lock = plugin_transaction_lock(packages_root)?;
    FileExt::lock_shared(&lock)
        .map_err(|error| format!("failed to lock plugin transaction: {error}"))?;
    Ok(lock)
}

fn recover_plugin_transactions(packages_root: &Path) {
    // A catalog read must never delete a concurrent install/update's staging
    // directory or restore its backup. Do not wait for downloads or copies.
    let Ok(lock) = plugin_transaction_lock(packages_root) else {
        return;
    };
    if FileExt::try_lock_exclusive(&lock).is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(packages_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(core) = name.strip_prefix('.') else {
            continue;
        };
        if let Some(core) = core.strip_suffix(".backup") {
            let Some((plugin_id, _transaction_id)) = core.rsplit_once('.') else {
                continue;
            };
            if !is_plugin_name(plugin_id) {
                continue;
            }
            let destination = packages_root.join(plugin_id);
            if destination.exists() {
                let _ = std::fs::remove_dir_all(&path);
            } else if let Err(error) = std::fs::rename(&path, &destination) {
                tracing::warn!(
                    plugin_id,
                    error = %error,
                    "failed to recover interrupted Agent Plugin update"
                );
            }
        } else if core.ends_with(".installing") || core.ends_with(".updating") {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

pub async fn load_installed_plugins(
    packages_root: &Path,
    data_root: &Path,
) -> Vec<LoadedAgentPlugin> {
    let packages_root = packages_root.to_path_buf();
    let data_root = data_root.to_path_buf();
    tokio::task::spawn_blocking(move || load_all_blocking(&packages_root, &data_root))
        .await
        .unwrap_or_default()
}

const MARKETPLACE_MAX_BYTES: usize = 2 * 1024 * 1024;

fn marketplace_source_from_value(
    value: &Value,
    entry_name: &str,
    warnings: &mut Vec<String>,
) -> Result<AgentPluginMarketplaceSource, String> {
    let (kind, object) = match value {
        Value::String(path) => {
            if !component_path(path) || !path.starts_with("./") {
                return Err("local source path must start with './' and stay relative".to_string());
            }
            return Ok(AgentPluginMarketplaceSource {
                kind: "local".to_string(),
                path: Some(path.clone()),
                url: None,
                reference: None,
                package: None,
                version: None,
                registry: None,
            });
        }
        Value::Object(object) => {
            let Some(kind) = object.get("source").and_then(Value::as_str) else {
                return Err("source object requires a string 'source' discriminator".to_string());
            };
            (kind, object)
        }
        _ => return Err("source must be a relative path or object".to_string()),
    };

    let allowed = match kind {
        "local" => ["source", "path"].as_slice(),
        "url" => ["source", "url"].as_slice(),
        "git-subdir" => ["source", "url", "path", "ref", "sha"].as_slice(),
        "npm" => ["source", "package", "version", "registry"].as_slice(),
        _ => return Err(format!("unsupported marketplace source '{kind}'")),
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            warnings.push(format!(
                "Marketplace entry '{entry_name}' ignored unknown source field '{key}'"
            ));
        }
    }
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string);
    if matches!(kind, "local" | "git-subdir") {
        let Some(path) = path.as_deref() else {
            return Err(format!("{kind} source requires a path"));
        };
        if !component_path(path) || (kind == "local" && !path.starts_with("./")) {
            return Err(if kind == "local" {
                "local source path must start with './' and stay relative".to_string()
            } else {
                "git-subdir source path must stay relative to the repository".to_string()
            });
        }
    }
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string);
    if matches!(kind, "url" | "git-subdir") {
        let Some(url) = url.as_deref() else {
            return Err(format!("{kind} source requires a URL"));
        };
        let parsed =
            reqwest::Url::parse(url).map_err(|error| format!("invalid source URL: {error}"))?;
        if parsed.scheme() != "https" || parsed.username() != "" || parsed.query().is_some() {
            return Err(
                "marketplace source URL must be HTTPS without credentials or a query".to_string(),
            );
        }
    }
    let package = object
        .get("package")
        .and_then(Value::as_str)
        .map(str::to_string);
    if kind == "npm"
        && package
            .as_deref()
            .is_none_or(|package| package.trim().is_empty())
    {
        return Err("npm source requires a package name".to_string());
    }
    let registry = object
        .get("registry")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(registry) = registry.as_deref() {
        let parsed = reqwest::Url::parse(registry)
            .map_err(|error| format!("invalid npm registry URL: {error}"))?;
        if parsed.scheme() != "https"
            || parsed.username() != ""
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(
                "npm registry must be HTTPS without credentials, query, or fragment".to_string(),
            );
        }
    }
    let reference = object
        .get("ref")
        .or_else(|| object.get("sha"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(reference) = reference.as_deref() {
        validate_git_selector(reference)?;
    }
    Ok(AgentPluginMarketplaceSource {
        kind: kind.to_string(),
        path,
        url,
        reference,
        package,
        version: object
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string),
        registry,
    })
}

fn parse_marketplace_file(
    path: &Path,
    installed_ids: &std::collections::HashSet<String>,
) -> AgentPluginMarketplaceSummary {
    let path_string = path.to_string_lossy().into_owned();
    let source = if path_string.contains(".agents") {
        "local".to_string()
    } else {
        "compatibility".to_string()
    };
    let invalid = |error: String| AgentPluginMarketplaceSummary {
        name: path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("marketplace")
            .to_string(),
        display_name: None,
        path: path_string.clone(),
        source: source.clone(),
        plugins: Vec::new(),
        warnings: Vec::new(),
        error: Some(error),
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) if bytes.len() <= MARKETPLACE_MAX_BYTES => bytes,
        Ok(_) => return invalid("marketplace.json exceeds the 2 MiB limit".to_string()),
        Err(error) => return invalid(format!("failed to read marketplace.json: {error}")),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return invalid(format!("invalid marketplace JSON: {error}")),
    };
    let Some(object) = value.as_object() else {
        return invalid("marketplace root must be an object".to_string());
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return invalid("marketplace requires a string 'name'".to_string());
    };
    if !is_plugin_name(name) {
        return invalid("marketplace name must use the plugin identifier format".to_string());
    }
    let mut warnings = Vec::new();
    let display_name = object
        .get("interface")
        .and_then(Value::as_object)
        .and_then(|interface| interface.get("displayName"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let entries = match object.get("plugins").and_then(Value::as_array) {
        Some(entries) => entries,
        None => return invalid("marketplace requires a 'plugins' array".to_string()),
    };
    let marketplace_root = path
        .parent()
        .and_then(|root| std::fs::canonicalize(root).ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut plugins = Vec::new();
    let mut names = BTreeSet::new();
    for (index, value) in entries.iter().enumerate() {
        let Some(entry) = value.as_object() else {
            warnings.push(format!(
                "Skipped marketplace plugin {index}: entry must be an object"
            ));
            continue;
        };
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_plugin_name(name) || !names.insert(name.to_string()) {
            warnings.push(format!(
                "Skipped marketplace plugin {index}: invalid or duplicate name"
            ));
            continue;
        }
        let display_name = entry
            .get("interface")
            .and_then(Value::as_object)
            .and_then(|interface| interface.get("displayName"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let category = entry
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut entry_warnings = Vec::new();
        let source = match entry.get("source") {
            Some(value) => match marketplace_source_from_value(value, name, &mut entry_warnings) {
                Ok(source) => source,
                Err(error) => {
                    plugins.push(AgentPluginMarketplaceEntry {
                        name: name.to_string(),
                        display_name,
                        category,
                        installation: "AVAILABLE".to_string(),
                        authentication: "ON_INSTALL".to_string(),
                        products: Vec::new(),
                        source: AgentPluginMarketplaceSource {
                            kind: "invalid".to_string(),
                            path: None,
                            url: None,
                            reference: None,
                            package: None,
                            version: None,
                            registry: None,
                        },
                        installed: installed_ids.contains(name),
                        error: Some(error),
                    });
                    warnings.extend(entry_warnings);
                    continue;
                }
            },
            None => {
                plugins.push(AgentPluginMarketplaceEntry {
                    name: name.to_string(),
                    display_name,
                    category,
                    installation: "AVAILABLE".to_string(),
                    authentication: "ON_INSTALL".to_string(),
                    products: Vec::new(),
                    source: AgentPluginMarketplaceSource {
                        kind: "invalid".to_string(),
                        path: None,
                        url: None,
                        reference: None,
                        package: None,
                        version: None,
                        registry: None,
                    },
                    installed: installed_ids.contains(name),
                    error: Some("plugin entry requires a source".to_string()),
                });
                continue;
            }
        };
        let policy = entry.get("policy").and_then(Value::as_object);
        let installation = policy
            .and_then(|policy| policy.get("installation"))
            .and_then(Value::as_str)
            .unwrap_or("AVAILABLE")
            .to_string();
        let authentication = policy
            .and_then(|policy| policy.get("authentication"))
            .and_then(Value::as_str)
            .unwrap_or("ON_INSTALL")
            .to_string();
        let products = match policy.and_then(|policy| policy.get("products")) {
            None => Vec::new(),
            Some(Value::Array(values)) => values
                .iter()
                .filter_map(|value| match value.as_str() {
                    Some(value) if !value.trim().is_empty() => Some(value.to_string()),
                    Some(_) => None,
                    None => {
                        entry_warnings.push(
                            "Marketplace policy products must contain only strings".to_string(),
                        );
                        None
                    }
                })
                .collect(),
            Some(_) => {
                entry_warnings
                    .push("Marketplace policy 'products' must be an array of strings".to_string());
                Vec::new()
            }
        };
        let error = if !matches!(
            installation.as_str(),
            "AVAILABLE" | "INSTALLED_BY_DEFAULT" | "NOT_AVAILABLE"
        ) {
            Some(
                "policy.installation must be AVAILABLE, INSTALLED_BY_DEFAULT, or NOT_AVAILABLE"
                    .to_string(),
            )
        } else if !matches!(
            authentication.as_str(),
            "ON_INSTALL" | "ON_USE" | "ON_FIRST_USE"
        ) {
            Some("policy.authentication must be ON_INSTALL or ON_USE".to_string())
        } else if !products.is_empty()
            && !products
                .iter()
                .any(|product| product.eq_ignore_ascii_case("CODEX"))
        {
            Some("Marketplace policy excludes the CODEX product".to_string())
        } else if source.kind == "local" {
            match source.path.as_deref() {
                Some(relative) => {
                    let candidate = marketplace_root.join(relative);
                    match contained_existing(&marketplace_root, &candidate) {
                        Ok(resolved)
                            if resolved.is_dir() && resolved.join("plugin.json").is_file() =>
                        {
                            None
                        }
                        Ok(_) => Some("local plugin source must contain plugin.json".to_string()),
                        Err(error) => Some(format!("local plugin source is unavailable: {error}")),
                    }
                }
                None => Some("local source requires a path".to_string()),
            }
        } else {
            None
        };
        warnings.extend(entry_warnings);
        plugins.push(AgentPluginMarketplaceEntry {
            name: name.to_string(),
            display_name,
            category,
            installation,
            authentication,
            products,
            source,
            installed: installed_ids.contains(name),
            error,
        });
    }
    AgentPluginMarketplaceSummary {
        name: name.to_string(),
        display_name,
        path: path_string,
        source,
        plugins,
        warnings,
        error: None,
    }
}

/// Discover repo and personal marketplaces using the paths specified by the
/// OpenAI plugin packaging contract. Invalid catalogs are returned with an
/// error so one broken source cannot hide valid marketplaces.
pub async fn discover_agent_plugin_marketplaces(
    workspace: Option<&Path>,
    home: Option<&Path>,
    packages_root: &Path,
    data_root: &Path,
) -> Vec<AgentPluginMarketplaceSummary> {
    let workspace = workspace.map(Path::to_path_buf);
    let home = home.map(Path::to_path_buf);
    let packages_root = packages_root.to_path_buf();
    let data_root = data_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut candidates = Vec::new();
        if let Some(workspace) = workspace {
            candidates.push(workspace.join(".agents/plugins/marketplace.json"));
            candidates.push(workspace.join(".claude-plugin/marketplace.json"));
        }
        if let Some(home) = home {
            candidates.push(home.join(".agents/plugins/marketplace.json"));
        }
        let installed_ids = load_all_blocking(&packages_root, &data_root)
            .into_iter()
            .map(|plugin| plugin.summary.id)
            .collect::<std::collections::HashSet<_>>();
        let mut seen = BTreeSet::new();
        candidates
            .into_iter()
            .filter_map(|candidate| {
                let resolved = std::fs::canonicalize(&candidate).ok()?;
                if !seen.insert(resolved.clone()) {
                    return None;
                }
                Some(parse_marketplace_file(&resolved, &installed_ids))
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Install one source from a discovered marketplace. Every source is staged
/// and then passed through the same manifest validation and atomic local
/// activation path used by direct plugin installs.
pub async fn install_marketplace_plugin(
    marketplace_path: PathBuf,
    plugin_name: String,
    packages_root: PathBuf,
    data_root: PathBuf,
) -> Result<AgentPluginSummary, String> {
    install_marketplace_plugin_with_progress(
        marketplace_path,
        plugin_name,
        packages_root,
        data_root,
        std::sync::Arc::new(|_, _| {}),
    )
    .await
}

pub async fn install_marketplace_plugin_with_progress(
    marketplace_path: PathBuf,
    plugin_name: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    progress: PluginInstallReporter,
) -> Result<AgentPluginSummary, String> {
    progress(&plugin_name, PluginInstallStage::Preparing);
    if !is_plugin_name(&plugin_name) {
        return Err("invalid marketplace plugin name".to_string());
    }
    let marketplace_root = marketplace_path
        .parent()
        .ok_or_else(|| "marketplace path has no parent".to_string())?
        .to_path_buf();
    let marketplace_root = std::fs::canonicalize(&marketplace_root)
        .map_err(|error| format!("failed to resolve marketplace root: {error}"))?;
    let installed_ids = load_installed_plugins(&packages_root, &data_root)
        .await
        .into_iter()
        .map(|plugin| plugin.summary.id)
        .collect::<std::collections::HashSet<_>>();
    if installed_ids.contains(&plugin_name) {
        return Err(format!("Agent Plugin '{plugin_name}' is already installed"));
    }
    let marketplace = parse_marketplace_file(&marketplace_path, &installed_ids);
    if let Some(error) = marketplace.error {
        return Err(error);
    }
    let entry = marketplace
        .plugins
        .into_iter()
        .find(|entry| entry.name == plugin_name)
        .ok_or_else(|| format!("Marketplace does not contain plugin '{plugin_name}'"))?;
    if let Some(error) = entry.error {
        return Err(error);
    }
    if entry.installation == "NOT_AVAILABLE" {
        return Err("Marketplace policy marks this plugin as unavailable".to_string());
    }
    let mut staging_guard = None;
    let source = if entry.source.kind == "local" {
        let relative = entry
            .source
            .path
            .ok_or_else(|| "local marketplace source is missing path".to_string())?;
        let source = contained_existing(&marketplace_root, &marketplace_root.join(relative))?;
        if !source.is_dir() {
            return Err("marketplace plugin source is not a directory".to_string());
        }
        source
    } else {
        progress(&plugin_name, PluginInstallStage::Downloading);
        let (staging, source) = materialize_marketplace_source(&entry.source).await?;
        staging_guard = Some(staging);
        source
    };
    progress(&plugin_name, PluginInstallStage::Validating);
    let validated = load_one(&source, &data_root);
    if let Some(error) = validated.summary.error {
        return Err(error);
    }
    if validated.summary.name != plugin_name {
        return Err(format!(
            "Marketplace plugin manifest name '{}' does not match entry '{plugin_name}'",
            validated.summary.name
        ));
    }
    let result = install_plugin_with_progress(source, packages_root, data_root, progress).await;
    drop(staging_guard);
    result
}

/// A daemon contract read back from an installed package.
struct InstalledPluginDaemon {
    plugin_id: String,
    root: PathBuf,
    capabilities: Vec<String>,
    daemon: AgentPluginDaemonSummary,
    executable: AgentPluginExecutable,
}

/// Read one enabled installed package's daemon contract.
///
/// This is the only place a declared daemon command becomes a path, so package
/// containment is decided once: the file must canonicalize inside the package
/// root and be a file. Everything else a launch needs is derived from the result
/// rather than from the manifest again.
async fn load_installed_plugin_daemon(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    plugin_id: &str,
) -> Result<InstalledPluginDaemon, String> {
    let installed = load_installed_plugins(packages_root, data_root).await;
    let plugin = installed
        .iter()
        .find(|plugin| {
            plugin.summary.id == plugin_id
                && enabled_plugins.get(plugin_id).copied().unwrap_or(true)
                && plugin.summary.error.is_none()
        })
        .ok_or_else(|| format!("Agent Plugin '{plugin_id}' is not installed or enabled"))?;
    let (root, executable) = package_executable(plugin, data_root)?;
    let daemon = plugin
        .summary
        .daemon
        .clone()
        .ok_or_else(|| format!("Agent Plugin '{plugin_id}' does not declare a daemon"))?;
    Ok(InstalledPluginDaemon {
        plugin_id: plugin.summary.id.clone(),
        root,
        capabilities: plugin.summary.capabilities.clone(),
        daemon,
        executable,
    })
}

/// Resolve the executable of the daemon contract an installed package declares,
/// from a package list the caller has already loaded.
///
/// A reserved product capability runs a second process from the same package as
/// the daemon — the Cua client attaches to the daemon the host supervises — so
/// its mount point needs the package's executable without the daemon's
/// arguments. Reading it out of the caller's snapshot keeps one walk of the
/// packages root for the package's own MCP servers and for this entry, so the
/// two cannot disagree about which file the package ships.
///
/// The executable belongs to the package: a reserved capability starts the file
/// the manifest names or it does not start, whatever configuration holds.
pub fn resolve_plugin_executable(
    installed: &[LoadedAgentPlugin],
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    plugin_id: &str,
    data_root: &Path,
) -> Result<AgentPluginExecutable, String> {
    let plugin = installed
        .iter()
        .find(|plugin| {
            plugin.summary.id == plugin_id
                && enabled_plugins.get(plugin_id).copied().unwrap_or(true)
                && plugin.summary.error.is_none()
        })
        .ok_or_else(|| format!("Agent Plugin '{plugin_id}' is not installed or enabled"))?;
    package_executable(plugin, data_root).map(|(_, executable)| executable)
}

/// The canonical package root paired with the executable the package declares.
///
/// This is the only place a declared command becomes a path, so package
/// containment is decided once: the file must canonicalize inside the package
/// root and be a file. Consumers derive everything else from the result rather
/// than reading the manifest again.
fn package_executable(
    plugin: &LoadedAgentPlugin,
    data_root: &Path,
) -> Result<(PathBuf, AgentPluginExecutable), String> {
    let daemon = plugin.summary.daemon.as_ref().ok_or_else(|| {
        format!(
            "Agent Plugin '{}' does not declare a daemon",
            plugin.summary.id
        )
    })?;
    let root = std::fs::canonicalize(&plugin.summary.path)
        .map_err(|error| format!("failed to resolve plugin root: {error}"))?;
    let command = std::fs::canonicalize(root.join(&daemon.command)).map_err(|error| {
        format!(
            "failed to resolve daemon command '{}': {error}",
            daemon.command
        )
    })?;
    if !command.starts_with(&root) || !command.is_file() {
        return Err("plugin daemon command escapes the package root or is not a file".to_string());
    }
    let executable = executable_launch(
        &root,
        &command,
        &plugin_data_root(data_root, &plugin.summary.id)?,
    );
    Ok((root, executable))
}

/// Turn a resolved package file into the program an operating system will run.
///
/// The interpreter rule is a heuristic on the file extension, because that is
/// the only signal the portable manifest format carries: it declares a path, and
/// there is no field in which a package could name its runtime. The rule matches
/// what a standalone installation of these launchers already is — a JavaScript
/// entry point run by the user's own `node` — so a package and a hand-installed
/// driver are the same thing, and no package can reach a different interpreter by
/// naming one.
pub(crate) fn executable_launch(
    root: &Path,
    command: &Path,
    data_root: &Path,
) -> AgentPluginExecutable {
    let command = plugin_process_path(command);
    let scripted = scripted_entry(Path::new(&command));
    let batch = cfg!(windows)
        && Path::new(&command).extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
        });
    AgentPluginExecutable {
        program: if scripted {
            "node".to_string()
        } else if batch {
            "cmd.exe".to_string()
        } else {
            command.clone()
        },
        args: if scripted {
            vec![command]
        } else if batch {
            vec!["/d".into(), "/c".into(), command]
        } else {
            Vec::new()
        },
        root: plugin_process_path(root),
        data_root: plugin_process_path(data_root),
    }
}

/// Whether a declared entry point is a JavaScript file the user's `node` runs.
fn scripted_entry(command: &Path) -> bool {
    let command = command.to_string_lossy();
    command.ends_with(".mjs") || command.ends_with(".js")
}

/// Resolve one enabled installed plugin daemon for a host supervisor.
///
/// The returned launch carries the kernel process policy resolved for the
/// running session, so a supervisor consumes the decision instead of deciding
/// whether to confine the process itself.
pub async fn resolve_installed_plugin_daemon(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    launch: &PluginProcessLaunch,
    plugin_id: &str,
) -> Result<AgentPluginDaemonLaunch, String> {
    let resolved =
        load_installed_plugin_daemon(packages_root, data_root, enabled_plugins, plugin_id).await?;
    let process_identity = plugin_process_identity(
        &resolved.plugin_id,
        &resolved.root,
        data_root,
        &resolved.capabilities,
    )?;
    Ok(AgentPluginDaemonLaunch {
        plugin_id: resolved.plugin_id,
        root: resolved.executable.root.clone(),
        command: resolved.executable.program.clone(),
        launcher_args: resolved.executable.args.clone(),
        args: resolved
            .executable
            .args
            .iter()
            .cloned()
            .chain(resolved.daemon.args)
            .collect(),
        transport: resolved.daemon.transport,
        capabilities: resolved.daemon.capabilities,
        data_root: resolved.executable.data_root.clone(),
        environment: plugin_child_environment(&process_identity, launch.plugin_bridge_config()),
        process_policy: launch.resolve(&process_identity),
    })
}

/// Build the Runtime command projection for enabled portable plugins. A
/// command whose id matches its package id gets the same generic short alias
/// as every other package entry point, so `/plugin` and `/plugin:plugin` route
/// to one package command while the catalog exposes only `/plugin`.
pub async fn installed_plugin_command_specs(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
) -> Vec<CommandSpec> {
    load_installed_plugins(packages_root, data_root)
        .await
        .into_iter()
        .filter(|plugin| {
            enabled_plugins
                .get(&plugin.summary.id)
                .copied()
                .unwrap_or(true)
                && plugin.summary.error.is_none()
        })
        .flat_map(|plugin| {
            let plugin_id = plugin.summary.id.clone();
            let plugin_i18n = plugin.summary.i18n.clone();
            let entries = plugin
                .summary
                .command_specs
                .into_iter()
                .map(|command| {
                    let name = command_catalog_name(&plugin_id, &command.name);
                    (name, command.argument, command.label, command.description)
                })
                .collect::<Vec<_>>();
            let mut names = BTreeSet::new();
            entries
                .into_iter()
                .filter(|(name, _, _, _)| names.insert(name.clone()))
                .map(move |(name, argument, label, description)| CommandSpec {
                    plugin_i18n: plugin_i18n.clone(),
                    name,
                    owner: CommandOwner::Runtime,
                    argument: match argument.as_str() {
                        "required_text" => CommandArgument::RequiredText,
                        "optional_text" => CommandArgument::OptionalText,
                        _ => CommandArgument::None,
                    },
                    label_key: String::new(),
                    description_key: String::new(),
                    plugin_id: Some(plugin_id.clone()),
                    label: Some(label),
                    description: Some(description),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Return the one catalog spelling for a package command. The parser emits
/// `<plugin>:<command>`, but old installed manifests may have persisted the
/// package id alone. Both forms are normalized before they reach any catalog
/// consumer; the resolver still accepts the fully-qualified route.
fn command_catalog_name(plugin_id: &str, command_name: &str) -> String {
    let command_name = command_name.trim_start_matches('/');
    if command_name == plugin_id || command_name == format!("{plugin_id}:{plugin_id}") {
        plugin_id.to_string()
    } else {
        command_name.to_string()
    }
}

fn command_matches_name(plugin_id: &str, command_name: &str, requested: &str) -> bool {
    let requested = requested.trim_start_matches('/');
    let command_name = command_name.trim_start_matches('/');
    command_name == requested
        || command_catalog_name(plugin_id, command_name) == requested
        || (command_catalog_name(plugin_id, command_name) == plugin_id
            && requested == format!("{plugin_id}:{plugin_id}"))
}

/// Resolve one user-facing namespaced command to a contained executable.
/// Symlinks are canonicalized again at dispatch time so an installed package
/// cannot redirect command execution outside its package root.
///
/// The resolved command carries the kernel process policy for the running
/// session, exactly as the package's MCP servers and daemon do. A package whose
/// data root cannot be resolved yields no command: without one there is no
/// policy to hand the terminal.
pub async fn resolve_installed_plugin_command(
    packages_root: &Path,
    data_root: &Path,
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    launch: &PluginProcessLaunch,
    name: &str,
) -> Option<InstalledPluginCommand> {
    let plugins = load_installed_plugins(packages_root, data_root).await;
    let plugin = plugins.into_iter().find(|plugin| {
        enabled_plugins
            .get(&plugin.summary.id)
            .copied()
            .unwrap_or(true)
            && plugin.summary.error.is_none()
            && plugin.commands.iter().any(|command| {
                command_matches_name(&plugin.summary.id, &command.summary.name, name)
            })
    })?;
    let command = plugin
        .commands
        .into_iter()
        .find(|command| command_matches_name(&plugin.summary.id, &command.summary.name, name))?;
    let root = std::fs::canonicalize(&plugin.summary.path).ok()?;
    let executable = std::fs::canonicalize(root.join(&command.summary.command)).ok()?;
    if !executable.starts_with(&root) || !std::fs::metadata(&executable).ok()?.is_file() {
        return None;
    }
    let Some(process_identity) = plugin_process_identity(
        &plugin.summary.id,
        &root,
        data_root,
        &plugin.summary.capabilities,
    )
    .map_err(|error| {
        tracing::warn!(
            plugin = %plugin.summary.id,
            %error,
            "plugin command cannot run because its process policy cannot be resolved"
        );
    })
    .ok() else {
        return None;
    };
    Some(InstalledPluginCommand {
        plugin_id: plugin.summary.id,
        name: command.summary.name,
        argument: command.summary.argument,
        command: plugin_process_path(&executable),
        timeout_secs: command.summary.timeout_secs,
        env: plugin_child_environment(&process_identity, launch.plugin_bridge_config()),
        process_policy: launch.resolve(&process_identity),
    })
}

/// A GitHub release as the update path reads it. Serialized into the update
/// cache, so the shape doubles as the cache's persisted release record.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
struct GitHubLatestRelease {
    #[serde(default)]
    body: Option<String>,
    tag_name: String,
    html_url: String,
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Debug, Clone)]
struct SelectedPluginAsset {
    name: String,
    url: String,
    digest: String,
}

const MAX_PLUGIN_ASSET_BYTES: usize = 50 * 1024 * 1024;
const MAX_PLUGIN_EXTRACTED_BYTES: u64 = 100 * 1024 * 1024;

const GITHUB_API_BASE: &str = "https://api.github.com";
const GITHUB_USER_AGENT: &str = "OpenAgent-AgentPlugin/1.0";
const PLUGIN_UPDATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a fetched release is trusted without asking GitHub again. This is
/// what keeps repeated checks from spending the anonymous 60-per-hour quota:
/// inside the window no request is made at all, for authenticated and
/// anonymous callers alike.
const PLUGIN_UPDATE_FRESH_TTL: Duration = Duration::from_secs(600);
/// How long a remembered release may still stand in for one that could not be
/// refreshed. Past this the metadata is dropped rather than shown as current.
const PLUGIN_UPDATE_STALE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Bumped only to invalidate the derived cache when its shape changes.
const PLUGIN_UPDATE_CACHE_VERSION: u32 = 1;

/// Serializes concurrent checks inside one Runtime so overlapping triggers
/// perform one round of requests, and — through the cache file lock — so the
/// window processes of one desktop session merge instead of clobbering.
static PLUGIN_UPDATE_FETCH_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn plugin_update_fetch_lock() -> &'static tokio::sync::Mutex<()> {
    PLUGIN_UPDATE_FETCH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn select_plugin_asset(release: &GitHubLatestRelease) -> Option<SelectedPluginAsset> {
    release
        .assets
        .iter()
        .filter(|asset| {
            let name = asset.name.to_ascii_lowercase();
            (name.ends_with(".zip") || name.ends_with(".tar.gz") || name.ends_with(".tgz"))
                && asset
                    .browser_download_url
                    .starts_with("https://github.com/")
                && asset.digest.as_deref().is_some_and(|digest| {
                    digest.strip_prefix("sha256:").is_some_and(|value| {
                        value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
                    })
                })
        })
        .min_by_key(|asset| asset.name.len())
        .map(|asset| SelectedPluginAsset {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            digest: asset.digest.clone().unwrap(),
        })
}

/// Outcome of one release-metadata request. `NotModified` means the caller's
/// cached release is still current and its bytes are reused unchanged.
enum ReleaseFetch {
    Modified {
        release: GitHubLatestRelease,
        etag: Option<String>,
    },
    NotModified,
}

/// A failed release-metadata request, classified so the surface can tell a
/// machine-wide condition apart from one unreadable repository.
#[derive(Debug)]
struct ReleaseFetchError {
    kind: AgentPluginUpdateErrorKind,
    message: String,
    rate_limit_reset: Option<u64>,
}

impl ReleaseFetchError {
    fn new(kind: AgentPluginUpdateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            rate_limit_reset: None,
        }
    }
}

/// Classify a non-success response using the rate-limit headers.
fn classify_github_failure(
    status: reqwest::StatusCode,
    remaining: Option<&str>,
    reset: Option<&str>,
    retry_after: Option<&str>,
) -> ReleaseFetchError {
    let rate_limit_reset = reset.and_then(|value| value.trim().parse::<u64>().ok());
    let exhausted = remaining.is_some_and(|value| value.trim() == "0");
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN && (exhausted || retry_after.is_some()))
    {
        let mut error = ReleaseFetchError::new(
            AgentPluginUpdateErrorKind::RateLimited,
            "GitHub rate limit reached (anonymous requests allow 60 per hour per IP address)",
        );
        error.rate_limit_reset = rate_limit_reset;
        return error;
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return ReleaseFetchError::new(
            AgentPluginUpdateErrorKind::ReleaseUnavailable,
            "GitHub has no readable release for this repository (404 Not Found)",
        );
    }
    ReleaseFetchError::new(
        AgentPluginUpdateErrorKind::NetworkFailed,
        format!("GitHub update check failed: HTTP {status}"),
    )
}

/// Read the release metadata for one repository.
///
/// `etag` is the validator remembered from the previous successful fetch, so an
/// unchanged repository answers `304 Not Modified` and its stored bytes are
/// reused. All metadata is public and this request intentionally carries no
/// user credentials.
async fn fetch_latest_release(
    client: &reqwest::Client,
    api_base: &str,
    repository_path: &str,
    etag: Option<&str>,
) -> Result<ReleaseFetch, ReleaseFetchError> {
    let endpoint = format!("{api_base}/repos/{repository_path}/releases/latest");
    let mut request = client
        .get(endpoint)
        .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json");
    if let Some(etag) = etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request.send().await.map_err(|error| {
        ReleaseFetchError::new(
            AgentPluginUpdateErrorKind::NetworkFailed,
            format!("GitHub update check failed: {error}"),
        )
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ReleaseFetch::NotModified);
    }
    if !status.is_success() {
        let headers = response.headers();
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        return Err(classify_github_failure(
            status,
            header("x-ratelimit-remaining"),
            header("x-ratelimit-reset"),
            header("retry-after"),
        ));
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut release = response
        .json::<GitHubLatestRelease>()
        .await
        .map_err(|error| {
            ReleaseFetchError::new(
                AgentPluginUpdateErrorKind::NetworkFailed,
                format!("invalid GitHub release response: {error}"),
            )
        })?;
    // Publisher metadata lets an older Runtime skip an incompatible latest
    // release without downloading or executing it. Legacy releases are still
    // validated from their complete manifest before activation.
    if !release_supports_plugin_protocol(&release) {
        let releases = client
            .get(format!(
                "{api_base}/repos/{repository_path}/releases?per_page=100"
            ))
            .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
            .send()
            .await
            .map_err(|error| {
                ReleaseFetchError::new(AgentPluginUpdateErrorKind::NetworkFailed, error.to_string())
            })?
            .error_for_status()
            .map_err(|error| {
                ReleaseFetchError::new(AgentPluginUpdateErrorKind::NetworkFailed, error.to_string())
            })?
            .json::<Vec<Value>>()
            .await
            .map_err(|error| {
                ReleaseFetchError::new(AgentPluginUpdateErrorKind::NetworkFailed, error.to_string())
            })?;
        release = releases
            .into_iter()
            .filter(|value| {
                value.get("draft").and_then(Value::as_bool) == Some(false)
                    && value.get("prerelease").and_then(Value::as_bool) == Some(false)
            })
            .filter_map(|value| serde_json::from_value::<GitHubLatestRelease>(value).ok())
            .filter(release_supports_plugin_protocol)
            .reduce(|selected, candidate| {
                if version_is_newer(&selected.tag_name, &candidate.tag_name) {
                    candidate
                } else {
                    selected
                }
            })
            .ok_or_else(|| {
                ReleaseFetchError::new(
                    AgentPluginUpdateErrorKind::ReleaseUnavailable,
                    "no compatible plugin release was found in the latest 100 releases",
                )
            })?;
        // The latest endpoint's ETag must not cache a fallback indefinitely.
        return Ok(ReleaseFetch::Modified {
            release,
            etag: None,
        });
    }
    Ok(ReleaseFetch::Modified { release, etag })
}

fn release_supports_plugin_protocol(release: &GitHubLatestRelease) -> bool {
    let Some(body) = release.body.as_deref() else {
        return openagent_protocol::PLUGIN_PROTOCOL_VERSION == 1;
    };
    let Some(metadata) = body
        .split_once("<!-- openagent-plugin ")
        .map(|(_, tail)| tail)
    else {
        return openagent_protocol::PLUGIN_PROTOCOL_VERSION == 1;
    };
    let Some((metadata, _)) = metadata.split_once(" -->") else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(metadata) else {
        return false;
    };
    value
        .get("plugin_protocol")
        .cloned()
        .and_then(|range| {
            serde_json::from_value::<crate::plugin_compatibility::PluginProtocolRange>(range).ok()
        })
        .is_some_and(|range| range.accepts(openagent_protocol::PLUGIN_PROTOCOL_VERSION))
}

fn github_repository_path(repository: &str) -> Option<String> {
    let url = reqwest::Url::parse(repository).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return None;
    }
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?.trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || segments.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn version_parts(value: &str) -> Vec<u64> {
    value
        .trim_start_matches(['v', 'V'])
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Whether `latest` outranks `current` under SemVer precedence.
///
/// Comparing numeric components alone reports a prerelease as newer than the
/// release it precedes, so `1.0.0-beta.1` would be offered as an update to
/// `1.0.0` and accepted by the updater. A release outranks its own prerelease,
/// prerelease identifiers compare numerically then ASCII-lexically, and build
/// metadata is ignored. `Version`'s own `Ord` compares build metadata, so the
/// comparison goes through `cmp_precedence` to match the specification.
///
/// The plugin format leaves `version` free-form, so a value that is not SemVer
/// keeps the numeric-component comparison rather than being rejected or
/// silently treated as older.
fn version_is_newer(current: &str, latest: &str) -> bool {
    if let (Ok(current), Ok(latest)) = (
        semver::Version::parse(plugin_release_version(current)),
        semver::Version::parse(plugin_release_version(latest)),
    ) {
        return latest.cmp_precedence(&current) == std::cmp::Ordering::Greater;
    }
    let mut current_parts = version_parts(current);
    let mut latest_parts = version_parts(latest);
    let width = current_parts.len().max(latest_parts.len());
    current_parts.resize(width, 0);
    latest_parts.resize(width, 0);
    latest_parts > current_parts
}

fn plugin_release_version(value: &str) -> &str {
    value
        .strip_prefix("plugin-v")
        .unwrap_or(value)
        .trim_start_matches(['v', 'V'])
}

/// Windows canonicalization returns verbatim (`\\?\`) paths. Neither
/// PowerShell nor process creation can execute them, so the prefix is removed
/// before the executable is handed to process creation.
#[cfg(windows)]
fn strip_verbatim_prefix(value: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    match value.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => std::borrow::Cow::Borrowed(rest),
        _ => std::borrow::Cow::Borrowed(value),
    }
}

/// Wall-clock seconds for cache freshness. A clock before the epoch reads as
/// zero, which makes every entry look old and simply refetches.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Release metadata remembered between checks, keyed by `owner/repo`.
///
/// This is a derived cache, not durable state: every value in it is one request
/// away from being rebuilt, it holds no user-authored content, and deleting it
/// costs exactly one extra check. It therefore carries a version only so that an
/// unrecognized future shape is discarded instead of misread — never a
/// migration, backup, or compatibility path.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct PluginUpdateCacheFile {
    version: u32,
    entries: BTreeMap<String, PluginUpdateCacheEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PluginUpdateCacheEntry {
    etag: Option<String>,
    fetched_at: u64,
    release: GitHubLatestRelease,
}

/// Reading the cache is a total function. A missing, unreadable, malformed, or
/// unknown-version file is simply an empty cache: a miss costs one request, and
/// it must never surface to the user as an error.
fn load_update_cache(path: &Path) -> PluginUpdateCacheFile {
    let Ok(bytes) = std::fs::read(path) else {
        return PluginUpdateCacheFile::default();
    };
    let Ok(cache) = serde_json::from_slice::<PluginUpdateCacheFile>(&bytes) else {
        return PluginUpdateCacheFile::default();
    };
    if cache.version != PLUGIN_UPDATE_CACHE_VERSION {
        return PluginUpdateCacheFile::default();
    }
    cache
}

/// Merge refreshed entries into the cache file under its own lock, so the
/// window processes of one desktop session combine their findings instead of
/// overwriting one another, and prune repositories that are no longer
/// installed. The lock is a synchronization inode only.
fn store_update_cache(
    path: &Path,
    refreshed: HashMap<String, PluginUpdateCacheEntry>,
    live: &BTreeSet<String>,
) -> Result<(), String> {
    if refreshed.is_empty() && !path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        // Opening the lock must not mutate bytes another process still holds.
        .truncate(false)
        .open(path.with_extension("json.lock"))
        .map_err(|error| error.to_string())?;
    lock.lock_exclusive().map_err(|error| error.to_string())?;

    let mut cache = load_update_cache(path);
    cache.version = PLUGIN_UPDATE_CACHE_VERSION;
    for (repository_path, entry) in refreshed {
        cache.entries.insert(repository_path, entry);
    }
    cache.entries.retain(|key, _| live.contains(key));

    let content = serde_json::to_vec_pretty(&cache).map_err(|error| error.to_string())?;
    let written = crate::config::atomic_write(path, &content).map_err(|error| error.to_string());
    let _ = FileExt::unlock(&lock);
    written
}

/// Release metadata for one repository, with the reason it could not be
/// refreshed when that happened.
struct ResolvedRelease {
    release: Option<GitHubLatestRelease>,
    /// The entry to merge back into the cache, when this run talked to GitHub.
    refreshed: Option<PluginUpdateCacheEntry>,
    /// Answered without any request because the remembered value is still fresh.
    from_cache: bool,
    /// Metadata that could not be refreshed and is standing in.
    stale: bool,
    failure: Option<ReleaseFetchError>,
}

/// The single path both the check and the updater use to read release metadata,
/// so a rate limit is classified once and neither caller can bypass the cache.
async fn resolve_release(
    client: &reqwest::Client,
    api_base: &str,
    repository_path: &str,
    remembered: Option<&PluginUpdateCacheEntry>,
    fresh_ttl: Duration,
) -> ResolvedRelease {
    let remembered = remembered.filter(|entry| release_supports_plugin_protocol(&entry.release));
    let now = unix_now();
    if let Some(entry) = remembered {
        // Inside the freshness window no request is made at all. That is what
        // protects the anonymous quota, and it is not a stale fallback: nothing
        // was attempted, so nothing failed.
        if now.saturating_sub(entry.fetched_at) < fresh_ttl.as_secs() {
            return ResolvedRelease {
                release: Some(entry.release.clone()),
                refreshed: None,
                from_cache: true,
                stale: false,
                failure: None,
            };
        }
    }
    match fetch_latest_release(
        client,
        api_base,
        repository_path,
        remembered.and_then(|entry| entry.etag.as_deref()),
    )
    .await
    {
        Ok(ReleaseFetch::Modified { release, etag }) => ResolvedRelease {
            refreshed: Some(PluginUpdateCacheEntry {
                etag,
                fetched_at: now,
                release: release.clone(),
            }),
            release: Some(release),
            from_cache: false,
            stale: false,
            failure: None,
        },
        Ok(ReleaseFetch::NotModified) => {
            // The remembered bytes are still current, so the freshness window
            // restarts from this confirmation.
            let refreshed = remembered.map(|entry| PluginUpdateCacheEntry {
                etag: entry.etag.clone(),
                fetched_at: now,
                release: entry.release.clone(),
            });
            ResolvedRelease {
                release: refreshed.as_ref().map(|entry| entry.release.clone()),
                refreshed,
                from_cache: false,
                stale: false,
                failure: None,
            }
        }
        Err(failure) => {
            // A remembered release may stand in, but only with its failure
            // still attached and only within the bounded window, so a withdrawn
            // release cannot be offered indefinitely.
            let usable = remembered.filter(|entry| {
                now.saturating_sub(entry.fetched_at) <= PLUGIN_UPDATE_STALE_MAX_AGE.as_secs()
            });
            ResolvedRelease {
                release: usable.map(|entry| entry.release.clone()),
                refreshed: None,
                from_cache: false,
                stale: usable.is_some(),
                failure: Some(failure),
            }
        }
    }
}

fn empty_update_summary(id: String, current_version: Option<String>) -> AgentPluginUpdateSummary {
    AgentPluginUpdateSummary {
        id,
        current_version,
        latest_version: None,
        release_url: None,
        asset_name: None,
        asset_url: None,
        asset_digest: None,
        update_available: false,
        error: None,
        error_kind: None,
        stale: false,
    }
}

fn failed_update_summary(
    id: String,
    current_version: Option<String>,
    message: impl Into<String>,
    kind: AgentPluginUpdateErrorKind,
) -> AgentPluginUpdateSummary {
    AgentPluginUpdateSummary {
        error: Some(message.into()),
        error_kind: Some(kind),
        ..empty_update_summary(id, current_version)
    }
}

fn update_summary(
    id: String,
    current_version: Option<String>,
    resolved: &ResolvedRelease,
) -> AgentPluginUpdateSummary {
    let Some(release) = resolved.release.as_ref() else {
        let Some(failure) = resolved.failure.as_ref() else {
            return empty_update_summary(id, current_version);
        };
        return failed_update_summary(id, current_version, failure.message.clone(), failure.kind);
    };
    let asset = select_plugin_asset(release);
    let update_available = current_version
        .as_deref()
        .is_some_and(|current| version_is_newer(current, &release.tag_name));
    // "The release cannot be installed" is its own reason even though metadata
    // was read successfully, and a failed refresh keeps its reason so the
    // surface can say the value may be out of date.
    let unavailable = update_available && asset.is_none();
    let (error, error_kind) = match (resolved.failure.as_ref(), unavailable) {
        (Some(failure), _) => (Some(failure.message.clone()), Some(failure.kind)),
        (None, true) => (
            Some("latest release has no verified .zip or .tar.gz asset".to_string()),
            Some(AgentPluginUpdateErrorKind::ReleaseUnavailable),
        ),
        (None, false) => (None, None),
    };
    AgentPluginUpdateSummary {
        id,
        current_version,
        latest_version: Some(release.tag_name.clone()),
        release_url: Some(release.html_url.clone()),
        asset_name: asset.as_ref().map(|value| value.name.clone()),
        asset_url: asset.as_ref().map(|value| value.url.clone()),
        asset_digest: asset.as_ref().map(|value| value.digest.clone()),
        update_available,
        error,
        error_kind,
        stale: resolved.stale,
    }
}

/// Machine-wide conditions outrank one unreadable plugin.
fn update_check_rank(status: AgentPluginUpdateCheckStatus) -> u8 {
    match status {
        AgentPluginUpdateCheckStatus::RateLimited => 3,
        AgentPluginUpdateCheckStatus::NetworkFailed => 2,
        AgentPluginUpdateCheckStatus::Partial => 1,
        AgentPluginUpdateCheckStatus::Ok => 0,
    }
}

fn worse_update_check_status(
    left: AgentPluginUpdateCheckStatus,
    right: AgentPluginUpdateCheckStatus,
) -> AgentPluginUpdateCheckStatus {
    if update_check_rank(left) >= update_check_rank(right) {
        left
    } else {
        right
    }
}

fn update_check_status_for(kind: AgentPluginUpdateErrorKind) -> AgentPluginUpdateCheckStatus {
    match kind {
        AgentPluginUpdateErrorKind::RateLimited => AgentPluginUpdateCheckStatus::RateLimited,
        AgentPluginUpdateErrorKind::NetworkFailed => AgentPluginUpdateCheckStatus::NetworkFailed,
        AgentPluginUpdateErrorKind::RepositoryUnsupported
        | AgentPluginUpdateErrorKind::ReleaseUnavailable => AgentPluginUpdateCheckStatus::Partial,
    }
}

pub async fn check_plugin_updates(
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
) -> AgentPluginUpdateReport {
    check_plugin_updates_at(
        packages_root,
        data_root,
        cache_path,
        GITHUB_API_BASE,
        PLUGIN_UPDATE_FRESH_TTL,
    )
    .await
}

/// The check with its base URL and freshness window injected, so tests can aim
/// it at a loopback server and control the window. Classification, caching,
/// locking, and staleness all stay on the production path.
async fn check_plugin_updates_at(
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
    api_base: &str,
    fresh_ttl: Duration,
) -> AgentPluginUpdateReport {
    // One round of requests per Runtime, so overlapping triggers and the
    // window processes of one session do not each spend the same quota.
    let _fetch_guard = plugin_update_fetch_lock().lock().await;
    let installed = load_installed_plugins(&packages_root, &data_root).await;
    let mut plugins = builtin_agent_plugin_catalog();
    for plugin in installed {
        if plugin.summary.id == MULTI_AGENT_V2_ID {
            continue;
        }
        plugins.push(plugin.summary);
    }
    let client = match reqwest::Client::builder()
        .timeout(PLUGIN_UPDATE_REQUEST_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            let message = error.to_string();
            return AgentPluginUpdateReport {
                updates: plugins
                    .into_iter()
                    .map(|plugin| {
                        failed_update_summary(
                            plugin.id,
                            plugin.version,
                            message.clone(),
                            AgentPluginUpdateErrorKind::NetworkFailed,
                        )
                    })
                    .collect(),
                check: AgentPluginUpdateCheck {
                    status: AgentPluginUpdateCheckStatus::NetworkFailed,
                    checked: 0,
                    cached: 0,
                    rate_limit_reset: None,
                },
            };
        }
    };

    let remembered = load_update_cache(&cache_path);
    // Repositories still worth remembering, so the cache does not accumulate
    // entries for plugins the user has removed.
    let live: BTreeSet<String> = plugins
        .iter()
        .filter_map(|plugin| plugin.repository.as_deref())
        .filter_map(github_repository_path)
        .collect();
    let mut results = Vec::with_capacity(plugins.len());
    let mut refreshed = HashMap::new();
    let mut status = AgentPluginUpdateCheckStatus::Ok;
    let mut checked = 0usize;
    let mut cached = 0usize;
    let mut rate_limit_reset = None;
    for plugin in plugins {
        let id = plugin.id;
        let current_version = plugin.version;
        let Some(repository) = plugin.repository.as_deref() else {
            results.push(empty_update_summary(id, current_version));
            continue;
        };
        let Some(repository_path) = github_repository_path(repository) else {
            // A malformed URL is a defect of this one plugin, so it is Partial
            // rather than a machine-wide condition.
            status = worse_update_check_status(status, AgentPluginUpdateCheckStatus::Partial);
            results.push(failed_update_summary(
                id,
                current_version,
                "repository is not a supported GitHub URL",
                AgentPluginUpdateErrorKind::RepositoryUnsupported,
            ));
            continue;
        };
        let resolved = resolve_release(
            &client,
            api_base,
            &repository_path,
            remembered.entries.get(&repository_path),
            fresh_ttl,
        )
        .await;
        checked += 1;
        if resolved.from_cache {
            cached += 1;
        }
        if let Some(entry) = resolved.refreshed.clone() {
            refreshed.insert(repository_path, entry);
        }
        if let Some(failure) = resolved.failure.as_ref() {
            rate_limit_reset = rate_limit_reset.or(failure.rate_limit_reset);
            status = worse_update_check_status(status, update_check_status_for(failure.kind));
        }
        results.push(update_summary(id, current_version, &resolved));
    }
    // A cache write failure costs one extra request next time and is never a
    // reason to report a failed check.
    let _ = store_update_cache(&cache_path, refreshed, &live);
    AgentPluginUpdateReport {
        updates: results,
        check: AgentPluginUpdateCheck {
            status,
            checked,
            cached,
            rate_limit_reset,
        },
    }
}

pub fn automation_hooks_from_installed_plugins(
    packages_root: &Path,
    data_root: &Path,
) -> Vec<AutomationHookConfig> {
    load_all_blocking(packages_root, data_root)
        .into_iter()
        .flat_map(|plugin| {
            let plugin_name = plugin.summary.name;
            let plugin_root = PathBuf::from(plugin.summary.path);
            plugin
                .summary
                .automation_hooks
                .into_iter()
                .filter_map(move |hook| {
                    let executable =
                        contained_existing(&plugin_root, &plugin_root.join(&hook.command)).ok()?;
                    if !std::fs::metadata(&executable).ok()?.is_file() {
                        return None;
                    }
                    let event = serde_json::from_value::<AutomationHookEvent>(Value::String(
                        hook.event.clone(),
                    ))
                    .ok()?;
                    Some(AutomationHookConfig {
                        id: hook.id,
                        plugin_id: Some(plugin_name.clone()),
                        name: format!("{} automation", plugin_name),
                        enabled: true,
                        event,
                        matcher: hook.matcher,
                        timeout_secs: hook.timeout_secs,
                        action: AutomationHookAction::Command {
                            command: plugin_process_path(&executable),
                        },
                    })
                })
        })
        .collect()
}

pub async fn read_plugin_asset(
    packages_root: PathBuf,
    plugin_id: String,
    entry: String,
) -> Result<AgentPluginAsset, String> {
    tokio::task::spawn_blocking(move || {
        if !is_plugin_name(&plugin_id) || !component_path(&entry) {
            return Err("Plugin asset entry must be a relative path".to_string());
        }
        let packages_root = std::fs::canonicalize(&packages_root)
            .map_err(|error| format!("plugins directory is unavailable: {error}"))?;
        let plugin_root = std::fs::canonicalize(packages_root.join(&plugin_id))
            .map_err(|error| format!("plugin is unavailable: {error}"))?;
        if plugin_root.parent() != Some(packages_root.as_path()) {
            return Err("plugin root resolves outside the plugins directory".to_string());
        }
        let target = plugin_root.join(&entry);
        let resolved = std::fs::canonicalize(&target)
            .map_err(|error| format!("plugin asset is unavailable: {error}"))?;
        if !resolved.starts_with(&plugin_root)
            || !std::fs::metadata(&resolved)
                .map_err(|error| format!("failed to inspect plugin asset: {error}"))?
                .is_file()
        {
            return Err("plugin asset resolves outside the plugin root".to_string());
        }
        let bytes = std::fs::read(&resolved)
            .map_err(|error| format!("failed to read plugin asset: {error}"))?;
        let content = String::from_utf8(bytes)
            .map_err(|_| "plugin sidebar entry must be UTF-8 HTML".to_string())?;
        let mime = match resolved.extension().and_then(|value| value.to_str()) {
            Some("htm") | Some("html") => "text/html; charset=utf-8",
            Some("css") => "text/css; charset=utf-8",
            Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
            _ => "text/plain; charset=utf-8",
        };
        Ok(AgentPluginAsset {
            content,
            mime: mime.to_string(),
        })
    })
    .await
    .map_err(|error| format!("plugin asset task failed: {error}"))?
}

fn copy_package(source: &Path, destination: &Path) -> Result<(), String> {
    let source = std::fs::canonicalize(source)
        .map_err(|error| format!("failed to resolve plugin source: {error}"))?;
    std::fs::create_dir_all(destination)
        .map_err(|error| format!("failed to create plugin staging directory: {error}"))?;
    for entry in WalkDir::new(&source).follow_links(true) {
        let entry = entry.map_err(|error| format!("failed to inspect plugin package: {error}"))?;
        if entry.depth() == 0 {
            continue;
        }
        let resolved = std::fs::canonicalize(entry.path())
            .map_err(|error| format!("failed to resolve package path: {error}"))?;
        if !resolved.starts_with(&source) {
            return Err(format!(
                "package path escapes the plugin root: {}",
                entry.path().display()
            ));
        }
        let relative = entry
            .path()
            .strip_prefix(&source)
            .map_err(|_| "failed to derive package-relative path".to_string())?;
        let target = destination.join(relative);
        let metadata = std::fs::metadata(entry.path())
            .map_err(|error| format!("failed to inspect package path: {error}"))?;
        if metadata.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|error| format!("failed to create plugin directory: {error}"))?;
        } else if metadata.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("failed to create plugin directory: {error}"))?;
            }
            std::fs::copy(entry.path(), &target)
                .map_err(|error| format!("failed to copy plugin file: {error}"))?;
        }
    }
    Ok(())
}

fn archive_relative_path(path: &Path) -> Result<PathBuf, String> {
    // Archives are portable: reject Windows separators and drive/stream syntax
    // on every host before the host-specific Path parser interprets the name.
    if path.to_string_lossy().contains(['\\', ':']) {
        return Err(format!(
            "archive path escapes package root: {}",
            path.display()
        ));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(value) => relative.push(value),
            std::path::Component::CurDir => {}
            std::path::Component::Prefix(_)
            | std::path::Component::RootDir
            | std::path::Component::ParentDir => {
                return Err(format!(
                    "archive path escapes package root: {}",
                    path.display()
                ))
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err("archive contains an empty path".to_string());
    }
    Ok(relative)
}

fn write_extracted_file(
    mut source: impl Read,
    target: &Path,
    extracted_bytes: &mut u64,
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create extracted directory: {error}"))?;
    }
    let mut output = std::fs::File::create(target)
        .map_err(|error| format!("failed to create extracted file: {error}"))?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source
            .read(&mut buffer)
            .map_err(|error| format!("failed to read plugin archive: {error}"))?;
        if read == 0 {
            break;
        }
        *extracted_bytes = extracted_bytes.saturating_add(read as u64);
        if *extracted_bytes > MAX_PLUGIN_EXTRACTED_BYTES {
            return Err("plugin archive expands beyond the size limit".to_string());
        }
        std::io::Write::write_all(&mut output, &buffer[..read])
            .map_err(|error| format!("failed to write extracted plugin file: {error}"))?;
    }
    Ok(())
}

fn extract_plugin_archive(
    bytes: &[u8],
    asset_name: &str,
    destination: &Path,
) -> Result<(), String> {
    let lower_name = asset_name.to_ascii_lowercase();
    std::fs::create_dir_all(destination)
        .map_err(|error| format!("failed to create plugin extraction directory: {error}"))?;
    let mut extracted_bytes = 0_u64;
    if lower_name.ends_with(".zip") {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|error| format!("invalid plugin zip archive: {error}"))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| format!("failed to read plugin zip entry: {error}"))?;
            let relative = archive_relative_path(Path::new(entry.name()))?;
            let target = destination.join(relative);
            if entry.is_dir() {
                std::fs::create_dir_all(&target)
                    .map_err(|error| format!("failed to create extracted directory: {error}"))?;
                continue;
            }
            if entry.is_symlink()
                || entry
                    .unix_mode()
                    .is_some_and(|mode| mode & 0o170000 == 0o120000)
            {
                return Err("plugin archives cannot contain symbolic links".to_string());
            }
            write_extracted_file(&mut entry, &target, &mut extracted_bytes)?;
        }
        return Ok(());
    }
    if !(lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz")) {
        return Err("plugin update asset must be a .zip or .tar.gz archive".to_string());
    }
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("invalid plugin tar archive: {error}"))?;
    for entry_result in entries {
        let mut entry =
            entry_result.map_err(|error| format!("failed to read plugin tar entry: {error}"))?;
        let entry_type = entry.header().entry_type();
        // `git archive` — and so GitHub's source tarballs — opens every archive
        // with a `pax_global_header` member carrying the commit id, which makes
        // it the first member of a perfectly valid package. tar-rs consumes
        // local pax extensions and GNU long names itself, but hands global ones
        // to the caller, so this metadata member is dropped here instead of
        // being reported as an unsupported entry.
        if entry_type.is_pax_global_extensions() {
            continue;
        }
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err("plugin archives cannot contain links".to_string());
        }
        let relative = archive_relative_path(
            &entry
                .path()
                .map_err(|error| format!("invalid plugin tar path: {error}"))?,
        )?;
        let target = destination.join(relative);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|error| format!("failed to create extracted directory: {error}"))?;
        } else if entry_type.is_file() {
            write_extracted_file(&mut entry, &target, &mut extracted_bytes)?;
        } else {
            return Err("plugin archives may contain only files and directories".to_string());
        }
    }
    Ok(())
}

fn find_extracted_package(root: &Path) -> Result<PathBuf, String> {
    let is_package = |path: &Path| {
        path.join("plugin.json").is_file() || path.join(".codex-plugin/plugin.json").is_file()
    };
    if is_package(root) {
        return Ok(root.to_path_buf());
    }
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(root)
        .map_err(|error| format!("failed to inspect extracted plugin: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("failed to inspect extracted plugin: {error}"))?;
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
            && is_package(&entry.path())
        {
            candidates.push(entry.path());
        }
    }
    match candidates.as_slice() {
        [candidate] => Ok(candidate.clone()),
        [] => Err("plugin archive does not contain a plugin.json manifest".to_string()),
        _ => Err("plugin archive contains multiple plugin packages".to_string()),
    }
}

const MAX_MARKETPLACE_DOWNLOAD_BYTES: usize = 50 * 1024 * 1024;
const MARKETPLACE_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

fn marketplace_archive_name(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let path = parsed.path();
    let lower = path.to_ascii_lowercase();
    [".zip", ".tar.gz", ".tgz"]
        .iter()
        .find(|suffix| lower.ends_with(**suffix))
        .map(|suffix| {
            let name = path
                .rsplit('/')
                .next()
                .filter(|value| !value.is_empty())
                .unwrap_or("plugin.archive");
            if name.to_ascii_lowercase().ends_with(suffix) {
                name.to_string()
            } else {
                format!("plugin{suffix}")
            }
        })
}

async fn download_marketplace_archive(
    client: &reqwest::Client,
    url: &str,
    name: &str,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "OpenAgent-AgentPlugin/1.0")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("Marketplace source download failed: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MARKETPLACE_DOWNLOAD_BYTES as u64)
    {
        return Err("Marketplace source exceeds the 50 MiB download limit".to_string());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read Marketplace source: {error}"))?;
    if bytes.len() > MAX_MARKETPLACE_DOWNLOAD_BYTES {
        return Err("Marketplace source exceeds the 50 MiB download limit".to_string());
    }
    if bytes.is_empty() {
        return Err(format!("Marketplace source '{name}' is empty"));
    }
    Ok(bytes.to_vec())
}

fn git_selector_is_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|character| character.is_ascii_hexdigit())
}

fn validate_git_selector(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || value.starts_with('-')
        || value.contains("..")
        || value.contains("@{")
        || value.chars().any(char::is_control)
    {
        return Err("Marketplace Git ref is invalid".to_string());
    }
    Ok(())
}

fn marketplace_git_command() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

async fn clone_marketplace_repository(
    url: &str,
    reference: Option<&str>,
    root: &Path,
) -> Result<PathBuf, String> {
    let repository = root.join("repository");
    let mut command = marketplace_git_command();
    command
        .arg("-c")
        .arg("protocol.file.allow=never")
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg("--no-tags")
        .arg("--single-branch");
    if let Some(reference) = reference.filter(|value| !git_selector_is_sha(value)) {
        command.arg("--branch").arg(reference);
    }
    command.arg(url).arg(&repository);
    let output = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "Marketplace Git clone timed out".to_string())?
        .map_err(|error| format!("failed to start Git for Marketplace source: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Marketplace Git clone failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if let Some(reference) = reference.filter(|value| git_selector_is_sha(value)) {
        let fetch = marketplace_git_command()
            .arg("-c")
            .arg("protocol.file.allow=never")
            .arg("-C")
            .arg(&repository)
            .arg("fetch")
            .arg("--depth")
            .arg("1")
            .arg("origin")
            .arg(reference)
            .output();
        let fetch = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, fetch)
            .await
            .map_err(|_| "Marketplace Git ref fetch timed out".to_string())?
            .map_err(|error| format!("failed to fetch Marketplace Git ref: {error}"))?;
        if !fetch.status.success() {
            return Err(format!(
                "Marketplace Git ref fetch failed: {}",
                String::from_utf8_lossy(&fetch.stderr).trim()
            ));
        }
        let checkout = marketplace_git_command()
            .arg("-C")
            .arg(&repository)
            .arg("checkout")
            .arg("--detach")
            .arg("FETCH_HEAD")
            .output();
        let checkout = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, checkout)
            .await
            .map_err(|_| "Marketplace Git checkout timed out".to_string())?
            .map_err(|error| format!("failed to checkout Marketplace Git ref: {error}"))?;
        if !checkout.status.success() {
            return Err(format!(
                "Marketplace Git checkout failed: {}",
                String::from_utf8_lossy(&checkout.stderr).trim()
            ));
        }
    }
    Ok(repository)
}

async fn materialize_npm_marketplace_source(
    source: &AgentPluginMarketplaceSource,
    root: &Path,
) -> Result<PathBuf, String> {
    let package = source
        .package
        .as_deref()
        .filter(|value| {
            !value.trim().is_empty()
                && value.len() <= 214
                && !value
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
        })
        .ok_or_else(|| "npm Marketplace source has an invalid package name".to_string())?;
    let selector = source
        .version
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|version| format!("{package}@{version}"))
        .unwrap_or_else(|| package.to_string());
    let destination = root.join("npm");
    std::fs::create_dir_all(&destination)
        .map_err(|error| format!("failed to create npm staging directory: {error}"))?;
    let mut command = Command::new("npm");
    command
        .arg("pack")
        .arg("--ignore-scripts")
        .arg("--json")
        .arg("--pack-destination")
        .arg(&destination);
    if let Some(registry) = source.registry.as_deref() {
        command.arg("--registry").arg(registry);
    }
    command.arg(selector);
    command.env("npm_config_ignore_scripts", "true");
    let output = tokio::time::timeout(MARKETPLACE_COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "npm Marketplace install timed out".to_string())?
        .map_err(|error| format!("failed to start npm for Marketplace source: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "npm Marketplace install failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        format!(
            "npm returned invalid package metadata: {error}: {}",
            String::from_utf8_lossy(&output.stdout).trim()
        )
    })?;
    let filename = value
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| entry.get("filename"))
        .and_then(Value::as_str)
        .ok_or_else(|| "npm did not report a packed plugin archive".to_string())?;
    let archive = destination.join(filename);
    let resolved = std::fs::canonicalize(&archive)
        .map_err(|error| format!("npm package archive is unavailable: {error}"))?;
    if resolved.parent() != Some(destination.as_path()) || !resolved.is_file() {
        return Err("npm package archive escaped its staging directory".to_string());
    }
    let bytes = std::fs::read(&resolved)
        .map_err(|error| format!("failed to read npm package archive: {error}"))?;
    let extracted = root.join("npm-extracted");
    extract_plugin_archive(&bytes, filename, &extracted)?;
    find_extracted_package(&extracted)
}

async fn materialize_marketplace_source(
    source: &AgentPluginMarketplaceSource,
) -> Result<(tempfile::TempDir, PathBuf), String> {
    let root = tempfile::tempdir()
        .map_err(|error| format!("failed to create Marketplace staging directory: {error}"))?;
    let client = reqwest::Client::builder()
        .timeout(MARKETPLACE_COMMAND_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("failed to build Marketplace HTTP client: {error}"))?;
    let package = match source.kind.as_str() {
        "url" => {
            let url = source
                .url
                .as_deref()
                .ok_or_else(|| "url Marketplace source is missing a URL".to_string())?;
            if let Some(name) = marketplace_archive_name(url) {
                let bytes = download_marketplace_archive(&client, url, &name).await?;
                let extracted = root.path().join("url-extracted");
                extract_plugin_archive(&bytes, &name, &extracted)?;
                find_extracted_package(&extracted)?
            } else {
                clone_marketplace_repository(url, source.reference.as_deref(), root.path()).await?
            }
        }
        "git-subdir" => {
            let url = source
                .url
                .as_deref()
                .ok_or_else(|| "git-subdir Marketplace source is missing a URL".to_string())?;
            let repository =
                clone_marketplace_repository(url, source.reference.as_deref(), root.path()).await?;
            let relative = source
                .path
                .as_deref()
                .ok_or_else(|| "git-subdir Marketplace source is missing a path".to_string())?;
            let relative = relative.strip_prefix("./").unwrap_or(relative);
            let candidate = repository.join(relative);
            let resolved = contained_existing(&repository, &candidate)?;
            if !resolved.is_dir() {
                return Err("git-subdir Marketplace source path is not a directory".to_string());
            }
            resolved
        }
        "npm" => materialize_npm_marketplace_source(source, root.path()).await?,
        other => return Err(format!("unsupported Marketplace source '{other}'")),
    };
    Ok((root, package))
}

async fn download_plugin_asset(
    client: &reqwest::Client,
    asset: &SelectedPluginAsset,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(&asset.url)
        .header(reqwest::header::USER_AGENT, "OpenAgent-AgentPlugin/1.0")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("plugin asset download failed: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PLUGIN_ASSET_BYTES as u64)
    {
        return Err("plugin asset exceeds the 50 MiB download limit".to_string());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read plugin asset: {error}"))?;
    if bytes.len() > MAX_PLUGIN_ASSET_BYTES {
        return Err("plugin asset exceeds the 50 MiB download limit".to_string());
    }
    let expected = asset
        .digest
        .strip_prefix("sha256:")
        .ok_or_else(|| "GitHub asset is missing a sha256 digest".to_string())?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("plugin asset sha256 digest did not match GitHub".to_string());
    }
    Ok(bytes.to_vec())
}

pub async fn update_plugin(
    id: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
) -> Result<AgentPluginSummary, String> {
    update_plugin_with_timeout(
        id,
        packages_root,
        data_root,
        cache_path,
        Duration::from_secs(30),
    )
    .await
}

pub async fn update_plugin_with_timeout(
    id: String,
    packages_root: PathBuf,
    data_root: PathBuf,
    cache_path: PathBuf,
    download_timeout: Duration,
) -> Result<AgentPluginSummary, String> {
    if !is_plugin_name(&id) {
        return Err("invalid Agent Plugin id".to_string());
    }
    if id == MULTI_AGENT_V2_ID {
        return Err(
            "Multi-Agent V2 is a built-in Runtime capability, not an Agent Plugin".to_string(),
        );
    }
    let installed = load_installed_plugins(&packages_root, &data_root)
        .await
        .into_iter()
        .find(|plugin| plugin.summary.id == id);
    if installed.is_none() {
        return Err(format!("Agent Plugin '{id}' is not installed"));
    }
    let repository = installed
        .as_ref()
        .and_then(|plugin| plugin.summary.repository.as_deref())
        .ok_or_else(|| "Agent Plugin does not declare a GitHub repository".to_string())?;
    let repository_path = github_repository_path(repository)
        .ok_or_else(|| "repository is not a supported GitHub URL".to_string())?;
    // Metadata goes through the same cached, classified path as the check, so
    // installing an update cannot bypass the freshness window, spend quota the
    // check just saved, or misreport a rate limit as a broken plugin.
    let metadata_client = reqwest::Client::builder()
        .timeout(PLUGIN_UPDATE_REQUEST_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let remembered = load_update_cache(&cache_path);
    let resolved = resolve_release(
        &metadata_client,
        GITHUB_API_BASE,
        &repository_path,
        remembered.entries.get(&repository_path),
        PLUGIN_UPDATE_FRESH_TTL,
    )
    .await;
    let ResolvedRelease {
        release,
        stale,
        failure,
        ..
    } = resolved;
    // Installing requires metadata known to be current: a release withdrawn
    // since the last successful check must not be offered out of the cache.
    let Some(release) = release.filter(|_| !stale) else {
        return Err(failure
            .map(|failure| failure.message)
            .unwrap_or_else(|| "latest release is unavailable".to_string()));
    };
    let client = reqwest::Client::builder()
        .timeout(download_timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let current_version = installed
        .as_ref()
        .and_then(|plugin| plugin.summary.version.as_deref())
        .unwrap_or("0.0.0");
    if !version_is_newer(current_version, &release.tag_name) {
        return Err("Agent Plugin is already up to date".to_string());
    }
    let asset = select_plugin_asset(&release)
        .ok_or_else(|| "latest release has no verified .zip or .tar.gz asset".to_string())?;
    let bytes = download_plugin_asset(&client, &asset).await?;
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&packages_root)
            .map_err(|error| format!("failed to create plugins directory: {error}"))?;
        let packages_root = std::fs::canonicalize(&packages_root)
            .map_err(|error| format!("failed to resolve plugins directory: {error}"))?;
        let _transaction = active_plugin_transaction(&packages_root)?;
        let destination = packages_root.join(&id);
        let installed = if destination.exists() {
            let installed = std::fs::canonicalize(&destination)
                .map_err(|error| format!("failed to resolve installed plugin: {error}"))?;
            if installed.parent() != Some(packages_root.as_path()) || !installed.is_dir() {
                return Err("plugin replacement target escapes the plugins directory".to_string());
            }
            Some(installed)
        } else {
            None
        };
        let staging = packages_root.join(format!(".{id}.{}.updating", uuid::Uuid::new_v4()));
        let extracted = staging.join("extracted");
        let normalized = staging.join("package");
        let result = (|| {
            extract_plugin_archive(&bytes, &asset.name, &extracted)?;
            let source = find_extracted_package(&extracted)?;
            copy_package(&source, &normalized)?;
            let validated = load_one(&normalized, &data_root);
            if validated.summary.error.is_some() {
                return Err(validated.summary.error.unwrap());
            }
            if validated.summary.id != id || validated.summary.name != id {
                return Err(
                    "updated plugin manifest name does not match installed plugin".to_string(),
                );
            }
            let version = validated.summary.version.as_deref().unwrap_or_default();
            if plugin_release_version(version) != plugin_release_version(&release.tag_name) {
                return Err(
                    "updated plugin manifest version does not match its release tag".into(),
                );
            }
            let backup = packages_root.join(format!(".{id}.{}.backup", uuid::Uuid::new_v4()));
            if installed.is_some() {
                std::fs::rename(&destination, &backup).map_err(|error| {
                    format!("failed to stage current plugin for replacement: {error}")
                })?;
            }
            if let Err(error) = std::fs::rename(&normalized, &destination) {
                if installed.is_some() {
                    let _ = std::fs::rename(&backup, &destination);
                }
                return Err(format!("failed to activate updated plugin: {error}"));
            }
            if installed.is_some() {
                let _ = std::fs::remove_dir_all(&backup);
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result?;
        let _ = std::fs::remove_dir_all(&staging);
        let installed = load_one(&destination, &data_root);
        installed
            .summary
            .error
            .clone()
            .map_or(Ok(installed.summary), Err)
    })
    .await
    .map_err(|error| format!("plugin update task failed: {error}"))?
}

pub async fn install_plugin(
    source: PathBuf,
    packages_root: PathBuf,
    data_root: PathBuf,
) -> Result<AgentPluginSummary, String> {
    install_plugin_with_progress(
        source,
        packages_root,
        data_root,
        std::sync::Arc::new(|_, _| {}),
    )
    .await
}

pub async fn install_plugin_with_progress(
    source: PathBuf,
    packages_root: PathBuf,
    data_root: PathBuf,
    progress: PluginInstallReporter,
) -> Result<AgentPluginSummary, String> {
    tokio::task::spawn_blocking(move || {
        if !std::fs::metadata(&source).is_ok_and(|metadata| metadata.is_dir()) {
            return Err("Agent Plugin source must be a directory".to_string());
        }
        let source = std::fs::canonicalize(&source)
            .map_err(|error| format!("failed to resolve plugin source: {error}"))?;
        let validated = load_one(&source, &data_root);
        if let Some(error) = validated.summary.error {
            return Err(error);
        }
        std::fs::create_dir_all(&packages_root)
            .map_err(|error| format!("failed to create plugins directory: {error}"))?;
        std::fs::create_dir_all(&data_root)
            .map_err(|error| format!("failed to create plugin data directory: {error}"))?;
        let _transaction = active_plugin_transaction(&packages_root)?;
        progress(&validated.summary.id, PluginInstallStage::Installing);
        let destination = packages_root.join(&validated.summary.name);
        if destination.exists() {
            return Err(format!(
                "Agent Plugin '{}' is already installed",
                validated.summary.name
            ));
        }
        let staging = packages_root.join(format!(
            ".{}.{}.installing",
            validated.summary.name,
            uuid::Uuid::new_v4()
        ));
        let result = copy_package(&source, &staging).and_then(|_| {
            std::fs::rename(&staging, &destination)
                .map_err(|error| format!("failed to activate plugin: {error}"))
        });
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result?;
        let installed = load_one(&destination, &data_root);
        installed
            .summary
            .error
            .clone()
            .map_or(Ok(installed.summary), Err)
    })
    .await
    .map_err(|error| format!("plugin installation task failed: {error}"))?
}

pub async fn uninstall_plugin(id: String, packages_root: PathBuf) -> Result<(), String> {
    if id == MULTI_AGENT_V2_ID {
        return Err(
            "Multi-Agent V2 is a built-in Runtime capability, not an Agent Plugin".to_string(),
        );
    }
    tokio::task::spawn_blocking(move || {
        if !is_plugin_name(&id) {
            return Err("invalid Agent Plugin id".to_string());
        }
        let packages_root = std::fs::canonicalize(&packages_root)
            .map_err(|error| format!("failed to resolve plugins directory: {error}"))?;
        let target = std::fs::canonicalize(packages_root.join(&id))
            .map_err(|error| format!("Agent Plugin '{id}' is not installed: {error}"))?;
        if target.parent() != Some(packages_root.as_path()) || !target.is_dir() {
            return Err("plugin removal target escapes the plugins directory".to_string());
        }
        std::fs::remove_dir_all(&target)
            .map_err(|error| format!("failed to uninstall Agent Plugin '{id}': {error}"))
    })
    .await
    .map_err(|error| format!("plugin removal task failed: {error}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn release_metadata_and_automation_tags_preserve_compatibility_and_semver() {
        let mut release = GitHubLatestRelease {
            body: None,
            tag_name: "plugin-v2.0.0".into(),
            html_url: String::new(),
            assets: Vec::new(),
        };
        assert!(release_supports_plugin_protocol(&release));
        for (body, supported) in [
            (
                "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":1,\"max\":2}} -->",
                true,
            ),
            (
                "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":2,\"max\":3}} -->",
                false,
            ),
            ("<!-- openagent-plugin {} -->", false),
            ("<!-- openagent-plugin broken", false),
        ] {
            release.body = Some(body.into());
            assert_eq!(release_supports_plugin_protocol(&release), supported);
        }
        assert!(version_is_newer("1.0.0", "plugin-v1.0.1"));
        assert!(!version_is_newer("1.0.1", "plugin-v1.0.1"));
        assert!(!version_is_newer("1.0.1", "plugin-v1.0.1-beta.1"));
    }

    #[tokio::test]
    async fn incompatible_latest_selects_newest_compatible_stable_release() {
        let release = |version: &str, protocol: u32, prerelease: bool| {
            serde_json::json!({
                "tag_name":version, "html_url":"https://github.com/example/plugin/releases",
                "assets":[], "draft":false, "prerelease":prerelease,
                "body":format!("<!-- openagent-plugin {{\"schema_version\":1,\"plugin_protocol\":{{\"min\":{protocol},\"max\":{protocol}}}}} -->")
            })
        };
        let latest = release("plugin-v3.0.0", 2, false);
        let releases = serde_json::json!([
            latest.clone(),
            release("plugin-v2.9.0", 1, true),
            release("plugin-v2.0.0", 1, false),
            release("v1.0.0", 1, false)
        ]);
        let router = axum::Router::new()
            .route(
                "/repos/example/plugin/releases/latest",
                axum::routing::get(move || {
                    let value = latest.clone();
                    async move { axum::Json(value) }
                }),
            )
            .route(
                "/repos/example/plugin/releases",
                axum::routing::get(move || {
                    let value = releases.clone();
                    async move { axum::Json(value) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let result =
            fetch_latest_release(&reqwest::Client::new(), &base, "example/plugin", None).await;
        server.abort();
        match result.unwrap() {
            ReleaseFetch::Modified { release, etag } => {
                assert_eq!(release.tag_name, "plugin-v2.0.0");
                assert!(etag.is_none());
            }
            ReleaseFetch::NotModified => panic!("first check must fetch a candidate"),
        }
    }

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

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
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
        manifest["extensions"]["openagent"]["mcp_tool_modes"] =
            serde_json::json!({"missing":"relay"});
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
            Some(
                "name 'Good' must be 1-64 lowercase letters, digits, or single hyphens".to_string()
            )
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
    fn runtime_owned_multi_agent_capability_is_not_a_plugin_catalog_entry() {
        let catalog = builtin_agent_plugin_catalog();
        assert!(!catalog.iter().any(|plugin| plugin.id == MULTI_AGENT_V2_ID));
        assert_eq!(
            builtin_plugin_for_tool("spawn_agent").map(|plugin| plugin.id),
            Some(MULTI_AGENT_V2_ID)
        );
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
            let resolved =
                resolve_installed_plugin_command(&packages, &data, &enabled, &launch, route)
                    .await
                    .expect("both the short and namespaced route should resolve");
            assert_eq!(resolved.plugin_id, "goal");
            assert_eq!(resolved.name, "goal:goal");
        }
    }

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
        let daemon =
            resolve_installed_plugin_daemon(&packages, &data, &enabled, &launch, "cua-driver")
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
    fn parses_github_repositories_and_compares_release_versions() {
        assert_eq!(
            github_repository_path("https://github.com/example/plugin.git"),
            Some("example/plugin".to_string())
        );
        assert_eq!(
            github_repository_path("http://github.com/example/plugin"),
            None
        );
        assert_eq!(
            github_repository_path("https://gitlab.com/example/plugin"),
            None
        );
        assert!(version_is_newer("0.28.2", "0.30.1"));
        assert!(!version_is_newer("1.0.0", "v1.0.0"));
        assert!(!version_is_newer("1.2.0", "1.1.9"));
    }

    #[test]
    fn release_precedence_follows_semver() {
        // A release outranks its own prerelease, in both directions.
        assert!(!version_is_newer("1.0.0", "1.0.0-beta.1"));
        assert!(!version_is_newer("1.0.0", "1.0.0-beta.1+build.5"));
        assert!(version_is_newer("1.0.0-beta.1", "1.0.0"));
        assert!(version_is_newer("1.0.0-beta.1", "v1.0.0"));

        // Build metadata changes no precedence.
        assert!(!version_is_newer("1.0.0", "1.0.0+build.5"));
        assert!(!version_is_newer("1.0.0+build.5", "1.0.0+build.6"));
        assert!(version_is_newer("1.0.0+build.5", "1.0.1"));

        // Numeric identifiers compare as numbers, not as text.
        assert!(version_is_newer("1.0.0-beta.2", "1.0.0-beta.11"));
        assert!(version_is_newer("1.0.0-2", "1.0.0-11"));

        // A numeric identifier ranks below an alphanumeric one, and a shorter
        // prerelease ranks below a longer one that shares its prefix.
        assert!(version_is_newer("1.0.0-1", "1.0.0-alpha"));
        assert!(!version_is_newer("1.0.0-alpha", "1.0.0-1"));
        assert!(version_is_newer("1.0.0-alpha", "1.0.0-alpha.1"));
        assert!(version_is_newer("1.0.0-alpha", "1.0.0-beta"));

        // A value the format allows but SemVer does not keeps the numeric
        // comparison instead of panicking or being treated as older.
        for (current, latest) in [
            ("", ""),
            ("nightly", "nightly"),
            ("1.0", "1.0.0"),
            ("v1.0.0.0", "1.0.0"),
            ("1.0.0-01", "1.0.0-01"),
            ("release-2024", "release-2025"),
        ] {
            let _ = version_is_newer(current, latest);
            let _ = version_is_newer(latest, current);
        }
        assert!(!version_is_newer("1.0", "1.0.0"));
        assert!(version_is_newer("1.0", "1.0.1"));
        assert!(version_is_newer("release-2024", "release-2025"));
    }

    #[test]
    fn selects_only_verified_github_archives() {
        let release = GitHubLatestRelease {
            body: None,
            tag_name: "v2.0.0".to_string(),
            html_url: "https://github.com/example/plugin/releases/tag/v2.0.0".to_string(),
            assets: vec![GitHubReleaseAsset {
                name: "plugin.zip".to_string(),
                browser_download_url:
                    "https://github.com/example/plugin/releases/download/v2/plugin.zip".to_string(),
                digest: Some(format!("sha256:{}", "a".repeat(64))),
            }],
        };
        let asset = select_plugin_asset(&release).unwrap();
        assert_eq!(asset.name, "plugin.zip");
        assert!(select_plugin_asset(&GitHubLatestRelease {
            assets: vec![GitHubReleaseAsset {
                digest: None,
                ..release.assets[0].clone()
            }],
            ..release
        })
        .is_none());
    }

    /// One scripted answer from the loopback release source.
    #[derive(Clone)]
    enum ScriptedResponse {
        Release {
            tag: String,
            etag: Option<String>,
        },
        NotModified,
        Status {
            code: u16,
            headers: Vec<(&'static str, String)>,
        },
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        repository: String,
        authorization: Option<String>,
        if_none_match: Option<String>,
    }

    fn release_body(repository: &str, tag: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"https://github.com/{repository}/releases/tag/{tag}","assets":[{{"name":"package.zip","browser_download_url":"https://github.com/{repository}/releases/download/{tag}/package.zip","digest":"sha256:{}"}}]}}"#,
            "a".repeat(64)
        )
    }

    /// The `owner/repo` an update request addresses.
    fn requested_repository(path: &str) -> String {
        let mut segments = path.split('/').filter(|segment| !segment.is_empty());
        let _repos = segments.next();
        match (segments.next(), segments.next()) {
            (Some(owner), Some(repository)) => format!("{owner}/{repository}"),
            _ => String::new(),
        }
    }

    /// Serve scripted GitHub release responses over loopback and record what
    /// each request carried, so the freshness window, the validator, and the
    /// token header are all observable without reaching the network.
    ///
    /// Answers are keyed by repository because one check also covers the
    /// built-in catalog, whose entries belong to real repositories: a fixture
    /// must be able to script its own repository without the others exhausting
    /// the script. Any unscripted repository answers with a fresh release, which
    /// is what keeps the built-in entries out of a fixture's assertions.
    async fn serve_release_sources(
        scripts: Vec<(&'static str, Vec<ScriptedResponse>)>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}", listener.local_addr().unwrap());
        let scripted = std::sync::Arc::new(std::sync::Mutex::new(
            scripts
                .into_iter()
                .map(|(repository, responses)| {
                    (
                        repository.to_string(),
                        std::collections::VecDeque::from(responses),
                    )
                })
                .collect::<HashMap<_, _>>(),
        ));
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let router = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let scripted = scripted.clone();
            let recorded = recorded.clone();
            async move {
                let header = |name: &str| {
                    request
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string)
                };
                let repository = requested_repository(request.uri().path());
                recorded.lock().unwrap().push(RecordedRequest {
                    repository: repository.clone(),
                    authorization: header("authorization"),
                    if_none_match: header("if-none-match"),
                });
                let answer = scripted
                    .lock()
                    .unwrap()
                    .get_mut(&repository)
                    .and_then(std::collections::VecDeque::pop_front)
                    .unwrap_or(ScriptedResponse::Release {
                        tag: "v9.9.9".to_string(),
                        etag: None,
                    });
                let (status, headers, body) = match answer {
                    ScriptedResponse::Release { tag, etag } => (
                        200,
                        etag.map(|etag| vec![("etag", etag)]).unwrap_or_default(),
                        release_body(&repository, &tag),
                    ),
                    ScriptedResponse::NotModified => (304, Vec::new(), String::new()),
                    ScriptedResponse::Status { code, headers } => (code, headers, String::new()),
                };
                let mut response = axum::response::Response::new(axum::body::Body::from(body));
                *response.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
                for (name, value) in headers {
                    response.headers_mut().insert(
                        axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                        axum::http::HeaderValue::from_str(&value).unwrap(),
                    );
                }
                response
            }
        });
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (api_base, requests)
    }

    const DEMO_REPOSITORY: &str = "example/demo-plugin";

    /// What a plugin without a repository or with a foreign one contributes to
    /// `checked` is measured against the catalog, so a fixture assertion stays
    /// independent of how many built-in entries declare a repository.
    fn builtin_repository_count() -> usize {
        builtin_agent_plugin_catalog()
            .iter()
            .filter(|plugin| {
                plugin
                    .repository
                    .as_deref()
                    .and_then(github_repository_path)
                    .is_some()
            })
            .count()
    }

    fn requests_for(
        requests: &std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    ) -> Vec<RecordedRequest> {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.repository == DEMO_REPOSITORY)
            .cloned()
            .collect()
    }

    /// A temporary application-data root with the plugin paths the update path
    /// reads and writes.
    struct PluginRoots {
        temp: tempfile::TempDir,
    }

    impl PluginRoots {
        fn new() -> Self {
            Self {
                temp: tempfile::tempdir().unwrap(),
            }
        }

        fn packages(&self) -> PathBuf {
            self.temp.path().join("plugins")
        }

        fn data(&self) -> PathBuf {
            self.temp.path().join("plugin-data")
        }

        fn cache(&self) -> PathBuf {
            self.temp.path().join("plugin-update-cache.json")
        }

        async fn check(
            &self,
            api_base: &str,
            fresh_ttl: Duration,
            _token: Option<&str>,
        ) -> AgentPluginUpdateReport {
            check_plugin_updates_at(
                self.packages(),
                self.data(),
                self.cache(),
                api_base,
                fresh_ttl,
            )
            .await
        }
    }

    /// Install a package that declares a repository, which is what makes the
    /// update path resolve release metadata at all.
    fn write_installed_plugin(packages: &Path, version: &str, repository: Option<&str>) {
        let repository = repository
            .map(|value| format!(r#","repository":"{value}""#))
            .unwrap_or_default();
        write(
            &packages.join("demo-plugin").join("plugin.json"),
            &format!(
                r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"demo-plugin","version":"{version}"{repository}}}"#
            ),
        );
    }

    fn update_cache_bytes(cache: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(cache).unwrap()).unwrap()
    }

    fn demo_summary(report: &AgentPluginUpdateReport) -> &AgentPluginUpdateSummary {
        report
            .updates
            .iter()
            .find(|update| update.id == "demo-plugin")
            .expect("the fixture plugin is reported")
    }

    #[tokio::test]
    async fn a_fresh_cache_entry_answers_without_spending_quota() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let (api_base, requests) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![ScriptedResponse::Release {
                tag: "v1.1.0".to_string(),
                etag: Some("\"one\"".to_string()),
            }],
        )])
        .await;

        let first = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(first.check.status, AgentPluginUpdateCheckStatus::Ok);
        assert!(first.check.checked > 0);
        assert_eq!(
            first.check.cached, 0,
            "the first check has nothing to reuse"
        );
        let summary = demo_summary(&first);
        assert!(summary.update_available);
        assert!(summary.error.is_none());
        assert_eq!(requests_for(&requests).len(), 1);

        let second = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(
            requests_for(&requests).len(),
            1,
            "an entry inside the freshness window must not be refetched"
        );
        assert_eq!(
            second.check.cached, second.check.checked,
            "a second check inside the window is answered entirely from the cache"
        );
        assert_eq!(
            demo_summary(&second).latest_version.as_deref(),
            Some("v1.1.0")
        );
        assert_eq!(
            demo_summary(&second).asset_name.as_deref(),
            Some("package.zip")
        );
    }

    #[tokio::test]
    async fn an_expired_entry_revalidates_with_its_validator() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let (api_base, requests) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![
                ScriptedResponse::Release {
                    tag: "v1.1.0".to_string(),
                    etag: Some("\"one\"".to_string()),
                },
                ScriptedResponse::NotModified,
            ],
        )])
        .await;

        roots.check(&api_base, Duration::ZERO, None).await;
        let second = roots.check(&api_base, Duration::ZERO, None).await;

        let recorded = requests_for(&requests);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].if_none_match, None);
        assert_eq!(recorded[1].if_none_match.as_deref(), Some("\"one\""));
        assert_eq!(
            second.check.cached, 0,
            "a revalidated entry spent a request"
        );
        assert!(
            demo_summary(&second).update_available,
            "304 Not Modified keeps the stored release"
        );
        assert!(demo_summary(&second).error.is_none());
    }

    #[tokio::test]
    async fn an_exhausted_quota_is_reported_as_a_machine_condition() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let (api_base, _) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![ScriptedResponse::Status {
                code: 403,
                headers: vec![
                    ("x-ratelimit-remaining", "0".to_string()),
                    ("x-ratelimit-reset", "1800000000".to_string()),
                ],
            }],
        )])
        .await;

        let report = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(
            report.check.status,
            AgentPluginUpdateCheckStatus::RateLimited
        );
        assert_eq!(report.check.rate_limit_reset, Some(1_800_000_000));
        let summary = demo_summary(&report);
        assert_eq!(
            summary.error_kind,
            Some(AgentPluginUpdateErrorKind::RateLimited)
        );
        assert!(!summary.update_available);
    }

    #[tokio::test]
    async fn a_missing_release_stays_local_to_its_plugin() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let (api_base, _) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![ScriptedResponse::Status {
                code: 404,
                headers: Vec::new(),
            }],
        )])
        .await;

        let report = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Partial);
        let summary = demo_summary(&report);
        assert_eq!(
            summary.error_kind,
            Some(AgentPluginUpdateErrorKind::ReleaseUnavailable)
        );
        assert!(summary.error.is_some());
    }

    #[tokio::test]
    async fn an_unauthorized_response_is_a_transport_failure_without_credentials() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let (api_base, requests) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![ScriptedResponse::Status {
                code: 401,
                headers: Vec::new(),
            }],
        )])
        .await;

        let report = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(
            report.check.status,
            AgentPluginUpdateCheckStatus::NetworkFailed
        );
        assert_eq!(requests_for(&requests)[0].authorization, None);
        assert_eq!(
            demo_summary(&report).error_kind,
            Some(AgentPluginUpdateErrorKind::NetworkFailed)
        );
    }

    #[tokio::test]
    async fn an_anonymous_check_sends_no_credential_and_persists_none() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let scripted = || {
            vec![ScriptedResponse::Release {
                tag: "v1.1.0".to_string(),
                etag: Some("\"one\"".to_string()),
            }]
        };
        let (api_base, requests) =
            serve_release_sources(vec![(DEMO_REPOSITORY, [scripted(), scripted()].concat())]).await;

        let anonymous = roots.check(&api_base, Duration::ZERO, None).await;
        assert_eq!(requests_for(&requests)[0].authorization, None);
        let second = roots.check(&api_base, Duration::ZERO, None).await;
        assert_eq!(requests_for(&requests)[1].authorization, None);
        let cache = std::fs::read_to_string(roots.cache()).unwrap();
        let report = serde_json::to_string(&second).expect("the report is serializable");
        assert!(!cache.contains("Authorization"));
        assert!(!report.contains("token"));
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_a_bounded_stale_entry() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        let (api_base, _) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![
                ScriptedResponse::Release {
                    tag: "v1.1.0".to_string(),
                    etag: None,
                },
                ScriptedResponse::Status {
                    code: 500,
                    headers: Vec::new(),
                },
                ScriptedResponse::Status {
                    code: 500,
                    headers: Vec::new(),
                },
            ],
        )])
        .await;

        roots.check(&api_base, Duration::ZERO, None).await;
        let failed = roots.check(&api_base, Duration::ZERO, None).await;
        let summary = demo_summary(&failed);
        assert!(summary.stale);
        assert_eq!(
            summary.latest_version.as_deref(),
            Some("v1.1.0"),
            "remembered metadata stands in"
        );
        assert!(summary.update_available);
        assert_eq!(
            summary.error_kind,
            Some(AgentPluginUpdateErrorKind::NetworkFailed),
            "a stand-in still carries why it could not be refreshed"
        );
        assert_eq!(
            failed.check.status,
            AgentPluginUpdateCheckStatus::NetworkFailed
        );

        // Past the retention window the remembered release is dropped, so a
        // withdrawn release cannot be offered indefinitely.
        let mut cache = update_cache_bytes(&roots.cache());
        cache["entries"][DEMO_REPOSITORY]["fetched_at"] = serde_json::json!(1);
        std::fs::write(roots.cache(), serde_json::to_vec(&cache).unwrap()).unwrap();
        let aged = roots.check(&api_base, Duration::ZERO, None).await;
        let summary = demo_summary(&aged);
        assert!(!summary.stale);
        assert_eq!(summary.latest_version, None);
        assert!(!summary.update_available);
        assert!(summary.error.is_some());
    }

    #[tokio::test]
    async fn an_unreadable_cache_is_rebuilt_instead_of_reported() {
        let roots = PluginRoots::new();
        write_installed_plugin(
            &roots.packages(),
            "1.0.0",
            Some("https://github.com/example/demo-plugin"),
        );
        std::fs::write(roots.cache(), b"{ not json").unwrap();
        let (api_base, requests) = serve_release_sources(vec![(
            DEMO_REPOSITORY,
            vec![ScriptedResponse::Release {
                tag: "v1.1.0".to_string(),
                etag: None,
            }],
        )])
        .await;

        let report = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Ok);
        assert!(demo_summary(&report).error.is_none());
        assert_eq!(requests_for(&requests).len(), 1);
        assert_eq!(update_cache_bytes(&roots.cache())["version"], 1);
    }

    #[tokio::test]
    async fn plugins_without_a_usable_repository_never_spend_a_request() {
        let roots = PluginRoots::new();
        write_installed_plugin(&roots.packages(), "1.0.0", None);
        write(
            &roots.packages().join("other-plugin").join("plugin.json"),
            &format!(
                r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"other-plugin","version":"1.0.0","repository":"https://gitlab.com/example/other-plugin"}}"#
            ),
        );
        let (api_base, requests) = serve_release_sources(Vec::new()).await;

        let report = roots.check(&api_base, Duration::from_secs(600), None).await;
        assert_eq!(requests_for(&requests).len(), 0);
        assert_eq!(
            report.check.checked,
            builtin_repository_count(),
            "only plugins with a resolvable repository are checked"
        );
        assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Partial);
        assert!(
            demo_summary(&report).error.is_none(),
            "declaring no repository is not a failure"
        );
        let unsupported = report
            .updates
            .iter()
            .find(|update| update.id == "other-plugin")
            .unwrap();
        assert_eq!(
            unsupported.error_kind,
            Some(AgentPluginUpdateErrorKind::RepositoryUnsupported)
        );
    }

    #[test]
    fn rejects_archive_path_traversal() {
        for path in [
            "../outside",
            "/outside",
            "C:/outside",
            "C:outside",
            r"C:\outside",
            r"..\outside",
            r"\\server\share\outside",
            "nested/file:stream",
        ] {
            assert!(archive_relative_path(Path::new(path)).is_err(), "{path}");
        }
        assert_eq!(
            archive_relative_path(Path::new("nested/plugin.json")).unwrap(),
            PathBuf::from("nested/plugin.json")
        );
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

    #[test]
    fn recognizes_archive_urls_and_legacy_package_roots() {
        assert_eq!(
            marketplace_archive_name("https://example.com/plugin.tar.gz"),
            Some("plugin.tar.gz".to_string())
        );
        assert!(marketplace_archive_name("https://example.com/plugin").is_none());
        let temp = tempfile::tempdir().unwrap();
        write(&temp.path().join(".codex-plugin/plugin.json"), "{}");
        assert_eq!(find_extracted_package(temp.path()).unwrap(), temp.path());
    }

    #[tokio::test]
    async fn discovers_repo_and_personal_marketplaces_and_installs_local_source() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let home = temp.path().join("home");
        let plugin = workspace.join(".agents/plugins/plugins/demo-plugin");
        write(
            &plugin.join("plugin.json"),
            &format!(
                r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"demo-plugin","version":"1.0.0"}}"#
            ),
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
            discover_agent_plugin_marketplaces(Some(&workspace), Some(&home), &packages, &data)
                .await;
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

    #[test]
    fn rejects_archive_traversal_entries() {
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buffer);
            let options: zip::write::SimpleFileOptions = Default::default();
            writer.start_file("plugin.json", options).unwrap();
            std::io::Write::write_all(&mut writer, b"{}").unwrap();
            writer.start_file("../escaped.txt", options).unwrap();
            std::io::Write::write_all(&mut writer, b"escape").unwrap();
            writer.finish().unwrap();
        }
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("extracted");
        let error = extract_plugin_archive(&buffer.into_inner(), "plugin.zip", &destination)
            .expect_err("traversal entry must be rejected");
        assert!(error.contains("escapes package root"), "{error}");
        assert!(!temp.path().join("escaped.txt").exists());
    }

    /// The member `git archive` writes before the first real entry of every
    /// tarball, which is how the published plugin packages are built.
    const PAX_GLOBAL_HEADER: &[u8] = b"52 comment=0000000000000000000000000000000000000000\n";

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn append_tar_entry(
        builder: &mut tar::Builder<Vec<u8>>,
        entry_type: tar::EntryType,
        name: &str,
        data: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, name, data).unwrap();
    }

    #[test]
    fn extracts_git_archive_tarballs_with_a_global_pax_header() {
        // A package built from a repository checkout opens with
        // `pax_global_header`, so rejecting that metadata member would reject
        // every such release.
        let mut builder = tar::Builder::new(Vec::new());
        append_tar_entry(
            &mut builder,
            tar::EntryType::XGlobalHeader,
            "pax_global_header",
            PAX_GLOBAL_HEADER,
        );
        append_tar_entry(
            &mut builder,
            tar::EntryType::Regular,
            "plugin.json",
            &b"{}"[..],
        );
        let archive = gzip(&builder.into_inner().unwrap());

        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("extracted");
        extract_plugin_archive(&archive, "plugin-1.2.3.tar.gz", &destination)
            .expect("a git archive tarball must extract");
        assert_eq!(
            std::fs::read_to_string(destination.join("plugin.json")).unwrap(),
            "{}"
        );
        assert!(!destination.join("pax_global_header").exists());
    }

    #[test]
    fn rejects_tar_entries_that_are_neither_files_nor_directories() {
        // Skipping the pax metadata member must not open the archive to
        // device, FIFO, or sparse members.
        let mut builder = tar::Builder::new(Vec::new());
        append_tar_entry(&mut builder, tar::EntryType::Fifo, "pipe", &b""[..]);
        let archive = gzip(&builder.into_inner().unwrap());

        let temp = tempfile::tempdir().unwrap();
        let error = extract_plugin_archive(&archive, "plugin.tar.gz", &temp.path().join("out"))
            .expect_err("a FIFO member must be rejected");
        assert!(error.contains("only files and directories"), "{error}");
    }
}
