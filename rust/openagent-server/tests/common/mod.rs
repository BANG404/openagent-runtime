//! Helpers shared by the Windows sandbox integration tests.
//!
//! Both files drive the same wrapper in `openagent-server`, so the environment
//! they hand it and the way they read a failure back must not fork: a launch that
//! fails for one of them has to be classified identically by the other, or a
//! measurement can be mistaken for a defect in the thing being measured.

#![allow(dead_code)]

use std::collections::HashMap;

pub fn materialized_runner_exists(state_root: &std::path::Path) -> bool {
    std::fs::read_dir(state_root.join(".sandbox-bin"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .any(|name| name.starts_with("codex-command-runner-") && name.ends_with(".exe"))
}

/// Classify why a sandboxed launch never reached the point of running its
/// command, using only what the wrapper left behind.
pub fn classify_runner_launch_failure(stderr: &str, state_root: &std::path::Path) -> &'static str {
    let stderr = stderr.to_ascii_lowercase();
    let setup_root = state_root.join(".sandbox");
    if setup_root.join("setup_error.json").is_file() {
        "setup-failed"
    } else if stderr.contains("timed out") && stderr.contains("connecting runner pipe-in") {
        "runner-pipe-in-timeout"
    } else if stderr.contains("timed out") && stderr.contains("connecting runner pipe-out") {
        "runner-pipe-out-timeout"
    } else if stderr.contains("timed out") && stderr.contains("waiting for runner spawn_ready") {
        "runner-ready-timeout"
    } else if stderr.contains("timed out") {
        "runner-timeout"
    } else if stderr.contains("createprocesswithlogonw") {
        "runner-logon-failed"
    } else if stderr.contains("runner failed during readspawnrequest") {
        "runner-read-request-failed"
    } else if stderr.contains("runner failed during spawnchild") {
        "runner-spawn-child-failed"
    } else if stderr.contains("runner failed during writespawnready") {
        "runner-write-ready-failed"
    } else if stderr.contains("runner pipe closed before spawn_ready") {
        "runner-pipe-closed"
    } else if stderr.contains("setup refresh") || stderr.contains("setup orchestrator") {
        "runner-refresh-failed"
    } else if stderr.contains("helper not found") || stderr.contains("helper copy failed") {
        "runner-helper-failed"
    } else if stderr.contains("connect pipe-in") {
        "runner-pipe-in-connect-failed"
    } else if stderr.contains("connect pipe-out") {
        "runner-pipe-out-connect-failed"
    } else if stderr.contains("named pipe client pid") {
        "runner-pipe-client-mismatch"
    } else if stderr.contains("duplicatehandle") || stderr.contains("cancelsynchronousio") {
        "runner-connect-thread-failed"
    } else if stderr.contains("peeknamedpipe") {
        "runner-peek-failed"
    } else if stderr.contains("expected spawn_ready") {
        "runner-unexpected-ready"
    } else if stderr.contains("set-content") {
        "workspace-write-failed"
    } else if (stderr.contains("access") && stderr.contains("denied"))
        || stderr.contains("os error 5")
    {
        "runner-access-denied"
    } else if stderr.contains("cannot find the file")
        || stderr.contains("cannot find the path")
        || stderr.contains("os error 2")
        || stderr.contains("os error 3")
    {
        "runner-path-not-found"
    } else if stderr.contains("os error 1312")
        || stderr.contains("os error 1326")
        || stderr.contains("os error 1385")
    {
        "runner-logon-session-failed"
    } else if stderr.contains("broken pipe")
        || stderr.contains("pipe has been ended")
        || stderr.contains("os error 109")
        || stderr.contains("os error 230")
        || stderr.contains("os error 231")
        || stderr.contains("os error 232")
        || stderr.contains("os error 233")
    {
        "runner-broken-pipe"
    } else if stderr.contains("os error 6") || stderr.contains("os error 87") {
        "runner-invalid-handle"
    } else if stderr.contains("os error 267") {
        "runner-invalid-directory"
    } else if stderr.contains("os error 740") {
        "runner-elevation-required"
    } else if stderr.contains("os error") {
        "runner-os-error"
    } else if stderr.contains("cryptprotectdata")
        || stderr.contains("cryptunprotectdata")
        || stderr.contains("base64 decode password")
        || stderr.contains("password not utf-8")
    {
        "runner-credential-error"
    } else if stderr.contains("invalid sid string") {
        "runner-invalid-sid"
    } else if stderr.contains("workspace-write sandbox has no writable root") {
        "runner-write-root-missing"
    } else if stderr.contains("checktokenmembership") || stderr.contains("null device") {
        "runner-token-preflight-error"
    } else if stderr.contains("permission profile")
        || stderr.contains("filesystem permissions")
        || stderr.contains("managed filesystem")
    {
        "runner-permission-profile-error"
    } else if stderr.contains("sandbox setup")
        || stderr.contains("sandbox credentials")
        || stderr.contains("setup helper")
        || stderr.contains("setup flight")
    {
        "runner-setup-error"
    } else if stderr.contains("capability sid")
        || stderr.contains("capability sids")
        || stderr.contains("cap sid")
    {
        "runner-capability-error"
    } else if stderr.contains("failed to build runtime")
        || stderr.contains("wrapper argument")
        || stderr.contains("missing sandboxed command")
    {
        "runner-wrapper-request-error"
    } else if stderr.contains("runner") {
        "runner-protocol-error"
    } else if setup_root.join("setup_marker.json").is_file()
        && !materialized_runner_exists(state_root)
    {
        "runner-helper-missing"
    } else if stderr.trim().is_empty() && setup_root.join("setup_marker.json").is_file() {
        "runner-stderr-empty"
    } else if setup_root.join("setup_marker.json").is_file() {
        "runner-error-unclassified"
    } else {
        "child-not-started"
    }
}

pub fn sandbox_environment() -> HashMap<&'static str, String> {
    [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "ComSpec",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
    ]
    .into_iter()
    .filter_map(|name| std::env::var(name).ok().map(|value| (name, value)))
    .collect()
}

pub fn sandbox_environment_with_temp(temp: &std::path::Path) -> HashMap<&'static str, String> {
    let mut environment = sandbox_environment();
    let temp = temp.to_string_lossy().into_owned();
    environment.insert("TEMP", temp.clone());
    environment.insert("TMP", temp);
    environment
}

/// Print everything the wrapper and the pinned crate recorded about a launch
/// that never started its command. Only runs when asked, because it reads the
/// private setup state and the sandbox log.
pub fn emit_private_network_diagnostic(
    output: &std::process::Output,
    state_root: &std::path::Path,
) {
    if std::env::var_os("OPENAGENT_WINDOWS_NETWORK_PRIVATE_DIAGNOSTIC").is_none() {
        return;
    }

    eprintln!("wrapper status: {}", output.status);
    eprintln!(
        "wrapper stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    eprintln!(
        "wrapper stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let setup_error = state_root.join(".sandbox").join("setup_error.json");
    if let Ok(report) = std::fs::read_to_string(setup_error) {
        eprintln!("setup error report:\n{report}");
    }
    let sandbox_dir = state_root.join(".sandbox");
    let mut logs = std::fs::read_dir(&sandbox_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sandbox.") && name.ends_with(".log"))
        })
        .collect::<Vec<_>>();
    logs.sort();
    for log in logs {
        if let Ok(contents) = std::fs::read_to_string(&log) {
            eprintln!("sandbox log {}:\n{contents}", log.display());
        }
    }
}
