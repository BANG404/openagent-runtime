//! Branch-scoped presentation derived from immutable per-operation snapshots.
use crate::checkpoint::FileChange;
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
    /// Ordered operation IDs on this file's selected recovery path.
    pub change_ids: Vec<String>,
    /// Forward cumulative diff. None means the recorded chain is incomplete.
    pub diff: Option<String>,
    /// Latest recorded text, independent of cumulative-diff availability.
    pub content: Option<String>,
    pub available: bool,
}

pub(crate) fn old_text(change: &FileChange) -> Result<Option<String>, ()> {
    if change.old_patch.is_none() {
        return Ok(None);
    }
    decode(change.old_content_z.as_deref()).map(Some)
}

pub(crate) fn new_text(change: &FileChange) -> Result<Option<String>, ()> {
    if change.operation == "delete" {
        return Ok(None);
    }
    decode(change.new_content_z.as_deref()).map(Some)
}

fn decode(bytes: Option<&[u8]>) -> Result<String, ()> {
    let bytes = bytes.ok_or(())?;
    let decoded = zstd::decode_all(bytes).map_err(|_| ())?;
    String::from_utf8(decoded).map_err(|_| ())
}

struct DecodedChange {
    before: Result<Option<String>, ()>,
    after: Result<Option<String>, ()>,
}

impl DecodedChange {
    fn from_change(change: &FileChange) -> Self {
        Self {
            before: old_text(change),
            after: new_text(change),
        }
    }
}

/// Project one file's recorded operations, in recovery-path and sequence order.
pub fn project_file_chain(changes: &[&FileChange]) -> FileChangeProjection {
    let decoded: Vec<_> = changes
        .iter()
        .map(|change| DecodedChange::from_change(change))
        .collect();
    let chain: Vec<_> = changes
        .iter()
        .zip(&decoded)
        .map(|(change, decoded)| (*change, decoded))
        .collect();
    project_decoded_chain(&chain)
}

fn project_decoded_chain(changes: &[(&FileChange, &DecodedChange)]) -> FileChangeProjection {
    let (first, first_text) = changes.first().expect("nonempty file-change chain");
    let (last, last_text) = changes.last().unwrap();
    let before = &first_text.before;
    let after = &last_text.after;
    let continuous = changes.windows(2).all(|pair| {
        matches!((&pair[0].1.after, &pair[1].1.before), (Ok(left), Ok(right)) if left == right)
    });
    let available = continuous && before.is_ok() && after.is_ok();
    let kind = match (first.old_patch.is_some(), last.operation != "delete") {
        (false, true) => FileChangeKind::Created,
        (true, false) => FileChangeKind::Deleted,
        (false, false) => FileChangeKind::Unchanged,
        (true, true) if available && before == after => FileChangeKind::Unchanged,
        _ => FileChangeKind::Edited,
    };
    let diff = if available {
        Some(
            diffy::create_patch(
                before.as_ref().unwrap().as_deref().unwrap_or(""),
                after.as_ref().unwrap().as_deref().unwrap_or(""),
            )
            .to_string(),
        )
    } else {
        None
    };
    FileChangeProjection {
        kind,
        change_ids: changes
            .iter()
            .map(|(change, _)| change.id.clone())
            .collect(),
        diff,
        content: after.as_ref().ok().cloned().flatten(),
        available,
    }
}

/// Only the latest operation per path/checkpoint needs a cumulative projection.
/// Decode snapshots once per read, rather than for every historical prefix.
/// Parent links scope file history only; checkpoint messages remain snapshots.
pub fn decorate_file_changes(
    changes: &mut [FileChange],
    parents: &HashMap<String, Option<String>>,
) {
    let mut paths = HashMap::<String, Vec<usize>>::new();
    for (index, change) in changes.iter().enumerate() {
        paths.entry(change.path.clone()).or_default().push(index);
    }
    let decoded: Vec<_> = changes.iter().map(DecodedChange::from_change).collect();
    let mut latest = HashMap::<(String, String), usize>::new();
    for (index, change) in changes.iter().enumerate() {
        let key = (change.path.clone(), change.checkpoint_id.clone());
        if latest
            .get(&key)
            .is_none_or(|&previous| changes[previous].seq < change.seq)
        {
            latest.insert(key, index);
        }
    }
    let mut ancestry = HashMap::<String, Option<Vec<String>>>::new();
    for index in 0..changes.len() {
        let change = &changes[index];
        if latest[&(change.path.clone(), change.checkpoint_id.clone())] != index {
            changes[index].projection = None;
            continue;
        }
        let path = ancestry
            .entry(change.checkpoint_id.clone())
            .or_insert_with(|| checkpoint_path(&change.checkpoint_id, parents));
        let projection = match path {
            Some(path) => {
                let position: HashMap<_, _> = path
                    .iter()
                    .enumerate()
                    .map(|(index, id)| (id.as_str(), index))
                    .collect();
                let mut chain: Vec<_> = paths[&change.path]
                    .iter()
                    .map(|&index| (&changes[index], &decoded[index]))
                    .filter(|(candidate, _)| {
                        position.contains_key(candidate.checkpoint_id.as_str())
                            && (candidate.checkpoint_id != change.checkpoint_id
                                || candidate.seq <= change.seq)
                    })
                    .collect();
                chain.sort_by_key(|(candidate, _)| {
                    (position[candidate.checkpoint_id.as_str()], candidate.seq)
                });
                project_decoded_chain(&chain)
            }
            None => {
                let mut projection = project_decoded_chain(&[(change, &decoded[index])]);
                projection.available = false;
                projection.diff = None;
                projection
            }
        };
        changes[index].projection = Some(projection);
    }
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

#[cfg(test)]
mod tests;
