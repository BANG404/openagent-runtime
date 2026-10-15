//! Exercise the real bootstrap process across the public-policy/storage boundary.
use fs2::FileExt;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::{Command, Output};

fn bootstrap(root: &Path, workspace: &Path, operation: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_openagent-server"))
        .env("OPENAGENT_HOME", root)
        .args(["--desktop-bootstrap", operation, "--openagent-workspace"])
        .arg(workspace)
        .output()
        .unwrap()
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
