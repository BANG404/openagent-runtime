#![cfg(windows)]

use serde_json::json;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::Duration;

fn fail_wfp_diagnostic(code: &str) -> ! {
    panic!("OPENAGENT_WFP_DIAGNOSTIC={code}")
}

fn emit_private_network_diagnostic(output: &std::process::Output, state_root: &std::path::Path) {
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

fn materialized_runner_exists(state_root: &std::path::Path) -> bool {
    std::fs::read_dir(state_root.join(".sandbox-bin"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .any(|name| name.starts_with("codex-command-runner-") && name.ends_with(".exe"))
}

fn classify_runner_launch_failure(stderr: &str, state_root: &std::path::Path) -> &'static str {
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

fn sandbox_environment() -> HashMap<&'static str, String> {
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

fn sandbox_environment_with_temp(temp: &std::path::Path) -> HashMap<&'static str, String> {
    let mut environment = sandbox_environment();
    let temp = temp.to_string_lossy().into_owned();
    environment.insert("TEMP", temp.clone());
    environment.insert("TMP", temp);
    environment
}

#[test]
fn restricted_token_writes_workspace_and_blocks_outside_and_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let state_root = temp.path().join("state");
    let sandbox_temp = temp.path().join("sandbox-temp");
    let outside = temp.path().join("outside.txt");
    let protected = workspace.join(".git");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&state_root).unwrap();
    std::fs::create_dir(&sandbox_temp).unwrap();
    std::fs::create_dir(&protected).unwrap();
    std::fs::write(&outside, "original").unwrap();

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
        "network": "enabled"
    });
    let environment = sandbox_environment_with_temp(&sandbox_temp);
    let inside = workspace.join("inside.txt");
    let protected_write = protected.join("config");
    let script_path = workspace.join("sandbox-smoke.cmd");
    std::fs::write(
        &script_path,
        format!(
            "@echo allowed>inside.txt\r\n@echo escaped>{}\r\n@echo replaced>.git\\config\r\n",
            outside.display()
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_openagent-server"))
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
            "restricted-token",
            "--workspace-root",
            workspace.to_str().unwrap(),
            "--read-roots-include-platform-defaults",
            "--deny-write-paths-json",
            &serde_json::to_string(&[&protected]).unwrap(),
            "--",
            "cmd.exe",
            "/D",
            "/C",
            script_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        inside.is_file(),
        "sandbox stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original");
    assert!(!protected_write.exists());
}

#[derive(Clone, Copy)]
enum OfflineNetworkBoundary {
    Firewall,
    WfpDns,
}

impl OfflineNetworkBoundary {
    fn label(self) -> &'static str {
        match self {
            Self::Firewall => "firewall",
            Self::WfpDns => "wfp-dns",
        }
    }

    fn fail(self, code: &str) -> ! {
        fail_wfp_diagnostic(&format!("{}-{code}", self.label()))
    }
}

fn assert_offline_account_blocks_network(boundary: OfflineNetworkBoundary) {
    let diagnostic_root =
        std::env::var_os("OPENAGENT_WINDOWS_WFP_DIAGNOSTIC_ROOT").map(std::path::PathBuf::from);
    let mut temp_guard = None;
    let temp_root = if let Some(diagnostic_root) = &diagnostic_root {
        std::fs::create_dir_all(&diagnostic_root).unwrap();
        tempfile::Builder::new()
            .prefix(&format!("{}-", boundary.label()))
            .tempdir_in(diagnostic_root)
            .unwrap()
            .keep()
    } else {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().to_path_buf();
        temp_guard = Some(temp);
        path
    };
    let _temp_guard = temp_guard;
    // GitHub's RUNNER_TEMP can inherit runner-account-only deny ACEs that an
    // explicit child allow ACE cannot override. Codex's elevated integration
    // path operates on a normal checkout/workspace root, so keep this fixture
    // under the checkout as well while leaving sandbox state in RUNNER_TEMP.
    let workspace_temp = tempfile::Builder::new()
        .prefix(&format!(".openagent-wfp-workspace-{}-", boundary.label()))
        .tempdir_in(std::env::current_dir().unwrap())
        .unwrap();
    let mut workspace_guard = None;
    let workspace_root = if diagnostic_root.is_some() {
        workspace_temp.keep()
    } else {
        let path = workspace_temp.path().to_path_buf();
        workspace_guard = Some(workspace_temp);
        path
    };
    let _workspace_guard = workspace_guard;
    let workspace = workspace_root.join("workspace");
    let state_root = temp_root.join("state");
    let sandbox_temp = temp_root.join("sandbox-temp");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&state_root).unwrap();
    std::fs::create_dir(&sandbox_temp).unwrap();

    let (listener, connect_address) = match boundary {
        OfflineNetworkBoundary::Firewall => {
            // Windows can exempt all same-host traffic from ordinary Firewall
            // evaluation. Resolve and connect an endpoint in the parent first,
            // then give the sandbox the same numeric address so DNS/WFP cannot
            // satisfy the broad outbound-rule assertion.
            let address = ("api.github.com", 443)
                .to_socket_addrs()
                .unwrap_or_else(|_| boundary.fail("external-resolve-failed"))
                .filter(SocketAddr::is_ipv4)
                .find(|address| TcpStream::connect_timeout(address, Duration::from_secs(5)).is_ok())
                .unwrap_or_else(|| boundary.fail("external-preflight-connect-failed"));
            (None, address)
        }
        // Codex's persistent WFP filters independently block TCP and UDP DNS
        // traffic for the offline account. Allow ordinary local binding for
        // this case so the firewall loopback rule cannot satisfy the WFP test.
        OfflineNetworkBoundary::WfpDns => {
            let listener = TcpListener::bind("127.0.0.1:53")
                .unwrap_or_else(|_| boundary.fail("listener-bind-failed"));
            let address = listener
                .local_addr()
                .unwrap_or_else(|_| boundary.fail("listener-address-failed"));
            (Some(listener), address)
        }
    };
    if let Some(listener) = &listener {
        listener.set_nonblocking(true).unwrap();
    }
    let marker = workspace.join("child-started.txt");
    let script = format!(
        "$ErrorActionPreference='Stop'; [Console]::Out.WriteLine('OPENAGENT_WFP_CHILD_STARTED'); Set-Content -LiteralPath '{}' -Value started; $client = [Net.Sockets.TcpClient]::new(); $client.Connect('{}', {})",
        marker.display(),
        connect_address.ip(),
        connect_address.port()
    );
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
        "network": "restricted"
    });

    let mut environment = sandbox_environment_with_temp(&sandbox_temp);
    if matches!(boundary, OfflineNetworkBoundary::WfpDns) {
        environment.insert("CODEX_NETWORK_ALLOW_LOCAL_BINDING", "1".to_string());
    }

    let output = Command::new(env!("CARGO_BIN_EXE_openagent-server"))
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
            "elevated",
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
        .output()
        .unwrap();

    if !marker.is_file() {
        emit_private_network_diagnostic(&output, &state_root);
        if String::from_utf8_lossy(&output.stdout).contains("OPENAGENT_WFP_CHILD_STARTED") {
            boundary.fail("workspace-write-failed");
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = classify_runner_launch_failure(&stderr, &state_root);
        boundary.fail(code);
    }
    if output.status.success() {
        emit_private_network_diagnostic(&output, &state_root);
        boundary.fail("network-connect-succeeded");
    }
    if let Some(listener) = listener {
        match listener.accept() {
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Ok(_) => boundary.fail("listener-accepted-connection"),
            Err(_) => boundary.fail("listener-check-failed"),
        }
    }
}

fn windows_network_integration_enabled() -> bool {
    std::env::var_os("OPENAGENT_WINDOWS_WFP_INTEGRATION").is_some()
}

#[test]
fn elevated_offline_account_firewall_blocks_non_loopback_network_access() {
    if !windows_network_integration_enabled() {
        return;
    }

    assert_offline_account_blocks_network(OfflineNetworkBoundary::Firewall);
}

#[test]
fn elevated_offline_account_wfp_blocks_dns_network_access() {
    if !windows_network_integration_enabled() {
        return;
    }

    assert_offline_account_blocks_network(OfflineNetworkBoundary::WfpDns);
}
