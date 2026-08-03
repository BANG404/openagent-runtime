use crate::config::Config;
use crate::permissions::{FileSystemAccess, PermissionProfile};
use crate::process_sandbox::{
    canonicalize_with_missing_suffix, resolve_managed_file_system_policy,
};
use crate::tools::{ToolCallError, WorkspaceArc};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Authorize a model-facing filesystem path against the active permission
/// profile. Approval controls whether a tool call may execute; it never changes
/// the roots or access modes evaluated here.
pub(crate) async fn authorize_workspace_path(
    raw: &str,
    requested_access: FileSystemAccess,
    workspace: &WorkspaceArc,
    config: &Arc<Mutex<Config>>,
) -> Result<PathBuf, ToolCallError> {
    if requested_access == FileSystemAccess::Deny {
        return Err(ToolCallError(
            "Deny is not a valid filesystem operation".to_string(),
        ));
    }

    let permission_profile = config.lock().await.permission_profile.clone();
    let workspace = workspace.lock().await.clone();
    let candidate = match workspace.as_deref() {
        Some(root) => crate::wsl::resolve_input_path(Path::new(root), raw),
        None => PathBuf::from(raw),
    };

    let PermissionProfile::Managed { file_system, .. } = permission_profile else {
        return Ok(candidate);
    };
    let Some(workspace) = workspace else {
        return Err(ToolCallError(
            "Managed filesystem permissions require an active workspace".to_string(),
        ));
    };
    let workspace_root = PathBuf::from(workspace);
    let canonical_target = canonicalize_with_missing_suffix(&candidate)
        .await
        .map_err(|error| {
            ToolCallError(format!(
                "Cannot authorize path '{}': {error}",
                candidate.display()
            ))
        })?;

    let mut best_match: Option<(usize, u8, FileSystemAccess)> = None;
    let policy = resolve_managed_file_system_policy(
        &file_system,
        &workspace_root,
        crate::permissions::NetworkAccess::Enabled,
    )
    .await
    .map_err(|error| ToolCallError(error.to_string()))?;
    for rule in policy.file_system {
        if !canonical_target.starts_with(&rule.root) {
            continue;
        }
        let candidate_match = (
            rule.root.components().count(),
            rule.access.precedence(),
            rule.access,
        );
        if best_match.as_ref().is_none_or(|current| {
            candidate_match.0 > current.0
                || candidate_match.0 == current.0 && candidate_match.1 > current.1
        }) {
            best_match = Some(candidate_match);
        }
    }

    let granted = best_match.map(|(_, _, access)| access);
    if !granted.is_some_and(|access| access.permits(requested_access)) {
        return Err(ToolCallError(format!(
            "Filesystem permission denied: {} access to '{}' is not allowed by the active managed profile",
            requested_access.operation_name(),
            canonical_target.display()
        )));
    }

    Ok(canonical_target)
}

#[cfg(test)]
mod tests {
    use super::authorize_workspace_path;
    use crate::config::Config;
    use crate::permissions::{
        FileSystemAccess, FileSystemPermissionEntry, FileSystemPermissionPath,
        ManagedFileSystemPermissions, NetworkAccess, PermissionProfile,
    };
    use crate::tools::WorkspaceArc;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::Mutex;

    fn workspace(path: &std::path::Path) -> WorkspaceArc {
        Arc::new(Mutex::new(Some(path.to_string_lossy().to_string())))
    }

    fn config_with_permissions(permission_profile: PermissionProfile) -> Arc<Mutex<Config>> {
        let mut config = Config::default();
        config.permission_profile = permission_profile;
        Arc::new(Mutex::new(config))
    }

    fn managed(entries: Vec<FileSystemPermissionEntry>) -> PermissionProfile {
        PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions { entries },
            network: NetworkAccess::Restricted,
        }
    }

    #[tokio::test]
    async fn workspace_write_authorizes_missing_descendants() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();

        let authorized = authorize_workspace_path(
            "new/nested/file.txt",
            FileSystemAccess::Write,
            &workspace(&root),
            &config_with_permissions(PermissionProfile::workspace_write()),
        )
        .await
        .unwrap();

        assert_eq!(
            authorized,
            root.canonicalize().unwrap().join("new/nested/file.txt")
        );
    }

    #[tokio::test]
    async fn workspace_write_reads_but_does_not_write_an_existing_outside_path() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, "secret").unwrap();

        authorize_workspace_path(
            outside.to_str().unwrap(),
            FileSystemAccess::Read,
            &workspace(&root),
            &config_with_permissions(PermissionProfile::workspace_write()),
        )
        .await
        .unwrap();
        let error = authorize_workspace_path(
            outside.to_str().unwrap(),
            FileSystemAccess::Write,
            &workspace(&root),
            &config_with_permissions(PermissionProfile::workspace_write()),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("permission denied"));
    }

    #[tokio::test]
    async fn read_only_profile_rejects_writes_but_allows_reads() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let file = root.join("file.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&file, "content").unwrap();
        let workspace = workspace(&root);
        let config = config_with_permissions(PermissionProfile::read_only());

        authorize_workspace_path("file.txt", FileSystemAccess::Read, &workspace, &config)
            .await
            .unwrap();
        let error =
            authorize_workspace_path("file.txt", FileSystemAccess::Write, &workspace, &config)
                .await
                .unwrap_err();

        assert!(error.to_string().contains("write access"));
    }

    #[tokio::test]
    async fn a_more_specific_deny_overrides_workspace_write() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let protected = root.join("protected");
        std::fs::create_dir_all(&protected).unwrap();
        let profile = managed(vec![
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace(),
                FileSystemAccess::Write,
            ),
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace_subpath("protected"),
                FileSystemAccess::Deny,
            ),
        ]);

        let error = authorize_workspace_path(
            "protected/new.txt",
            FileSystemAccess::Write,
            &workspace(&root),
            &config_with_permissions(profile),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("permission denied"));
    }

    #[tokio::test]
    async fn deny_wins_an_equal_path_conflict() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let protected = root.join("protected");
        std::fs::create_dir_all(&protected).unwrap();
        let profile = managed(vec![
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace_subpath("protected"),
                FileSystemAccess::Write,
            ),
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace_subpath("protected"),
                FileSystemAccess::Deny,
            ),
        ]);

        let error = authorize_workspace_path(
            "protected/new.txt",
            FileSystemAccess::Read,
            &workspace(&root),
            &config_with_permissions(profile),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("permission denied"));
    }

    #[tokio::test]
    async fn a_more_specific_read_root_limits_a_broad_write_grant() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let references = root.join("references");
        std::fs::create_dir_all(&references).unwrap();
        let profile = managed(vec![
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace(),
                FileSystemAccess::Write,
            ),
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace_subpath("references"),
                FileSystemAccess::Read,
            ),
        ]);
        let workspace = workspace(&root);
        let config = config_with_permissions(profile);

        authorize_workspace_path(
            "references/source.txt",
            FileSystemAccess::Read,
            &workspace,
            &config,
        )
        .await
        .unwrap();
        let error = authorize_workspace_path(
            "references/source.txt",
            FileSystemAccess::Write,
            &workspace,
            &config,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("write access"));
    }

    #[tokio::test]
    async fn workspace_write_keeps_agent_metadata_read_only() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let metadata = root.join(".agents");
        std::fs::create_dir_all(&metadata).unwrap();
        std::fs::write(metadata.join("policy.md"), "rules").unwrap();
        let workspace = workspace(&root);
        let config = config_with_permissions(PermissionProfile::workspace_write());

        authorize_workspace_path(
            ".agents/policy.md",
            FileSystemAccess::Read,
            &workspace,
            &config,
        )
        .await
        .unwrap();
        let error = authorize_workspace_path(
            ".agents/policy.md",
            FileSystemAccess::Write,
            &workspace,
            &config,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("write access"));
    }

    #[tokio::test]
    async fn explicit_metadata_write_rule_reopens_only_that_subtree() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(root.join(".agents/skills")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let profile = managed(vec![
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace(),
                FileSystemAccess::Write,
            ),
            FileSystemPermissionEntry::new(
                FileSystemPermissionPath::workspace_subpath(".agents/skills"),
                FileSystemAccess::Write,
            ),
        ]);
        let workspace = workspace(&root);
        let config = config_with_permissions(profile);

        authorize_workspace_path(
            ".agents/skills/new.md",
            FileSystemAccess::Write,
            &workspace,
            &config,
        )
        .await
        .unwrap();
        let error =
            authorize_workspace_path(".git/config", FileSystemAccess::Write, &workspace, &config)
                .await
                .unwrap_err();

        assert!(error.to_string().contains("write access"));
    }

    #[tokio::test]
    async fn an_absolute_read_root_does_not_grant_write() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let shared = temp.path().join("shared");
        let file = shared.join("reference.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(&file, "reference").unwrap();
        let profile = managed(vec![FileSystemPermissionEntry::new(
            FileSystemPermissionPath::absolute(shared.to_string_lossy()),
            FileSystemAccess::Read,
        )]);
        let workspace = workspace(&root);
        let config = config_with_permissions(profile);

        authorize_workspace_path(
            file.to_str().unwrap(),
            FileSystemAccess::Read,
            &workspace,
            &config,
        )
        .await
        .unwrap();
        let error = authorize_workspace_path(
            file.to_str().unwrap(),
            FileSystemAccess::Write,
            &workspace,
            &config,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("write access"));
    }

    #[tokio::test]
    async fn disabled_and_external_profiles_leave_access_to_the_host() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("file.txt");
        std::fs::write(&file, "content").unwrap();
        let no_workspace = Arc::new(Mutex::new(None));
        let profiles = [
            PermissionProfile::disabled(),
            PermissionProfile::External {
                network: NetworkAccess::Restricted,
            },
        ];

        for profile in profiles {
            let authorized = authorize_workspace_path(
                file.to_str().unwrap(),
                FileSystemAccess::Read,
                &no_workspace,
                &config_with_permissions(profile),
            )
            .await
            .unwrap();
            assert_eq!(authorized, file);
        }
    }

    #[tokio::test]
    async fn managed_permissions_require_an_active_workspace() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("file.txt");
        std::fs::write(&file, "secret").unwrap();
        let no_workspace = Arc::new(Mutex::new(None));

        let result = authorize_workspace_path(
            file.to_str().unwrap(),
            FileSystemAccess::Read,
            &no_workspace,
            &config_with_permissions(PermissionProfile::workspace_write()),
        )
        .await;

        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_permissions_reject_a_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();

        let error = authorize_workspace_path(
            "link/new.txt",
            FileSystemAccess::Write,
            &workspace(&root),
            &config_with_permissions(PermissionProfile::workspace_write()),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("permission denied"));
    }
}
