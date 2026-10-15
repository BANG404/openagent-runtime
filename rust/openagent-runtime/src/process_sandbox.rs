//! Host-process sandbox contract shared by foreground and background terminal tools.
//!
//! Platform backends receive canonical filesystem rules and must either prepare
//! a command that enforces them or return an error. The runtime never treats an
//! approval as permission to relax this policy.

use crate::permissions::{
    FileSystemAccess, FileSystemPermissionEntry, FileSystemPermissionPath,
    ManagedFileSystemPermissions, NetworkAccess, PermissionProfile, PROTECTED_METADATA_PATH_NAMES,
};
use async_trait::async_trait;
use std::ffi::OsString;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::process::Command;

mod helper;
#[path = "process_sandbox/native.rs"]
mod native;
pub use helper::run_native_process_sandbox_helper_if_requested;

pub use native::NativeProcessSandbox;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessSandboxCapabilities {
    pub managed_file_system: bool,
    pub restricted_network: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSandboxPathRule {
    pub root: PathBuf,
    pub access: FileSystemAccess,
    pub host_root: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedProcessSandboxPolicy {
    pub workspace_root: PathBuf,
    pub file_system: Vec<ProcessSandboxPathRule>,
    pub network: NetworkAccess,
}

pub struct ProcessSandboxRequest {
    pub command: Command,
    pub cwd: PathBuf,
    pub policy: ManagedProcessSandboxPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSandboxError {
    message: String,
}

impl ProcessSandboxError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ProcessSandboxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProcessSandboxError {}

#[async_trait]
pub trait ProcessSandbox: Send + Sync + 'static {
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> ProcessSandboxCapabilities;

    /// Why this backend cannot start a managed process under `network` until
    /// the host provisions it, or `None` when it can start one now.
    ///
    /// A backend that answers `Some` is not incapable, it is unready: preparing
    /// the process would begin first-time setup, and setup is exactly the step
    /// that may need the user to approve an elevation prompt. A caller decides
    /// whether asking is acceptable for its launch, so this is a separate
    /// question from [`Self::capabilities`] and a separate method from
    /// [`Self::prepare`], which reports unenforceable profiles.
    ///
    /// The default is `None` because provisioning is a Windows sandbox concern:
    /// the Unix backends derive everything they need from the host's own
    /// executable at spawn time.
    fn pending_provisioning(&self, network: NetworkAccess) -> Option<String> {
        let _ = network;
        None
    }

    async fn prepare(&self, request: ProcessSandboxRequest)
        -> Result<Command, ProcessSandboxError>;
}

pub type SharedProcessSandbox = Arc<dyn ProcessSandbox>;

/// Why the backend cannot enforce this profile, or `None` when it can.
pub(crate) fn unsupported_profile_reason(
    permission_profile: &PermissionProfile,
    sandbox_name: &str,
    capabilities: ProcessSandboxCapabilities,
) -> Option<String> {
    let PermissionProfile::Managed { network, .. } = permission_profile else {
        return None;
    };
    if !capabilities.managed_file_system {
        return Some(format!(
            "Process sandbox '{sandbox_name}' cannot enforce managed filesystem permissions"
        ));
    }
    if *network == NetworkAccess::Restricted && !capabilities.restricted_network {
        return Some(format!(
            "Process sandbox '{sandbox_name}' cannot enforce restricted network access"
        ));
    }
    None
}

pub(crate) async fn prepare_managed_process(
    command: Command,
    cwd: PathBuf,
    permission_profile: &PermissionProfile,
    workspace_root: &Path,
    sandbox: &SharedProcessSandbox,
) -> Result<Command, ProcessSandboxError> {
    let PermissionProfile::Managed {
        file_system,
        network,
    } = permission_profile
    else {
        return Ok(command);
    };

    if let Some(message) =
        unsupported_profile_reason(permission_profile, sandbox.name(), sandbox.capabilities())
    {
        return Err(ProcessSandboxError::new(message));
    }

    let policy = resolve_managed_file_system_policy(file_system, workspace_root, *network).await?;
    sandbox
        .prepare(ProcessSandboxRequest {
            command,
            cwd,
            policy,
        })
        .await
}

pub(crate) async fn resolve_managed_file_system_policy(
    file_system: &ManagedFileSystemPermissions,
    workspace_root: &Path,
    network: NetworkAccess,
) -> Result<ManagedProcessSandboxPolicy, ProcessSandboxError> {
    let canonical_workspace = fs::canonicalize(workspace_root).await.map_err(|error| {
        ProcessSandboxError::new(format!(
            "Cannot resolve process-sandbox workspace root '{}': {error}",
            workspace_root.display()
        ))
    })?;
    let mut rules =
        Vec::with_capacity(file_system.entries.len() * (PROTECTED_METADATA_PATH_NAMES.len() + 1));
    for entry in &file_system.entries {
        rules.push(ProcessSandboxPathRule {
            root: resolve_permission_root(entry, workspace_root, &canonical_workspace).await?,
            access: entry.access,
            host_root: matches!(&entry.path, FileSystemPermissionPath::HostRoot),
        });
    }
    let writable_roots = rules
        .iter()
        .filter(|rule| rule.access == FileSystemAccess::Write)
        .map(|rule| rule.root.clone())
        .collect::<Vec<_>>();
    for writable_root in writable_roots {
        for name in PROTECTED_METADATA_PATH_NAMES {
            rules.push(ProcessSandboxPathRule {
                root: writable_root.join(name),
                access: FileSystemAccess::Read,
                host_root: false,
            });
        }
    }
    Ok(ManagedProcessSandboxPolicy {
        workspace_root: canonical_workspace,
        file_system: rules,
        network,
    })
}

async fn resolve_permission_root(
    entry: &FileSystemPermissionEntry,
    workspace_root: &Path,
    canonical_workspace: &Path,
) -> Result<PathBuf, ProcessSandboxError> {
    let unresolved = match &entry.path {
        FileSystemPermissionPath::HostRoot => {
            return canonical_workspace
                .ancestors()
                .last()
                .filter(|root| !root.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    ProcessSandboxError::new(format!(
                        "Cannot determine host root for workspace '{}'",
                        canonical_workspace.display()
                    ))
                });
        }
        FileSystemPermissionPath::Workspace { subpath: None } => {
            return Ok(canonical_workspace.to_path_buf());
        }
        FileSystemPermissionPath::Workspace {
            subpath: Some(subpath),
        } => {
            let relative = Path::new(subpath);
            if relative.is_absolute()
                || relative.components().any(|component| {
                    matches!(
                        component,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                return Err(ProcessSandboxError::new(format!(
                    "Workspace permission subpath must be relative and cannot contain '..': {subpath}"
                )));
            }
            workspace_root.join(relative)
        }
        FileSystemPermissionPath::Absolute { path } => {
            let resolved = crate::wsl::resolve_input_path(workspace_root, path);
            if !resolved.is_absolute() {
                return Err(ProcessSandboxError::new(format!(
                    "Absolute filesystem permission path is not absolute: {path}"
                )));
            }
            resolved
        }
    };

    canonicalize_with_missing_suffix(&unresolved)
        .await
        .map_err(|error| {
            ProcessSandboxError::new(format!(
                "Cannot resolve filesystem permission root '{}': {error}",
                unresolved.display()
            ))
        })
}

pub(crate) async fn canonicalize_with_missing_suffix(path: &Path) -> std::io::Result<PathBuf> {
    let mut ancestor = path;
    let mut suffix = Vec::<OsString>::new();

    loop {
        match fs::canonicalize(ancestor).await {
            Ok(mut canonical) => {
                for component in suffix.iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = ancestor.file_name() else {
                    return Err(error);
                };
                suffix.push(name.to_os_string());
                let Some(parent) = ancestor.parent() else {
                    return Err(error);
                };
                ancestor = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        prepare_managed_process, resolve_managed_file_system_policy, ProcessSandbox,
        ProcessSandboxCapabilities, ProcessSandboxError, ProcessSandboxRequest,
    };
    use crate::permissions::{
        FileSystemAccess, FileSystemPermissionEntry, FileSystemPermissionPath,
        ManagedFileSystemPermissions, NetworkAccess, PermissionProfile,
    };
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::process::Command;

    struct RecordingSandbox {
        capabilities: ProcessSandboxCapabilities,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ProcessSandbox for RecordingSandbox {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn capabilities(&self) -> ProcessSandboxCapabilities {
            self.capabilities
        }

        async fn prepare(
            &self,
            request: ProcessSandboxRequest,
        ) -> Result<Command, ProcessSandboxError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert!(request.policy.workspace_root.is_absolute());
            assert!(request.policy.file_system[0].root.is_absolute());
            Ok(request.command)
        }
    }

    fn command() -> Command {
        if cfg!(windows) {
            Command::new("cmd")
        } else {
            Command::new("sh")
        }
    }

    #[tokio::test]
    async fn managed_profiles_are_resolved_before_the_backend_runs() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let sandbox = Arc::new(RecordingSandbox {
            capabilities: ProcessSandboxCapabilities {
                managed_file_system: true,
                restricted_network: true,
            },
            calls: AtomicUsize::new(0),
        });
        let profile = PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions {
                entries: vec![FileSystemPermissionEntry::new(
                    FileSystemPermissionPath::workspace_subpath("generated"),
                    FileSystemAccess::Write,
                )],
            },
            network: NetworkAccess::Restricted,
        };

        prepare_managed_process(
            command(),
            workspace.clone(),
            &profile,
            &workspace,
            &(sandbox.clone() as Arc<dyn ProcessSandbox>),
        )
        .await
        .unwrap();

        assert_eq!(sandbox.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn missing_network_enforcement_fails_before_launch_preparation() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let sandbox = Arc::new(RecordingSandbox {
            capabilities: ProcessSandboxCapabilities {
                managed_file_system: true,
                restricted_network: false,
            },
            calls: AtomicUsize::new(0),
        });

        let error = prepare_managed_process(
            command(),
            workspace.clone(),
            &PermissionProfile::read_only(),
            &workspace,
            &(sandbox.clone() as Arc<dyn ProcessSandbox>),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("restricted network"));
        assert_eq!(sandbox.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unmanaged_profiles_do_not_invoke_the_backend() {
        let temp = tempdir().unwrap();
        let sandbox = Arc::new(RecordingSandbox {
            capabilities: ProcessSandboxCapabilities::default(),
            calls: AtomicUsize::new(0),
        });

        prepare_managed_process(
            command(),
            temp.path().to_path_buf(),
            &PermissionProfile::disabled(),
            temp.path(),
            &(sandbox.clone() as Arc<dyn ProcessSandbox>),
        )
        .await
        .unwrap();

        assert_eq!(sandbox.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn writable_roots_protect_agent_and_repository_metadata() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let PermissionProfile::Managed {
            file_system,
            network,
        } = PermissionProfile::workspace_write()
        else {
            panic!("workspace profile should be managed");
        };

        let policy = resolve_managed_file_system_policy(&file_system, &workspace, network)
            .await
            .unwrap();

        for name in [".git", ".agents", ".codex"] {
            assert!(policy.file_system.iter().any(|rule| {
                rule.root == workspace.canonicalize().unwrap().join(name)
                    && rule.access == FileSystemAccess::Read
            }));
        }
    }
}
