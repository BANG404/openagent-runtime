//! Kernel policy for every process an Agent Plugin package causes to run.
//!
//! Package content never decides its own permissions. Sandbox policy is
//! client-owned behavior, so portable manifests carry no permission field and a
//! plugin cannot widen its own grant by declaring one. A plugin process is
//! therefore either confined by a profile this module derived from the user's
//! session posture, or exempt with a recorded reason. There is no third state,
//! which is what makes an unconfined plugin process a decision rather than an
//! omission.

use crate::permissions::{
    FileSystemAccess, FileSystemPermissionEntry, FileSystemPermissionPath,
    ManagedFileSystemPermissions, NetworkAccess, PermissionProfile,
};
use crate::process_sandbox::SharedProcessSandbox;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Recorded when the user disabled managed confinement for every agent command.
pub const SESSION_PROFILE_DISABLED_REASON: &str =
    "the session permission profile is disabled for every agent command";

/// Suffixes that name a credential whichever service it belongs to.
const HOST_CREDENTIAL_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_ACCESS_KEY",
    "_API_TOKEN",
    "_ACCESS_TOKEN",
    "_SECRET_KEY",
];

/// Credential names no suffix rule catches.
const HOST_CREDENTIAL_NAMES: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SESSION_TOKEN",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
];

/// Namespaces that hold the host's own provider configuration.
const HOST_CREDENTIAL_PREFIXES: &[&str] = &["ANTHROPIC_", "OPENAI_", "OPENAGENT_"];

/// Host variables in a credential namespace that are contract, not state.
const RETAINED_HOST_NAMESPACE: &[&str] = &["OPENAGENT_HOME"];

fn is_host_credential(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    if RETAINED_HOST_NAMESPACE.contains(&key.as_str()) {
        return false;
    }
    HOST_CREDENTIAL_NAMES.contains(&key.as_str())
        || HOST_CREDENTIAL_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix))
        || HOST_CREDENTIAL_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Remove the host's credentials from a confined plugin child's environment.
///
/// A child inherits the environment of the process that starts it, and that
/// process holds the credentials the user configured for OpenAgent itself:
/// provider keys injected from the operating system's keychain, the desktop
/// runtime token, a harness token. A package the user installed was never
/// granted them, and an inherited credential is exactly the kind of access that
/// is spent without anyone noticing.
///
/// Only credential-shaped names are removed. Interpreters, package managers,
/// and language runtimes need `PATH`, `HOME`, `APPDATA`, and proxy settings, so
/// a whitelist would break the servers this is meant to keep working;
/// `OPENAGENT_HOME` stays because it is where a package's own state lives
/// rather than a secret. A key the command already declares is left alone: that
/// value came from the package's `mcp.json` or the user's configuration, not
/// from the host environment.
///
/// This is a narrow boundary, not a complete one. A managed profile grants the
/// host root read access by user choice, so a credential store on disk remains
/// readable; what is removed here is the ambient access that no file records.
fn remove_host_credentials(
    command: &mut Command,
    ambient: impl IntoIterator<Item = (OsString, OsString)>,
) {
    let declared = command
        .as_std()
        .get_envs()
        .map(|(key, _)| key.to_os_string())
        .collect::<Vec<_>>();
    for (key, _) in ambient {
        let Some(key) = key.to_str() else { continue };
        if !is_host_credential(key) || declared.iter().any(|declared| declared == key) {
            continue;
        }
        command.env_remove(key);
    }
}

/// Capability token a package uses to announce that its processes reach the
/// network.
///
/// The token carries no authority — the session profile owns the network tier —
/// but a package that declares it and then runs under a restricted profile has
/// asked for something it will not get, and the mismatch is reported when its
/// process starts rather than when a socket fails.
pub const DECLARED_NETWORK_CAPABILITY: &str = "network";

/// A plugin process confined by a profile the kernel derived from the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedPluginProcess {
    plugin_id: String,
    policy_root: PathBuf,
    data_root: PathBuf,
    temp_root: PathBuf,
    profile: PermissionProfile,
    declared_capabilities: Vec<String>,
}

impl ManagedPluginProcess {
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Root that relative `Workspace` permission entries resolve against. It is
    /// the active workspace when one exists, and the package root otherwise.
    pub fn policy_root(&self) -> &Path {
        &self.policy_root
    }

    /// `<OPENAGENT_HOME>/plugin-data/<plugin>`, the plugin's own writable state.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Scratch directory the confined child must create before it starts.
    pub fn temp_root(&self) -> &Path {
        &self.temp_root
    }

    pub fn profile(&self) -> &PermissionProfile {
        &self.profile
    }

    pub fn network_restricted(&self) -> bool {
        matches!(
            &self.profile,
            PermissionProfile::Managed {
                network: NetworkAccess::Restricted,
                ..
            }
        )
    }

    /// Diagnostic for a package whose declaration contradicts its policy.
    ///
    /// A package `capabilities` declaration is a signal, never an authorization:
    /// the session profile decides the network tier and nothing in the package
    /// can widen it. The signal is still worth reading, because a server that
    /// needs the network would otherwise fail at its first socket instead of at
    /// the declaration that announced the need. `None` means the declaration and
    /// the policy agree, which is the ordinary case.
    pub fn network_declaration_warning(&self) -> Option<String> {
        if !self.network_restricted() {
            return None;
        }
        if !self
            .declared_capabilities
            .iter()
            .any(|capability| capability.eq_ignore_ascii_case(DECLARED_NETWORK_CAPABILITY))
        {
            return None;
        }
        Some(format!(
            "plugin '{}' declares the '{DECLARED_NETWORK_CAPABILITY}' capability, but the session permission profile restricts network access for its processes; the declaration grants nothing",
            self.plugin_id
        ))
    }

    /// Environment a confined plugin child gets instead of the host's.
    ///
    /// Two things change. The host's own credentials are removed — see
    /// [`remove_host_credentials`]. And the child's scratch directory points
    /// inside its own data root: the managed backends bind no system temp
    /// directory and the only writable roots outside the workspace are
    /// deliberately narrow, so the temp contract is part of the confinement
    /// rather than an extra grant.
    ///
    /// Every backend learns this environment from the command itself, so it has
    /// to be applied while the command is still the caller's — before
    /// [`Self::confine_command`] hands it over. The Windows backend in
    /// particular serializes the command's environment into the wrapper
    /// invocation and starts the child from that copy, so a value set afterwards
    /// never reaches the child at all. The scratch redirect is not decoration
    /// there: the profile's `Tmpdir` write grant resolves from the child's own
    /// `TEMP`/`TMP`, so an unredirected child keeps the host temp directory as a
    /// writable root.
    pub fn apply_process_environment(&self, command: &mut Command) {
        remove_host_credentials(command, std::env::vars_os());
        let temp_root = self.temp_root.to_string_lossy().into_owned();
        for key in ["TMPDIR", "TEMP", "TMP"] {
            command.env(key, &temp_root);
        }
    }

    /// Prepare one plugin process under this policy.
    ///
    /// This is the single place a confined plugin process is built, so "the
    /// kernel prepared this process" is a property of the call rather than of
    /// each spawn site. The backend decides whether the profile is enforceable
    /// and fails closed, which keeps that decision in one place too.
    ///
    /// `cwd` is the confined process's own working directory; permission entries
    /// still resolve against `policy_root`. Callers apply their platform
    /// creation flags afterwards, because the backends replace the command.
    pub async fn confine_command(
        &self,
        mut command: Command,
        cwd: PathBuf,
        sandbox: &SharedProcessSandbox,
    ) -> Result<Command, String> {
        // A plugin process is never the launch that provisions a backend. The
        // restricted-network Windows tier installs an offline account and its
        // filters on first use, which can ask the user to approve elevation, so
        // an unprovisioned backend fails closed here instead. The gate sits
        // first because provisioning is a property of the host, not of this
        // launch: reporting it before the scratch root exists leaves nothing
        // behind and keeps the reason identical for every plugin.
        //
        // The ordinary terminal path deliberately does not pass through this
        // method — it is where a user's own command may complete that setup.
        if let PermissionProfile::Managed { network, .. } = &self.profile {
            if let Some(reason) = sandbox.pending_provisioning(*network) {
                return Err(format!(
                    "plugin '{}' cannot start a confined process: {reason}; provision it from an ordinary agent command, which may ask for elevation, and retry",
                    self.plugin_id
                ));
            }
        }
        // The managed backends bind no system temp directory, so the child's
        // scratch space is part of its confinement and must exist first.
        tokio::fs::create_dir_all(&self.temp_root)
            .await
            .map_err(|error| {
                format!(
                    "cannot create the plugin scratch directory '{}': {error}",
                    self.temp_root.display()
                )
            })?;
        // Before the backend, never after: see `apply_process_environment`.
        self.apply_process_environment(&mut command);
        let confined = crate::process_sandbox::prepare_managed_process(
            command,
            cwd,
            &self.profile,
            &self.policy_root,
            sandbox,
        )
        .await
        .map_err(|error| error.to_string())?;
        // Recorded after the backend accepted the process, so the diagnostic
        // describes a child that is really starting rather than a launch that
        // failed for the profile's own reason.
        if let Some(warning) = self.network_declaration_warning() {
            tracing::warn!(plugin = %self.plugin_id, "{warning}");
        }
        Ok(confined)
    }
}

/// The policy every plugin process launch must carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginProcessPolicy {
    /// The kernel confines the process to `ManagedPluginProcess`.
    Managed(ManagedPluginProcess),
    /// Deliberately unconfined. `reason` is a fixed product statement so the
    /// exemption is visible in diagnostics and asserted by tests.
    Unmanaged {
        plugin_id: String,
        reason: &'static str,
    },
}

impl PluginProcessPolicy {
    pub fn plugin_id(&self) -> &str {
        match self {
            Self::Managed(policy) => policy.plugin_id(),
            Self::Unmanaged { plugin_id, .. } => plugin_id,
        }
    }

    pub fn managed(&self) -> Option<&ManagedPluginProcess> {
        match self {
            Self::Managed(policy) => Some(policy),
            Self::Unmanaged { .. } => None,
        }
    }

    /// The recorded exemption reason, or `None` for a confined process.
    pub fn exemption_reason(&self) -> Option<&'static str> {
        match self {
            Self::Managed(_) => None,
            Self::Unmanaged { reason, .. } => Some(reason),
        }
    }

    /// Attach the package's declared capabilities for diagnostics.
    ///
    /// An exempt process keeps none: it has no resolved tier a declaration could
    /// contradict, and its exemption is already the recorded explanation.
    pub fn with_declared_capabilities(
        mut self,
        declared: impl IntoIterator<Item = String>,
    ) -> Self {
        if let Self::Managed(policy) = &mut self {
            policy.declared_capabilities = declared.into_iter().collect();
        }
        self
    }
}

/// Fixed product exemption for a reserved plugin identity, if any.
pub fn reserved_plugin_process_exemption(_plugin_id: &str) -> Option<&'static str> { None }

/// Resolve the policy applied to every process this plugin package starts.
///
/// The session profile is inherited rather than replaced: a user who confined
/// agent commands confined plugin commands too, and the one existing permission
/// setting stays the single knob. Two grants are added because plugin state
/// lives outside the workspace: the plugin's own data root becomes writable, and
/// its scratch directory moves inside that root. Nothing here can widen a
/// restricted network profile.
///
/// `plugin_root` anchors the policy only when no workspace is active. A package
/// is immutable — package containment depends on it — so in that case the
/// inherited workspace write grant is downgraded to read.
pub fn resolve_plugin_process_policy(
    session: &PermissionProfile,
    plugin_id: &str,
    plugin_root: &Path,
    plugin_data_root: &Path,
    active_workspace: Option<&Path>,
) -> PluginProcessPolicy {
    let PermissionProfile::Managed {
        file_system,
        network,
    } = session
    else {
        return PluginProcessPolicy::Unmanaged {
            plugin_id: plugin_id.to_string(),
            reason: SESSION_PROFILE_DISABLED_REASON,
        };
    };

    let has_active_workspace = active_workspace.is_some();
    let mut entries = file_system
        .entries
        .iter()
        .map(|entry| confined_entry(entry, has_active_workspace))
        .collect::<Vec<_>>();
    if !entries.iter().any(|entry| {
        entry.access == FileSystemAccess::Write
            && matches!(&entry.path, FileSystemPermissionPath::Absolute { path }
                if Path::new(path) == plugin_data_root)
    }) {
        entries.push(FileSystemPermissionEntry::new(
            FileSystemPermissionPath::absolute(plugin_data_root.to_string_lossy()),
            FileSystemAccess::Write,
        ));
    }

    PluginProcessPolicy::Managed(ManagedPluginProcess {
        plugin_id: plugin_id.to_string(),
        policy_root: active_workspace.unwrap_or(plugin_root).to_path_buf(),
        data_root: plugin_data_root.to_path_buf(),
        temp_root: plugin_data_root.join("tmp"),
        profile: PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions { entries },
            network: *network,
        },
        // The resolution never reads declarations; callers attach them
        // afterwards through `with_declared_capabilities` so the two facts stay
        // separable.
        declared_capabilities: Vec::new(),
    })
}

fn confined_entry(
    entry: &FileSystemPermissionEntry,
    has_active_workspace: bool,
) -> FileSystemPermissionEntry {
    if has_active_workspace || !matches!(&entry.path, FileSystemPermissionPath::Workspace { .. }) {
        return entry.clone();
    }
    FileSystemPermissionEntry::new(
        entry.path.clone(),
        match entry.access {
            FileSystemAccess::Write => FileSystemAccess::Read,
            access => access,
        },
    )
}

/// The plugin identity a trusted package walk established for one process.
///
/// Resolution is deliberately deferred to the launch. The session profile and
/// the active workspace are both launch-time facts, and a policy frozen when
/// the packages were assembled would keep granting writes to whatever workspace
/// happened to be open then. Carrying the identity instead keeps a spawn site
/// unable to start a plugin process without asking for its policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginProcessIdentity {
    plugin_id: String,
    package_root: PathBuf,
    data_root: PathBuf,
    declared_capabilities: Vec<String>,
}

impl PluginProcessIdentity {
    pub fn new(plugin_id: String, package_root: PathBuf, data_root: PathBuf) -> Self {
        Self {
            plugin_id,
            package_root,
            data_root,
            declared_capabilities: Vec::new(),
        }
    }

    /// Carry the package's own `capabilities` declarations into the resolution.
    ///
    /// They are diagnostics input only: the resolved policy never reads them, so
    /// a declaration can explain a failure but never avoid one.
    pub fn with_declared_capabilities(
        mut self,
        declared: impl IntoIterator<Item = String>,
    ) -> Self {
        self.declared_capabilities = declared.into_iter().collect();
        self
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Canonicalized package root established by the trusted loader.
    pub fn package_root(&self) -> &Path {
        &self.package_root
    }

    /// `<OPENAGENT_HOME>/plugin-data/<plugin>`, the plugin's own writable state.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn resolve_policy(
        &self,
        session: &PermissionProfile,
        active_workspace: Option<&Path>,
    ) -> PluginProcessPolicy {
        resolve_plugin_process_policy(
            session,
            &self.plugin_id,
            &self.package_root,
            &self.data_root,
            active_workspace,
        )
        .with_declared_capabilities(self.declared_capabilities.iter().cloned())
    }
}

/// Launch-time facts a spawn site must have before it may start a plugin process.
///
/// The policy is deliberately not derivable from package data alone: the session
/// posture and the active workspace exist only in the running session. Requiring
/// this value at the spawn site is what makes "every plugin process carries a
/// kernel-resolved policy" a property of the call, not of the implementer.
#[derive(Clone)]
pub struct PluginProcessLaunch {
    session: PermissionProfile,
    active_workspace: Option<PathBuf>,
    sandbox: Option<SharedProcessSandbox>,
    plugin_bridge: Option<crate::plugin_bridge::PluginBridgeConfig>,
    host_access_plugins: std::collections::BTreeSet<String>,
}

impl PluginProcessLaunch {
    pub fn new(
        session: PermissionProfile,
        active_workspace: Option<PathBuf>,
        sandbox: Option<SharedProcessSandbox>,
    ) -> Self {
        Self {
            session,
            active_workspace,
            sandbox,
            plugin_bridge: None,
            host_access_plugins: std::collections::BTreeSet::new(),
        }
    }

    pub fn plugin_bridge(
        mut self,
        bridge: Option<crate::plugin_bridge::PluginBridgeConfig>,
    ) -> Self {
        self.plugin_bridge = bridge;
        self
    }

    pub fn plugin_bridge_config(&self) -> Option<&crate::plugin_bridge::PluginBridgeConfig> {
        self.plugin_bridge.as_ref()
    }

    /// Authorizations explicitly granted by the user for plugin processes that
    /// need the real desktop environment. This is a per-plugin grant; package
    /// declarations can request it but cannot create it.
    pub fn with_host_access_plugins(
        mut self,
        plugins: impl IntoIterator<Item = String>,
    ) -> Self {
        self.host_access_plugins = plugins.into_iter().collect();
        self
    }

    pub fn sandbox(&self) -> Option<&SharedProcessSandbox> {
        self.sandbox.as_ref()
    }

    pub fn resolve(&self, identity: &PluginProcessIdentity) -> PluginProcessPolicy {
        if self.host_access_plugins.contains(identity.plugin_id()) {
            return PluginProcessPolicy::Unmanaged {
                plugin_id: identity.plugin_id().to_string(),
                reason: "the user explicitly authorized this plugin to use the real computer environment",
            };
        }
        identity.resolve_policy(&self.session, self.active_workspace.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_host_credential, remove_host_credentials, reserved_plugin_process_exemption,
        resolve_plugin_process_policy, ManagedPluginProcess, PluginProcessIdentity,
        PluginProcessLaunch, PluginProcessPolicy, SESSION_PROFILE_DISABLED_REASON,
    };
    use crate::permissions::{
        FileSystemAccess, FileSystemPermissionEntry, FileSystemPermissionPath,
        ManagedFileSystemPermissions, NetworkAccess, PermissionProfile,
    };
    use crate::process_sandbox::resolve_managed_file_system_policy;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;
    use tokio::process::Command;

    fn managed(policy: PluginProcessPolicy) -> ManagedPluginProcess {
        match policy {
            PluginProcessPolicy::Managed(policy) => policy,
            PluginProcessPolicy::Unmanaged { reason, .. } => {
                panic!("expected a confined policy, got exemption: {reason}")
            }
        }
    }

    fn entries(policy: &ManagedPluginProcess) -> &[FileSystemPermissionEntry] {
        let PermissionProfile::Managed { file_system, .. } = policy.profile() else {
            panic!("a confined policy must have a managed profile");
        };
        &file_system.entries
    }

    fn write_roots(policy: &ManagedPluginProcess) -> Vec<&Path> {
        entries(policy)
            .iter()
            .filter(|entry| entry.access == FileSystemAccess::Write)
            .filter_map(|entry| match &entry.path {
                FileSystemPermissionPath::Absolute { path } => Some(Path::new(path)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_session_workspace_grant_survives_with_a_workspace_active() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let data = temp.path().join("plugin-data").join("example");

        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &temp.path().join("plugins").join("example"),
            &data,
            Some(&workspace),
        ));

        assert_eq!(policy.policy_root(), workspace);
        assert!(policy.network_restricted());
        assert_eq!(write_roots(&policy), vec![data.as_path()]);
        assert!(entries(&policy).iter().any(|entry| matches!(
            &entry.path,
            FileSystemPermissionPath::Workspace { subpath: None }
        ) && entry.access == FileSystemAccess::Write));
        assert_eq!(policy.temp_root, data.join("tmp"));
    }

    #[test]
    fn without_a_workspace_the_package_root_is_read_only() {
        let temp = tempdir().unwrap();
        let plugin_root = temp.path().join("plugins").join("example");
        std::fs::create_dir_all(&plugin_root).unwrap();
        let data = temp.path().join("plugin-data").join("example");

        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &plugin_root,
            &data,
            None,
        ));

        assert_eq!(policy.policy_root(), plugin_root.as_path());
        assert_eq!(
            write_roots(&policy),
            vec![data.as_path()],
            "a package must stay immutable when it anchors the policy"
        );
        assert!(entries(&policy).iter().all(|entry| {
            !matches!(&entry.path, FileSystemPermissionPath::Workspace { .. })
                || entry.access == FileSystemAccess::Read
        }));
    }

    #[test]
    fn an_existing_plugin_data_write_grant_is_not_duplicated() {
        let temp = tempdir().unwrap();
        let data = temp.path().join("plugin-data").join("example");
        let session = PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions {
                entries: vec![
                    FileSystemPermissionEntry::new(
                        FileSystemPermissionPath::workspace(),
                        FileSystemAccess::Write,
                    ),
                    FileSystemPermissionEntry::new(
                        FileSystemPermissionPath::absolute(data.to_string_lossy()),
                        FileSystemAccess::Write,
                    ),
                ],
            },
            network: NetworkAccess::Enabled,
        };

        let policy = managed(resolve_plugin_process_policy(
            &session,
            "example",
            &temp.path().join("plugins").join("example"),
            &data,
            Some(temp.path()),
        ));

        assert_eq!(write_roots(&policy), vec![data.as_path()]);
        assert!(!policy.network_restricted());
    }

    #[test]
    fn a_disabled_session_profile_is_a_recorded_exemption() {
        let temp = tempdir().unwrap();
        let policy = resolve_plugin_process_policy(
            &PermissionProfile::disabled(),
            "example",
            temp.path(),
            temp.path(),
            Some(temp.path()),
        );

        assert_eq!(policy.managed(), None);
        assert_eq!(
            policy.exemption_reason(),
            Some(SESSION_PROFILE_DISABLED_REASON)
        );
        assert_eq!(policy.plugin_id(), "example");
    }

    #[test]
    fn the_reserved_topology_uses_the_standard_managed_policy() {
        assert_eq!(reserved_plugin_process_exemption("example"), None);

        let temp = tempdir().unwrap();
        let policy = resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "cua-driver",
            temp.path(),
            temp.path(),
            Some(temp.path()),
        );
        assert!(policy.managed().is_some());
        assert_eq!(policy.exemption_reason(), None);
    }

    #[test]
    fn host_access_requires_an_explicit_per_plugin_grant() {
        let temp = tempdir().unwrap();
        let identity = PluginProcessIdentity::new(
            "desktop-plugin".to_string(),
            temp.path().join("plugins").join("desktop-plugin"),
            temp.path().join("plugin-data").join("desktop-plugin"),
        );
        let launch = PluginProcessLaunch::new(
            PermissionProfile::workspace_write(),
            Some(temp.path().to_path_buf()),
            None,
        );
        assert!(launch.resolve(&identity).managed().is_some());
        assert!(launch
            .with_host_access_plugins(["desktop-plugin".to_string()])
            .resolve(&identity)
            .managed()
            .is_none());
    }

    #[test]
    fn a_declared_network_capability_under_a_restricted_profile_is_reported() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let identity = PluginProcessIdentity::new(
            "example".to_string(),
            temp.path().join("plugins").join("example"),
            temp.path().join("plugin-data").join("example"),
        )
        .with_declared_capabilities(["network".to_string()]);
        let launch =
            PluginProcessLaunch::new(PermissionProfile::workspace_write(), Some(workspace), None);

        let policy = managed(launch.resolve(&identity));
        let warning = policy
            .network_declaration_warning()
            .expect("a declaration the profile cannot honour must be reported");

        assert!(warning.contains("example"));
        assert!(warning.contains("network"));
        // The report is the whole effect: the declaration is not an input to the
        // resolution, so the restricted tier the session chose still stands.
        assert!(policy.network_restricted());
        let PermissionProfile::Managed { network, .. } = policy.profile() else {
            panic!("a confined policy must have a managed profile");
        };
        assert_eq!(*network, NetworkAccess::Restricted);
    }

    #[test]
    fn a_declared_network_capability_matching_the_profile_is_not_reported() {
        let temp = tempdir().unwrap();
        let identity = PluginProcessIdentity::new(
            "example".to_string(),
            temp.path().join("plugins").join("example"),
            temp.path().join("plugin-data").join("example"),
        )
        .with_declared_capabilities(["sidebar".to_string(), "Network".to_string()]);
        let session = PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions {
                entries: vec![FileSystemPermissionEntry::new(
                    FileSystemPermissionPath::workspace(),
                    FileSystemAccess::Write,
                )],
            },
            network: NetworkAccess::Enabled,
        };

        let policy = managed(PluginProcessLaunch::new(session, None, None).resolve(&identity));

        assert!(!policy.network_restricted());
        assert_eq!(policy.network_declaration_warning(), None);
    }

    #[test]
    fn an_exempt_process_reports_no_declaration_mismatch() {
        let temp = tempdir().unwrap();
        let identity = PluginProcessIdentity::new(
            "cua-driver".to_string(),
            temp.path().join("plugins").join("cua-driver"),
            temp.path().join("plugin-data").join("cua-driver"),
        )
        .with_declared_capabilities(["network".to_string()]);

        let policy = PluginProcessLaunch::new(
            PermissionProfile::workspace_write(),
            Some(temp.path().to_path_buf()),
            None,
        )
        .resolve(&identity);

        assert!(policy.managed().is_some());
        assert_eq!(policy.exemption_reason(), None);
    }

    #[tokio::test]
    async fn an_escaping_workspace_subpath_is_rejected_by_the_shared_resolver() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let session = PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions {
                entries: vec![FileSystemPermissionEntry::new(
                    FileSystemPermissionPath::workspace_subpath("../outside"),
                    FileSystemAccess::Write,
                )],
            },
            network: NetworkAccess::Restricted,
        };

        let policy = managed(resolve_plugin_process_policy(
            &session,
            "example",
            &temp.path().join("plugins").join("example"),
            &temp.path().join("plugin-data").join("example"),
            Some(&workspace),
        ));
        let PermissionProfile::Managed {
            file_system,
            network,
        } = policy.profile()
        else {
            panic!("a confined policy must have a managed profile");
        };

        let error = resolve_managed_file_system_policy(file_system, policy.policy_root(), *network)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("cannot contain '..'"));
    }

    #[test]
    fn a_carried_identity_resolves_against_the_launch_time_session() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let other_workspace = temp.path().join("other-workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&other_workspace).unwrap();
        let data = temp.path().join("plugin-data").join("example");
        let identity = PluginProcessIdentity::new(
            "example".to_string(),
            temp.path().join("plugins").join("example"),
            data.clone(),
        );

        let policy = managed(identity.resolve_policy(
            &PermissionProfile::workspace_write(),
            Some(&other_workspace),
        ));

        assert_eq!(identity.plugin_id(), "example");
        assert_eq!(policy.plugin_id(), "example");
        assert_eq!(policy.data_root(), data.as_path());
        assert_eq!(
            policy.policy_root(),
            other_workspace.as_path(),
            "the identity must follow the workspace active at launch, not the one at assembly"
        );
        assert_eq!(
            managed(identity.resolve_policy(&PermissionProfile::workspace_write(), None))
                .policy_root(),
            identity.package_root(),
        );
    }

    /// A backend that records what it was asked to prepare.
    struct RecordingSandbox {
        restricted_network: bool,
        /// The reason this backend reports while it is unprovisioned, or `None`
        /// when it is ready to start a managed process.
        provisioning: Option<&'static str>,
        asked_about: std::sync::Mutex<Option<NetworkAccess>>,
        seen: std::sync::Mutex<Option<(PathBuf, PathBuf)>>,
        /// The environment of the command as this backend received it. A backend
        /// reads that environment while it prepares — the Windows one copies it
        /// into the wrapper invocation — so this is what decides the child's
        /// environment, not what the caller holds afterwards.
        seen_environment: std::sync::Mutex<Option<Vec<(String, Option<String>)>>>,
    }

    impl RecordingSandbox {
        fn ready(restricted_network: bool) -> Self {
            Self {
                restricted_network,
                provisioning: None,
                asked_about: std::sync::Mutex::new(None),
                seen: std::sync::Mutex::new(None),
                seen_environment: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::process_sandbox::ProcessSandbox for RecordingSandbox {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn capabilities(&self) -> crate::process_sandbox::ProcessSandboxCapabilities {
            crate::process_sandbox::ProcessSandboxCapabilities {
                managed_file_system: true,
                restricted_network: self.restricted_network,
            }
        }

        fn pending_provisioning(&self, network: NetworkAccess) -> Option<String> {
            *self.asked_about.lock().unwrap() = Some(network);
            self.provisioning.map(str::to_string)
        }

        async fn prepare(
            &self,
            request: crate::process_sandbox::ProcessSandboxRequest,
        ) -> Result<tokio::process::Command, crate::process_sandbox::ProcessSandboxError> {
            *self.seen.lock().unwrap() =
                Some((request.cwd.clone(), request.policy.workspace_root.clone()));
            *self.seen_environment.lock().unwrap() = Some(environment(&request.command));
            Ok(tokio::process::Command::new("plugin"))
        }
    }

    fn environment(command: &Command) -> Vec<(String, Option<String>)> {
        command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn confining_a_command_prepares_the_scratch_root_inside_the_plugin_data_grant() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let data = temp.path().join("plugin-data").join("example");
        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &temp.path().join("plugins").join("example"),
            &data,
            Some(&workspace),
        ));
        let recorder = std::sync::Arc::new(RecordingSandbox::ready(true));
        let sandbox: crate::process_sandbox::SharedProcessSandbox = recorder.clone();

        policy
            .confine_command(Command::new("plugin"), workspace.clone(), &sandbox)
            .await
            .expect("a supported profile must confine the command");

        assert!(
            policy.temp_root().is_dir(),
            "the child's scratch directory must exist before it starts"
        );
        assert!(
            write_roots(&policy)
                .iter()
                .any(|root| policy.temp_root().starts_with(root)),
            "the child's scratch directory must live inside a root the policy grants write access to"
        );
        let (cwd, workspace_root) = recorder.seen.lock().unwrap().clone().unwrap();
        assert_eq!(
            cwd, workspace,
            "the confined command runs in the working directory its launch supplied"
        );
        assert_eq!(
            std::fs::canonicalize(workspace_root).unwrap(),
            std::fs::canonicalize(&workspace).unwrap(),
            "permission entries resolve against the canonical workspace root"
        );
    }

    #[tokio::test]
    async fn the_backend_receives_the_plugin_environment_not_the_host_s() {
        // A backend reads the command's environment while it prepares, and the
        // Windows backend copies it into the wrapper invocation, so the plugin
        // environment has to be on the command the backend is handed. Applied any
        // later, the child keeps the host's environment: its credentials, and a
        // temp directory that is also the root the profile's `Tmpdir` grant
        // resolves to.
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let data = temp.path().join("plugin-data").join("example");
        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &temp.path().join("plugins").join("example"),
            &data,
            Some(&workspace),
        ));
        let recorder = std::sync::Arc::new(RecordingSandbox::ready(true));
        let sandbox: crate::process_sandbox::SharedProcessSandbox = recorder.clone();

        policy
            .confine_command(Command::new("plugin"), workspace, &sandbox)
            .await
            .expect("a supported profile must confine the command");

        let seen = recorder.seen_environment.lock().unwrap().clone().unwrap();
        let value = |key: &str| {
            seen.iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, value)| value.clone())
        };
        let temp_root = policy.temp_root().to_string_lossy().into_owned();
        for key in ["TMPDIR", "TEMP", "TMP"] {
            assert_eq!(
                value(key).as_deref(),
                Some(temp_root.as_str()),
                "{key} must already point inside the plugin's own data root when the backend \
                 prepares the command"
            );
        }
        // Which credentials this machine's host holds is not fixed, so the
        // invariant is checked over whatever the backend was given: no
        // credential-shaped name may reach it with a value.
        for (name, value) in &seen {
            if is_host_credential(name) {
                assert!(
                    value.is_none(),
                    "'{name}' must reach the backend as an explicit removal, not with a value"
                );
            }
        }
    }

    #[test]
    fn the_credential_set_excludes_what_a_plugin_child_must_keep() {
        for key in [
            "OPENAI_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "GOOGLE_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "CI_DEPLOY_ACCESS_TOKEN",
            "OPENAGENT_HARNESS_TOKEN",
            "OPENAGENT_DESKTOP_RUNTIME_TOKEN",
            "openagent_logs_ingest_token",
        ] {
            assert!(
                is_host_credential(key),
                "{key} must not reach a plugin child"
            );
        }

        for key in [
            "PATH",
            "HOME",
            "APPDATA",
            "HTTPS_PROXY",
            "NODE_OPTIONS",
            "AWS_REGION",
            "AWS_PROFILE",
            "OPENAGENT_HOME",
            "PLUGIN_ROOT",
            "PLUGIN_DATA",
            "TERM",
        ] {
            assert!(!is_host_credential(key), "{key} must reach a plugin child");
        }
    }

    #[test]
    fn ambient_credentials_are_removed_but_declared_values_survive() {
        let mut command = Command::new("plugin");
        command.env("PLUGIN_DATA", "/data/example");
        command.env("SERVICE_API_KEY", "declared-by-the-package");

        remove_host_credentials(
            &mut command,
            [
                ("PATH", "/usr/bin"),
                ("OPENAI_API_KEY", "sk-host"),
                ("OPENAGENT_HARNESS_TOKEN", "host-token"),
                ("SERVICE_API_KEY", "host-value-that-must-not-win"),
            ]
            .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        );

        // A removed variable is recorded as an explicit `None`, which is what
        // every platform backend reads as "this child does not have it"; the
        // key is never simply absent from the command.
        let child_environment = environment(&command);
        assert!(child_environment.iter().any(|(key, value)| {
            key == "SERVICE_API_KEY" && value.as_deref() == Some("declared-by-the-package")
        }));
        for key in ["OPENAI_API_KEY", "OPENAGENT_HARNESS_TOKEN"] {
            assert!(
                child_environment
                    .iter()
                    .any(|(name, value)| name == key && value.is_none()),
                "{key} must be explicitly removed from the child environment"
            );
        }
    }

    #[tokio::test]
    async fn confining_a_command_fails_closed_when_the_backend_cannot_enforce_the_profile() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &temp.path().join("plugins").join("example"),
            &temp.path().join("plugin-data").join("example"),
            Some(&workspace),
        ));
        let recorder = std::sync::Arc::new(RecordingSandbox::ready(false));
        let sandbox: crate::process_sandbox::SharedProcessSandbox = recorder.clone();

        let error = policy
            .confine_command(Command::new("plugin"), workspace, &sandbox)
            .await
            .map(|_| ())
            .expect_err("an unenforceable profile must not prepare a confined command");

        assert!(error.contains("restricted network"), "{error}");
        assert!(recorder.seen.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn confining_a_command_fails_closed_while_the_backend_is_unprovisioned() {
        // The restricted-network Windows tier installs its account and filters on
        // first use, which can ask the user to approve elevation. A plugin process
        // must never be that launch, so an unready backend is refused here: before
        // the scratch root is created and before the backend prepares anything.
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &temp.path().join("plugins").join("example"),
            &temp.path().join("plugin-data").join("example"),
            Some(&workspace),
        ));
        let recorder = std::sync::Arc::new(RecordingSandbox {
            restricted_network: true,
            provisioning: Some("no setup marker exists yet"),
            asked_about: std::sync::Mutex::new(None),
            seen: std::sync::Mutex::new(None),
            seen_environment: std::sync::Mutex::new(None),
        });
        let sandbox: crate::process_sandbox::SharedProcessSandbox = recorder.clone();

        let error = policy
            .confine_command(Command::new("plugin"), workspace, &sandbox)
            .await
            .map(|_| ())
            .expect_err("an unprovisioned backend must not prepare a confined command");

        assert!(error.contains("plugin 'example'"), "{error}");
        assert!(error.contains("no setup marker exists yet"), "{error}");
        assert!(
            error.contains("ordinary agent command"),
            "the diagnostic must name the launch that may provision: {error}"
        );
        assert!(recorder.seen.lock().unwrap().is_none());
        assert!(
            !policy.temp_root().exists(),
            "the refusal must not leave the plugin's scratch root behind"
        );
    }

    #[tokio::test]
    async fn the_gate_asks_the_backend_about_the_resolved_network_tier() {
        // The tier is the resolved profile's, not the package's declaration, and a
        // backend that is ready for it must not be refused. `workspace_write()`
        // resolves to the restricted tier, which is the one that provisions.
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let policy = managed(resolve_plugin_process_policy(
            &PermissionProfile::workspace_write(),
            "example",
            &temp.path().join("plugins").join("example"),
            &temp.path().join("plugin-data").join("example"),
            Some(&workspace),
        ));
        let recorder = std::sync::Arc::new(RecordingSandbox::ready(true));
        let sandbox: crate::process_sandbox::SharedProcessSandbox = recorder.clone();

        policy
            .confine_command(Command::new("plugin"), workspace, &sandbox)
            .await
            .expect("a provisioned backend must confine the command");

        assert_eq!(
            *recorder.asked_about.lock().unwrap(),
            Some(NetworkAccess::Restricted),
            "the gate must ask about the tier the profile resolved to"
        );
        assert!(recorder.seen.lock().unwrap().is_some());
    }
}
