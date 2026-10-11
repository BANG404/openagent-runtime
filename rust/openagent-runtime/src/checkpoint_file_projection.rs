//! Read-only estimates from checkpoint tool calls. Never read or restore workspace files.
use crate::checkpoint::{tool_result_text, CheckpointMessage, FileChange, SerializableContent};
use crate::file_change_projection::{FileChangeKind, FileChangeProjection};
use crate::file_tools::{replace_text, TextEdit};
use crate::tools::{parse_apply_patch, PatchOperation};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
struct Estimate {
    baseline: Option<String>,
    current: Option<String>,
    created: bool,
    deleted: bool,
    fragments: Vec<String>,
    calls: Vec<String>,
}

fn successful(name: &str, result: &str) -> bool {
    if let Ok(value) = serde_json::from_str::<Value>(result) {
        return value.get("status").and_then(Value::as_str) == Some("applied");
    }
    match name {
        "apply_patch" => result.starts_with("Applied patch to "),
        "write_file" => result.starts_with("Created "),
        "edit_file" => result.starts_with("Replaced "),
        _ => false,
    }
}

fn replacement_diff(old: &str, new: &str) -> String {
    diffy::create_patch(old, new).to_string()
}

fn display_path(path: &str, workspace: Option<&str>) -> String {
    use std::path::{Component, Path, PathBuf};
    let input = Path::new(path);
    let path = if input.is_absolute() {
        input.to_path_buf()
    } else {
        workspace
            .map(|root| Path::new(root).join(input))
            .unwrap_or_else(|| input.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if normalized.file_name().is_some()
                    && normalized.file_name() != Some(std::ffi::OsStr::new("..")) =>
            {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized.to_string_lossy().replace('\\', "/")
}

/// Messages include ancestry omitted by compaction, deduplicated by stable message ID.
/// Only paired results reporting success contribute modifications. This cannot prove
/// disk state or reconstruct shell writes and partially failed patch applications.
pub(crate) fn project_messages(
    messages: &[CheckpointMessage],
    conv_id: &str,
    checkpoint_id: &str,
    ancestry: &[String],
    created_at: i64,
    workspace: Option<&str>,
) -> Vec<FileChange> {
    let results = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| {
            if let SerializableContent::ToolResult {
                tool_use_id,
                content,
                ..
            } = content
            {
                Some((tool_use_id.as_str(), tool_result_text(content)))
            } else {
                None
            }
        })
        .collect::<HashMap<_, _>>();
    let mut seen_calls = HashSet::new();
    let mut files = BTreeMap::<String, Estimate>::new();
    for message in messages {
        if message.role == "ui" {
            continue;
        }
        for content in &message.content {
            let SerializableContent::ToolUse {
                id, name, input, ..
            } = content
            else {
                continue;
            };
            let Some(result) = results.get(id.as_str()) else {
                continue;
            };
            if !successful(name, result) || !seen_calls.insert(id.as_str()) {
                continue;
            }
            let path = input
                .get("path")
                .or_else(|| input.get("file_path"))
                .and_then(Value::as_str)
                .map(|path| display_path(path, workspace));
            match name.as_str() {
                "create_file" | "write_file" => {
                    if let (Some(path), Some(text)) =
                        (path, input.get("content").and_then(Value::as_str))
                    {
                        let state = files.entry(path).or_default();
                        if state.calls.is_empty() && name == "create_file" {
                            state.baseline = Some(String::new());
                            state.created = true;
                        }
                        state.deleted = false;
                        state.current = Some(text.into());
                        state.fragments.push(replacement_diff("", text));
                        state.calls.push(id.clone());
                    }
                }
                "edit_file" => {
                    let edits = input
                        .get("edits")
                        .cloned()
                        .and_then(|value| serde_json::from_value::<Vec<TextEdit>>(value).ok())
                        .or_else(|| {
                            Some(vec![TextEdit {
                                old_text: input.get("old_string")?.as_str()?.into(),
                                new_text: input.get("new_string")?.as_str()?.into(),
                            }])
                        });
                    if let (Some(path), Some(edits)) = (path, edits) {
                        let state = files.entry(path).or_default();
                        state.current = state
                            .current
                            .as_ref()
                            .and_then(|source| replace_text(source, &edits).ok());
                        state.fragments.extend(
                            edits
                                .iter()
                                .map(|edit| replacement_diff(&edit.old_text, &edit.new_text)),
                        );
                        state.calls.push(id.clone());
                    }
                }
                "apply_patch" => {
                    let Some(operations) = input
                        .get("patch")
                        .and_then(Value::as_str)
                        .and_then(|patch| parse_apply_patch(patch).ok())
                    else {
                        continue;
                    };
                    for operation in operations {
                        match operation {
                            PatchOperation::Add { path, lines } => {
                                let text = lines
                                    .into_iter()
                                    .map(|line| format!("{line}\n"))
                                    .collect::<String>();
                                let state =
                                    files.entry(display_path(&path, workspace)).or_default();
                                state.deleted = false;
                                state.fragments.push(replacement_diff("", &text));
                                state.current = Some(text);
                                state.calls.push(id.clone());
                            }
                            PatchOperation::Delete { path } => {
                                let state =
                                    files.entry(display_path(&path, workspace)).or_default();
                                state.deleted = true;
                                state.current = None;
                                state.calls.push(id.clone());
                            }
                            PatchOperation::Update {
                                path,
                                move_path,
                                hunks,
                            } => {
                                let state =
                                    files.entry(display_path(&path, workspace)).or_default();
                                for hunk in &hunks {
                                    let old = hunk
                                        .lines
                                        .iter()
                                        .filter(|line| !line.starts_with('+'))
                                        .map(|line| format!("{}\n", &line[1..]))
                                        .collect::<String>();
                                    let new = hunk
                                        .lines
                                        .iter()
                                        .filter(|line| !line.starts_with('-'))
                                        .map(|line| format!("{}\n", &line[1..]))
                                        .collect::<String>();
                                    state.fragments.push(replacement_diff(&old, &new));
                                }
                                state.current = state.current.as_ref().and_then(|source| {
                                    crate::tools::apply_update_contents(source, &hunks, &path).ok()
                                });
                                state.calls.push(id.clone());
                                if let Some(target) = move_path {
                                    let content = state.current.take();
                                    state.deleted = true;
                                    let destination =
                                        files.entry(display_path(&target, workspace)).or_default();
                                    destination.deleted = false;
                                    destination.current = content;
                                    destination.calls.push(id.clone());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    files
        .into_iter()
        .filter(|(_, state)| !state.calls.is_empty())
        .enumerate()
        .map(|(index, (path, state))| {
            let new_text = if state.deleted {
                Some("")
            } else {
                state.current.as_deref()
            };
            let diff = match (state.baseline.as_deref(), new_text) {
                (Some(old), Some(new)) => Some(replacement_diff(old, new)),
                _ if !state.fragments.is_empty() => Some(state.fragments.join("\n")),
                _ => None,
            };
            let kind = if state.created && state.deleted {
                FileChangeKind::Unchanged
            } else if state.deleted {
                FileChangeKind::Deleted
            } else if state.created {
                FileChangeKind::Created
            } else if state.baseline.is_some() && state.baseline == state.current {
                FileChangeKind::Unchanged
            } else {
                FileChangeKind::Edited
            };
            FileChange {
                id: format!("{checkpoint_id}:{path}"),
                conv_id: conv_id.into(),
                checkpoint_id: checkpoint_id.into(),
                projection: Some(FileChangeProjection {
                    kind,
                    change_ids: ancestry
                        .iter()
                        .map(|checkpoint| format!("{checkpoint}:{path}"))
                        .collect(),
                    available: diff.is_some() || state.deleted,
                    complete: state.baseline.is_some() && new_text.is_some(),
                    diff,
                    content: state.current,
                }),
                path,
                operation: "inferred".into(),
                seq: index as i64,
                created_at,
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rig::message::ToolResultContent;

    pub(crate) fn message(
        id: &str,
        role: &str,
        content: Vec<SerializableContent>,
    ) -> CheckpointMessage {
        serde_json::from_value(
            serde_json::json!({"id":id,"role":role,"content":content,"timestamp":1}),
        )
        .unwrap()
    }
    pub(crate) fn operation(
        id: &str,
        name: &str,
        input: Value,
        result: &str,
    ) -> Vec<CheckpointMessage> {
        vec![
            message(
                &format!("{id}:call"),
                "assistant",
                vec![SerializableContent::ToolUse {
                    id: id.into(),
                    call_id: None,
                    name: name.into(),
                    input,
                    signature: None,
                    additional_params: None,
                }],
            ),
            message(
                &format!("{id}:result"),
                "user",
                vec![SerializableContent::ToolResult {
                    tool_use_id: id.into(),
                    call_id: None,
                    content: vec![ToolResultContent::text(result)],
                    meta: None,
                }],
            ),
        ]
    }
    #[test]
    fn successful_tools_infer_complete_created_content_and_partial_existing_edits() {
        let mut messages = operation(
            "create",
            "create_file",
            serde_json::json!({"path":"new.txt","content":"one\ntwo\n"}),
            r#"{"status":"applied"}"#,
        );
        messages.extend(operation(
            "edit",
            "edit_file",
            serde_json::json!({"path":"new.txt","edits":[{"old_text":"two","new_text":"TWO"}]}),
            r#"{"status":"applied"}"#,
        ));
        messages.extend(operation("existing", "edit_file", serde_json::json!({"path":"existing.txt","edits":[{"old_text":"before","new_text":"after"}]}), r#"{"status":"applied"}"#));
        messages.extend(operation(
            "failed",
            "edit_file",
            serde_json::json!({"path":"failed.txt","edits":[{"old_text":"a","new_text":"b"}]}),
            "Error: target_not_found",
        ));
        let changes = project_messages(
            &messages,
            "conv",
            "tip",
            &["root".into(), "tip".into()],
            1,
            None,
        );
        assert_eq!(changes.len(), 2);
        let new = changes
            .iter()
            .find(|change| change.path == "new.txt")
            .unwrap()
            .projection
            .as_ref()
            .unwrap();
        assert_eq!(new.kind, FileChangeKind::Created);
        assert_eq!(new.content.as_deref(), Some("one\nTWO\n"));
        assert!(new.diff.as_ref().unwrap().contains("+TWO"));
        let existing = changes[0].projection.as_ref().unwrap();
        assert!(existing.content.is_none());
        assert!(existing.diff.as_ref().unwrap().contains("-before"));
    }
    #[test]
    fn duplicate_calls_path_aliases_and_overwrite_patches_preserve_uncertainty() {
        let mut messages = operation(
            "create",
            "create_file",
            serde_json::json!({"path":"./folder/../new.txt","content":"before"}),
            r#"{"status":"applied"}"#,
        );
        let edit = operation(
            "edit",
            "edit_file",
            serde_json::json!({"path":"new.txt","edits":[{"old_text":"before","new_text":"after"}]}),
            r#"{"status":"applied"}"#,
        );
        messages.extend(edit.clone());
        // Repeated full snapshots may carry the same call under another logical message.
        let mut repeated = edit;
        repeated[0].id = "duplicate-logical-message".into();
        messages.extend(repeated);
        messages.extend(operation("overwrite", "apply_patch", serde_json::json!({"patch":"*** Begin Patch\n*** Add File: existing.txt\n+unknown previous body\n*** End Patch"}), "Applied patch to 1 file: existing.txt"));
        let changes = project_messages(&messages, "conv", "tip", &[], 1, None);
        assert_eq!(changes.len(), 2);
        let created = changes
            .iter()
            .find(|change| change.path == "new.txt")
            .unwrap()
            .projection
            .as_ref()
            .unwrap();
        assert_eq!(created.content.as_deref(), Some("after"));
        let overwritten = changes[0].projection.as_ref().unwrap();
        assert_eq!(overwritten.kind, FileChangeKind::Edited);
        assert!(!overwritten.complete);
        assert_eq!(
            overwritten.content.as_deref(),
            Some("unknown previous body\n")
        );
    }
    #[test]
    fn unpaired_calls_and_terminal_commands_do_not_claim_file_effects() {
        let mut messages = operation(
            "shell",
            "exec_command",
            serde_json::json!({"cmd":"write a.txt"}),
            r#"{"status":"applied"}"#,
        );
        messages.extend(
            operation(
                "pending",
                "create_file",
                serde_json::json!({"path":"a.txt","content":"a"}),
                "success",
            )
            .into_iter()
            .take(1),
        );
        assert!(project_messages(&messages, "conv", "tip", &[], 1, None).is_empty());
    }
}
