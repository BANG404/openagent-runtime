use super::{ManagedProcessSandboxPolicy, ProcessSandboxPathRule};
use super::{
    ProcessSandbox, ProcessSandboxCapabilities, ProcessSandboxError, ProcessSandboxRequest,
};
use crate::permissions::NetworkAccess;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;

const PLAYWRIGHT_DAEMON_SESSION_DIR: &str = "PWTEST_DAEMON_SESSION_DIR";

#[cfg(target_os = "linux")]
#[path = "native/linux.rs"]
mod linux;
#[cfg(target_os = "macos")]
#[path = "native/macos.rs"]
mod macos;
#[cfg(target_os = "windows")]
#[path = "native/windows.rs"]
mod windows;

/// The first-party sandbox backend for the current operating system.
///
/// Linux delegates to the pinned Codex seccomp/Bubblewrap helper, macOS uses
/// Seatbelt, and Windows delegates process construction to the pinned Codex
/// restricted-token/elevated sandbox implementation.
#[derive(Clone, Debug, Default)]
pub struct NativeProcessSandbox {
    state_root: Option<PathBuf>,
}

impl NativeProcessSandbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the durable, host-owned directory used by platform sandbox setup.
    /// Windows capability identifiers and ACL setup state live beneath this
    /// directory. Unix backends do not currently persist sandbox state.
    pub fn with_state_root(mut self, state_root: impl Into<PathBuf>) -> Self {
        self.state_root = Some(state_root.into());
        self
    }

    pub fn is_supported() -> bool {
        cfg!(any(target_os = "linux", target_os = "macos", windows))
    }
}

#[async_trait]
impl ProcessSandbox for NativeProcessSandbox {
    fn name(&self) -> &'static str {
        if cfg!(target_os = "linux") {
            "linux-codex"
        } else if cfg!(target_os = "macos") {
            "seatbelt"
        } else if cfg!(windows) {
            "windows-codex"
        } else {
            "unsupported-native"
        }
    }

    fn capabilities(&self) -> ProcessSandboxCapabilities {
        ProcessSandboxCapabilities {
            managed_file_system: Self::is_supported(),
            restricted_network: Self::is_supported(),
        }
    }

    fn pending_provisioning(&self, network: NetworkAccess) -> Option<String> {
        #[cfg(windows)]
        {
            return windows::pending_provisioning(self.state_root.as_deref(), network);
        }
        #[cfg(not(windows))]
        {
            // Linux and macOS derive their confinement from the host's own
            // executable at spawn time and persist no setup state.
            let _ = network;
            None
        }
    }

    async fn prepare(
        &self,
        mut request: ProcessSandboxRequest,
    ) -> Result<Command, ProcessSandboxError> {
        apply_managed_scratch_environment(&mut request.command);
        #[cfg(target_os = "linux")]
        {
            let snapshot = CommandSnapshot::capture(&request.command);
            return linux::prepare(request, snapshot);
        }
        #[cfg(target_os = "macos")]
        {
            let snapshot = CommandSnapshot::capture(&request.command);
            return macos::prepare(request, snapshot);
        }
        #[cfg(windows)]
        {
            let snapshot = CommandSnapshot::capture(&request.command);
            let state_root = self.state_root.as_deref().ok_or_else(|| {
                ProcessSandboxError::new(
                    "The Windows process sandbox requires an explicit durable state root",
                )
            })?;
            return windows::prepare(request, snapshot, state_root);
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = request;
            Err(ProcessSandboxError::new(
                "The first-party native process sandbox is not available on this platform",
            ))
        }
    }
}

fn apply_managed_scratch_environment(command: &mut Command) {
    let explicitly_configured = command.as_std().get_envs().any(|(key, _)| {
        key.to_string_lossy()
            .eq_ignore_ascii_case(PLAYWRIGHT_DAEMON_SESSION_DIR)
    });
    if explicitly_configured || std::env::var_os(PLAYWRIGHT_DAEMON_SESSION_DIR).is_some() {
        return;
    }

    // playwright-cli otherwise stores its daemon files in the user cache
    // directory. Managed sandboxes intentionally keep that directory
    // read-only, while every native backend already grants its scratch root.
    //
    // The scratch root is the command's own when it declares one, because a
    // caller that redirected the command's temporary directory also changed
    // which root the profile grants write access to. A confined plugin process
    // is exactly that case: its host temp directory is not one of its writable
    // roots, so pointing the daemon there would be a directory it cannot use.
    let daemon_root = declared_scratch_root(command).unwrap_or_else(std::env::temp_dir);
    command.env(
        PLAYWRIGHT_DAEMON_SESSION_DIR,
        daemon_root.join("openagent-playwright-daemon"),
    );
}

/// The temporary directory a command declares for itself, if it declares one.
///
/// `TMPDIR` is the name the Unix toolchains read and `TEMP`/`TMP` are the ones
/// Windows reads, so the first absolute value among them is the root that
/// command's own children will treat as scratch.
fn declared_scratch_root(command: &Command) -> Option<PathBuf> {
    ["TMPDIR", "TEMP", "TMP"]
        .into_iter()
        .find_map(|key| {
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case(key))
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
        })
        .filter(|path| path.is_absolute())
}

pub(super) struct CommandSnapshot {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, Option<OsString>)>,
}

impl CommandSnapshot {
    fn capture(command: &Command) -> Self {
        let command = command.as_std();
        Self {
            program: command.get_program().to_os_string(),
            args: command.get_args().map(OsString::from).collect(),
            env: command
                .get_envs()
                .map(|(key, value)| (key.to_os_string(), value.map(OsString::from)))
                .collect(),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn append_to(&self, command: &mut Command) {
        command.arg(&self.program).args(&self.args);
    }

    #[cfg(unix)]
    pub(super) fn apply_environment(&self, command: &mut Command) {
        for (key, value) in &self.env {
            match value {
                Some(value) => {
                    command.env(key, value);
                }
                None => {
                    command.env_remove(key);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn command_strings(&self) -> Vec<String> {
        std::iter::once(&self.program)
            .chain(&self.args)
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(windows)]
    fn command_strings(&self) -> Result<Vec<String>, ProcessSandboxError> {
        let mut command = Vec::with_capacity(self.args.len() + 1);
        command.push(os_string(self.program.clone(), "program")?);
        for argument in &self.args {
            command.push(os_string(argument.clone(), "argument")?);
        }
        Ok(command)
    }

    #[cfg(windows)]
    fn environment_strings(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, ProcessSandboxError> {
        let mut environment = std::env::vars().collect::<std::collections::HashMap<_, _>>();
        for (key, value) in &self.env {
            let key = os_string(key.clone(), "environment key")?;
            match value {
                Some(value) => {
                    environment.insert(key, os_string(value.clone(), "environment value")?);
                }
                None => {
                    environment.remove(&key);
                }
            }
        }
        Ok(environment)
    }
}

pub(super) fn effective_rules(policy: &ManagedProcessSandboxPolicy) -> Vec<ProcessSandboxPathRule> {
    let mut by_root = BTreeMap::<PathBuf, ProcessSandboxPathRule>::new();
    for rule in &policy.file_system {
        match by_root.get(&rule.root) {
            Some(current)
                if current.access.precedence() > rule.access.precedence()
                    || current.access.precedence() == rule.access.precedence()
                        && (current.host_root || !rule.host_root) => {}
            _ => {
                by_root.insert(rule.root.clone(), rule.clone());
            }
        }
    }
    let mut rules = by_root.into_values().collect::<Vec<_>>();
    rules.sort_by(|left, right| {
        path_depth(&left.root)
            .cmp(&path_depth(&right.root))
            .then_with(|| left.root.cmp(&right.root))
    });
    rules
}

pub(super) fn path_depth(path: &Path) -> usize {
    path.components().count()
}

#[cfg(windows)]
fn os_string(value: OsString, label: &str) -> Result<String, ProcessSandboxError> {
    value.into_string().map_err(|value| {
        ProcessSandboxError::new(format!(
            "Windows sandbox {label} is not valid Unicode: '{}'",
            value.to_string_lossy()
        ))
    })
}

#[cfg(all(test, windows))]
mod windows_capability_tests {
    use super::NativeProcessSandbox;
    use crate::process_sandbox::ProcessSandbox;

    #[test]
    fn codex_backend_advertises_enforced_boundaries() {
        let capabilities = NativeProcessSandbox::new().capabilities();
        assert!(capabilities.managed_file_system);
        assert!(capabilities.restricted_network);
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_managed_scratch_environment, PLAYWRIGHT_DAEMON_SESSION_DIR};
    use std::path::PathBuf;
    use tokio::process::Command;

    #[test]
    fn managed_commands_redirect_playwright_daemon_state_to_scratch() {
        let mut command = Command::new("sandboxed-command");

        apply_managed_scratch_environment(&mut command);

        let configured = command
            .as_std()
            .get_envs()
            .find(|(key, _)| key.to_string_lossy() == PLAYWRIGHT_DAEMON_SESSION_DIR)
            .and_then(|(_, value)| value)
            .map(PathBuf::from);
        assert_eq!(
            configured,
            Some(std::env::temp_dir().join("openagent-playwright-daemon"))
        );
    }

    #[test]
    fn managed_commands_preserve_explicit_playwright_daemon_state() {
        let mut command = Command::new("sandboxed-command");
        command.env(PLAYWRIGHT_DAEMON_SESSION_DIR, "explicit-daemon-root");

        apply_managed_scratch_environment(&mut command);

        let configured = command
            .as_std()
            .get_envs()
            .find(|(key, _)| key.to_string_lossy() == PLAYWRIGHT_DAEMON_SESSION_DIR)
            .and_then(|(_, value)| value);
        assert_eq!(
            configured,
            Some(std::ffi::OsStr::new("explicit-daemon-root"))
        );
    }

    #[test]
    fn daemon_state_follows_the_scratch_root_the_command_declares() {
        // A command that redirected its own scratch directory also changed which
        // root the profile grants it, so the daemon files have to live under
        // that root rather than under the host's temporary directory.
        let scratch = if cfg!(windows) {
            std::path::PathBuf::from("C:\\scratch\\plugin")
        } else {
            std::path::PathBuf::from("/scratch/plugin")
        };
        let mut command = Command::new("sandboxed-command");
        for key in ["TMPDIR", "TEMP", "TMP"] {
            command.env(key, &scratch);
        }

        apply_managed_scratch_environment(&mut command);

        let configured = command
            .as_std()
            .get_envs()
            .find(|(key, _)| key.to_string_lossy() == PLAYWRIGHT_DAEMON_SESSION_DIR)
            .and_then(|(_, value)| value)
            .map(PathBuf::from);
        assert_eq!(
            configured,
            Some(scratch.join("openagent-playwright-daemon"))
        );
    }

    #[test]
    fn a_relative_declared_scratch_root_is_not_used_for_daemon_state() {
        let mut command = Command::new("sandboxed-command");
        command.env("TMPDIR", "relative-scratch");

        apply_managed_scratch_environment(&mut command);

        let configured = command
            .as_std()
            .get_envs()
            .find(|(key, _)| key.to_string_lossy() == PLAYWRIGHT_DAEMON_SESSION_DIR)
            .and_then(|(_, value)| value)
            .map(PathBuf::from);
        assert_eq!(
            configured,
            Some(std::env::temp_dir().join("openagent-playwright-daemon"))
        );
    }
}
