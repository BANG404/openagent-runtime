use crate::config::{ApprovalMode, Config};
use crate::tools::{ToolCallError, WorkspaceArc};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::sync::Mutex;

/// Authorize a model-facing filesystem path against the active workspace.
///
/// Approval controls whether a tool call may execute; it never expands the
/// filesystem boundary enforced here. In sandbox mode every existing path is
/// canonicalized, while a missing target is rebuilt from its nearest existing
/// canonical ancestor. That prevents `..` and existing symlink ancestors from
/// escaping the workspace, including for files that are about to be created.
pub(crate) async fn authorize_workspace_path(
    raw: &str,
    workspace: &WorkspaceArc,
    config: &Arc<Mutex<Config>>,
) -> Result<PathBuf, ToolCallError> {
    let sandbox_mode = config.lock().await.approval_mode == ApprovalMode::Sandbox;
    let workspace = workspace.lock().await.clone();
    let Some(workspace) = workspace else {
        return if sandbox_mode {
            Err(ToolCallError(
                "Sandbox mode requires an active workspace before accessing paths".to_string(),
            ))
        } else {
            Ok(PathBuf::from(raw))
        };
    };

    let workspace_root = PathBuf::from(&workspace);
    let candidate = crate::wsl::resolve_input_path(&workspace_root, raw);
    if !sandbox_mode {
        return Ok(candidate);
    }

    let canonical_workspace = fs::canonicalize(&workspace_root).await.map_err(|error| {
        ToolCallError(format!(
            "Cannot authorize workspace root '{}': {error}",
            workspace_root.display()
        ))
    })?;
    let canonical_target = canonicalize_with_missing_suffix(&candidate)
        .await
        .map_err(|error| {
            ToolCallError(format!(
                "Cannot authorize path '{}': {error}",
                candidate.display()
            ))
        })?;

    if !canonical_target.starts_with(&canonical_workspace) {
        return Err(ToolCallError(format!(
            "Path '{}' escapes the workspace root '{}'",
            canonical_target.display(),
            canonical_workspace.display()
        )));
    }

    Ok(canonical_target)
}

async fn canonicalize_with_missing_suffix(path: &Path) -> std::io::Result<PathBuf> {
    let mut ancestor = path;
    let mut suffix = Vec::<OsString>::new();

    loop {
        match fs::canonicalize(ancestor).await {
            Ok(mut canonical) => {
                for component in suffix.iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = ancestor.file_name() else {
                    return Err(error);
                };
                suffix.push(name.to_os_string());
                let Some(parent) = ancestor.parent() else {
                    return Err(error);
                };
                ancestor = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::authorize_workspace_path;
    use crate::config::Config;
    use crate::tools::WorkspaceArc;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::Mutex;

    fn workspace(path: &std::path::Path) -> WorkspaceArc {
        Arc::new(Mutex::new(Some(path.to_string_lossy().to_string())))
    }

    fn sandbox_config() -> Arc<Mutex<Config>> {
        Arc::new(Mutex::new(Config::default()))
    }

    #[tokio::test]
    async fn authorizes_missing_descendants_inside_the_workspace() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();

        let authorized =
            authorize_workspace_path("new/nested/file.txt", &workspace(&root), &sandbox_config())
                .await
                .unwrap();

        assert_eq!(
            authorized,
            root.canonicalize().unwrap().join("new/nested/file.txt")
        );
    }

    #[tokio::test]
    async fn rejects_an_existing_path_outside_the_workspace() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, "secret").unwrap();

        let error = authorize_workspace_path(
            outside.to_str().unwrap(),
            &workspace(&root),
            &sandbox_config(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("escapes the workspace root"));
    }

    #[tokio::test]
    async fn rejects_paths_without_an_active_workspace() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("file.txt");
        std::fs::write(&file, "secret").unwrap();
        let no_workspace = Arc::new(Mutex::new(None));

        let result =
            authorize_workspace_path(file.to_str().unwrap(), &no_workspace, &sandbox_config())
                .await;

        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_missing_target_beneath_a_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();

        let error = authorize_workspace_path("link/new.txt", &workspace(&root), &sandbox_config())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("escapes the workspace root"));
    }
}
