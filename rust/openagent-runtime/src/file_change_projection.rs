//! Branch-scoped presentation derived from checkpoint tool records.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Created,
    Edited,
    Deleted,
    Unchanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChangeProjection {
    pub kind: FileChangeKind,
    /// Ordered operation IDs on this file's selected checkpoint path.
    pub change_ids: Vec<String>,
    /// Inferred forward diff or ordered tool fragments. No disk-state assertion.
    pub diff: Option<String>,
    /// Latest inferred complete text when tool inputs establish it.
    pub content: Option<String>,
    pub available: bool,
    /// False means diff hunks are tool-supplied fragments with unknown file offsets.
    pub complete: bool,
}

pub(crate) fn checkpoint_path(
    tip: &str,
    parents: &HashMap<String, Option<String>>,
) -> Option<Vec<String>> {
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = Some(tip);
    while let Some(id) = cursor {
        if !seen.insert(id) {
            return None;
        }
        path.push(id.to_string());
        cursor = parents.get(id)?.as_deref();
    }
    path.reverse();
    Some(path)
}
