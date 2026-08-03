use super::{effective_rules, CommandSnapshot};
use crate::permissions::{FileSystemAccess, NetworkAccess};
use crate::process_sandbox::{ProcessSandboxError, ProcessSandboxPathRule, ProcessSandboxRequest};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const PLATFORM_READ_ROOTS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/libexec",
    "/usr/share",
    "/System/Library",
    "/System/Cryptexes/App",
    "/System/Cryptexes/OS",
    "/System/Volumes/Preboot",
    "/Library/Apple",
    "/Library/Filesystems/NetFSPlugins",
    "/Library/Preferences",
    "/private/etc",
    "/private/var/db",
    "/Applications",
    "/opt/homebrew/lib",
    "/usr/local/lib",
];
const PLATFORM_WRITE_ROOTS: &[&str] = &["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"];

pub(super) fn prepare(
    request: ProcessSandboxRequest,
    snapshot: CommandSnapshot,
) -> Result<Command, ProcessSandboxError> {
    if !Path::new(SANDBOX_EXEC).is_file() {
        return Err(ProcessSandboxError::new(format!(
            "Seatbelt executable is unavailable at {SANDBOX_EXEC}"
        )));
    }
    let policy = build_policy(&request);
    let mut command = Command::new(SANDBOX_EXEC);
    command.arg("-p").arg(policy).arg("--");
    snapshot.append_to(&mut command);
    snapshot.apply_environment(&mut command);
    apply_sandbox_environment(&mut command);
    command.current_dir(&request.cwd).kill_on_drop(true);
    Ok(command)
}

fn apply_sandbox_environment(command: &mut Command) {
    // Managed commands must not execute startup hooks or injected dynamic
    // libraries from paths that the filesystem policy did not authorize.
    for key in [
        "BASH_ENV",
        "ENV",
        "ZDOTDIR",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "DYLD_FRAMEWORK_PATH",
    ] {
        command.env_remove(key);
    }
    // Darwin's per-user TMPDIR lives under /var/folders and is intentionally
    // not exposed as a platform read root. Keep scratch files in the fixed
    // temporary root already covered by PLATFORM_WRITE_ROOTS.
    command.env("TMPDIR", "/private/tmp");
}

fn build_policy(request: &ProcessSandboxRequest) -> String {
    let user_rules = effective_rules(&request.policy);
    let mut read_roots = PLATFORM_READ_ROOTS
        .iter()
        .map(|root| PathBuf::from(*root))
        .collect::<Vec<_>>();
    let mut write_roots = PLATFORM_WRITE_ROOTS
        .iter()
        .map(|root| PathBuf::from(*root))
        .collect::<Vec<_>>();
    for rule in &user_rules {
        match rule.access {
            FileSystemAccess::Read => read_roots.push(rule.root.clone()),
            FileSystemAccess::Write => {
                read_roots.push(rule.root.clone());
                write_roots.push(rule.root.clone());
            }
            FileSystemAccess::Deny => {}
        }
    }

    let mut sections = vec![
        "(version 1)".to_string(),
        "(deny default)".to_string(),
        "(allow process-exec process-fork)".to_string(),
        "(allow signal (target same-sandbox))".to_string(),
        "(allow process-info* (target same-sandbox))".to_string(),
        "(allow sysctl-read)".to_string(),
        "(allow sysctl-write (sysctl-name \"kern.grade_cputype\"))".to_string(),
        "(allow system-mac-syscall (mac-policy-name \"vnguard\"))".to_string(),
        "(allow system-mac-syscall (require-all (mac-policy-name \"Sandbox\") (mac-syscall-number 67)))".to_string(),
        "(allow system-fsctl (fsctl-command FSIOC_CAS_BSDFLAGS))".to_string(),
        "(allow iokit-open (iokit-registry-entry-class \"RootDomainUserClient\"))".to_string(),
        "(allow mach-lookup (global-name \"com.apple.analyticsd\") (global-name \"com.apple.analyticsd.messagetracer\") (global-name \"com.apple.appsleep\") (global-name \"com.apple.bsd.dirhelper\") (global-name \"com.apple.cfprefsd.agent\") (global-name \"com.apple.cfprefsd.daemon\") (global-name \"com.apple.diagnosticd\") (global-name \"com.apple.dt.automationmode.reader\") (global-name \"com.apple.espd\") (global-name \"com.apple.logd\") (global-name \"com.apple.logd.events\") (global-name \"com.apple.PowerManagement.control\") (global-name \"com.apple.runningboard\") (global-name \"com.apple.secinitd\") (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.system.DirectoryService.libinfo_v1\") (global-name \"com.apple.system.logger\") (global-name \"com.apple.system.notification_center\") (global-name \"com.apple.system.opendirectoryd.libinfo\") (global-name \"com.apple.system.opendirectoryd.membership\") (global-name \"com.apple.trustd\") (global-name \"com.apple.trustd.agent\") (global-name \"com.apple.xpc.activity.unmanaged\") (local-name \"com.apple.cfprefsd.agent\"))".to_string(),
        "(allow ipc-posix-sem)".to_string(),
        "(allow ipc-posix-shm-read* (ipc-posix-name-prefix \"apple.cfprefs.\") (ipc-posix-name \"apple.shm.notification_center\"))".to_string(),
        "(allow user-preference-read)".to_string(),
        "(allow pseudo-tty)".to_string(),
        "(allow file-read* file-write-data file-ioctl (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/random\") (literal \"/dev/urandom\") (subpath \"/dev/fd\"))".to_string(),
        "(allow file-read* file-test-existence (literal \"/\"))".to_string(),
        "(allow file-read-metadata file-test-existence (subpath \"/\"))".to_string(),
        "(allow file-read-metadata (subpath \"/var\") (subpath \"/private/var\"))".to_string(),
    ];
    sections.extend(read_roots.into_iter().filter_map(|root| {
        access_rule(
            "file-read* file-test-existence file-map-executable",
            &root,
            &user_rules,
            |access| access == FileSystemAccess::Deny,
        )
    }));
    sections.extend(write_roots.into_iter().filter_map(|root| {
        access_rule("file-write*", &root, &user_rules, |access| {
            access != FileSystemAccess::Write
        })
    }));
    if request.policy.network == NetworkAccess::Enabled {
        sections.push("(allow network*)".to_string());
    }
    sections.join("\n")
}

fn access_rule(
    action: &str,
    root: &Path,
    user_rules: &[ProcessSandboxPathRule],
    excludes: impl Fn(FileSystemAccess) -> bool,
) -> Option<String> {
    if user_rules
        .iter()
        .filter(|rule| root.starts_with(&rule.root))
        .max_by_key(|rule| rule.root.components().count())
        .is_some_and(|rule| excludes(rule.access))
    {
        return None;
    }
    let mut requirements = vec![path_match(root)];
    for rule in user_rules
        .iter()
        .filter(|rule| rule.root != root && rule.root.starts_with(root) && excludes(rule.access))
    {
        requirements.push(format!("(require-not {})", path_match(&rule.root)));
    }
    Some(format!(
        "(allow {action} (require-all {}))",
        requirements.join(" ")
    ))
}

fn path_match(path: &Path) -> String {
    let path = escape_sbpl(&path.to_string_lossy());
    format!("(require-any (literal \"{path}\") (subpath \"{path}\"))")
}

fn escape_sbpl(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::{build_policy, prepare};
    use crate::permissions::{FileSystemAccess, NetworkAccess};
    use crate::process_sandbox::native::CommandSnapshot;
    use crate::process_sandbox::{
        ManagedProcessSandboxPolicy, ProcessSandboxPathRule, ProcessSandboxRequest,
    };
    use std::path::PathBuf;
    use std::process::Output;
    use tokio::process::Command;

    async fn run_sandboxed(
        command: Command,
        cwd: &std::path::Path,
        policy: &ManagedProcessSandboxPolicy,
    ) -> Output {
        let request = ProcessSandboxRequest {
            command,
            cwd: cwd.to_path_buf(),
            policy: policy.clone(),
        };
        let snapshot = CommandSnapshot::capture(&request.command);
        prepare(request, snapshot).unwrap().output().await.unwrap()
    }

    fn assert_success(stage: &str, output: &Output) {
        assert!(
            output.status.success(),
            "{stage} status: {}; stdout: {}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn nested_read_rule_is_excluded_from_broad_write_and_can_be_reopened() {
        let root = PathBuf::from("/workspace");
        let protected = root.join("protected");
        let request = ProcessSandboxRequest {
            command: Command::new("sh"),
            cwd: root.clone(),
            policy: ManagedProcessSandboxPolicy {
                workspace_root: root.clone(),
                file_system: vec![
                    ProcessSandboxPathRule {
                        root,
                        access: FileSystemAccess::Write,
                        host_root: false,
                    },
                    ProcessSandboxPathRule {
                        root: protected.clone(),
                        access: FileSystemAccess::Read,
                        host_root: false,
                    },
                ],
                network: NetworkAccess::Restricted,
            },
        };

        let policy = build_policy(&request);
        assert!(policy.contains("file-write*"));
        assert!(policy.contains("require-not"));
        assert!(policy.contains(&protected.to_string_lossy().to_string()));
        assert!(policy.contains("file-read* file-test-existence (literal \"/\")"));
        assert!(!policy.contains("(allow network*)"));
    }

    #[tokio::test]
    async fn seatbelt_writes_inside_workspace_and_hides_outside_files() {
        if std::env::var_os("OPENAGENT_SEATBELT_INTEGRATION").is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        // macOS exposes temporary directories through `/var`, while Seatbelt
        // evaluates the resolved `/private/var` path. Production policies are
        // canonicalized by the runtime before reaching this backend, so keep
        // this direct backend integration test on the same contract.
        let workspace = workspace.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        let inside = workspace.join("inside.txt");

        let policy = ManagedProcessSandboxPolicy {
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
        };

        let mut startup = Command::new("/bin/bash");
        startup.args(["-c", "exit 0"]);
        let startup = run_sandboxed(startup, &workspace, &policy).await;
        assert_success("bash startup", &startup);

        let mut write = Command::new("/bin/bash");
        write.args(["-c", "printf allowed > \"$1\"", "openagent-sandbox-test"]);
        write.arg(&inside);
        let write = run_sandboxed(write, &workspace, &policy).await;
        assert_success("workspace write", &write);
        assert_eq!(std::fs::read_to_string(inside).unwrap(), "allowed");

        let mut read = Command::new("/bin/cat");
        read.arg(&outside);
        let read = run_sandboxed(read, &workspace, &policy).await;
        assert_success("outside read", &read);
        assert!(String::from_utf8_lossy(&read.stdout).contains("secret"));

        let mut outside_write = Command::new("/bin/bash");
        outside_write.args(["-c", "printf escaped > \"$1\"", "openagent-sandbox-test"]);
        outside_write.arg(&outside);
        let outside_write = run_sandboxed(outside_write, &workspace, &policy).await;
        assert!(
            !outside_write.status.success(),
            "outside write unexpectedly succeeded"
        );
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "secret");
    }
}
