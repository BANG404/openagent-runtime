#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{ManagedProcessSandboxPolicy, ProcessSandboxPathRule};
use super::{
    ProcessSandbox, ProcessSandboxCapabilities, ProcessSandboxError, ProcessSandboxRequest,
};
use async_trait::async_trait;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::collections::BTreeMap;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::OsString;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[cfg(target_os = "linux")]
#[path = "native/linux.rs"]
mod linux;
#[cfg(target_os = "macos")]
#[path = "native/macos.rs"]
mod macos;

/// The first-party sandbox backend for the current operating system.
///
/// Linux uses Bubblewrap and macOS uses Seatbelt. Native Windows intentionally
/// remains unavailable until its restricted-token helper and setup lifecycle
/// are installed; callers must not treat an unsupported platform as confined.
#[derive(Clone, Debug, Default)]
pub struct NativeProcessSandbox;

impl NativeProcessSandbox {
    pub fn new() -> Self {
        Self
    }

    pub fn is_supported() -> bool {
        cfg!(any(target_os = "linux", target_os = "macos"))
    }
}

#[async_trait]
impl ProcessSandbox for NativeProcessSandbox {
    fn name(&self) -> &'static str {
        if cfg!(target_os = "linux") {
            "bubblewrap"
        } else if cfg!(target_os = "macos") {
            "seatbelt"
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
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = request;
            Err(ProcessSandboxError::new(
                "The first-party native process sandbox is not available on this platform",
            ))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct CommandSnapshot {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, Option<OsString>)>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

    pub(super) fn append_to(&self, command: &mut Command) {
        command.arg(&self.program).args(&self.args);
    }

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
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn effective_rules(policy: &ManagedProcessSandboxPolicy) -> Vec<ProcessSandboxPathRule> {
    let mut by_root = BTreeMap::<PathBuf, ProcessSandboxPathRule>::new();
    for rule in &policy.file_system {
        match by_root.get(&rule.root) {
            Some(current) if current.access.precedence() >= rule.access.precedence() => {}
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn path_depth(path: &Path) -> usize {
    path.components().count()
}
