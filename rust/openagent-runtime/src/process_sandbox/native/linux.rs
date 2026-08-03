use super::{effective_rules, path_depth, CommandSnapshot};
use crate::permissions::{FileSystemAccess, NetworkAccess};
use crate::process_sandbox::{ProcessSandboxError, ProcessSandboxRequest};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio::process::Command;

const PLATFORM_READ_ROOTS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/etc",
    "/lib",
    "/lib64",
    "/nix/store",
    "/run/current-system/sw",
];

pub(super) fn prepare(
    request: ProcessSandboxRequest,
    snapshot: CommandSnapshot,
) -> Result<Command, ProcessSandboxError> {
    let bwrap = trusted_bwrap_path(&request)?;
    let mut command = Command::new(bwrap);
    command.args([
        "--new-session",
        "--die-with-parent",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--tmpfs",
        "/",
        "--dev",
        "/dev",
    ]);

    for root in PLATFORM_READ_ROOTS
        .iter()
        .map(Path::new)
        .filter(|path| path.exists())
    {
        command.arg("--ro-bind").arg(root).arg(root);
    }
    command.args(["--proc", "/proc", "--tmpfs", "/tmp"]);
    if Path::new("/var").exists() {
        command.args(["--dir", "/var", "--tmpfs", "/var/tmp"]);
    }

    append_network_policy(&mut command, request.policy.network);

    let mut rules = effective_rules(&request.policy);
    rules.sort_by_key(|rule| path_depth(&rule.root));
    for rule in rules {
        match rule.access {
            FileSystemAccess::Read => append_read_only_rule(&mut command, &rule.root),
            FileSystemAccess::Write => append_writable_rule(&mut command, &rule.root)?,
            FileSystemAccess::Deny => append_mask_rule(&mut command, &rule.root),
        }
    }

    command.arg("--chdir").arg(&request.cwd).arg("--");
    snapshot.append_to(&mut command);
    snapshot.apply_environment(&mut command);
    apply_sandbox_environment(&mut command);
    command.current_dir(&request.cwd).kill_on_drop(true);
    Ok(command)
}

fn apply_sandbox_environment(command: &mut Command) {
    // These variables are interpreted before the requested program starts.
    // Leaving them pointed at a managed writable root could inject code into
    // Bubblewrap itself or into every shell launched inside the sandbox.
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

fn append_network_policy(command: &mut Command, network: NetworkAccess) {
    if network == NetworkAccess::Restricted {
        command.arg("--unshare-net");
    }
}

fn trusted_bwrap_path(request: &ProcessSandboxRequest) -> Result<PathBuf, ProcessSandboxError> {
    let path = which::which("bwrap").map_err(|error| {
        ProcessSandboxError::new(format!(
            "Bubblewrap is required for managed terminal commands on Linux: {error}"
        ))
    })?;
    let canonical = std::fs::canonicalize(&path).map_err(|error| {
        ProcessSandboxError::new(format!(
            "Cannot canonicalize Bubblewrap executable '{}': {error}",
            path.display()
        ))
    })?;
    if request
        .policy
        .file_system
        .iter()
        .any(|rule| rule.access == FileSystemAccess::Write && canonical.starts_with(&rule.root))
    {
        return Err(ProcessSandboxError::new(format!(
            "Refusing to launch a writable-policy Bubblewrap executable: '{}'",
            canonical.display()
        )));
    }
    for ancestor in canonical.ancestors() {
        let metadata = std::fs::metadata(ancestor).map_err(|error| {
            ProcessSandboxError::new(format!(
                "Cannot inspect Bubblewrap path '{}': {error}",
                ancestor.display()
            ))
        })?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(ProcessSandboxError::new(format!(
                "Refusing untrusted Bubblewrap path component: '{}'",
                ancestor.display()
            )));
        }
    }
    Ok(canonical)
}

fn append_read_only_rule(command: &mut Command, root: &Path) {
    if root.exists() {
        command.arg("--ro-bind").arg(root).arg(root);
    } else {
        append_read_only_empty_directory(command, root);
    }
}

fn append_writable_rule(command: &mut Command, root: &Path) -> Result<(), ProcessSandboxError> {
    if !root.exists() {
        return Err(ProcessSandboxError::new(format!(
            "Bubblewrap writable roots must exist before launch: '{}'",
            root.display()
        )));
    }
    command.arg("--bind").arg(root).arg(root);
    Ok(())
}

fn append_mask_rule(command: &mut Command, root: &Path) {
    if root.is_file() {
        command.arg("--ro-bind").arg("/dev/null").arg(root);
    } else {
        append_read_only_empty_directory(command, root);
    }
}

fn append_read_only_empty_directory(command: &mut Command, root: &Path) {
    command
        .arg("--tmpfs")
        .arg(root)
        .arg("--remount-ro")
        .arg(root);
}

#[cfg(test)]
mod tests {
    use super::{
        append_mask_rule, append_network_policy, append_writable_rule, apply_sandbox_environment,
        prepare,
    };
    use crate::permissions::{FileSystemAccess, NetworkAccess};
    use crate::process_sandbox::native::CommandSnapshot;
    use crate::process_sandbox::{
        ManagedProcessSandboxPolicy, ProcessSandboxPathRule, ProcessSandboxRequest,
    };
    use tempfile::tempdir;
    use tokio::process::Command;

    #[test]
    fn missing_write_roots_fail_closed() {
        let temp = tempdir().unwrap();
        let mut command = Command::new("bwrap");
        let error = append_writable_rule(&mut command, &temp.path().join("missing")).unwrap_err();
        assert!(error.to_string().contains("must exist"));
    }

    #[test]
    fn denied_directories_are_empty_and_read_only() {
        let temp = tempdir().unwrap();
        let denied = temp.path().join("denied");
        std::fs::create_dir(&denied).unwrap();
        let mut command = Command::new("bwrap");
        append_mask_rule(&mut command, &denied);
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let denied = denied.to_string_lossy().into_owned();
        assert_eq!(
            args,
            vec![
                "--tmpfs".to_string(),
                denied.clone(),
                "--remount-ro".to_string(),
                denied,
            ]
        );
    }

    #[test]
    fn restricted_network_uses_an_isolated_network_namespace() {
        let mut command = Command::new("bwrap");
        append_network_policy(&mut command, NetworkAccess::Restricted);
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(args, vec!["--unshare-net"]);
    }

    #[test]
    fn sandbox_wrapper_drops_loader_and_shell_startup_injection() {
        let mut command = Command::new("bwrap");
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

    #[tokio::test]
    async fn bubblewrap_writes_inside_workspace_and_hides_outside_files() {
        if std::env::var_os("OPENAGENT_BWRAP_INTEGRATION").is_none() {
            return;
        }
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let inside = workspace.join("inside.txt");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(&outside, "secret").unwrap();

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
                // GitHub-hosted Linux runners prohibit creating the loopback
                // device inside an unprivileged network namespace. This test
                // exercises the real mount namespace and filesystem boundary;
                // the network namespace flag is covered independently above.
                network: NetworkAccess::Enabled,
            },
        };
        let snapshot = CommandSnapshot::capture(&request.command);
        let output = prepare(request, snapshot).unwrap().output().await.unwrap();

        assert!(
            output.status.success(),
            "sandbox stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_to_string(inside).unwrap(), "allowed");
        assert!(String::from_utf8_lossy(&output.stdout).contains("secret"));
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "secret");
    }
}
