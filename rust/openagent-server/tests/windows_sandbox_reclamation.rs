//! Measure what survives each way a host can give up on a running sandboxed
//! command.
//!
//! The wrapper is our own process (`openagent-server --run-as-windows-sandbox`),
//! so the host decides how it ends: it can terminate it, or it can close its
//! stdin and wait. This file measures both, and the middle arm exists because
//! the pinned crate's stdio bridge treats those as different events — stdin EOF
//! calls `session.close_stdin()` and the wrapper keeps waiting for the child,
//! while only termination or a console interrupt reaches `request_terminate()`.
//! Which of them reclaims the sandbox tree is therefore an empirical question,
//! and this test reports the answer instead of asserting one.
//!
//! The elevated tier needs provisioned sandbox state, and provisioning raises an
//! elevation prompt. A test must never be the launch that provisions, so that
//! tier reports `provisioned=false` until an operator provisions a state root
//! and names it in `OPENAGENT_WINDOWS_RECLAMATION_STATE_ROOT`.
//!
//! Run with `OPENAGENT_WINDOWS_RECLAMATION_INTEGRATION=1` and `--nocapture`; the
//! machine-readable line is `OPENAGENT_RECLAMATION_DIAGNOSTIC`.

#![cfg(windows)]

mod common;

use common::{classify_runner_launch_failure, sandbox_environment_with_temp};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const GATE: &str = "OPENAGENT_WINDOWS_RECLAMATION_INTEGRATION";
const STATE_ROOT_OVERRIDE: &str = "OPENAGENT_WINDOWS_RECLAMATION_STATE_ROOT";
/// Sandbox startup includes materializing helpers on a fresh state root.
const CHILD_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
/// How long to watch what survives an arm before recording the outcome.
const OBSERVATION_WINDOW: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tier {
    RestrictedToken,
    Elevated,
}

impl Tier {
    fn label(self) -> &'static str {
        match self {
            Self::RestrictedToken => "restricted-token",
            Self::Elevated => "elevated",
        }
    }

    fn network(self) -> &'static str {
        match self {
            Self::RestrictedToken => "enabled",
            Self::Elevated => "restricted",
        }
    }
}

/// How the host gives up on a running command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm {
    /// Terminate the wrapper with its stdio still open.
    HardKill,
    /// Close the wrapper's stdin and wait.
    StdinEof,
    /// Close stdin, wait, then terminate.
    StdinEofThenKill,
}

impl Arm {
    fn label(self) -> &'static str {
        match self {
            Self::HardKill => "A",
            Self::StdinEof => "B",
            Self::StdinEofThenKill => "C",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::HardKill => "terminated the wrapper with stdio open",
            Self::StdinEof => "closed stdin and waited",
            Self::StdinEofThenKill => "closed stdin, waited, then terminated",
        }
    }
}

#[test]
fn measures_what_survives_each_teardown() {
    if std::env::var_os(GATE).is_none() {
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let mut tracked = Tracked::new();
    for tier in [Tier::RestrictedToken, Tier::Elevated] {
        let state_root = state_root_for(tier, temp.path());
        if tier == Tier::Elevated && !state_root_is_provisioned(&state_root) {
            eprintln!(
                "OPENAGENT_RECLAMATION_DIAGNOSTIC tier={} provisioned=false \
                 hint=provision the restricted-network sandbox from an ordinary agent command, \
                 then set {STATE_ROOT_OVERRIDE} to that state root and rerun",
                tier.label()
            );
            continue;
        }
        for arm in [Arm::HardKill, Arm::StdinEof, Arm::StdinEofThenKill] {
            measure(
                tier,
                arm,
                &state_root,
                &temp
                    .path()
                    .join(format!("{}-{}", tier.label(), arm.label())),
                &mut tracked,
            );
        }
    }
}

/// A provisioned root is one the pinned crate's own readiness predicate accepts.
/// This test reads the marker files directly rather than depending on the crate,
/// and asks before launching: a test must never be the first sandbox launch.
fn state_root_is_provisioned(state_root: &Path) -> bool {
    state_root
        .join(".sandbox")
        .join("setup_marker.json")
        .is_file()
        && state_root
            .join(".sandbox-secrets")
            .join("sandbox_users.json")
            .is_file()
}

fn state_root_for(tier: Tier, temp: &Path) -> PathBuf {
    if tier == Tier::Elevated {
        if let Some(root) = std::env::var_os(STATE_ROOT_OVERRIDE) {
            return PathBuf::from(root);
        }
    }
    temp.join(format!("state-{}", tier.label()))
}

fn measure(tier: Tier, arm: Arm, state_root: &Path, root: &Path, tracked: &mut Tracked) {
    let workspace = root.join("workspace");
    let sandbox_temp = root.join("sandbox-temp");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&sandbox_temp).unwrap();
    std::fs::create_dir_all(state_root).unwrap();

    let marker = workspace.join("child-pid.txt");
    let _ = std::fs::remove_file(&marker);

    let profile = json!({
        "type": "managed",
        "file_system": {
            "type": "restricted",
            "entries": [
                {
                    "path": { "type": "special", "value": { "kind": "root" } },
                    "access": "read"
                },
                {
                    "path": { "type": "path", "path": workspace },
                    "access": "write"
                },
                {
                    "path": { "type": "special", "value": { "kind": "tmpdir" } },
                    "access": "write"
                }
            ]
        },
        "network": tier.network()
    });
    let environment = sandbox_environment_with_temp(&sandbox_temp);
    // The child never reads stdin, so closing it cannot end the command: its exit
    // has to come from the harness, which is what makes the surviving processes
    // measurable rather than an artifact of the child choosing to quit.
    let script = format!(
        "$ErrorActionPreference='Stop'; Set-Content -LiteralPath '{}' -Value $PID; \
         while ($true) {{ Start-Sleep -Seconds 1 }}",
        marker.display().to_string().replace('\'', "''")
    );

    let preexisting_runners = runner_pids();
    let mut wrapper = Command::new(env!("CARGO_BIN_EXE_openagent-server"))
        .args([
            "--run-as-windows-sandbox",
            "--codex-home",
            state_root.to_str().unwrap(),
            "--command-cwd",
            workspace.to_str().unwrap(),
            "--permission-profile",
            &profile.to_string(),
            "--env-json",
            &serde_json::to_string(&environment).unwrap(),
            "--windows-sandbox-level",
            tier.label(),
            "--workspace-root",
            workspace.to_str().unwrap(),
            "--read-roots-include-platform-defaults",
            "--",
            "powershell.exe",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the sandbox wrapper starts");
    tracked.track(wrapper.id());
    let stdin = wrapper.stdin.take();

    let started = wait_until(Instant::now() + CHILD_STARTUP_TIMEOUT, || marker.is_file());
    if !started {
        drop(stdin);
        terminate_tree(wrapper.id());
        let output = wrapper.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracked.reap();
        panic!(
            "OPENAGENT_RECLAMATION_DIAGNOSTIC tier={} arm={} child=absent reason={} stderr={}",
            tier.label(),
            arm.label(),
            classify_runner_launch_failure(&stderr, state_root),
            stderr.trim()
        );
    }

    let child_pid = read_pid(&marker);
    tracked.track(child_pid);
    // The runner is the elevated tier's intermediate process; the restricted
    // token tier spawns the child directly and contributes nothing here.
    let runners = runner_pids()
        .into_iter()
        .filter(|pid| !preexisting_runners.contains(pid))
        .collect::<Vec<_>>();
    tracked.track_all(&runners);

    match arm {
        Arm::HardKill => {
            terminate(wrapper.id());
            drop(stdin);
        }
        Arm::StdinEof => drop(stdin),
        Arm::StdinEofThenKill => drop(stdin),
    }
    std::thread::sleep(OBSERVATION_WINDOW);
    if arm == Arm::StdinEofThenKill {
        terminate(wrapper.id());
        std::thread::sleep(OBSERVATION_WINDOW);
    }

    // The wrapper is our own child, so its own handle answers for it; every other
    // process is only visible through the system process list.
    let wrapper_exited = matches!(wrapper.try_wait(), Ok(Some(_)));
    let runners_survived = runners.iter().filter(|pid| probe(**pid) == "alive").count();
    let child_state = probe(child_pid);
    eprintln!(
        "OPENAGENT_RECLAMATION_DIAGNOSTIC tier={} arm={} runner={} child={child_state} \
         wrapper={} ({})",
        tier.label(),
        arm.label(),
        runners_survived,
        if wrapper_exited { "exited" } else { "running" },
        arm.description()
    );

    // Leave nothing behind that would be counted as the next arm's leak.
    if !wrapper_exited {
        terminate(wrapper.id());
    }
    let _ = wrapper.wait_with_output();
    tracked.reap();
}

/// Every process this measurement has seen, reaped on the way out of each arm. A
/// survivor that outlives an arm would otherwise be indistinguishable from the
/// next arm's result.
struct Tracked {
    pids: Vec<u32>,
}

impl Tracked {
    fn new() -> Self {
        Self { pids: Vec::new() }
    }

    fn track(&mut self, pid: u32) {
        if pid != 0 && !self.pids.contains(&pid) {
            self.pids.push(pid);
        }
    }

    fn track_all(&mut self, pids: &[u32]) {
        for pid in pids {
            self.track(*pid);
        }
    }

    /// Reap only what is still running: a pid whose process already ended may
    /// have been handed to something unrelated, and this file must not signal a
    /// process it did not start.
    fn reap(&self) {
        for pid in &self.pids {
            if probe(*pid) == "alive" {
                terminate_tree(*pid);
            }
        }
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.reap();
    }
}

fn powershell(script: &str) -> String {
    let output = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .output()
        .expect("powershell is available on every supported Windows host");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Pids of the elevated tier's intermediate processes. Listing a process that
/// belongs to the sandbox's own account does not require opening a handle, so
/// this sees the runner no matter which account started it.
fn runner_pids() -> Vec<u32> {
    powershell(
        "Get-Process -Name 'codex-command-runner*' -ErrorAction SilentlyContinue \
         | Select-Object -ExpandProperty Id",
    )
    .lines()
    .filter_map(|line| line.trim().parse().ok())
    .collect()
}

/// `alive`, `exited`, or `gone`, probing a process this test did not spawn.
///
/// A terminated process stays in the system process list while any handle to it
/// is open — which is exactly the state a child reaches when it exits and its
/// parent does not. Asking `HasExited` separates that from a running process; a
/// sandbox child belongs to another account, where the probe can be refused, and
/// that refusal is reported rather than folded into either answer.
fn probe(pid: u32) -> &'static str {
    let outcome = powershell(&format!(
        "$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue; \
         if (-not $p) {{ 'gone' }} else {{ try {{ if ($p.HasExited) {{ 'exited' }} else {{ 'alive' }} }} \
         catch {{ 'alive' }} }}"
    ));
    match outcome.trim() {
        "gone" => "gone",
        "exited" => "exited",
        _ => "alive",
    }
}

fn read_pid(marker: &Path) -> u32 {
    std::fs::read_to_string(marker)
        .expect("the child recorded its own pid")
        .trim_start_matches('\u{feff}')
        .trim()
        .parse()
        .expect("the child pid marker holds a pid")
}

/// Terminate one process without its tree, so the measurement is what the
/// sandbox does on its own rather than what a tree kill would have done anyway.
fn terminate(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Cleanup, not measurement: everything this file started goes away, including
/// descendants. Failures are reported because a survivor would corrupt the next
/// arm's reading, and a sandbox process started under another account may not be
/// killable from here.
fn terminate_tree(pid: u32) {
    let status = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(status, Ok(status) if status.success()) {
        eprintln!("OPENAGENT_RECLAMATION_CLEANUP pid={pid} outcome=failed");
    }
}

fn wait_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    done()
}
