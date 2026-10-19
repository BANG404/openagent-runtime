//! Exercise the real bootstrap process across the public-policy/storage boundary.
use fs2::FileExt;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::{Command, Output};

fn policy_fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/compatibility-policy.json")).unwrap()
}

fn isolated_command(root: &Path, workspace: &Path) -> Command {
    let key = root.join("policy-test-public-key.txt");
    fs::write(&key, policy_fixture()["public_key"].as_str().unwrap()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_openagent-server"));
    command
        .env("OPENAGENT_HOME", root)
        .env("OPENAGENT_BOOTSTRAP_TEST", "1")
        .env("OPENAGENT_POLICY_TEST_KEY", key)
        .env(
            "OPENAGENT_POLICY_TEST_URL",
            "http://127.0.0.1:1/policy.json",
        )
        .env("OPENAGENT_POLICY_SHELL_VERSION", "1.0.0")
        .env("OPENAGENT_POLICY_OPERATION", "startup")
        .env("OPENAGENT_RUNTIME_PLUGIN_UPDATE_PROTOCOL", "1")
        .env_remove("OPENAGENT_POLICY_PREVIOUS_RUNTIME")
        .arg("--openagent-workspace")
        .arg(workspace);
    command
}

fn bootstrap(root: &Path, workspace: &Path, operation: &str) -> Output {
    isolated_command(root, workspace)
        .args(["--desktop-bootstrap", operation])
        .output()
        .unwrap()
}

#[test]
fn binary_identity_is_versioned_and_does_not_initialize_user_data() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("unused-home");
    let output = Command::new(env!("CARGO_BIN_EXE_openagent-server"))
        .env("OPENAGENT_HOME", &home)
        .arg("--version-json")
        .output()
        .unwrap();
    assert!(output.status.success());
    let identity: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(identity["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(identity["plugin_contract"]["plugin_protocol"], 1);
    assert!(identity["plugin_contract"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|feature| feature == "configuration-v1"));
    assert!(!home.exists());
}

#[test]
fn online_plugin_conflicts_and_older_shells_are_gated_without_package_mutation() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let server = PolicyServer::start();
    let package = root.path().join("plugins/future");
    fs::create_dir_all(&package).unwrap();
    let bytes = serde_json::json!({"name":"future","version":"1.0.0",
        "extensions":{"openagent":{"compatibility":{
            "plugin_protocol":{"min":1,"max":1},"features":["future-api-v99"]}}}})
    .to_string();
    fs::write(package.join("plugin.json"), &bytes).unwrap();
    for (lifecycle, expected) in [
        (Some("1"), "plugins_incompatible"),
        (None, "restart_required"),
    ] {
        let mut command = isolated_command(root.path(), workspace.path());
        command
            .env("OPENAGENT_POLICY_TEST_URL", &server.url)
            .env("OPENAGENT_POLICY_OPERATION", "online_activation")
            .env("OPENAGENT_POLICY_PREVIOUS_RUNTIME", "1.5.0");
        if let Some(version) = lifecycle {
            command.env("OPENAGENT_RUNTIME_PLUGIN_UPDATE_PROTOCOL", version);
        } else {
            command.env_remove("OPENAGENT_RUNTIME_PLUGIN_UPDATE_PROTOCOL");
        }
        let output = command
            .args(["--desktop-bootstrap", "inspect"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let inspection: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(inspection["status"], expected);
        assert_eq!(inspection["plugin_conflicts"][0]["id"], "future");
        assert_eq!(
            fs::read_to_string(package.join("plugin.json")).unwrap(),
            bytes
        );
        assert!(!root.path().join("plugin-data/future").exists());
    }
}

struct PolicyServer {
    url: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PolicyServer {
    fn start() -> Self {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/policy.json", listener.local_addr().unwrap());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || {
            let fixture = policy_fixture();
            while !worker_stop.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("Policy fixture listener: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = [0; 4096];
                let size = stream.read(&mut bytes).unwrap();
                let request = String::from_utf8_lossy(&bytes[..size]);
                let body = fixture[if request.starts_with("GET /policy.json.sig ") {
                    "signature"
                } else {
                    "payload"
                }]
                .as_str()
                .unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        Self {
            url,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for PolicyServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn signed_online_policy_controls_real_bootstrap_before_mutating_data() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let server = PolicyServer::start();
    let config = b"config_version = 999\ntheme = 'dark'\n";
    let database = b"synthetic invalid database bytes";
    fs::write(root.path().join("config.toml"), config).unwrap();
    fs::write(root.path().join("messages.db"), database).unwrap();
    let mut command = isolated_command(root.path(), workspace.path());
    let blocked = command
        .env("OPENAGENT_POLICY_TEST_URL", &server.url)
        .env("OPENAGENT_POLICY_OPERATION", "online_activation")
        .env("OPENAGENT_POLICY_PREVIOUS_RUNTIME", "0.5.0")
        .args(["--desktop-bootstrap", "inspect"])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        error.contains("revision 1") && error.contains("blocked-direct-upgrade"),
        "{error}"
    );
    assert_eq!(fs::read(root.path().join("config.toml")).unwrap(), config);
    assert_eq!(fs::read(root.path().join("messages.db")).unwrap(), database);
    assert!(!root.path().join("backups").exists());
    // Ordinary startup must also check the cached policy before writable open.
    let startup = isolated_command(root.path(), workspace.path())
        .env("OPENAGENT_POLICY_SHELL_VERSION", "0.1.0")
        .arg("--desktop-api")
        .output()
        .unwrap();
    assert!(!startup.status.success());
    assert!(String::from_utf8_lossy(&startup.stderr).contains("blocked-old-shell"));
    let transition = isolated_command(root.path(), workspace.path())
        .env("OPENAGENT_POLICY_SHELL_VERSION", "0.1.0")
        .args(["--desktop-bootstrap", "apply-transition"])
        .output()
        .unwrap();
    assert!(!transition.status.success());
    assert_eq!(fs::read(root.path().join("config.toml")).unwrap(), config);
    assert_eq!(fs::read(root.path().join("messages.db")).unwrap(), database);
    assert!(!root.path().join("backups").exists());
}

#[test]
fn signed_policy_requires_restart_for_the_selected_upgrade_path() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let server = PolicyServer::start();
    for (previous, expected) in [("1.2.0", "restart_required"), ("1.5.0", "ready")] {
        let output = isolated_command(root.path(), workspace.path())
            .env("OPENAGENT_POLICY_TEST_URL", &server.url)
            .env("OPENAGENT_POLICY_OPERATION", "online_activation")
            .env("OPENAGENT_POLICY_PREVIOUS_RUNTIME", previous)
            .args(["--desktop-bootstrap", "inspect"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let inspection: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(inspection["status"], expected);
        assert_eq!(inspection["compatibility_policy"]["revision"], 1);
        assert!(!root.path().join("messages.db").exists());
    }
    let output = bootstrap(root.path(), workspace.path(), "inspect");
    assert!(output.status.success());
    let inspection: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(inspection["status"], "ready");
    assert_eq!(inspection["compatibility_policy"]["revision"], 1);
}

#[test]
fn inspection_preserves_incompatible_settings_until_the_confirmed_transition() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let original = b"config_version = 999\ntheme = 'dark'\n";
    let config = root.path().join("config.toml");
    fs::write(&config, original).unwrap();

    let inspected = bootstrap(root.path(), workspace.path(), "inspect");
    assert!(inspected.status.success());
    let inspection: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(inspection["schema_version"], 1);
    assert_eq!(inspection["status"], "transition_required");
    assert_eq!(fs::read(&config).unwrap(), original);
    assert!(!root.path().join("backups").exists());

    let applied = bootstrap(root.path(), workspace.path(), "apply-transition");
    assert!(applied.status.success());
    let transition: serde_json::Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(transition["status"], "transition_applied");
    let backup = Path::new(transition["backup_dir"].as_str().unwrap());
    assert_eq!(fs::read(backup.join("config.toml")).unwrap(), original);
    assert_ne!(fs::read(&config).unwrap(), original);

    let inspected = bootstrap(root.path(), workspace.path(), "inspect");
    assert!(inspected.status.success());
    let inspection: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(inspection["status"], "ready");
    assert_eq!(
        Path::new(inspection["launch"]["workspace"].as_str().unwrap()),
        workspace.path()
    );
}

#[test]
fn active_primary_owner_blocks_maintenance_before_any_backup_or_reset() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let original = b"config_version = 999\ntheme = 'dark'\n";
    fs::write(root.path().join("config.toml"), original).unwrap();
    let owner = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(root.path().join("desktop-primary.lock"))
        .unwrap();
    owner.lock_exclusive().unwrap();

    let applied = bootstrap(root.path(), workspace.path(), "apply-transition");
    assert!(!applied.status.success());
    assert!(String::from_utf8_lossy(&applied.stderr).contains("Another primary desktop Runtime"));
    assert_eq!(fs::read(root.path().join("config.toml")).unwrap(), original);
    assert!(!root.path().join("backups").exists());
}
