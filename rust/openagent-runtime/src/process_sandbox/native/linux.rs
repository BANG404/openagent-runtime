use super::{effective_rules, CommandSnapshot};
use crate::permissions::{FileSystemAccess, NetworkAccess};
use crate::process_sandbox::{ProcessSandboxError, ProcessSandboxRequest};
use codex_protocol::models::{
    ManagedFileSystemPermissions as CodexFileSystemPermissions,
    PermissionProfile as CodexPermissionProfile,
};
use codex_protocol::permissions::{
    FileSystemAccessMode, FileSystemPath, FileSystemSandboxEntry, FileSystemSpecialPath,
    NetworkSandboxPolicy,
};
use codex_sandboxing::landlock::{
    create_linux_sandbox_command_args_for_permission_profile, CODEX_LINUX_SANDBOX_ARG0,
};
use codex_utils_absolute_path::AbsolutePathBuf;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use tokio::process::Command;

const WSL1_UNSUPPORTED: &str = concat!(
    "Codex's Linux sandbox uses bubblewrap, which is not supported on WSL1 ",
    "because WSL1 cannot create the required user namespaces. ",
    "Use WSL2 for sandboxed shell commands."
);

pub(super) fn prepare(
    request: ProcessSandboxRequest,
    snapshot: CommandSnapshot,
) -> Result<Command, ProcessSandboxError> {
    if is_wsl1() {
        return Err(ProcessSandboxError::new(WSL1_UNSUPPORTED));
    }

    let current_exe = std::env::current_exe().map_err(|error| {
        ProcessSandboxError::new(format!(
            "Cannot resolve the OpenAgent executable for Linux sandbox launch: {error}"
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
            "Refusing to launch a writable-policy Linux sandbox wrapper: '{}'",
            current_exe.display()
        )));
    }

    let permission_profile = codex_permission_profile(&request)?;
    let args = create_linux_sandbox_command_args_for_permission_profile(
        snapshot.command_strings(),
        &request.cwd,
        &permission_profile,
        &request.policy.workspace_root,
        false,
        false,
    );

    let mut wrapper = Command::new(current_exe);
    wrapper.as_std_mut().arg0(CODEX_LINUX_SANDBOX_ARG0);
    wrapper.args(args);
    snapshot.apply_environment(&mut wrapper);
    apply_sandbox_environment(&mut wrapper);
    wrapper.current_dir(&request.cwd).kill_on_drop(true);
    Ok(wrapper)
}

fn apply_sandbox_environment(command: &mut Command) {
    // These variables are interpreted before the requested program starts.
    // Leaving them pointed at a managed writable root could inject code into
    // the sandbox helper, Bubblewrap, or every shell launched inside it.
    for key in [
        "BASH_ENV",
        "ENV",
        "LD_AUDIT",
        "LD_LIBRARY_PATH",
        "LD_PRELOAD",
    ] {
        command.env_remove(key);
    }
}

fn codex_permission_profile(
    request: &ProcessSandboxRequest,
) -> Result<CodexPermissionProfile, ProcessSandboxError> {
    let entries = effective_rules(&request.policy)
        .into_iter()
        .map(|rule| {
            let path = absolute_path(&rule.root, "permission root")?;
            let access = match rule.access {
                FileSystemAccess::Read => FileSystemAccessMode::Read,
                FileSystemAccess::Write => FileSystemAccessMode::Write,
                FileSystemAccess::Deny => FileSystemAccessMode::Deny,
            };
            Ok(FileSystemSandboxEntry::new(
                codex_path(rule.host_root, path),
                access,
            ))
        })
        .collect::<Result<Vec<_>, ProcessSandboxError>>()?;
    let network = match request.policy.network {
        NetworkAccess::Restricted => NetworkSandboxPolicy::Restricted,
        NetworkAccess::Enabled => NetworkSandboxPolicy::Enabled,
    };
    Ok(CodexPermissionProfile::Managed {
        file_system: CodexFileSystemPermissions::Restricted {
            entries,
            glob_scan_max_depth: None,
        },
        network,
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
            "Linux sandbox {label} must be absolute ('{}'): {error}",
            path.display()
        ))
    })
}

fn is_wsl1() -> bool {
    std::fs::read_to_string("/proc/version")
        .is_ok_and(|proc_version| proc_version_indicates_wsl1(&proc_version))
}

fn proc_version_indicates_wsl1(proc_version: &str) -> bool {
    let proc_version = proc_version.to_ascii_lowercase();
    let mut remaining = proc_version.as_str();
    while let Some(marker) = remaining.find("wsl") {
        let version_start = marker + "wsl".len();
        let version_digits: String = remaining[version_start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(version) = version_digits.parse::<u32>() {
            return version == 1;
        }
        remaining = &remaining[version_start..];
    }

    proc_version.contains("microsoft") && !proc_version.contains("microsoft-standard")
}

#[cfg(test)]
mod tests {
    use super::{apply_sandbox_environment, codex_permission_profile, proc_version_indicates_wsl1};
    use crate::permissions::{FileSystemAccess, NetworkAccess};
    use crate::process_sandbox::{
        ManagedProcessSandboxPolicy, ProcessSandboxPathRule, ProcessSandboxRequest,
    };
    use tempfile::tempdir;
    use tokio::process::Command;

    #[ctor::ctor(unsafe)]
    fn dispatch_codex_linux_sandbox_for_test_reexec() {
        if std::env::args_os()
            .next()
            .as_deref()
            .and_then(|arg0| std::path::Path::new(arg0).file_name())
            == Some(std::ffi::OsStr::new(
                codex_sandboxing::landlock::CODEX_LINUX_SANDBOX_ARG0,
            ))
        {
            codex_linux_sandbox::run_main();
        }
    }

    #[test]
    fn permission_profile_preserves_nested_read_only_and_denied_paths() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut command = Command::new("/bin/true");
        command.env("SAFE_VALUE", "preserved");
        let request = ProcessSandboxRequest {
            command,
            cwd: workspace.clone(),
            policy: ManagedProcessSandboxPolicy {
                workspace_root: workspace.clone(),
                file_system: vec![
                    ProcessSandboxPathRule {
                        root: std::path::PathBuf::from("/"),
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
                    ProcessSandboxPathRule {
                        root: workspace.join("secret"),
                        access: FileSystemAccess::Deny,
                        host_root: false,
                    },
                ],
                network: NetworkAccess::Restricted,
            },
        };

        let profile = serde_json::to_value(codex_permission_profile(&request).unwrap()).unwrap();
        assert_eq!(profile["type"], "managed");
        assert_eq!(profile["network"], "restricted");
        assert_eq!(
            profile["file_system"]["entries"][0]["path"]["value"]["kind"],
            "root"
        );
        assert_eq!(profile["file_system"]["entries"][1]["access"], "write");
        assert_eq!(profile["file_system"]["entries"][2]["access"], "read");
        assert_eq!(profile["file_system"]["entries"][3]["access"], "deny");
    }

    #[test]
    fn sandbox_wrapper_drops_loader_and_shell_startup_injection() {
        let mut command = Command::new("codex-linux-sandbox");
        command
            .env("BASH_ENV", "/workspace/hook.sh")
            .env("ENV", "/workspace/hook.sh")
            .env("LD_AUDIT", "/workspace/audit.so")
            .env("LD_LIBRARY_PATH", "/workspace/lib")
            .env("LD_PRELOAD", "/workspace/inject.so")
            .env("SAFE_VALUE", "preserved");

        apply_sandbox_environment(&mut command);

        let environment = command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        for key in [
            "BASH_ENV",
            "ENV",
            "LD_AUDIT",
            "LD_LIBRARY_PATH",
            "LD_PRELOAD",
        ] {
            assert_eq!(environment.get(key), Some(&None));
        }
        assert_eq!(
            environment.get("SAFE_VALUE"),
            Some(&Some("preserved".to_string()))
        );
    }

    #[test]
    fn rejects_wsl1_but_not_wsl2_versions() {
        assert!(proc_version_indicates_wsl1("4.4.0-19041-Microsoft WSL1"));
        assert!(proc_version_indicates_wsl1("4.4.0-Microsoft"));
        assert!(!proc_version_indicates_wsl1(
            "5.15.153.1-microsoft-standard-WSL2"
        ));
    }

    #[tokio::test]
    async fn bubblewrap_writes_inside_workspace_and_hides_outside_files() {
        if std::env::var_os("OPENAGENT_BWRAP_INTEGRATION").is_none() {
            return;
        }
        let temp = tempdir().expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=tempdir-failed");
        let workspace = temp.path().join("workspace");
        let inside = workspace.join("inside.txt");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir(&workspace)
            .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=workspace-setup-failed");
        std::fs::write(&outside, "secret")
            .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=outside-setup-failed");

        let mut original = Command::new("/bin/sh");
        original.args([
            "-c",
            "printf allowed > \"$1\"; cat \"$2\"; if printf escaped > \"$2\"; then exit 9; fi",
            "openagent-sandbox-test",
        ]);
        original.arg(&inside).arg(&outside);
        let request = ProcessSandboxRequest {
            command: original,
            cwd: workspace.clone(),
            policy: ManagedProcessSandboxPolicy {
                workspace_root: workspace.clone(),
                file_system: vec![
                    ProcessSandboxPathRule {
                        root: std::path::PathBuf::from("/"),
                        access: FileSystemAccess::Read,
                        host_root: true,
                    },
                    ProcessSandboxPathRule {
                        root: workspace.clone(),
                        access: FileSystemAccess::Write,
                        host_root: false,
                    },
                ],
                network: NetworkAccess::Enabled,
            },
        };
        let snapshot = crate::process_sandbox::native::CommandSnapshot::capture(&request.command);
        let output = super::prepare(request, snapshot)
            .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=filesystem-prepare-failed")
            .output()
            .await
            .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=filesystem-launch-failed");

        assert!(
            output.status.success(),
            "OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=filesystem-command-failed\nsandbox stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(inside)
                .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=workspace-readback-failed"),
            "allowed",
            "OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=workspace-write-failed"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("secret"),
            "OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=outside-read-failed"
        );
        assert_eq!(
            std::fs::read_to_string(outside)
                .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=outside-readback-failed"),
            "secret",
            "OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=outside-write-succeeded"
        );

        // The same authoritative invocation also proves the Codex helper gets
        // far enough to start the target before seccomp denies socket creation.
        let marker = workspace.join("child-started.txt");
        let python =
            which::which("python3").expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=python-missing");

        let mut original = Command::new(python);
        original
            .args([
                "-c",
                "from pathlib import Path; import sys; Path(sys.argv[1]).write_text('started'); import socket; socket.socket()",
            ])
            .arg(&marker);
        let network_request = ProcessSandboxRequest {
            command: original,
            cwd: workspace.clone(),
            policy: ManagedProcessSandboxPolicy {
                workspace_root: workspace.clone(),
                file_system: vec![
                    ProcessSandboxPathRule {
                        root: std::path::PathBuf::from("/"),
                        access: FileSystemAccess::Read,
                        host_root: true,
                    },
                    ProcessSandboxPathRule {
                        root: workspace.clone(),
                        access: FileSystemAccess::Write,
                        host_root: false,
                    },
                ],
                network: NetworkAccess::Restricted,
            },
        };
        let snapshot =
            crate::process_sandbox::native::CommandSnapshot::capture(&network_request.command);
        let output = super::prepare(network_request, snapshot)
            .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=network-prepare-failed")
            .output()
            .await
            .expect("OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=network-launch-failed");

        assert!(
            marker.is_file(),
            "OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=network-child-not-started\nCodex Linux sandbox did not launch the child: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success(),
            "OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=network-socket-succeeded\nrestricted Linux sandbox unexpectedly created a network socket"
        );
    }
}
