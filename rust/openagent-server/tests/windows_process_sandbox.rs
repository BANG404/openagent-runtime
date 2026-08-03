#![cfg(windows)]

use serde_json::json;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Command;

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

#[test]
fn restricted_token_writes_workspace_and_blocks_outside_and_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let state_root = temp.path().join("state");
    let outside = temp.path().join("outside.txt");
    let protected = workspace.join(".git");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&state_root).unwrap();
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
                }
            ]
        },
        "network": "enabled"
    });
    let environment = sandbox_environment();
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

#[test]
fn elevated_offline_account_blocks_loopback_network_access() {
    if std::env::var_os("OPENAGENT_WINDOWS_WFP_INTEGRATION").is_none() {
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let state_root = temp.path().join("state");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&state_root).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let marker = workspace.join("child-started.txt");
    let script = format!(
        "$ErrorActionPreference='Stop'; Set-Content -LiteralPath '{}' -Value started; $client = [Net.Sockets.TcpClient]::new(); $client.Connect('127.0.0.1', {})",
        marker.display(),
        port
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
                }
            ]
        },
        "network": "restricted"
    });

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
            &serde_json::to_string(&sandbox_environment()).unwrap(),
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

    assert!(
        marker.is_file(),
        "elevated sandbox did not launch the child; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success(),
        "offline sandbox unexpectedly connected to loopback"
    );
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == ErrorKind::WouldBlock
    ));
}
