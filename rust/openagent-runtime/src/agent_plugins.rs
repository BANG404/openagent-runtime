//! Public plugin contracts and composition of the installed-package domains.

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
    /// Exact transcript tool names that activate this view on the selected branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation_tools: Option<Vec<String>>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_source: Option<String>,
    #[serde(default)]
    pub plugin_type: AgentPluginType,
    #[serde(default)]
    pub theme: Option<AgentPluginTheme>,
    pub configuration: Option<configuration::PluginConfiguration>,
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
    pub category: Option<String>,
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
    plugin_type: AgentPluginType,
    theme: Option<AgentPluginTheme>,
    configuration: Option<configuration::PluginConfiguration>,
    conversation_observations: Option<observations::ConversationObservations>,
    model_observations: Option<observations::ConversationObservations>,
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
    category: Option<String>,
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

const MARKETPLACE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// A daemon contract read back from an installed package.
struct InstalledPluginDaemon {
    plugin_id: String,
    root: PathBuf,
    capabilities: Vec<String>,
    daemon: AgentPluginDaemonSummary,
    executable: AgentPluginExecutable,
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
#[derive(Debug, Clone)]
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

const MAX_MARKETPLACE_DOWNLOAD_BYTES: usize = 50 * 1024 * 1024;
const MARKETPLACE_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

mod builtins;
use builtins::*;
pub use builtins::{
    builtin_agent_plugin_catalog, builtin_agent_plugins, builtin_command_enabled,
    builtin_message_owner, builtin_message_policy, builtin_plugin, builtin_plugin_for_command,
    builtin_plugin_for_command_name, builtin_plugin_for_tool, builtin_plugin_registry,
    builtin_tool_enabled, extend_advertised_tool_names, retain_enabled_commands,
};
pub mod configuration;
mod loader;
pub(crate) mod observations;
use loader::*;
pub use loader::{
    automation_hooks_from_installed_plugins, installed_plugin_message_policy,
    load_installed_plugins, read_plugin_asset,
};
mod paths;
pub(crate) use paths::is_plugin_name;
use paths::*;
mod extensions;
use extensions::*;
mod openai;
use openai::*;
mod presentation;
pub use presentation::{AgentPluginTheme, AgentPluginType};
mod manifest;
use manifest::*;
mod skills;
use skills::*;
mod process;
use process::*;
pub(crate) use process::{plugin_child_environment, plugin_hook_identity};
mod mcp;
use mcp::*;
mod installation;
mod local_sources;
pub use local_sources::{
    activate_local_plugin, forget_local_plugin_source, local_plugin_digest, local_plugin_sources,
    prepare_local_plugin, save_local_plugin_source, LocalPluginRefreshReport, LocalPluginSource,
    PreparedLocalPlugin,
};

pub fn inspect_plugin_source(source: &Path, data: &Path) -> AgentPluginSummary {
    loader::load_one(source, data).summary
}
use installation::*;
pub use installation::{install_plugin, install_plugin_with_progress, uninstall_plugin};
mod marketplaces;
#[cfg(test)]
use marketplaces::*;
pub use marketplaces::{
    discover_agent_plugin_marketplaces, install_marketplace_plugin,
    install_marketplace_plugin_with_progress,
};
mod launch;
pub(crate) use launch::executable_launch;
#[cfg(test)]
use launch::*;
pub use launch::{
    installed_plugin_command_specs, resolve_installed_plugin_command,
    resolve_installed_plugin_daemon, resolve_plugin_executable,
};
mod update_cache;
use update_cache::*;
mod release_index;
use release_index::*;
mod release_install;
pub(crate) use release_install::{install_repository_plugin, is_release_repository};
mod releases;
use releases::*;
mod updates;
#[cfg(test)]
use updates::*;
pub(crate) use updates::{activate_plugin_update, prepare_plugin_update};
pub use updates::{check_plugin_updates, update_plugin, update_plugin_with_timeout};
mod archives;
use archives::*;
mod sources;
use sources::*;

#[cfg(test)]
mod tests;

pub(crate) use paths::component_path;
