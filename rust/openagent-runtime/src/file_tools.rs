//! Model-neutral file tools. Edits target one observed source, never intermediate replacements.
use crate::config::Config;
use crate::permissions::FileSystemAccess;
use crate::tools::{ToolCallError, WorkspaceArc};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use tokio::fs;
use tokio::sync::{Mutex, OwnedMutexGuard};

type FileLocks = Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>;
static FILE_LOCKS: OnceLock<FileLocks> = OnceLock::new();

/// Coordinates built-in mutations within this Runtime process, including patch writes.
pub(crate) async fn lock_file(path: &Path) -> Result<OwnedMutexGuard<()>, ToolCallError> {
    let key = crate::process_sandbox::canonicalize_with_missing_suffix(path)
        .await
        .map_err(|error| ToolCallError(format!("Cannot resolve file: {error}")))?;
    let lock = {
        let mut locks = FILE_LOCKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .await;
        locks.retain(|_, lock| lock.strong_count() > 0);
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        }
    };
    Ok(lock.lock_owned().await)
}

fn error(code: &str, message: impl Into<String>) -> ToolCallError {
    ToolCallError(json!({"code": code, "message": message.into()}).to_string())
}

#[derive(Clone, Debug, Deserialize)]
pub struct TextEdit {
    pub old_text: String,
    pub new_text: String,
}

/// Preserve source bytes outside exact replacement spans, including mixed line endings.
pub(crate) fn replace_text(original: &str, edits: &[TextEdit]) -> Result<String, ToolCallError> {
    if edits.is_empty() {
        return Err(error(
            "invalid_edits",
            "edits must contain at least one replacement",
        ));
    }
    let mut spans = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(error(
                "empty_target",
                format!("edits[{index}].old_text must not be empty"),
            ));
        }
        let matches = original
            .char_indices()
            .filter(|(offset, _)| original[*offset..].starts_with(&edit.old_text))
            .map(|(offset, _)| (offset, edit.old_text.as_str()))
            .collect::<Vec<_>>();
        if matches.is_empty() {
            return Err(error("target_not_found", format!("edits[{index}] was not found. Read the file again and copy its exact text, including whitespace.")));
        }
        if matches.len() != 1 {
            let lines = matches
                .iter()
                .take(8)
                .map(|(offset, _)| {
                    original[..*offset]
                        .bytes()
                        .filter(|byte| *byte == b'\n')
                        .count()
                        + 1
                })
                .collect::<Vec<_>>();
            return Err(error("ambiguous_target", format!("edits[{index}] matches {} locations at lines {lines:?}. Include more surrounding text to identify one location.", matches.len())));
        }
        spans.push((matches[0].0, matches[0].0 + edit.old_text.len(), index));
    }
    spans.sort_by_key(|span| span.0);
    for pair in spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(error(
                "overlapping_edits",
                format!(
                    "edits[{}] and edits[{}] overlap. Merge them into one replacement.",
                    pair[0].2, pair[1].2
                ),
            ));
        }
    }
    let mut updated = original.to_string();
    for (start, end, index) in spans.into_iter().rev() {
        updated.replace_range(start..end, &edits[index].new_text);
    }
    if updated == original {
        return Err(error(
            "no_change",
            "The replacements leave the file unchanged",
        ));
    }
    Ok(updated)
}

#[derive(Deserialize)]
pub struct CreateArgs {
    pub path: String,
    pub content: String,
}
#[derive(Deserialize)]
pub struct EditArgs {
    pub path: String,
    pub edits: Vec<TextEdit>,
}

pub struct CreateTextFileTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}
pub struct EditTextFileTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

/// Publish a completed temporary file without ever replacing an existing destination.
async fn atomic_create(path: &Path, content: &[u8]) -> Result<(), ToolCallError> {
    let temporary = path.with_file_name(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let result = async {
        use tokio::io::AsyncWriteExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(|e| error("create_failed", e.to_string()))?;
        file.write_all(content)
            .await
            .map_err(|e| error("write_failed", e.to_string()))?;
        file.sync_all()
            .await
            .map_err(|e| error("write_failed", e.to_string()))?;
        drop(file);
        fs::hard_link(&temporary, path).await.map_err(|e| {
            error(
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    "already_exists"
                } else {
                    "create_failed"
                },
                e.to_string(),
            )
        })
    }
    .await;
    let _ = fs::remove_file(&temporary).await;
    result
}

impl Tool for CreateTextFileTool {
    const NAME: &'static str = "create_file";
    type Error = ToolCallError;
    type Args = CreateArgs;
    type Output = String;
    fn description(&self) -> String {
        "Create a new UTF-8 file and missing parent directories. Fails if the path already exists. Use edit_file for existing files.".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]})
    }
    async fn call(&self, _: &mut ToolContext, args: CreateArgs) -> Result<String, ToolCallError> {
        let path = crate::workspace_fs::authorize_workspace_path(
            &args.path,
            FileSystemAccess::Write,
            &self.workspace,
            &self.config,
        )
        .await?;
        let _guard = lock_file(&path).await?;
        if fs::try_exists(&path)
            .await
            .map_err(|e| error("stat_failed", e.to_string()))?
        {
            return Err(error(
                "already_exists",
                "The file already exists. Read it and use edit_file.",
            ));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| error("create_directory_failed", e.to_string()))?;
        }
        atomic_create(&path, args.content.as_bytes()).await?;
        Ok(json!({"status":"applied","path":args.path,"operation":"create"}).to_string())
    }
}

impl Tool for EditTextFileTool {
    const NAME: &'static str = "edit_file";
    type Error = ToolCallError;
    type Args = EditArgs;
    type Output = String;
    fn description(&self) -> String {
        "Preferred tool for editing existing files. Replace one or more exact, unique, non-overlapping text regions. Every old_text matches the original file, never intermediate edits. Read the file first, copy exact whitespace, and include enough context to make each target unique. Empty old_text and unchanged output are rejected.".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"properties":{"path":{"type":"string"},"edits":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"properties":{"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"}},"required":["old_text","new_text"]}}},"required":["path","edits"]})
    }
    async fn call(&self, _: &mut ToolContext, args: EditArgs) -> Result<String, ToolCallError> {
        let path = crate::workspace_fs::authorize_workspace_path(
            &args.path,
            FileSystemAccess::Write,
            &self.workspace,
            &self.config,
        )
        .await?;
        let _guard = lock_file(&path).await?;
        let original = fs::read_to_string(&path)
            .await
            .map_err(|e| error("read_failed", e.to_string()))?;
        let updated = replace_text(&original, &args.edits)?;
        let current = fs::read_to_string(&path)
            .await
            .map_err(|e| error("read_failed", e.to_string()))?;
        if current != original {
            return Err(error(
                "file_changed",
                "The file changed while planning the edit. Read it again before retrying.",
            ));
        }
        crate::tools::atomic_write(&path, updated.as_bytes()).await?;
        Ok(json!({"status":"applied","path":args.path,"operation":"edit","replacements":args.edits.len()}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn edit(old: &str, new: &str) -> TextEdit {
        TextEdit {
            old_text: old.into(),
            new_text: new.into(),
        }
    }
    #[test]
    fn replacements_use_original_source_and_preserve_unrelated_bytes() {
        assert_eq!(
            replace_text(
                "\u{feff}a\r\nb\nc\r\n",
                &[edit("a", "b"), edit("b\n", "d\n")]
            )
            .unwrap(),
            "\u{feff}b\r\nd\nc\r\n"
        );
    }
    #[tokio::test]
    async fn creation_never_overwrites_and_publishes_complete_content() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.txt");
        let (left, right) = tokio::join!(
            atomic_create(&path, b"left"),
            atomic_create(&path, b"right")
        );
        assert_ne!(left.is_ok(), right.is_ok());
        assert!(matches!(
            fs::read_to_string(&path).await.unwrap().as_str(),
            "left" | "right"
        ));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
    #[tokio::test]
    async fn json_edits_and_patch_share_locks_and_read_only_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.txt");
        fs::write(&path, "one\ntwo\n").await.unwrap();
        let workspace = Arc::new(Mutex::new(Some(root.path().to_string_lossy().into_owned())));
        let config = Arc::new(Mutex::new(Config::default()));
        let edit_tool = EditTextFileTool {
            workspace: workspace.clone(),
            config: config.clone(),
        };
        let patch_tool = crate::tools::ApplyPatchTool {
            workspace: workspace.clone(),
            config: config.clone(),
        };
        let mut edit_context = ToolContext::new();
        let mut patch_context = ToolContext::new();
        let (edited, patched) = tokio::join!(
            edit_tool.call(
                &mut edit_context,
                EditArgs {
                    path: "file.txt".into(),
                    edits: vec![edit("one", "ONE")]
                }
            ),
            patch_tool.call(
                &mut patch_context,
                crate::tools::ApplyPatchArgs {
                    patch:
                        "*** Begin Patch\n*** Update File: file.txt\n@@\n-two\n+TWO\n*** End Patch"
                            .into()
                }
            )
        );
        edited.unwrap();
        patched.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "ONE\nTWO\n");
        config.lock().await.permission_profile = crate::permissions::PermissionProfile::read_only();
        let denied = edit_tool
            .call(
                &mut ToolContext::new(),
                EditArgs {
                    path: "file.txt".into(),
                    edits: vec![edit("ONE", "bad")],
                },
            )
            .await;
        assert!(denied
            .unwrap_err()
            .to_string()
            .contains("permission denied"));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "ONE\nTWO\n");
        let create = CreateTextFileTool { workspace, config };
        assert!(create
            .call(
                &mut ToolContext::new(),
                CreateArgs {
                    path: "absent.txt".into(),
                    content: "bad".into()
                }
            )
            .await
            .is_err());
        assert!(!root.path().join("absent.txt").exists());
    }
    #[test]
    fn invalid_or_unchanged_edits_are_rejected() {
        for edits in [vec![], vec![edit("", "a")], vec![edit("a", "a")]] {
            assert!(replace_text("a", &edits).is_err());
        }
    }
    #[test]
    fn ambiguous_overlapping_and_missing_targets_never_apply() {
        assert!(replace_text("aaa", &[edit("aa", "b")])
            .unwrap_err()
            .to_string()
            .contains("ambiguous_target"));
        assert!(replace_text("abcd", &[edit("abc", "x"), edit("bc", "y")])
            .unwrap_err()
            .to_string()
            .contains("overlapping_edits"));
        assert!(replace_text("a", &[edit("a", "b"), edit("b", "c")])
            .unwrap_err()
            .to_string()
            .contains("target_not_found"));
    }
}
