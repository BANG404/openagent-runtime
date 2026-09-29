use super::{effective_rules, CommandSnapshot};
use crate::permissions::{FileSystemAccess, NetworkAccess};
use crate::process_sandbox::{ProcessSandboxError, ProcessSandboxRequest};
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::{
    ManagedFileSystemPermissions as CodexFileSystemPermissions,
    PermissionProfile as CodexPermissionProfile,
};
use codex_protocol::permissions::{
    FileSystemAccessMode, FileSystemPath, FileSystemSandboxEntry, FileSystemSpecialPath,
    NetworkSandboxPolicy,
};
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;
use tokio::process::Command;

pub(super) fn prepare(
    request: ProcessSandboxRequest,
    snapshot: CommandSnapshot,
    state_root: &Path,
) -> Result<Command, ProcessSandboxError> {
    let current_exe = std::env::current_exe().map_err(|error| {
        ProcessSandboxError::new(format!(
            "Cannot resolve the OpenAgent executable for Windows sandbox launch: {error}"
        ))
    })?;
    let current_exe = std::fs::canonicalize(&current_exe).map_err(|error| {
        ProcessSandboxError::new(format!(
            "Cannot canonicalize the OpenAgent executable '{}': {error}",
            current_exe.display()
        ))
    })?;
    if effective_rules(&request.policy)
        .iter()
        .any(|rule| rule.access == FileSystemAccess::Write && current_exe.starts_with(&rule.root))
    {
        return Err(ProcessSandboxError::new(format!(
            "Refusing to launch a writable-policy Windows sandbox wrapper: '{}'",
            current_exe.display()
        )));
    }

    let compiled = codex_permission_profile(&request)?;
    let command_cwd = absolute_path(&request.cwd, "command working directory")?;
    let workspace_root = absolute_path(&request.policy.workspace_root, "workspace root")?;
    let command = snapshot.command_strings()?;
    let environment = snapshot.environment_strings()?;
    // Codex's elevated backend launches the command under its provisioned
    // offline account when the profile restricts networking. The setup path
    // installs WFP filters for that account and fails closed if its bundled
    // setup/runner helpers are unavailable or elevation is declined. Network-
    // enabled profiles retain the lighter restricted-token backend.
    let windows_sandbox_level = sandbox_level(request.policy.network);
    let args = codex_windows_sandbox::create_windows_sandbox_command_args_for_permission_profile(
        command,
        &command_cwd,
        &[workspace_root],
        &environment,
        &compiled.permission_profile,
        windows_sandbox_level,
        // Match Codex's secure default: sandboxed processes use a private
        // desktop instead of inheriting the caller's interactive desktop.
        true,
        false,
        None,
        codex_windows_sandbox::WindowsSandboxProxySettingsMode::Reconcile,
        None,
        true,
        None,
        &compiled.deny_read,
        &compiled.deny_write,
        state_root,
    );

    let mut wrapper = Command::new(current_exe);
    wrapper.args(args);
    wrapper.current_dir(&request.cwd).kill_on_drop(true);
    Ok(wrapper)
}

fn sandbox_level(network: NetworkAccess) -> WindowsSandboxLevel {
    match network {
        NetworkAccess::Restricted => WindowsSandboxLevel::Elevated,
        NetworkAccess::Enabled => WindowsSandboxLevel::RestrictedToken,
    }
}

/// Why the elevated backend would have to provision before it could start, or
/// `None` when it can start now.
///
/// The elevated backend owns an offline account and its WFP filters, and its
/// first launch installs them — a step that may raise an elevation prompt. The
/// restricted-token backend has no such state, so only the elevated level can
/// be unready.
///
/// `sandbox_setup_is_complete` is the pinned crate's own cheap readiness
/// predicate, and it reads the same `--codex-home` directory that the launch
/// below hands to `create_windows_sandbox_command_args_for_permission_profile`,
/// so this answer and the wrapper's own setup decision cannot disagree about
/// which marker counts as provisioned. It is therefore authoritative for the
/// case it covers rather than a proxy for it.
///
/// It is also coarse, which is the honest limit of this gate: the pinned
/// revision compares a setup version and the stored accounts, not the proxy
/// settings the offline account's filters depend on, so a host whose proxy
/// configuration changed while a marker from the previous configuration
/// survived still reads as provisioned here. Upstream fixed exactly that
/// afterwards, in a revision this pin does not carry. The gate therefore keeps
/// a plugin process from being the launch that provisions in the ordinary case,
/// and an unusual one can still reach setup — which is why the caller reports
/// the failure instead of retrying through an unconfined path.
pub(super) fn pending_provisioning(
    state_root: Option<&Path>,
    network: NetworkAccess,
) -> Option<String> {
    if network != NetworkAccess::Restricted {
        return None;
    }
    let state_root = state_root?;
    if codex_windows_sandbox::sandbox_setup_is_complete(state_root) {
        return None;
    }
    Some(format!(
        "its restricted-network sandbox has not been provisioned for '{}'",
        state_root.display()
    ))
}

struct CompiledWindowsPolicy {
    permission_profile: CodexPermissionProfile,
    deny_read: Vec<AbsolutePathBuf>,
    deny_write: Vec<AbsolutePathBuf>,
}

fn codex_permission_profile(
    request: &ProcessSandboxRequest,
) -> Result<CompiledWindowsPolicy, ProcessSandboxError> {
    let rules = effective_rules(&request.policy);
    let write_roots = rules
        .iter()
        .filter(|rule| rule.access == FileSystemAccess::Write)
        .map(|rule| rule.root.as_path())
        .collect::<Vec<_>>();
    let mut entries = Vec::new();
    let mut deny_read = Vec::new();
    let mut deny_write = Vec::new();
    for rule in &rules {
        let path = absolute_path(&rule.root, "permission root")?;
        match rule.access {
            FileSystemAccess::Write => entries.push(FileSystemSandboxEntry::new(
                codex_path(rule.host_root, path),
                FileSystemAccessMode::Write,
            )),
            FileSystemAccess::Read
                if write_roots
                    .iter()
                    .any(|write_root| rule.root.starts_with(write_root)) =>
            {
                if write_roots.iter().any(|write_root| {
                    write_root.starts_with(&rule.root) && *write_root != rule.root
                }) {
                    return Err(ProcessSandboxError::new(format!(
                        "The Windows restricted-token sandbox cannot reopen a writable descendant beneath read-only root '{}'",
                        rule.root.display()
                    )));
                }
                deny_write.push(path);
            }
            FileSystemAccess::Read
                if write_roots
                    .iter()
                    .any(|write_root| write_root.starts_with(&rule.root)) =>
            {
                entries.push(FileSystemSandboxEntry::new(
                    codex_path(rule.host_root, path),
                    FileSystemAccessMode::Read,
                ));
            }
            FileSystemAccess::Read if !write_roots.is_empty() => {
                return Err(ProcessSandboxError::new(format!(
                    "The Windows restricted-token sandbox cannot combine independent read root '{}' with writable roots",
                    rule.root.display()
                )));
            }
            FileSystemAccess::Read => entries.push(FileSystemSandboxEntry::new(
                codex_path(rule.host_root, path),
                FileSystemAccessMode::Read,
            )),
            FileSystemAccess::Deny => {
                if write_roots.iter().any(|write_root| {
                    write_root.starts_with(&rule.root) && *write_root != rule.root
                }) {
                    return Err(ProcessSandboxError::new(format!(
                        "The Windows restricted-token sandbox cannot reopen a writable descendant beneath denied root '{}'",
                        rule.root.display()
                    )));
                }
                deny_read.push(path.clone());
                deny_write.push(path);
            }
        }
    }
    // Match Codex's workspace-write profile: managed commands with any writable
    // root also need their TEMP/TMP target writable. The elevated offline
    // account may initialize runtime state there before executing the command.
    if !write_roots.is_empty() {
        entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Tmpdir,
            },
            FileSystemAccessMode::Write,
        ));
    }
    let network = match request.policy.network {
        NetworkAccess::Restricted => NetworkSandboxPolicy::Restricted,
        NetworkAccess::Enabled => NetworkSandboxPolicy::Enabled,
    };
    Ok(CompiledWindowsPolicy {
        permission_profile: CodexPermissionProfile::Managed {
            file_system: CodexFileSystemPermissions::Restricted {
                entries,
                glob_scan_max_depth: None,
            },
            network,
        },
        deny_read,
        deny_write,
    })
}

fn codex_path(host_root: bool, path: AbsolutePathBuf) -> FileSystemPath {
    if host_root {
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        }
    } else {
        FileSystemPath::Path { path }
    }
}

fn absolute_path(path: &Path, label: &str) -> Result<AbsolutePathBuf, ProcessSandboxError> {
    AbsolutePathBuf::from_absolute_path(path).map_err(|error| {
        ProcessSandboxError::new(format!(
            "Windows sandbox {label} must be absolute ('{}'): {error}",
            path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::{prepare, sandbox_level};
    use crate::permissions::{FileSystemAccess, NetworkAccess};
    use crate::process_sandbox::native::CommandSnapshot;
    use crate::process_sandbox::{
        ManagedProcessSandboxPolicy, ProcessSandboxPathRule, ProcessSandboxRequest,
    };
    use codex_protocol::config_types::WindowsSandboxLevel;
    use tempfile::tempdir;
    use tokio::process::Command;

    #[test]
    fn restricted_network_requires_the_elevated_backend() {
        assert_eq!(
            sandbox_level(NetworkAccess::Restricted),
            WindowsSandboxLevel::Elevated
        );
        assert_eq!(
            sandbox_level(NetworkAccess::Enabled),
            WindowsSandboxLevel::RestrictedToken
        );
    }

    #[test]
    fn wrapper_receives_compiled_permissions_and_target_environment() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let state_root = temp.path().join("state");
        std::fs::create_dir(&workspace).unwrap();
        let host_root = workspace.ancestors().last().unwrap().to_path_buf();

        let mut target = Command::new("cmd.exe");
        target
            .args(["/D", "/C", "echo", "sandboxed"])
            .env("OPENAGENT_SANDBOX_TEST", "preserved");
        let request = ProcessSandboxRequest {
            command: target,
            cwd: workspace.clone(),
            policy: ManagedProcessSandboxPolicy {
                workspace_root: workspace.clone(),
                file_system: vec![
                    ProcessSandboxPathRule {
                        root: host_root,
                        access: FileSystemAccess::Read,
                        host_root: true,
                    },
                    ProcessSandboxPathRule {
                        root: workspace.clone(),
                        access: FileSystemAccess::Write,
                        host_root: false,
                    },
                    ProcessSandboxPathRule {
                        root: workspace.join(".git"),
                        access: FileSystemAccess::Read,
                        host_root: false,
                    },
                ],
                network: NetworkAccess::Restricted,
            },
        };
        let snapshot = CommandSnapshot::capture(&request.command);

        let wrapper = prepare(request, snapshot, &state_root).unwrap();
        let args = wrapper
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            args.first().map(String::as_str),
            Some(codex_windows_sandbox::CODEX_WINDOWS_SANDBOX_ARG1)
        );
        assert!(args
            .windows(2)
            .any(|pair| { pair[0] == "--windows-sandbox-level" && pair[1] == "elevated" }));
        assert!(args
            .iter()
            .any(|argument| argument == "--windows-sandbox-private-desktop"));
        let deny_write_json = args
            .windows(2)
            .find(|pair| pair[0] == "--deny-write-paths-json")
            .map(|pair| &pair[1])
            .unwrap();
        let deny_write: serde_json::Value = serde_json::from_str(deny_write_json).unwrap();
        assert_eq!(
            deny_write[0],
            serde_json::Value::String(workspace.join(".git").to_string_lossy().into_owned())
        );
        let permission_json = args
            .windows(2)
            .find(|pair| pair[0] == "--permission-profile")
            .map(|pair| &pair[1])
            .unwrap();
        let permission: serde_json::Value = serde_json::from_str(permission_json).unwrap();
        assert_eq!(permission["type"], "managed");
        assert_eq!(permission["network"], "restricted");
        assert_eq!(
            permission["file_system"]["type"],
            serde_json::Value::String("restricted".to_string())
        );
        assert_eq!(
            permission["file_system"]["entries"][0]["path"]["value"]["kind"],
            "root"
        );
        assert!(permission["file_system"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["path"]["value"]["kind"] == "tmpdir" && entry["access"] == "write"
            }));
        let environment_json = args
            .windows(2)
            .find(|pair| pair[0] == "--env-json")
            .map(|pair| &pair[1])
            .unwrap();
        let environment: serde_json::Value = serde_json::from_str(environment_json).unwrap();
        assert_eq!(environment["OPENAGENT_SANDBOX_TEST"], "preserved");
        assert_eq!(
            args.iter()
                .position(|arg| arg == "--")
                .map(|index| &args[index + 1..]),
            Some(
                &[
                    "cmd.exe".to_string(),
                    "/D".to_string(),
                    "/C".to_string(),
                    "echo".to_string(),
                    "sandboxed".to_string(),
                ][..]
            )
        );
    }
}
