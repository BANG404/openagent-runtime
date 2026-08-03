use super::{ManagedProcessSandboxPolicy, ProcessSandboxPathRule};
use super::{
    ProcessSandbox, ProcessSandboxCapabilities, ProcessSandboxError, ProcessSandboxRequest,
};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;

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

    async fn prepare(
        &self,
        request: ProcessSandboxRequest,
    ) -> Result<Command, ProcessSandboxError> {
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

    #[cfg(unix)]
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
