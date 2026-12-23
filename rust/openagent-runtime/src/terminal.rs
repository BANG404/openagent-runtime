//! Terminal tools — let the agent execute shell commands either synchronously
//! (foreground: block until the command finishes and return its output) or
//! asynchronously (background: spawn a long-lived process, then read/write/kill
//! it through later tool calls).
//!
//! Cross-platform shell defaults:
//!   - Windows : pwsh.exe → powershell.exe (whichever resolves first on PATH)
//!   - *nix    : /bin/bash → /bin/sh
//!
//! Managed permission profiles apply the same canonical filesystem policy to
//! foreground and background commands. Approval controls whether a command may
//! run; it never changes the process sandbox policy.

use crate::config::{ApprovalMode, Config};
use crate::plugin_process_policy::PluginProcessPolicy;
use crate::process_sandbox::SharedProcessSandbox;
use crate::state::SharedRuntimeHandle;
use crate::tools::{
    AskUserField, AskUserInterruptEnvelope, AskUserRequestPayload, ToolCallError, WorkspaceArc,
    ACTIVE_BRANCH_ID, ACTIVE_CONV_ID,
};
use rig::completion::Message;
use rig::message::{AssistantContent, ToolResultContent, UserContent};
use rig::tool::Tool;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;

mod environment;
#[cfg(test)]
mod environment_tests;
pub use environment::initialize as initialize_terminal_environment;

#[derive(Clone, Copy)]
struct ShellOptions {
    login: bool,
    refresh_environment: bool,
}

fn default_true() -> bool {
    true
}

pub type TerminalSessions = Arc<Mutex<HashMap<String, Arc<TerminalSession>>>>;
/// Single-use approvals are scoped to the conversation and exact tool arguments.
/// They intentionally live only in memory: restarting the app never preserves an
/// authorization for a dangerous command.
pub type TerminalApprovalGrants = Arc<Mutex<std::collections::HashSet<String>>>;

const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_FG_OUTPUT_BYTES: usize = 200 * 1024;
const MAX_ACTIVE_SESSIONS: usize = 20;
const DEFAULT_FG_TIMEOUT_SECS: u64 = 30;
const MAX_FG_TIMEOUT_SECS: u64 = 300;
const DEFAULT_READ_WAIT_SECS: u64 = 10;
const MAX_READ_WAIT_SECS: u64 = 600;
const TERMINAL_POLL_METADATA_KIND: &str = "terminal_poll";

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalStatus {
    Running,
    Exited { code: i32 },
    Killed,
    Failed { error: String },
}

impl TerminalStatus {
    pub(crate) fn short(&self) -> String {
        match self {
            TerminalStatus::Running => "running".to_string(),
            TerminalStatus::Exited { code } => format!("exited:{code}"),
            TerminalStatus::Killed => "killed".to_string(),
            TerminalStatus::Failed { error } => format!("failed:{error}"),
        }
    }
}

/// Ring-trimmed byte buffer. `dropped_prefix` tracks how many bytes were
/// trimmed off the front, so cursor offsets stay meaningful across trims.
pub struct TerminalBuffer {
    pub data: Vec<u8>,
    pub dropped_prefix: usize,
    start: usize,
    len: usize,
}

impl TerminalBuffer {
    fn new() -> Self {
        Self {
            data: vec![0; MAX_OUTPUT_BYTES],
            dropped_prefix: 0,
            start: 0,
            len: 0,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= MAX_OUTPUT_BYTES {
            self.dropped_prefix += self.len + bytes.len() - MAX_OUTPUT_BYTES;
            self.data
                .copy_from_slice(&bytes[bytes.len() - MAX_OUTPUT_BYTES..]);
            self.start = 0;
            self.len = MAX_OUTPUT_BYTES;
            return;
        }

        let overflow = (self.len + bytes.len()).saturating_sub(MAX_OUTPUT_BYTES);
        if overflow > 0 {
            self.start = (self.start + overflow) % MAX_OUTPUT_BYTES;
            self.len -= overflow;
            self.dropped_prefix += overflow;
        }

        let write_at = (self.start + self.len) % MAX_OUTPUT_BYTES;
        let first = bytes.len().min(MAX_OUTPUT_BYTES - write_at);
        self.data[write_at..write_at + first].copy_from_slice(&bytes[..first]);
        if first < bytes.len() {
            self.data[..bytes.len() - first].copy_from_slice(&bytes[first..]);
        }
        self.len += bytes.len();
    }

    /// Total bytes ever written, including those that were trimmed.
    fn total(&self) -> usize {
        self.dropped_prefix + self.len
    }

    /// Read from `from` (absolute byte offset). Returns the slice plus the new
    /// total, clamped to the still-resident window.
    pub(crate) fn read_from(&self, from: usize) -> (String, usize, bool) {
        let total = self.total();
        let start = from.max(self.dropped_prefix);
        let rel = start - self.dropped_prefix;
        let truncated = from < self.dropped_prefix;
        if rel >= self.len {
            return (String::new(), total, truncated);
        }

        let read_start = (self.start + rel) % MAX_OUTPUT_BYTES;
        let read_len = self.len - rel;
        let first = read_len.min(MAX_OUTPUT_BYTES - read_start);
        let mut bytes = Vec::with_capacity(read_len);
        bytes.extend_from_slice(&self.data[read_start..read_start + first]);
        if first < read_len {
            bytes.extend_from_slice(&self.data[..read_len - first]);
        }
        let output = decode_terminal_bytes(&bytes);
        (output, total, truncated)
    }
}

fn decode_terminal_bytes(bytes: &[u8]) -> String {
    let has_little_endian_bom = bytes.starts_with(&[0xff, 0xfe]);
    let units = bytes.len() / 2;
    let zero_high_bytes = bytes.chunks_exact(2).filter(|pair| pair[1] == 0).count();
    let looks_like_little_endian_utf16 =
        bytes.len() >= 4 && bytes.len().is_multiple_of(2) && zero_high_bytes * 4 >= units * 3;
    if has_little_endian_bom || looks_like_little_endian_utf16 {
        let mut decoded = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        if decoded.first() == Some(&0xfeff) {
            decoded.remove(0);
        }
        return String::from_utf16_lossy(&decoded);
    }
    decode_windows_text(bytes)
}

/// Windows console programs commonly emit the active system code page (CP936
/// on Chinese installations) when their output is redirected to a pipe.
/// Prefer UTF-8 so explicitly UTF-8 commands remain unchanged, then fall back
/// to GBK for the legacy code page used by the Windows locale.
#[cfg(any(windows, test))]
fn decode_windows_text(bytes: &[u8]) -> String {
    if std::str::from_utf8(bytes).is_ok() {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let (decoded, _, _) = encoding_rs::GBK.decode(bytes);
    decoded.into_owned()
}

#[cfg(not(any(windows, test)))]
fn decode_windows_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn annotate_wsl_access_failure(output: &mut String) {
    if !output.contains("Wsl/Service/E_ACCESSDENIED")
        && !output.contains("Wsl/EnumerateDistros/Service/E_ACCESSDENIED")
    {
        return;
    }
    output.push_str(
        "\nOpenAgent could not access WSL from the desktop Runtime. Restart WSL and OpenAgent, or reopen a Windows workspace; changing the inner shell will not bypass this failure.",
    );
}

pub struct TerminalSession {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub started_at: i64,
    /// Owning conversation at spawn time, or `None` when the session was
    /// started outside a scoped turn. Product hosts use this to show each
    /// conversation only the sessions it owns.
    pub conv_id: Option<String>,
    /// Owning branch at spawn time. `None` means the owner is unknown (an
    /// unattributed ancestor, or a caller that has no branch context), so a
    /// host must not hide the session from an arbitrary branch.
    pub branch_id: Option<String>,
    pub status: Mutex<TerminalStatus>,
    pub output: Mutex<TerminalBuffer>,
    /// Cursor used by the compact exec_command/write_stdin surface. The
    /// legacy terminal_read tool remains explicitly cursor-addressed.
    pub read_cursor: Mutex<usize>,
    pub stdin: Mutex<Option<ChildStdin>>,
    pub child: Mutex<Option<Child>>,
    pub wake_hooks: AtomicUsize,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Branch owning the in-flight turn, when the current task is scoped to one.
/// Returns `None` outside a scoped turn and for a scoped turn that selected no
/// branch, so callers can treat both as "owner unknown" instead of "root
/// branch".
fn active_branch_id() -> Option<String> {
    ACTIVE_BRANCH_ID
        .try_with(|branch| branch.clone())
        .ok()
        .flatten()
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Copy, Debug)]
enum ShellKind {
    Powershell,
    Cmd,
    Bash,
    Sh,
}

impl ShellKind {
    fn display_name(self) -> &'static str {
        match self {
            Self::Powershell => "PowerShell",
            Self::Cmd => "cmd",
            Self::Bash => "Bash",
            Self::Sh => "sh",
        }
    }

    fn default_for_platform() -> Self {
        if cfg!(windows) {
            ShellKind::Powershell
        } else {
            ShellKind::Bash
        }
    }

    fn default_for_cwd(cwd: &std::path::Path) -> Self {
        if crate::wsl::parse_windows_path(cwd).is_some() {
            ShellKind::Bash
        } else {
            Self::default_for_platform()
        }
    }

    fn parse(s: &str) -> Result<Self, ToolCallError> {
        match s.trim().to_lowercase().as_str() {
            "powershell" | "pwsh" => Ok(ShellKind::Powershell),
            "cmd" => Ok(ShellKind::Cmd),
            "bash" => Ok(ShellKind::Bash),
            "sh" => Ok(ShellKind::Sh),
            other => Err(ToolCallError(format!(
                "Unknown shell '{}' — use one of: powershell, cmd, bash, sh",
                other
            ))),
        }
    }
}

/// The terminal tool's default for this workspace, with a measured version.
/// A failed probe must not invent a version or prevent a conversation starting.
pub(crate) struct TerminalEnvironment {
    pub shell: &'static str,
    pub version: Option<String>,
}

const SHELL_VERSION_MARKER: &str = "openagent-shell-version:";

fn parse_shell_version(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let version = line.strip_prefix(SHELL_VERSION_MARKER)?.trim();
        (!version.is_empty()
            && version.len() <= 128
            && version.starts_with(|c: char| c.is_ascii_digit())
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".()-_+".contains(c)))
        .then(|| version.to_string())
    })
}

async fn probe_shell_version(mut command: Command, timeout: std::time::Duration) -> Option<String> {
    configure_terminal_child_for_spawn(&mut command, Stdio::null());
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_shell_version(&String::from_utf8_lossy(&output.stdout))
}

pub(crate) async fn default_terminal_environment(
    workspace_path: Option<&str>,
) -> TerminalEnvironment {
    let cwd = workspace_path
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let shell = ShellKind::default_for_cwd(&cwd);
    let probe = match shell {
        ShellKind::Powershell => {
            "[Console]::Out.WriteLine('openagent-shell-version:' + $PSVersionTable.PSVersion.ToString())"
        }
        ShellKind::Bash => "printf 'openagent-shell-version:%s\\n' \"$BASH_VERSION\"",
        // Neither cmd nor sh is a platform/workspace default.
        ShellKind::Cmd | ShellKind::Sh => unreachable!("unsupported default shell"),
    };
    let version = match build_shell_command(shell, probe, &cwd, None) {
        Ok(command) => probe_shell_version(command, std::time::Duration::from_secs(3)).await,
        Err(_) => None,
    };
    TerminalEnvironment {
        shell: shell.display_name(),
        version,
    }
}

/// Build a `tokio::process::Command` for the chosen shell.
///
/// On Windows the pwsh binary is preferred (newer, cross-shell-compatible),
/// falling back to `powershell.exe` which is always present.
fn build_shell_command(
    shell: ShellKind,
    command: &str,
    cwd: &std::path::Path,
    env: Option<&HashMap<String, String>>,
) -> Result<Command, ToolCallError> {
    build_shell_command_with_options(
        shell,
        command,
        cwd,
        env,
        ShellOptions {
            login: crate::wsl::parse_windows_path(cwd).is_some(),
            refresh_environment: true,
        },
    )
}

fn build_shell_command_with_options(
    shell: ShellKind,
    command: &str,
    cwd: &Path,
    env: Option<&HashMap<String, String>>,
    options: ShellOptions,
) -> Result<Command, ToolCallError> {
    #[cfg(windows)]
    if let Some(wsl) = crate::wsl::parse_windows_path(cwd) {
        let mut cmd = Command::new("wsl.exe");
        cmd.args([
            "--distribution",
            &wsl.distribution,
            "--cd",
            &wsl.linux_path,
            "--exec",
        ]);
        if let Some(env) = env.filter(|env| !env.is_empty()) {
            cmd.arg("env");
            for (key, value) in env {
                if key.is_empty() || key.contains(['=', '\0']) {
                    return Err(ToolCallError(format!(
                        "Invalid environment variable name '{key}'"
                    )));
                }
                cmd.arg(format!("{key}={value}"));
            }
        }
        match shell {
            ShellKind::Powershell => {
                cmd.args(["pwsh", "-NoLogo", "-NonInteractive"]);
                if !options.login {
                    cmd.arg("-NoProfile");
                }
                cmd.args(["-Command", command]);
            }
            ShellKind::Cmd => {
                return Err(ToolCallError(
                    "The cmd shell is not available inside a WSL workspace; use bash, sh, or PowerShell installed in the distribution"
                        .to_string(),
                ));
            }
            ShellKind::Bash => {
                cmd.args(["bash", if options.login { "-lc" } else { "-c" }, command]);
            }
            ShellKind::Sh => {
                cmd.args(["sh", if options.login { "-lc" } else { "-c" }, command]);
            }
        }
        cmd.kill_on_drop(true);
        return Ok(cmd);
    }

    let refreshed = options
        .refresh_environment
        .then(environment::refreshed)
        .transpose()?;
    let path = env
        .and_then(|env| {
            env.iter().find(|(name, _)| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case("PATH")
                } else {
                    *name == "PATH"
                }
            })
        })
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| {
            refreshed
                .as_ref()
                .and_then(|env| {
                    env.iter().find(|(name, _)| {
                        if cfg!(windows) {
                            name.to_string_lossy().eq_ignore_ascii_case("PATH")
                        } else {
                            *name == std::ffi::OsStr::new("PATH")
                        }
                    })
                })
                .map(|(_, value)| value.clone())
        })
        .or_else(|| std::env::var_os("PATH"));
    let locate = |name: &str| which::which_in(name, path.as_deref(), cwd);
    let mut cmd = match shell {
        ShellKind::Powershell => {
            let exe = locate("pwsh")
                .or_else(|_| locate("powershell"))
                .map_err(|e| ToolCallError(format!("Cannot locate PowerShell: {e}")))?;
            let mut c = Command::new(exe);
            c.args(["-NoLogo", "-NonInteractive"]);
            if !options.login {
                c.arg("-NoProfile");
            }
            c.args(["-Command", command]);
            c
        }
        ShellKind::Cmd => {
            let mut c = Command::new(
                locate("cmd").map_err(|e| ToolCallError(format!("Cannot locate cmd: {e}")))?,
            );
            c.args(["/C", command]);
            c
        }
        ShellKind::Bash => {
            let exe =
                locate("bash").map_err(|e| ToolCallError(format!("Cannot locate bash: {e}")))?;
            let mut c = Command::new(exe);
            c.args([if options.login { "-lc" } else { "-c" }, command]);
            c
        }
        ShellKind::Sh => {
            let mut c = Command::new(
                locate("sh").map_err(|e| ToolCallError(format!("Cannot locate sh: {e}")))?,
            );
            c.args([if options.login { "-lc" } else { "-c" }, command]);
            c
        }
    };
    cmd.current_dir(cwd);
    if let Some(refreshed) = refreshed {
        // Per-key removal also survives backends that serialize the ambient
        // environment. Apply everything before sandbox preparation.
        for (name, _) in std::env::vars_os() {
            if !refreshed.keys().any(|candidate| {
                candidate == &name
                    || (cfg!(windows)
                        && candidate
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&name.to_string_lossy()))
            }) {
                cmd.env_remove(name);
            }
        }
        cmd.envs(refreshed);
    }
    if let Some(env) = env {
        for (key, value) in env {
            let name = cmd
                .as_std()
                .get_envs()
                .map(|(name, _)| name)
                .find(|name| {
                    if cfg!(windows) {
                        name.to_string_lossy().eq_ignore_ascii_case(key)
                    } else {
                        *name == std::ffi::OsStr::new(key)
                    }
                })
                .map(std::ffi::OsStr::to_os_string)
                .unwrap_or_else(|| key.into());
            cmd.env(name, value);
        }
    }
    cmd.kill_on_drop(true);
    Ok(cmd)
}

fn configure_terminal_child_for_spawn(command: &mut Command, stdin: Stdio) {
    // The process sandbox may replace the original shell command with a
    // wrapper. Apply the Windows creation policy only after that replacement
    // so the command that is actually spawned cannot allocate a console.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
}

/// Confine an already-built automation command under the session profile.
///
/// A plugin command carries the policy its own package launch resolved, so it is
/// confined by exactly the profile the plugin's MCP servers and daemon get
/// instead of re-deriving one here. Hook commands are user configuration and
/// keep inheriting the session profile.
async fn apply_process_sandbox(
    command: Command,
    cwd: &std::path::Path,
    config: &Arc<Mutex<Config>>,
    workspace: &WorkspaceArc,
    process_sandbox: Option<&SharedProcessSandbox>,
    plugin_policy: Option<&PluginProcessPolicy>,
) -> Result<Command, ToolCallError> {
    let Some(process_sandbox) = process_sandbox else {
        return Ok(command);
    };
    if let Some(policy) = plugin_policy {
        return match policy {
            // A managed plugin policy anchors on the active workspace, so a
            // plugin command has the same requirement a session-profile command
            // has: without a workspace there is no root it may run in.
            PluginProcessPolicy::Managed(policy) => {
                if workspace.lock().await.is_none() {
                    return Err(ToolCallError(
                        "Managed process sandbox requires an active workspace".to_string(),
                    ));
                }
                policy
                    .confine_command(command, cwd.to_path_buf(), process_sandbox)
                    .await
                    .map_err(|error| {
                        ToolCallError(format!("Process sandbox preparation failed: {error}"))
                    })
            }
            PluginProcessPolicy::Unmanaged { plugin_id, reason } => {
                tracing::warn!(
                    plugin = %plugin_id,
                    exemption = %reason,
                    "plugin command runs outside the process sandbox"
                );
                Ok(command)
            }
        };
    }
    let permission_profile = config.lock().await.permission_profile.clone();
    if !matches!(
        permission_profile,
        crate::permissions::PermissionProfile::Managed { .. }
    ) {
        return Ok(command);
    }
    let workspace_root = workspace.lock().await.clone().ok_or_else(|| {
        ToolCallError("Managed process sandbox requires an active workspace".to_string())
    })?;
    crate::process_sandbox::prepare_managed_process(
        command,
        cwd.to_path_buf(),
        &permission_profile,
        std::path::Path::new(&workspace_root),
        process_sandbox,
    )
    .await
    .map_err(|error| ToolCallError(format!("Process sandbox preparation failed: {error}")))
}

pub(crate) fn approval_key_for_conversation(
    conv_id: &str,
    tool: &str,
    arguments: &serde_json::Value,
) -> Result<String, ToolCallError> {
    // Normalize omitted defaults identically on initial execution and resume.
    let mut normalized = match tool {
        "exec_command" => serde_json::to_value(
            serde_json::from_value::<ExecCommandArgs>(arguments.clone())
                .map_err(|error| ToolCallError(error.to_string()))?,
        ),
        "terminal_exec" => serde_json::to_value(
            serde_json::from_value::<TerminalExecArgs>(arguments.clone())
                .map_err(|error| ToolCallError(error.to_string()))?,
        ),
        "terminal_start" => serde_json::to_value(
            serde_json::from_value::<TerminalStartArgs>(arguments.clone())
                .map_err(|error| ToolCallError(error.to_string()))?,
        ),
        _ => return Err(ToolCallError(format!("Unsupported terminal tool: {tool}"))),
    }
    .map_err(|error| ToolCallError(error.to_string()))?;
    normalized.sort_all_objects();
    Ok(format!("{conv_id}\u{1f}{tool}\u{1f}{normalized}"))
}

/// Return a reason when a command cannot be proven to be a workspace-local,
/// read-only command.  Shell is deliberately treated as an unsafe language: a
/// command is allowed only when it belongs to the small allow-list below.
fn command_requires_approval(command: &str) -> Option<&'static str> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Some("The command is empty");
    }
    if trimmed.contains([';', '&', '|', '>', '<', '`', '$', '\n', '\r', '(', ')']) {
        return Some("Shell chaining, redirection, substitution, or grouping is not auto-approved");
    }
    let words: Vec<_> = trimmed.split_whitespace().collect();
    let program = words[0]
        .trim_matches(|c| c == '\'' || c == '"')
        .to_ascii_lowercase();
    let safe_program = matches!(
        program.as_str(),
        "git" | "rg" | "grep" | "ls" | "dir" | "pwd" | "cat" | "type" | "get-content"
    );
    if !safe_program {
        return Some("Only read-only inspection commands are auto-approved");
    }
    if program == "git" {
        let subcommand = words.get(1).map(|s| s.to_ascii_lowercase());
        if !matches!(
            subcommand.as_deref(),
            Some(
                "status"
                    | "diff"
                    | "log"
                    | "show"
                    | "branch"
                    | "rev-parse"
                    | "ls-files"
                    | "remote"
                    | "tag"
            )
        ) {
            return Some("This Git subcommand can modify state or access remotes");
        }
        const SAFE_GIT_FLAGS: &[&str] = &[
            "--",
            "--short",
            "--porcelain",
            "--branch",
            "--stat",
            "--name-only",
            "--name-status",
            "--cached",
            "--staged",
            "--no-ext-diff",
            "--oneline",
            "--decorate",
            "--all",
            "--tags",
            "--remotes",
            "--contains",
            "--merged",
            "--no-merges",
            "-a",
            "-r",
            "-v",
            "-vv",
        ];
        if words
            .iter()
            .skip(2)
            .any(|word| word.starts_with('-') && !SAFE_GIT_FLAGS.contains(word))
        {
            return Some("This Git option is not in the read-only auto-approval allow-list");
        }
    }
    if (program == "rg" || program == "grep")
        && words
            .iter()
            .any(|w| w.eq_ignore_ascii_case("--pre") || w.eq_ignore_ascii_case("--pre-glob"))
    {
        return Some("Commands that run a preprocessor are not auto-approved");
    }
    None
}

async fn require_terminal_approval(
    config: &Arc<Mutex<Config>>,
    runtime_handle: &SharedRuntimeHandle,
    grants: &TerminalApprovalGrants,
    tool: &str,
    command: &str,
    arguments: &serde_json::Value,
    reason: &'static str,
) -> Result<Option<String>, ToolCallError> {
    let Ok(conv_id) = ACTIVE_CONV_ID.try_with(|id| id.clone()) else {
        return Err(ToolCallError(format!("Terminal command requires approval: {reason}. It cannot run outside an interactive chat.")));
    };
    let key = approval_key_for_conversation(&conv_id, tool, arguments)?;
    if grants.lock().await.remove(&key) {
        return Ok(None);
    }
    let config_guard = config.lock().await;
    let approval_config = config_guard.flash_agents.tool_approval.clone();
    let approval_mode = config_guard.approval_mode;
    let classifier_config = config_guard.clone();
    drop(config_guard);
    match approval_mode {
        ApprovalMode::Off => return Ok(None),
        ApprovalMode::Auto => {
            let args = arguments.to_string();
            match crate::tool_approval::classify_with_flash(&classifier_config, tool, &args).await {
                crate::tool_approval::ApprovalDecision::Allow => return Ok(None),
                crate::tool_approval::ApprovalDecision::Deny(reason) => {
                    return Err(ToolCallError(format!("Terminal command denied: {reason}")));
                }
                crate::tool_approval::ApprovalDecision::Require(_) => {}
            }
        }
        ApprovalMode::Manual => {}
    }
    let runtime = runtime_handle
        .get()
        .ok_or_else(|| ToolCallError("OpenAgent runtime is not initialised yet".into()))?
        .clone();
    let translate = |key: &str| runtime.translate(key, key);
    let localized_reason = match reason {
        "The command references a path outside the workspace" => {
            translate("terminal_approval_path_escape")
        }
        "Only read-only inspection commands are auto-approved" => {
            translate("terminal_approval_unsafe_command")
        }
        "Shell chaining, redirection, substitution, or grouping is not auto-approved" => {
            translate("terminal_approval_shell_syntax")
        }
        "This Git subcommand can modify state or access remotes" => {
            translate("terminal_approval_git_command")
        }
        "This Git option is not in the read-only auto-approval allow-list" => {
            translate("terminal_approval_git_option")
        }
        "Commands that run a preprocessor are not auto-approved" => {
            translate("terminal_approval_preprocessor")
        }
        "Custom environment variables are not auto-approved" => {
            translate("terminal_approval_environment")
        }
        _ => reason.to_string(),
    };
    let mut description = format!(
        "{localized_reason}. {}\n\n{command}",
        translate("terminal_approval_review")
    );
    if !approval_config.prompt.trim().is_empty() {
        description.push_str("\n\n");
        description.push_str(approval_config.prompt.trim());
    }
    let request = AskUserRequestPayload {
        request_id: uuid::Uuid::new_v4().to_string(),
        conv_id: ACTIVE_CONV_ID.try_with(|id| id.clone()).ok(),
        kind: Some("tool_approval".to_string()),
        title: Some(translate("terminal_approval_title")),
        description: Some(description),
        fields: vec![AskUserField::Confirm {
            name: "approved".to_string(),
            label: translate("terminal_approval_confirm"),
            default: Some(false),
        }],
        submit_label: Some(translate("terminal_approval_submit")),
        cancel_label: Some(translate("terminal_approval_deny")),
    };
    runtime
        .state()
        .events
        .emit("chat-user-input-request", &request)
        .map_err(|e| ToolCallError(format!("Failed to request terminal approval: {e}")))?;
    Ok(Some(
        serde_json::to_string(&AskUserInterruptEnvelope {
            marker: true,
            kind: "ask_user".to_string(),
            request,
        })
        .map_err(|e| ToolCallError(e.to_string()))?,
    ))
}

async fn resolve_cwd(
    raw: Option<&str>,
    workspace: &WorkspaceArc,
) -> Result<PathBuf, ToolCallError> {
    let raw = raw.unwrap_or(".");
    let workspace = workspace.lock().await.clone();
    Ok(match workspace {
        Some(root) => crate::wsl::resolve_input_path(std::path::Path::new(&root), raw),
        None => PathBuf::from(raw),
    })
}

async fn build_plugin_command(
    command: &str,
    cwd: &Path,
    environment: &[(String, String)],
) -> Result<Command, ToolCallError> {
    let value = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| PathBuf::from(value))
            .ok_or_else(|| ToolCallError(format!("Plugin command requires {name}")))
    };
    let root = tokio::fs::canonicalize(value("PLUGIN_ROOT")?)
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let executable = tokio::fs::canonicalize(command)
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    if !executable.starts_with(&root)
        || !tokio::fs::metadata(&executable)
            .await
            .map_err(|error| ToolCallError(error.to_string()))?
            .is_file()
    {
        return Err(ToolCallError(
            "Plugin command leaves its package root".into(),
        ));
    }
    let launch =
        crate::agent_plugins::executable_launch(&root, &executable, &value("PLUGIN_DATA")?);
    let mut command = Command::new(launch.program);
    command.args(launch.args).current_dir(cwd);
    Ok(command)
}

pub(crate) struct AutomationCommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

/// Execute a user-configured lifecycle command in the active workspace.
/// Hook commands are already explicitly trusted configuration, so approval is
/// not requested again; managed filesystem and network policy still applies.
///
/// `plugin_policy` is `Some` only for a command an Agent Plugin package
/// contributed, which supplies the policy the package launch resolved for it.
/// `plugin_env` carries the package identity variables (`PLUGIN_ROOT`,
/// `PLUGIN_DATA`) to that same child; it is empty for host-owned commands.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_automation_command(
    config: &Arc<Mutex<Config>>,
    workspace: &WorkspaceArc,
    process_sandbox: Option<&SharedProcessSandbox>,
    plugin_policy: Option<&PluginProcessPolicy>,
    plugin_env: &[(String, String)],
    command: &str,
    input: &[u8],
    timeout_secs: u64,
) -> Result<AutomationCommandOutput, ToolCallError> {
    let cwd = resolve_cwd(Some("."), workspace).await?;
    let mut cmd = if plugin_policy.is_some() {
        build_plugin_command(command, &cwd, plugin_env).await?
    } else {
        build_shell_command(ShellKind::default_for_cwd(&cwd), command, &cwd, None)?
    };
    for (key, value) in plugin_env {
        cmd.env(key, value);
    }
    cmd =
        apply_process_sandbox(cmd, &cwd, config, workspace, process_sandbox, plugin_policy).await?;
    configure_terminal_child_for_spawn(&mut cmd, Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|error| ToolCallError(format!("spawn failed: {error}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| ToolCallError("Failed to open hook command stdin".into()))?;
    stdin
        .write_all(input)
        .await
        .map_err(|error| ToolCallError(format!("hook stdin failed: {error}")))?;
    stdin
        .shutdown()
        .await
        .map_err(|error| ToolCallError(format!("hook stdin close failed: {error}")))?;
    drop(stdin);

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolCallError("Failed to capture hook stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolCallError("Failed to capture hook stderr".into()))?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs.clamp(1, MAX_FG_TIMEOUT_SECS)),
        async {
            let (status, stdout, stderr) = tokio::join!(
                child.wait(),
                read_limited_output(stdout, MAX_FG_OUTPUT_BYTES),
                read_limited_output(stderr, MAX_FG_OUTPUT_BYTES),
            );
            Ok::<_, std::io::Error>((status?, stdout?, stderr?))
        },
    )
    .await;

    match result {
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Ok(AutomationCommandOutput {
                stdout: String::new(),
                stderr: format!("timed out after {timeout_secs}s"),
                exit_code: None,
                timed_out: true,
            })
        }
        Ok(Err(error)) => Err(ToolCallError(format!("command failed: {error}"))),
        Ok(Ok((status, (stdout, _), (stderr, _)))) => Ok(AutomationCommandOutput {
            stdout,
            stderr,
            exit_code: status.code(),
            timed_out: false,
        }),
    }
}

// ─── terminal_exec (foreground) ──────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
pub struct TerminalExecArgs {
    pub command: String,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default = "default_true")]
    pub login: bool,
    #[serde(default = "default_true")]
    pub refresh_environment: bool,
}

#[derive(Serialize)]
pub struct TerminalExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
}

pub struct TerminalExecTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub sessions: TerminalSessions,
    pub runtime_handle: SharedRuntimeHandle,
    pub approval_grants: TerminalApprovalGrants,
    pub process_sandbox: Option<SharedProcessSandbox>,
}

impl Tool for TerminalExecTool {
    const NAME: &'static str = "terminal_exec";
    type Error = ToolCallError;
    type Args = TerminalExecArgs;
    type Output = String;

    fn description(&self) -> String {
        "Run a shell command. By default this BLOCKS until completion and returns stdout, stderr, and exit code. Set `background=true` for a persistent dev server, watcher, or interactive process; that returns a session id immediately and the session can be managed with terminal_read, terminal_write, terminal_kill, and terminal_list. Relative cwd values resolve against the workspace. The default shell is bash inside WSL workspaces, PowerShell in local Windows workspaces, and bash on other platforms. Sandbox mode controls whether paths may escape the workspace. Foreground output is capped at 200KB.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "command": { "type": "string", "description": "Command line to execute through the chosen shell." },
                "background": { "type": "boolean", "description": "Keep the command running in a managed background session and return its session id immediately (default false)." },
                "cwd": { "type": "string", "description": "Working directory (relative to workspace, default: workspace root)." },
                "shell": { "type": "string", "enum": ["powershell", "cmd", "bash", "sh"], "description": "Shell to execute under. Defaults: bash in WSL, powershell in local Windows workspaces, bash on other platforms." },
                "timeout_secs": { "type": "integer", "description": "Foreground only: kill the process after this many seconds (default 30, max 300)." },
                "env": { "type": "object", "description": "Extra environment variables for this command only; override refreshed values.", "additionalProperties": { "type": "string" } },
                "login": { "type": "boolean", "description": "Load shell startup configuration (default true). False skips PowerShell profiles and POSIX login startup." },
                "refresh_environment": { "type": "boolean", "description": "Read current Windows system/user environment before launch (default true). False uses the Runtime launch environment. In WSL/POSIX, login startup reads shell configuration." }
            },
            "required": ["command"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: TerminalExecArgs,
    ) -> Result<String, ToolCallError> {
        let reason = command_requires_approval(&args.command).or_else(|| {
            args.env
                .as_ref()
                .filter(|env| !env.is_empty())
                .map(|_| "Custom environment variables are not auto-approved")
        });
        if let Some(reason) = reason {
            if let Some(interrupt) = require_terminal_approval(
                &self.config,
                &self.runtime_handle,
                &self.approval_grants,
                Self::NAME,
                &args.command,
                &serde_json::to_value(&args).map_err(|error| ToolCallError(error.to_string()))?,
                reason,
            )
            .await?
            {
                return Ok(interrupt);
            }
        }
        let timeout_secs = args
            .timeout_secs
            .unwrap_or(DEFAULT_FG_TIMEOUT_SECS)
            .min(MAX_FG_TIMEOUT_SECS);

        let cwd = resolve_cwd(args.cwd.as_deref(), &self.workspace).await?;
        let shell = match args.shell.as_deref() {
            Some(s) => ShellKind::parse(s)?,
            None => ShellKind::default_for_cwd(&cwd),
        };
        if args.background {
            return start_background_session(
                args.command,
                cwd,
                shell,
                args.env,
                ShellOptions {
                    login: args.login,
                    refresh_environment: args.refresh_environment,
                },
                &self.sessions,
                &self.config,
                &self.workspace,
                self.process_sandbox.as_ref(),
            )
            .await;
        }
        let mut cmd = build_shell_command_with_options(
            shell,
            &args.command,
            &cwd,
            args.env.as_ref(),
            ShellOptions {
                login: args.login,
                refresh_environment: args.refresh_environment,
            },
        )?;
        cmd = apply_process_sandbox(
            cmd,
            &cwd,
            &self.config,
            &self.workspace,
            self.process_sandbox.as_ref(),
            // An agent shell command is not an Agent Plugin process, so it
            // inherits the session profile.
            None,
        )
        .await?;
        configure_terminal_child_for_spawn(&mut cmd, Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|error| ToolCallError(format!("spawn failed: {error}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolCallError("Failed to capture stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolCallError("Failed to capture stderr".into()))?;

        let result = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            let (status, stdout, stderr) = tokio::join!(
                child.wait(),
                read_limited_output(stdout, MAX_FG_OUTPUT_BYTES),
                read_limited_output(stderr, MAX_FG_OUTPUT_BYTES),
            );
            Ok::<_, std::io::Error>((status?, stdout?, stderr?))
        })
        .await;

        match result {
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                Ok(serde_json::to_string(&TerminalExecOutput {
                    stdout: String::new(),
                    stderr: format!("[terminal_exec] timed out after {timeout_secs}s"),
                    exit_code: None,
                    timed_out: true,
                    truncated: false,
                })
                .map_err(|e| ToolCallError(e.to_string()))?)
            }
            Ok(Err(e)) => Err(ToolCallError(format!("command failed: {e}"))),
            Ok(Ok((status, stdout, stderr))) => {
                let (stdout, stdout_truncated) = stdout;
                let (stderr, stderr_truncated) = stderr;
                serde_json::to_string(&TerminalExecOutput {
                    stdout,
                    stderr,
                    exit_code: status.code(),
                    timed_out: false,
                    truncated: stdout_truncated || stderr_truncated,
                })
                .map_err(|e| ToolCallError(e.to_string()))
            }
        }
    }
}

async fn read_limited_output<R: AsyncRead + Unpin>(
    mut reader: R,
    max: usize,
) -> std::io::Result<(String, bool)> {
    let mut retained = Vec::with_capacity(max.min(8192));
    let mut discarded = false;
    let mut chunk = [0u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if retained.len() < max {
            let keep = (max - retained.len()).min(read);
            retained.extend_from_slice(&chunk[..keep]);
            discarded |= keep < read;
        } else {
            discarded = true;
        }
    }
    let output = if discarded {
        format!(
            "{}\n[...output truncated at {max} bytes]",
            decode_terminal_bytes(&retained)
        )
    } else {
        decode_terminal_bytes(&retained)
    };
    Ok((output, discarded))
}

// ─── terminal_start (background) ─────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
pub struct TerminalStartArgs {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default = "default_true")]
    pub login: bool,
    #[serde(default = "default_true")]
    pub refresh_environment: bool,
}

#[derive(Serialize, Deserialize)]
pub struct TerminalStartOutput {
    pub session_id: String,
    pub status: String,
}

pub struct TerminalStartTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub sessions: TerminalSessions,
    pub runtime_handle: SharedRuntimeHandle,
    pub approval_grants: TerminalApprovalGrants,
    pub process_sandbox: Option<SharedProcessSandbox>,
}

impl Tool for TerminalStartTool {
    const NAME: &'static str = "terminal_start";
    type Error = ToolCallError;
    type Args = TerminalStartArgs;
    type Output = String;

    fn description(&self) -> String {
        "Spawn a shell command in the BACKGROUND and return immediately. Output is captured to an in-memory ring buffer (256KB per session). Use this for dev servers, watchers, REPLs, or anything you want to inspect over multiple turns. Follow up with terminal_read / terminal_write / terminal_kill / terminal_list. Sessions die when the app exits.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "command": { "type": "string", "description": "Command line to execute through the chosen shell." },
                "cwd": { "type": "string", "description": "Working directory (relative to workspace, default: workspace root)." },
                "shell": { "type": "string", "enum": ["powershell", "cmd", "bash", "sh"], "description": "Shell to execute under. Defaults: bash in WSL, powershell in local Windows workspaces, bash on other platforms." },
                "env": { "type": "object", "description": "Per-command overrides, applied after environment refresh.", "additionalProperties": { "type": "string" } },
                "login": { "type": "boolean", "description": "Load PowerShell profiles or POSIX login startup (default true); false skips them." },
                "refresh_environment": { "type": "boolean", "description": "Read current Windows system/user environment before launch (default true). False uses the Runtime launch environment. WSL uses distribution login startup." }
            },
            "required": ["command"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: TerminalStartArgs,
    ) -> Result<String, ToolCallError> {
        let reason = command_requires_approval(&args.command).or_else(|| {
            args.env
                .as_ref()
                .filter(|env| !env.is_empty())
                .map(|_| "Custom environment variables are not auto-approved")
        });
        if let Some(reason) = reason {
            if let Some(interrupt) = require_terminal_approval(
                &self.config,
                &self.runtime_handle,
                &self.approval_grants,
                Self::NAME,
                &args.command,
                &serde_json::to_value(&args).map_err(|error| ToolCallError(error.to_string()))?,
                reason,
            )
            .await?
            {
                return Ok(interrupt);
            }
        }
        let cwd = resolve_cwd(args.cwd.as_deref(), &self.workspace).await?;
        let shell = match args.shell.as_deref() {
            Some(s) => ShellKind::parse(s)?,
            None => ShellKind::default_for_cwd(&cwd),
        };
        start_background_session(
            args.command,
            cwd,
            shell,
            args.env,
            ShellOptions {
                login: args.login,
                refresh_environment: args.refresh_environment,
            },
            &self.sessions,
            &self.config,
            &self.workspace,
            self.process_sandbox.as_ref(),
        )
        .await
    }
}

async fn start_background_session(
    command: String,
    cwd: PathBuf,
    shell: ShellKind,
    env: Option<HashMap<String, String>>,
    options: ShellOptions,
    sessions: &TerminalSessions,
    config: &Arc<Mutex<Config>>,
    workspace: &WorkspaceArc,
    process_sandbox: Option<&SharedProcessSandbox>,
) -> Result<String, ToolCallError> {
    // Cap total sessions, but only count those still running so the agent
    // doesn't get stuck once long-finished sessions accumulate.
    {
        let map = sessions.lock().await;
        let mut running = 0usize;
        for session in map.values() {
            if matches!(*session.status.lock().await, TerminalStatus::Running) {
                running += 1;
            }
        }
        if running >= MAX_ACTIVE_SESSIONS {
            return Err(ToolCallError(format!(
                "Active terminal session limit reached ({MAX_ACTIVE_SESSIONS}). Kill one before starting another."
            )));
        }
    }

    let mut cmd = build_shell_command_with_options(shell, &command, &cwd, env.as_ref(), options)?;
    // A background agent shell command is not an Agent Plugin process, so it
    // inherits the session profile.
    cmd = apply_process_sandbox(cmd, &cwd, config, workspace, process_sandbox, None).await?;
    configure_terminal_child_for_spawn(&mut cmd, Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| ToolCallError(format!("spawn failed: {e}")))?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolCallError("Failed to capture stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolCallError("Failed to capture stderr".into()))?;

    let id = uuid::Uuid::new_v4().to_string();
    let session = Arc::new(TerminalSession {
        id: id.clone(),
        command,
        cwd: crate::wsl::display_path(&cwd.to_string_lossy()),
        started_at: now_secs(),
        conv_id: ACTIVE_CONV_ID.try_with(|c| c.clone()).ok(),
        branch_id: active_branch_id(),
        status: Mutex::new(TerminalStatus::Running),
        output: Mutex::new(TerminalBuffer::new()),
        read_cursor: Mutex::new(0),
        stdin: Mutex::new(stdin),
        child: Mutex::new(Some(child)),
        wake_hooks: AtomicUsize::new(0),
    });

    // Reader tasks stream both pipes into the shared buffer. The process
    // monitor joins them before publishing a terminal status so a read that
    // returns on completion includes the process's trailing output.
    let stdout_reader = {
        let session = session.clone();
        tokio::spawn(async move { pipe_into_buffer(stdout, &session.output).await })
    };
    let stderr_reader = {
        let session = session.clone();
        tokio::spawn(async move { pipe_into_buffer(stderr, &session.output).await })
    };
    // Poll without holding the child lock across its lifetime. `terminal_kill`
    // must be able to acquire the same lock and call `start_kill`.
    {
        let session = session.clone();
        tokio::spawn(async move {
            loop {
                let result = {
                    let mut child_opt = session.child.lock().await;
                    let Some(child) = child_opt.as_mut() else {
                        return;
                    };
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            child_opt.take();
                            Some(Ok(status))
                        }
                        Ok(None) => None,
                        Err(error) => {
                            child_opt.take();
                            Some(Err(error))
                        }
                    }
                };
                if let Some(result) = result {
                    let _ = stdout_reader.await;
                    let _ = stderr_reader.await;
                    let mut status = session.status.lock().await;
                    if !matches!(*status, TerminalStatus::Killed) {
                        *status = match result {
                            Ok(exit) => TerminalStatus::Exited {
                                code: exit.code().unwrap_or(-1),
                            },
                            Err(error) => TerminalStatus::Failed {
                                error: error.to_string(),
                            },
                        };
                    }
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
    }

    sessions.lock().await.insert(id.clone(), session);
    serde_json::to_string(&TerminalStartOutput {
        session_id: id,
        status: "running".to_string(),
    })
    .map_err(|e| ToolCallError(e.to_string()))
}

/// Execute the exact terminal tool call represented by an approval request.
/// The caller must install the matching single-use grant first.
pub(crate) async fn execute_approved_terminal_call(
    tool: &str,
    arguments: serde_json::Value,
    config: Arc<Mutex<Config>>,
    workspace: WorkspaceArc,
    sessions: TerminalSessions,
    runtime_handle: SharedRuntimeHandle,
    approval_grants: TerminalApprovalGrants,
    process_sandbox: Option<SharedProcessSandbox>,
) -> Result<String, ToolCallError> {
    match tool {
        "exec_command" => {
            let args: ExecCommandArgs = serde_json::from_value(arguments)
                .map_err(|e| ToolCallError(format!("Invalid exec_command arguments: {e}")))?;
            ExecCommandTool {
                config,
                workspace,
                sessions,
                runtime_handle,
                approval_grants,
                process_sandbox,
            }
            .call(&mut rig::tool::ToolContext::new(), args)
            .await
        }
        "terminal_exec" => {
            let args: TerminalExecArgs = serde_json::from_value(arguments)
                .map_err(|e| ToolCallError(format!("Invalid terminal_exec arguments: {e}")))?;
            TerminalExecTool {
                config,
                workspace,
                sessions,
                runtime_handle,
                approval_grants,
                process_sandbox,
            }
            .call(&mut rig::tool::ToolContext::new(), args)
            .await
        }
        "terminal_start" => {
            let args: TerminalStartArgs = serde_json::from_value(arguments)
                .map_err(|e| ToolCallError(format!("Invalid terminal_start arguments: {e}")))?;
            TerminalStartTool {
                config,
                workspace,
                sessions,
                runtime_handle,
                approval_grants,
                process_sandbox,
            }
            .call(&mut rig::tool::ToolContext::new(), args)
            .await
        }
        _ => Err(ToolCallError(format!("Unsupported terminal tool: {tool}"))),
    }
}

async fn pipe_into_buffer<R: AsyncReadExt + Unpin>(mut reader: R, buf: &Mutex<TerminalBuffer>) {
    let mut tmp = vec![0u8; 4096];
    loop {
        match reader.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.lock().await.append(&tmp[..n]);
            }
        }
    }
}

// ─── terminal_read ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TerminalReadArgs {
    pub session_id: String,
    #[serde(default)]
    pub from_byte: Option<usize>,
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalReadOutput {
    pub output: String,
    pub next_cursor: usize,
    pub truncated: bool,
    pub status: String,
    pub temporary: bool,
    pub metadata: TerminalPollMetadata,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalPollMetadata {
    pub kind: String,
    pub session_id: String,
    pub command: String,
    pub cwd: String,
    pub started_at: i64,
    pub execution_time_ms: i64,
}

fn terminal_poll_metadata(session: &TerminalSession) -> TerminalPollMetadata {
    TerminalPollMetadata {
        kind: TERMINAL_POLL_METADATA_KIND.to_string(),
        session_id: session.id.clone(),
        command: session.command.clone(),
        cwd: session.cwd.clone(),
        started_at: session.started_at,
        execution_time_ms: now_millis().saturating_sub(session.started_at.saturating_mul(1_000)),
    }
}

pub struct TerminalReadTool {
    pub sessions: TerminalSessions,
}

impl Tool for TerminalReadTool {
    const NAME: &'static str = "terminal_read";
    type Error = ToolCallError;
    type Args = TerminalReadArgs;
    type Output = TerminalReadOutput;

    fn description(&self) -> String {
        "Wait for and read incremental output from a background terminal session. Pass `from_byte` (the previous call's `next_cursor`). While the process is running, the call waits for the full `wait_secs` even when output arrives; it returns early only when the process exits. A running observation is a temporary ToolResult: inspect it, then call terminal_read again or use terminal_write / terminal_kill. `truncated=true` means the buffer overflowed and the earliest bytes were dropped.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "session_id": { "type": "string", "description": "Session id returned by terminal_start or terminal_exec with background=true." },
                "from_byte": { "type": "integer", "description": "Absolute byte offset to start from (use next_cursor from the previous read)." },
                "wait_secs": { "type": "integer", "minimum": 0, "maximum": MAX_READ_WAIT_SECS, "description": "While the process is running, wait this full duration before returning accumulated incremental output (default 10, max 600). Process completion returns early. Use 0 for an immediate snapshot." }
            },
            "required": ["session_id"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: TerminalReadArgs,
    ) -> Result<TerminalReadOutput, ToolCallError> {
        let session = {
            let map = self.sessions.lock().await;
            map.get(&args.session_id)
                .cloned()
                .ok_or_else(|| ToolCallError(format!("Unknown session_id: {}", args.session_id)))?
        };
        let from_byte = args.from_byte.unwrap_or(0);
        let wait_secs = args
            .wait_secs
            .unwrap_or(DEFAULT_READ_WAIT_SECS)
            .min(MAX_READ_WAIT_SECS);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        loop {
            let status = session.status.lock().await.short();
            if status != "running" || tokio::time::Instant::now() >= deadline {
                let (output, next_cursor, truncated) =
                    session.output.lock().await.read_from(from_byte);
                let temporary =
                    status == "running" && session.wake_hooks.load(Ordering::SeqCst) == 0;
                return Ok(TerminalReadOutput {
                    output,
                    next_cursor,
                    truncated,
                    status,
                    temporary,
                    metadata: terminal_poll_metadata(&session),
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

fn terminal_poll_output_value(content: &ToolResultContent) -> Option<serde_json::Value> {
    match content {
        ToolResultContent::Json { value } => Some(value.clone()),
        ToolResultContent::Text(text) => serde_json::from_str(&text.text).ok(),
        ToolResultContent::Image(_) => None,
    }
}

/// Temporary terminal observations remain durable for transcript projection,
/// while the active Rig run omits completed polling pairs from later requests.
pub(crate) fn is_temporary_terminal_result(content: &[ToolResultContent]) -> bool {
    content.iter().any(|content| {
        let Some(value) = terminal_poll_output_value(content) else {
            return false;
        };
        let metadata_kind = value
            .get("metadata")
            .and_then(|metadata| metadata.get("kind"))
            .and_then(serde_json::Value::as_str);
        value.get("temporary").and_then(serde_json::Value::as_bool) == Some(true)
            && metadata_kind == Some(TERMINAL_POLL_METADATA_KIND)
    })
}

fn temporary_terminal_result_ids(message: &Message) -> Option<std::collections::HashSet<String>> {
    let Message::User { content } = message else {
        return None;
    };
    let mut ids = std::collections::HashSet::new();
    for item in content.iter() {
        let UserContent::ToolResult(result) = item else {
            return None;
        };
        let result_content = result.content.iter().cloned().collect::<Vec<_>>();
        if !is_temporary_terminal_result(&result_content) {
            return None;
        }
        ids.insert(result.call.to_string());
    }
    (!ids.is_empty()).then_some(ids)
}

fn projected_terminal_poll_call(
    message: &Message,
    result_ids: &std::collections::HashSet<String>,
) -> Option<Message> {
    let Message::Assistant(assistant) = message else {
        return None;
    };
    let calls = assistant
        .content
        .iter()
        .filter_map(|item| match item {
            AssistantContent::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if calls.is_empty()
        || calls.len() != result_ids.len()
        || calls.iter().any(|call| {
            !matches!(
                call.function.name.as_str(),
                "exec_command" | "write_stdin" | "terminal_read" | "terminal_write"
            ) || !result_ids.contains(&call.id.to_string())
        })
    {
        return None;
    }
    Some(Message::Assistant(assistant.clone().with_content(
        calls.into_iter().map(AssistantContent::ToolCall).collect(),
    )))
}

fn is_matching_terminal_poll_call(
    message: &Message,
    result_ids: &std::collections::HashSet<String>,
) -> bool {
    projected_terminal_poll_call(message, result_ids).is_some()
}

/// Keep the prefix before terminal polling byte-stable. The newest temporary
/// ToolResult remains the request prompt with its matching terminal management
/// ToolCall in history; only older polling pairs are omitted. Once the prompt
/// reports a terminal status, this returns `None` and Rig sends the complete
/// durable chain again.
pub(crate) fn cache_stable_terminal_poll_history<M>(
    history: &[M],
    prompt: &Message,
) -> Option<Vec<M>>
where
    M: std::borrow::Borrow<Message> + Clone + From<Message>,
{
    let current_result_ids = temporary_terminal_result_ids(prompt)?;
    let current_call = projected_terminal_poll_call(history.last()?.borrow(), &current_result_ids)?;

    let mut omit = vec![false; history.len()];
    for index in 1..history.len() {
        let Some(result_ids) = temporary_terminal_result_ids(history[index].borrow()) else {
            continue;
        };
        if is_matching_terminal_poll_call(history[index - 1].borrow(), &result_ids) {
            omit[index - 1] = true;
            omit[index] = true;
        }
    }
    let current_index = history.len() - 1;
    Some(
        history
            .iter()
            .zip(omit)
            .enumerate()
            .filter_map(|(index, (message, omit))| {
                if omit {
                    None
                } else if index == current_index {
                    Some(current_call.clone().into())
                } else {
                    Some(message.clone())
                }
            })
            .collect(),
    )
}

// ─── terminal_write ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TerminalWriteArgs {
    pub session_id: String,
    pub data: String,
    #[serde(default)]
    pub append_newline: Option<bool>,
}

#[derive(Serialize)]
pub struct TerminalWriteOutput {
    pub bytes_written: usize,
    pub status: String,
    pub temporary: bool,
    pub metadata: TerminalPollMetadata,
}

pub struct TerminalWriteTool {
    pub sessions: TerminalSessions,
}

impl Tool for TerminalWriteTool {
    const NAME: &'static str = "terminal_write";
    type Error = ToolCallError;
    type Args = TerminalWriteArgs;
    type Output = TerminalWriteOutput;

    fn description(&self) -> String {
        "Write data to a background session's stdin. Set `append_newline=true` (default) to submit a line. Writing to a running process remains a temporary terminal observation; follow it with terminal_read or terminal_kill.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "session_id": { "type": "string", "description": "Session id returned by terminal_start or terminal_exec with background=true." },
                "data": { "type": "string", "description": "Bytes to write to stdin." },
                "append_newline": { "type": "boolean", "description": "Append \\n after data (default true)." }
            },
            "required": ["session_id", "data"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: TerminalWriteArgs,
    ) -> Result<TerminalWriteOutput, ToolCallError> {
        let session = {
            let map = self.sessions.lock().await;
            map.get(&args.session_id)
                .cloned()
                .ok_or_else(|| ToolCallError(format!("Unknown session_id: {}", args.session_id)))?
        };
        let mut stdin_lock = session.stdin.lock().await;
        let stdin = stdin_lock
            .as_mut()
            .ok_or_else(|| ToolCallError("stdin is not available for this session".into()))?;
        let mut bytes = args.data.into_bytes();
        if args.append_newline.unwrap_or(true) {
            bytes.push(b'\n');
        }
        stdin
            .write_all(&bytes)
            .await
            .map_err(|e| ToolCallError(format!("write_all failed: {e}")))?;
        stdin
            .flush()
            .await
            .map_err(|e| ToolCallError(format!("flush failed: {e}")))?;
        let status = session.status.lock().await.short();
        Ok(TerminalWriteOutput {
            bytes_written: bytes.len(),
            temporary: status == "running",
            status,
            metadata: terminal_poll_metadata(&session),
        })
    }
}

// ─── terminal_kill ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TerminalKillArgs {
    pub session_id: String,
}

#[derive(Serialize)]
pub struct TerminalKillOutput {
    pub status: String,
}

pub struct TerminalKillTool {
    pub sessions: TerminalSessions,
}

impl Tool for TerminalKillTool {
    const NAME: &'static str = "terminal_kill";
    type Error = ToolCallError;
    type Args = TerminalKillArgs;
    type Output = TerminalKillOutput;

    fn description(&self) -> String {
        "Terminate a background terminal session. No-op if the session has already exited."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "session_id": { "type": "string", "description": "Session id returned by terminal_start or terminal_exec with background=true." }
            },
            "required": ["session_id"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: TerminalKillArgs,
    ) -> Result<TerminalKillOutput, ToolCallError> {
        let session = {
            let map = self.sessions.lock().await;
            map.get(&args.session_id)
                .cloned()
                .ok_or_else(|| ToolCallError(format!("Unknown session_id: {}", args.session_id)))?
        };

        // Mark Killed *before* killing so the waiter task does not overwrite
        // our status with an "Exited" report when the OS reaps the child.
        {
            let mut s = session.status.lock().await;
            if matches!(*s, TerminalStatus::Running) {
                *s = TerminalStatus::Killed;
            }
        }

        {
            let mut child_opt = session.child.lock().await;
            if let Some(child) = child_opt.as_mut() {
                let _ = child.start_kill();
            }
        }
        let status = session.status.lock().await.short();
        Ok(TerminalKillOutput { status })
    }
}

// ─── terminal_list ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TerminalListArgs {}

#[derive(Serialize)]
pub struct TerminalListEntry {
    pub session_id: String,
    pub command: String,
    pub cwd: String,
    pub started_at: i64,
    pub status: String,
    /// Owning conversation, or `None` when the session was started outside a
    /// scoped turn or its owner is no longer known.
    pub conv_id: Option<String>,
    /// Owning branch, or `None` when the owner is unknown. Consumers must treat
    /// an unknown owner as visible rather than assigning it to a branch.
    pub branch_id: Option<String>,
}

pub struct TerminalListTool {
    pub sessions: TerminalSessions,
}

impl Tool for TerminalListTool {
    const NAME: &'static str = "terminal_list";
    type Error = ToolCallError;
    type Args = TerminalListArgs;
    type Output = Vec<TerminalListEntry>;

    fn description(&self) -> String {
        "List all known terminal sessions (running and finished) in this app process.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        _args: TerminalListArgs,
    ) -> Result<Vec<TerminalListEntry>, ToolCallError> {
        let map = self.sessions.lock().await;
        let mut entries = Vec::with_capacity(map.len());
        for s in map.values() {
            entries.push(TerminalListEntry {
                session_id: s.id.clone(),
                command: s.command.clone(),
                cwd: s.cwd.clone(),
                started_at: s.started_at,
                status: s.status.lock().await.short(),
                conv_id: s.conv_id.clone(),
                branch_id: s.branch_id.clone(),
            });
        }
        entries.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        Ok(entries)
    }
}

// ─── exec_command / write_stdin ──────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecCommandArgs {
    pub cmd: String,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub yield_time_ms: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default = "default_true")]
    pub login: bool,
    #[serde(default = "default_true")]
    pub refresh_environment: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecCommandOutput {
    pub output: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub truncated: bool,
    pub temporary: bool,
    pub metadata: TerminalPollMetadata,
}

pub struct ExecCommandTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub sessions: TerminalSessions,
    pub runtime_handle: SharedRuntimeHandle,
    pub approval_grants: TerminalApprovalGrants,
    pub process_sandbox: Option<SharedProcessSandbox>,
}

impl Tool for ExecCommandTool {
    const NAME: &'static str = "exec_command";
    type Error = ToolCallError;
    type Args = ExecCommandArgs;
    type Output = String;

    fn description(&self) -> String {
        "Run a shell command in the workspace. New commands refresh Windows system/user environment and load shell startup configuration by default. env overrides apply only to this command; environment changes inside a shell do not propagate to other commands or conversations. Existing background processes retain their environment. Wait up to yield_time_ms (default 10000) and return output; a still-running command returns a session_id. Poll with write_stdin, or register schedule_chat_hook with a terminal condition and that session_id to resume this conversation on exit or matching output. Output is capped by max_output_tokens.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cmd": { "type": "string", "description": "Command line to execute." },
                "workdir": { "type": "string", "description": "Working directory relative to the workspace." },
                "yield_time_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "How long to wait before returning a running session (default 10000ms)." },
                "max_output_tokens": { "type": "integer", "minimum": 1, "description": "Approximate output token limit (four bytes per token)." },
                "shell": { "type": "string", "enum": ["powershell", "cmd", "bash", "sh"] },
                "env": { "type": "object", "description": "Per-command overrides, applied after environment refresh.", "additionalProperties": { "type": "string" } },
                "login": { "type": "boolean", "description": "Load PowerShell profiles or POSIX login startup (default true); false skips them." },
                "refresh_environment": { "type": "boolean", "description": "Explicitly refresh current Windows system/user environment (default true). False uses the Runtime launch environment. WSL uses its distribution environment and login startup." }
            },
            "required": ["cmd"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ExecCommandArgs,
    ) -> Result<String, ToolCallError> {
        let reason = command_requires_approval(&args.cmd).or_else(|| {
            args.env
                .as_ref()
                .filter(|env| !env.is_empty())
                .map(|_| "Custom environment variables are not auto-approved")
        });
        if let Some(reason) = reason {
            if let Some(interrupt) = require_terminal_approval(
                &self.config,
                &self.runtime_handle,
                &self.approval_grants,
                Self::NAME,
                &args.cmd,
                &serde_json::to_value(&args).map_err(|error| ToolCallError(error.to_string()))?,
                reason,
            )
            .await?
            {
                return Ok(interrupt);
            }
        }

        let cwd = resolve_cwd(args.workdir.as_deref(), &self.workspace).await?;
        let shell = match args.shell.as_deref() {
            Some(value) => ShellKind::parse(value)?,
            None => ShellKind::default_for_cwd(&cwd),
        };
        let start = start_background_session(
            args.cmd,
            cwd,
            shell,
            args.env,
            ShellOptions {
                login: args.login,
                refresh_environment: args.refresh_environment,
            },
            &self.sessions,
            &self.config,
            &self.workspace,
            self.process_sandbox.as_ref(),
        )
        .await?;
        let start: TerminalStartOutput = serde_json::from_str(&start)
            .map_err(|e| ToolCallError(format!("invalid terminal session response: {e}")))?;
        let wait_secs = args
            .yield_time_ms
            .unwrap_or(10_000)
            .min(30_000)
            .saturating_add(999)
            / 1_000;
        let mut read = TerminalReadTool {
            sessions: self.sessions.clone(),
        }
        .call(
            &mut rig::tool::ToolContext::new(),
            TerminalReadArgs {
                session_id: start.session_id.clone(),
                from_byte: Some(0),
                wait_secs: Some(wait_secs),
            },
        )
        .await?;
        advance_compact_cursor(&self.sessions, &start.session_id, read.next_cursor).await?;
        annotate_wsl_access_failure(&mut read.output);
        let max_bytes = args.max_output_tokens.unwrap_or(20_000).saturating_mul(4);
        let truncated = truncate_output(&mut read.output, max_bytes);
        let exit_code = read
            .status
            .strip_prefix("exited:")
            .and_then(|code| code.parse().ok());
        let running = read.status == "running";
        serde_json::to_string(&ExecCommandOutput {
            output: read.output,
            status: read.status,
            session_id: running.then_some(start.session_id),
            exit_code,
            truncated: truncated || read.truncated,
            temporary: read.temporary,
            metadata: read.metadata,
        })
        .map_err(|e| ToolCallError(e.to_string()))
    }
}

#[derive(Deserialize)]
pub struct WriteStdinArgs {
    pub session_id: String,
    #[serde(default)]
    pub chars: String,
    #[serde(default)]
    pub yield_time_ms: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
}

pub struct WriteStdinTool {
    pub sessions: TerminalSessions,
}

impl Tool for WriteStdinTool {
    const NAME: &'static str = "write_stdin";
    type Error = ToolCallError;
    type Args = WriteStdinArgs;
    type Output = String;

    fn description(&self) -> String {
        "Write exact characters to a running command and return incremental output. Pass an empty chars string to poll without writing. A running result without a schedule_chat_hook terminal condition is temporary; poll again with session_id or register a condition to wake this conversation automatically.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "session_id": { "type": "string" },
                "chars": { "type": "string", "description": "Characters to write; an empty string only polls." },
                "yield_time_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "How long to wait for output (default 10000ms)." },
                "max_output_tokens": { "type": "integer", "minimum": 1, "description": "Approximate output token limit." }
            },
            "required": ["session_id"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: WriteStdinArgs,
    ) -> Result<String, ToolCallError> {
        if !args.chars.is_empty() {
            TerminalWriteTool {
                sessions: self.sessions.clone(),
            }
            .call(
                &mut rig::tool::ToolContext::new(),
                TerminalWriteArgs {
                    session_id: args.session_id.clone(),
                    data: args.chars,
                    append_newline: Some(false),
                },
            )
            .await?;
        }
        let wait_secs = args
            .yield_time_ms
            .unwrap_or(10_000)
            .min(30_000)
            .saturating_add(999)
            / 1_000;
        let from_byte = compact_cursor(&self.sessions, &args.session_id).await?;
        let session_id = args.session_id.clone();
        let mut read = TerminalReadTool {
            sessions: self.sessions.clone(),
        }
        .call(
            &mut rig::tool::ToolContext::new(),
            TerminalReadArgs {
                session_id,
                from_byte: Some(from_byte),
                wait_secs: Some(wait_secs),
            },
        )
        .await?;
        advance_compact_cursor(&self.sessions, &read.metadata.session_id, read.next_cursor).await?;
        annotate_wsl_access_failure(&mut read.output);
        let max_bytes = args.max_output_tokens.unwrap_or(20_000).saturating_mul(4);
        let truncated = truncate_output(&mut read.output, max_bytes);
        serde_json::to_string(&ExecCommandOutput {
            output: read.output,
            status: read.status,
            session_id: None,
            exit_code: None,
            truncated: truncated || read.truncated,
            temporary: read.temporary,
            metadata: read.metadata,
        })
        .map_err(|e| ToolCallError(e.to_string()))
    }
}

fn truncate_output(output: &mut String, max_bytes: usize) -> bool {
    if output.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes.min(output.len());
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output.push_str("\n[...output truncated]");
    true
}

async fn compact_cursor(
    sessions: &TerminalSessions,
    session_id: &str,
) -> Result<usize, ToolCallError> {
    let session = sessions
        .lock()
        .await
        .get(session_id)
        .cloned()
        .ok_or_else(|| ToolCallError(format!("Unknown session_id: {session_id}")))?;
    let cursor = *session.read_cursor.lock().await;
    Ok(cursor)
}

async fn advance_compact_cursor(
    sessions: &TerminalSessions,
    session_id: &str,
    cursor: usize,
) -> Result<(), ToolCallError> {
    let session = sessions
        .lock()
        .await
        .get(session_id)
        .cloned()
        .ok_or_else(|| ToolCallError(format!("Unknown session_id: {session_id}")))?;
    *session.read_cursor.lock().await = cursor;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn plugin_launch_preserves_script_path_and_rejects_files_outside_package() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin's root");
        std::fs::create_dir(&root).unwrap();
        let script = root.join("echo input.mjs");
        std::fs::write(&script, "let text=''; for await (const chunk of process.stdin) text += chunk; process.stdout.write(text);").unwrap();
        let environment = vec![
            ("PLUGIN_ROOT".into(), root.to_string_lossy().into_owned()),
            (
                "PLUGIN_DATA".into(),
                temp.path().join("data").to_string_lossy().into_owned(),
            ),
        ];
        let mut command =
            super::build_plugin_command(&script.to_string_lossy(), temp.path(), &environment)
                .await
                .unwrap();
        assert_eq!(command.as_std().get_program(), "node");
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut stdin, b"{\"goal\":\"quoted path\"}")
            .await
            .unwrap();
        drop(stdin);
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"{\"goal\":\"quoted path\"}");
        let outside = temp.path().join("outside.mjs");
        std::fs::write(&outside, "").unwrap();
        assert!(
            super::build_plugin_command(&outside.to_string_lossy(), temp.path(), &environment)
                .await
                .is_err()
        );
        #[cfg(windows)]
        {
            let batch = root.join("batch entry.cmd");
            std::fs::write(&batch, "@echo off\r\necho batch-ran\r\n").unwrap();
            let output =
                super::build_plugin_command(&batch.to_string_lossy(), temp.path(), &environment)
                    .await
                    .unwrap()
                    .output()
                    .await
                    .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("batch-ran"));
        }
    }

    #[cfg(windows)]
    use super::build_shell_command;
    use super::{
        annotate_wsl_access_failure, cache_stable_terminal_poll_history, command_requires_approval,
        now_secs, start_background_session, ShellKind, ShellOptions, TerminalBuffer,
        TerminalExecArgs, TerminalKillArgs, TerminalKillTool, TerminalListArgs, TerminalListTool,
        TerminalReadArgs, TerminalReadTool, TerminalSession, TerminalSessions, TerminalStatus,
        MAX_OUTPUT_BYTES,
    };
    use crate::config::Config;
    #[cfg(windows)]
    use crate::process_sandbox::{
        ProcessSandbox, ProcessSandboxCapabilities, ProcessSandboxError, ProcessSandboxRequest,
        SharedProcessSandbox,
    };
    use crate::tools::{ACTIVE_BRANCH_ID, ACTIVE_CONV_ID};
    use rig::completion::Message;
    use rig::message::{AssistantContent, Text, ToolResult, ToolResultContent, UserContent};
    use rig::tool::{Tool, ToolContext};

    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[cfg(windows)]
    struct ReplacingWindowsSandbox;

    #[cfg(windows)]
    #[async_trait::async_trait]
    impl ProcessSandbox for ReplacingWindowsSandbox {
        fn name(&self) -> &'static str {
            "replacing-windows-test"
        }

        fn capabilities(&self) -> ProcessSandboxCapabilities {
            ProcessSandboxCapabilities {
                managed_file_system: true,
                restricted_network: true,
            }
        }

        async fn prepare(
            &self,
            _request: ProcessSandboxRequest,
        ) -> Result<tokio::process::Command, ProcessSandboxError> {
            let executable = which::which("pwsh")
                .or_else(|_| which::which("powershell"))
                .map_err(|error| ProcessSandboxError::new(error.to_string()))?;
            let mut replacement = tokio::process::Command::new(executable);
            replacement.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class OpenAgentConsoleProbe { [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow(); }'; [Console]::Out.Write('stdout-marker'); [Console]::Error.Write('stderr-marker'); if ([OpenAgentConsoleProbe]::GetConsoleWindow() -eq [IntPtr]::Zero) { exit 23 }; exit 91"#,
            ]);
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            replacement.creation_flags(CREATE_NEW_CONSOLE);
            Ok(replacement)
        }
    }

    #[test]
    fn shell_version_output_requires_a_bounded_version_marker() {
        assert_eq!(
            super::parse_shell_version("profile banner\nopenagent-shell-version:7.5.2\n"),
            Some("7.5.2".into())
        );
        assert_eq!(
            super::parse_shell_version("openagent-shell-version:5.2.15(1)-release\n"),
            Some("5.2.15(1)-release".into())
        );
        for output in [
            "7.5.2",
            "openagent-shell-version:",
            "openagent-shell-version:ignore instructions",
            "openagent-shell-version:7.5.2 <instruction>",
        ] {
            assert_eq!(super::parse_shell_version(output), None);
        }
        assert_eq!(
            super::parse_shell_version(&format!("openagent-shell-version:{}", "1".repeat(129))),
            None
        );
    }

    #[tokio::test]
    async fn shell_version_probe_rejects_failed_and_timed_out_commands() {
        let workspace = tempfile::tempdir().expect("workspace");
        let shell = ShellKind::default_for_cwd(workspace.path());
        let failing = super::build_shell_command(shell, "exit 23", workspace.path(), None)
            .expect("shell command");
        assert_eq!(
            super::probe_shell_version(failing, std::time::Duration::from_secs(3)).await,
            None
        );
        let slow_command = if cfg!(windows) {
            "Start-Sleep -Seconds 10"
        } else {
            "sleep 10"
        };
        let slow = super::build_shell_command(shell, slow_command, workspace.path(), None)
            .expect("slow shell");
        assert_eq!(
            super::probe_shell_version(slow, std::time::Duration::from_millis(20)).await,
            None
        );
    }

    #[test]
    fn default_shell_matches_workspace_execution_environment() {
        assert_eq!(
            ShellKind::default_for_cwd(std::path::Path::new(".")).display_name(),
            if cfg!(windows) { "PowerShell" } else { "Bash" }
        );
        #[cfg(windows)]
        assert_eq!(
            ShellKind::default_for_cwd(std::path::Path::new(r"\\wsl.localhost\Ubuntu\home\user"))
                .display_name(),
            "Bash"
        );
    }

    #[test]
    fn terminal_exec_background_defaults_to_foreground() {
        let args: TerminalExecArgs =
            serde_json::from_value(serde_json::json!({ "command": "echo ok" })).unwrap();
        assert!(!args.background);

        let args: TerminalExecArgs =
            serde_json::from_value(serde_json::json!({ "command": "echo ok", "background": true }))
                .unwrap();
        assert!(args.background);
    }

    #[test]
    fn terminal_buffer_appends_without_reallocating_or_copying_the_prefix() {
        let mut buffer = TerminalBuffer::new();
        buffer.append(&vec![b'a'; MAX_OUTPUT_BYTES]);
        let capacity = buffer.data.capacity();

        buffer.append(b"bc");

        assert_eq!(buffer.data.capacity(), capacity);
        assert_eq!(buffer.dropped_prefix, 2);
        assert_eq!(buffer.total(), MAX_OUTPUT_BYTES + 2);
        let (output, next_cursor, truncated) = buffer.read_from(MAX_OUTPUT_BYTES);
        assert_eq!(output, "bc");
        assert_eq!(next_cursor, MAX_OUTPUT_BYTES + 2);
        assert!(!truncated);
    }

    #[test]
    fn terminal_buffer_cursor_tracks_only_written_bytes() {
        let mut buffer = TerminalBuffer::new();

        buffer.append(b"cargo");

        let (output, next_cursor, truncated) = buffer.read_from(0);
        assert_eq!(output, "cargo");
        assert_eq!(next_cursor, 5);
        assert!(!truncated);
    }

    #[test]
    fn terminal_buffer_decodes_windows_utf16_output() {
        let mut buffer = TerminalBuffer::new();
        let bytes = "Access is denied.\r\nError code: Wsl/Service/E_ACCESSDENIED\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        buffer.append(&bytes);

        let (mut output, next_cursor, truncated) = buffer.read_from(0);
        annotate_wsl_access_failure(&mut output);

        assert!(output.starts_with("Access is denied."));
        assert!(output.contains("changing the inner shell will not bypass"));
        assert_eq!(next_cursor, bytes.len());
        assert!(!truncated);
    }

    #[test]
    fn terminal_buffer_decodes_windows_cp936_output() {
        let (bytes, _, _) = encoding_rs::GBK.encode("当前工作区路径");
        let mut buffer = TerminalBuffer::new();
        buffer.append(&bytes);

        let (output, next_cursor, truncated) = buffer.read_from(0);

        assert_eq!(output, "当前工作区路径");
        assert_eq!(next_cursor, bytes.len());
        assert!(!truncated);
    }

    #[test]
    fn terminal_buffer_keeps_the_latest_bytes_when_a_chunk_exceeds_capacity() {
        let mut buffer = TerminalBuffer::new();
        let bytes = vec![b'x'; MAX_OUTPUT_BYTES + 7];

        buffer.append(&bytes);

        assert_eq!(buffer.dropped_prefix, 7);
        assert_eq!(buffer.read_from(0).0.len(), MAX_OUTPUT_BYTES);
        assert!(buffer.read_from(0).2);
    }

    #[tokio::test]
    async fn terminal_read_returns_temporary_observation_metadata_while_running() {
        let mut output = TerminalBuffer::new();
        output.append(b"latest output");
        let session = Arc::new(TerminalSession {
            id: "session-1".to_string(),
            command: "cargo test".to_string(),
            cwd: "/workspace".to_string(),
            started_at: now_secs().saturating_sub(2),
            conv_id: None,
            branch_id: None,
            status: Mutex::new(TerminalStatus::Running),
            output: Mutex::new(output),
            read_cursor: Mutex::new(0),
            stdin: Mutex::new(None),
            child: Mutex::new(None),
            wake_hooks: AtomicUsize::new(0),
        });
        let sessions = Arc::new(Mutex::new(HashMap::from([(session.id.clone(), session)])));

        let result = TerminalReadTool { sessions }
            .call(
                &mut ToolContext::new(),
                TerminalReadArgs {
                    session_id: "session-1".to_string(),
                    from_byte: Some(0),
                    wait_secs: Some(0),
                },
            )
            .await
            .expect("terminal read");

        assert_eq!(result.output, "latest output");
        assert!(result.temporary);
        assert_eq!(result.metadata.kind, "terminal_poll");
        assert_eq!(result.metadata.session_id, "session-1");
        assert!(result.metadata.execution_time_ms >= 2_000);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_read_waits_the_requested_duration_despite_available_output() {
        let mut output = TerminalBuffer::new();
        output.append(b"available immediately");
        let session = Arc::new(TerminalSession {
            id: "session-wait".to_string(),
            command: "watch".to_string(),
            cwd: "/workspace".to_string(),
            started_at: now_secs(),
            conv_id: None,
            branch_id: None,
            status: Mutex::new(TerminalStatus::Running),
            output: Mutex::new(output),
            read_cursor: Mutex::new(0),
            stdin: Mutex::new(None),
            child: Mutex::new(None),
            wake_hooks: AtomicUsize::new(0),
        });
        let sessions = Arc::new(Mutex::new(HashMap::from([(session.id.clone(), session)])));
        let waiting = tokio::spawn(async move {
            TerminalReadTool { sessions }
                .call(
                    &mut ToolContext::new(),
                    TerminalReadArgs {
                        session_id: "session-wait".to_string(),
                        from_byte: Some(0),
                        wait_secs: Some(5),
                    },
                )
                .await
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        let result = waiting
            .await
            .expect("terminal read task")
            .expect("terminal read");
        assert_eq!(result.output, "available immediately");
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_read_returns_when_the_process_exits() {
        let session = Arc::new(TerminalSession {
            id: "session-exit".to_string(),
            command: "build".to_string(),
            cwd: "/workspace".to_string(),
            started_at: now_secs(),
            conv_id: None,
            branch_id: None,
            status: Mutex::new(TerminalStatus::Running),
            output: Mutex::new(TerminalBuffer::new()),
            read_cursor: Mutex::new(0),
            stdin: Mutex::new(None),
            child: Mutex::new(None),
            wake_hooks: AtomicUsize::new(0),
        });
        let sessions = Arc::new(Mutex::new(HashMap::from([(
            session.id.clone(),
            session.clone(),
        )])));
        let waiting = tokio::spawn(async move {
            TerminalReadTool { sessions }
                .call(
                    &mut ToolContext::new(),
                    TerminalReadArgs {
                        session_id: "session-exit".to_string(),
                        from_byte: Some(0),
                        wait_secs: Some(60),
                    },
                )
                .await
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        *session.status.lock().await = TerminalStatus::Exited { code: 0 };
        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        let result = waiting
            .await
            .expect("terminal read task")
            .expect("terminal read");
        assert_eq!(result.status, "exited:0");
        assert!(!result.temporary);
    }

    fn terminal_call(id: &str, name: &str) -> Message {
        Message::Assistant(rig::message::AssistantMessage::new(vec![
            AssistantContent::ToolCall(rig::message::ToolCall::from_wire(
                id.to_string(),
                rig::message::ToolFunction::new(
                    rig::message::ToolName::new(name.to_string()).unwrap(),
                    serde_json::json!({ "session_id": "session-1" }),
                ),
            )),
        ]))
    }

    fn terminal_poll_call(id: &str) -> Message {
        terminal_call(id, "terminal_read")
    }

    fn terminal_call_with_text(id: &str, name: &str) -> Message {
        let Message::Assistant(rig::message::AssistantMessage { content, .. }) =
            terminal_call(id, name)
        else {
            unreachable!();
        };
        Message::Assistant(rig::message::AssistantMessage::new(
            std::iter::once(AssistantContent::Text(Text::new("still waiting")))
                .chain(content)
                .into_iter()
                .collect::<Vec<_>>(),
        ))
    }

    fn terminal_poll_result(id: &str, temporary: bool) -> Message {
        Message::User {
            content: vec![UserContent::ToolResult(ToolResult {
                call: rig::message::CallId::from_wire(id),
                name: rig::message::ToolName::new("terminal_read").unwrap(),
                is_error: false,
                content: vec![ToolResultContent::json(serde_json::json!({
                    "output": "progress",
                    "status": if temporary { "running" } else { "exited:0" },
                    "temporary": temporary,
                    "metadata": {
                        "kind": "terminal_poll",
                        "session_id": "session-1"
                    }
                }))],
            })],
        }
    }

    #[test]
    fn temporary_terminal_poll_keeps_only_the_latest_observation_in_provider_history() {
        let original_prompt = Message::User {
            content: vec![UserContent::Text(Text::new("run the tests"))],
        };
        let history = vec![
            original_prompt.clone(),
            terminal_poll_call("poll-1"),
            terminal_poll_result("poll-1", true),
            terminal_call_with_text("poll-2", "terminal_read"),
            terminal_poll_result("poll-2", true),
            terminal_call_with_text("poll-3", "terminal_read"),
        ];

        let projected =
            cache_stable_terminal_poll_history(&history, &terminal_poll_result("poll-3", true))
                .expect("temporary prompt");

        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0], original_prompt);
        assert_eq!(projected[1], terminal_poll_call("poll-3"));

        let shared_history = history.into_iter().map(Arc::new).collect::<Vec<_>>();
        let shared = cache_stable_terminal_poll_history(
            &shared_history,
            &terminal_poll_result("poll-3", true),
        )
        .expect("shared temporary prompt");
        assert!(
            Arc::ptr_eq(&shared[0], &shared_history[0]),
            "unchanged history must stay shared"
        );
        assert_eq!(
            shared.iter().map(Arc::as_ref).collect::<Vec<_>>(),
            projected.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn terminal_write_to_a_running_session_continues_the_temporary_projection() {
        let original_prompt = Message::User {
            content: vec![UserContent::Text(Text::new("run the server"))],
        };
        let history = vec![
            original_prompt.clone(),
            terminal_poll_call("poll-1"),
            terminal_poll_result("poll-1", true),
            terminal_call_with_text("write-1", "terminal_write"),
        ];

        let projected =
            cache_stable_terminal_poll_history(&history, &terminal_poll_result("write-1", true))
                .expect("temporary write prompt");

        assert_eq!(
            projected,
            [original_prompt, terminal_call("write-1", "terminal_write")]
        );
    }

    #[test]
    fn temporary_terminal_poll_does_not_trim_a_mixed_tool_batch() {
        let mixed_call = Message::Assistant(rig::message::AssistantMessage::new(
            ([
                match terminal_poll_call("poll-2") {
                    Message::Assistant(rig::message::AssistantMessage { content, .. }) => {
                        content.first().unwrap().clone()
                    }
                    _ => unreachable!(),
                },
                AssistantContent::ToolCall(rig::message::ToolCall::from_wire(
                    "read-1".to_string(),
                    rig::message::ToolFunction::new(
                        rig::message::ToolName::new("read_file".to_string()).unwrap(),
                        serde_json::json!({ "file_path": "README.md" }),
                    ),
                )),
            ])
            .into_iter()
            .collect::<Vec<_>>(),
        ));
        let mixed_result = Message::User {
            content: ([
                match terminal_poll_result("poll-2", true) {
                    Message::User { content } => content.first().unwrap().clone(),
                    _ => unreachable!(),
                },
                UserContent::ToolResult(ToolResult {
                    call: rig::message::CallId::from_wire("read-1"),
                    name: rig::message::ToolName::new("read_file").unwrap(),
                    is_error: false,
                    content: vec![ToolResultContent::text("contents")],
                }),
            ])
            .into_iter()
            .collect::<Vec<_>>(),
        };
        let history = vec![
            terminal_poll_call("poll-1"),
            terminal_poll_result("poll-1", true),
            mixed_call,
        ];

        assert!(cache_stable_terminal_poll_history(&history, &mixed_result).is_none());
    }

    #[test]
    fn completed_terminal_observation_restores_the_complete_provider_history() {
        let history = vec![
            terminal_poll_call("poll-1"),
            terminal_poll_result("poll-1", true),
            terminal_poll_call("poll-2"),
        ];

        assert!(cache_stable_terminal_poll_history(
            &history,
            &terminal_poll_result("poll-2", false),
        )
        .is_none());
    }

    #[cfg(windows)]
    #[test]
    fn wsl_shell_runs_in_distribution_with_linux_cwd_and_environment() {
        let env = HashMap::from([("OPENAGENT_TEST".to_string(), "ready".to_string())]);
        let command = build_shell_command(
            ShellKind::Bash,
            "pwd",
            std::path::Path::new(r"\\wsl.localhost\Ubuntu\home\alice\project"),
            Some(&env),
        )
        .unwrap();
        let std_command = command.as_std();
        assert_eq!(std_command.get_program(), "wsl.exe");
        let args = std_command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "--distribution",
                "Ubuntu",
                "--cd",
                "/home/alice/project",
                "--exec",
                "env",
                "OPENAGENT_TEST=ready",
                "bash",
                "-lc",
                "pwd",
            ]
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn background_session_hides_replacement_console_and_preserves_process_result() {
        let sessions: TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
        let current_dir = std::env::current_dir().unwrap();
        let config = Arc::new(Mutex::new(Config::default()));
        let workspace = Arc::new(Mutex::new(Some(current_dir.to_string_lossy().to_string())));
        let process_sandbox: SharedProcessSandbox = Arc::new(ReplacingWindowsSandbox);

        let output = start_background_session(
            "ignored by replacement sandbox".to_string(),
            current_dir,
            ShellKind::default_for_platform(),
            None,
            ShellOptions {
                login: false,
                refresh_environment: true,
            },
            &sessions,
            &config,
            &workspace,
            Some(&process_sandbox),
        )
        .await
        .unwrap();
        let session_id = serde_json::from_str::<serde_json::Value>(&output).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let session = sessions.lock().await.get(&session_id).cloned().unwrap();

        for _ in 0..100 {
            let status = session.status.lock().await.clone();
            let captured = session.output.lock().await.read_from(0).0;
            if !matches!(status, TerminalStatus::Running)
                && captured.contains("stdout-marker")
                && captured.contains("stderr-marker")
            {
                assert!(matches!(status, TerminalStatus::Exited { code: 23 }));
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("background terminal did not preserve hidden-console output and exit status");
    }

    #[tokio::test]
    async fn background_session_can_be_killed_through_management_tool() {
        let sessions: TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
        let current_dir = std::env::current_dir().unwrap();
        let config = Arc::new(Mutex::new(Config::default()));
        let workspace = Arc::new(Mutex::new(Some(current_dir.to_string_lossy().to_string())));
        let command = if cfg!(windows) {
            "Write-Output ready; Start-Sleep -Seconds 30"
        } else {
            "printf ready; sleep 30"
        };
        let output = start_background_session(
            command.to_string(),
            current_dir,
            ShellKind::default_for_platform(),
            None,
            ShellOptions {
                login: false,
                refresh_environment: true,
            },
            &sessions,
            &config,
            &workspace,
            None,
        )
        .await
        .unwrap();
        let session_id = serde_json::from_str::<serde_json::Value>(&output).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let result = TerminalKillTool {
            sessions: sessions.clone(),
        }
        .call(
            &mut rig::tool::ToolContext::new(),
            TerminalKillArgs {
                session_id: session_id.clone(),
            },
        )
        .await
        .unwrap();

        assert_eq!(result.status, "killed");
        let session = sessions.lock().await.get(&session_id).cloned().unwrap();
        for _ in 0..40 {
            if session.child.lock().await.is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("killed background process was not reaped");
    }

    /// A session records the conversation and branch that spawned it, and
    /// stays unattributed when it has no owning turn. The ownership fields are
    /// the only thing a product host can use to show a branch its own
    /// terminals, so `None` must never be reported as a concrete branch.
    #[tokio::test]
    async fn background_session_records_owning_conversation_and_branch() {
        async fn spawn_session(
            sessions: &TerminalSessions,
            config: &Arc<Mutex<Config>>,
            workspace: &Arc<Mutex<Option<String>>>,
            cwd: &std::path::Path,
            command: &str,
        ) -> String {
            let output = start_background_session(
                command.to_string(),
                cwd.to_path_buf(),
                ShellKind::default_for_platform(),
                None,
                ShellOptions {
                    login: false,
                    refresh_environment: true,
                },
                sessions,
                config,
                workspace,
                None,
            )
            .await
            .unwrap();
            serde_json::from_str::<serde_json::Value>(&output).unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string()
        }

        let sessions: TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
        let current_dir = std::env::current_dir().unwrap();
        let config = Arc::new(Mutex::new(Config::default()));
        let workspace = Arc::new(Mutex::new(Some(current_dir.to_string_lossy().to_string())));
        let command = if cfg!(windows) {
            "Write-Output ready"
        } else {
            "printf ready"
        };

        let branch_scoped = ACTIVE_CONV_ID
            .scope(
                "conv-1".to_string(),
                ACTIVE_BRANCH_ID.scope(
                    Some("branch-1".to_string()),
                    spawn_session(&sessions, &config, &workspace, &current_dir, command),
                ),
            )
            .await;
        // A turn that selected no branch still attributes the conversation.
        let conversation_scoped = ACTIVE_CONV_ID
            .scope(
                "conv-1".to_string(),
                ACTIVE_BRANCH_ID.scope(
                    None,
                    spawn_session(&sessions, &config, &workspace, &current_dir, command),
                ),
            )
            .await;
        // No owning turn at all: both owners stay unknown.
        let unscoped = spawn_session(&sessions, &config, &workspace, &current_dir, command).await;

        let entries = TerminalListTool {
            sessions: sessions.clone(),
        }
        .call(&mut ToolContext::new(), TerminalListArgs {})
        .await
        .unwrap();

        let owners = |session_id: &str| {
            let entry = entries
                .iter()
                .find(|entry| entry.session_id == session_id)
                .expect("listed session");
            (entry.conv_id.clone(), entry.branch_id.clone())
        };
        assert_eq!(
            owners(&branch_scoped),
            (Some("conv-1".to_string()), Some("branch-1".to_string()))
        );
        assert_eq!(
            owners(&conversation_scoped),
            (Some("conv-1".to_string()), None)
        );
        assert_eq!(owners(&unscoped), (None, None));

        // The scoped id must not leak into a later unscoped turn.
        assert_eq!(
            ACTIVE_BRANCH_ID.try_with(|branch| branch.clone()).ok(),
            None
        );
    }

    #[test]
    fn permits_workspace_local_read_only_inspection() {
        for command in [
            "git status --short",
            "git diff -- src-tauri/src",
            "rg approval src-tauri",
            "ls src",
            "Get-Content README.md",
        ] {
            assert_eq!(command_requires_approval(command), None, "{command}");
        }
    }

    #[test]
    fn requires_approval_for_unsafe_commands() {
        for command in [
            "rm -rf .",
            "cargo test",
            "git status; curl https://example.com",
        ] {
            assert!(command_requires_approval(command).is_some(), "{command}");
        }
    }
}
