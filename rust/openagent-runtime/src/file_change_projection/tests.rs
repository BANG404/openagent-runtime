use super::*;

fn change(
    id: &str,
    checkpoint: &str,
    old: Option<&str>,
    new: Option<&str>,
    seq: i64,
) -> FileChange {
    FileChange {
        projection: None,
        id: id.into(),
        conv_id: "conversation".into(),
        checkpoint_id: checkpoint.into(),
        path: "/workspace/demo.txt".into(),
        operation: if new.is_none() {
            "delete"
        } else {
            "apply_patch"
        }
        .into(),
        old_patch: old.map(|old| diffy::create_patch(new.unwrap_or(""), old).to_string()),
        old_content_z: old.map(|old| zstd::encode_all(old.as_bytes(), 3).unwrap()),
        new_content_z: new.map(|new| zstd::encode_all(new.as_bytes(), 3).unwrap()),
        new_hash: None,
        seq,
        created_at: 1,
    }
}

#[test]
fn created_then_edited_keeps_latest_complete_content_and_cumulative_additions() {
    let create = change("create", "tip", None, Some("one\ntwo\n"), 0);
    let append = change(
        "append",
        "tip",
        Some("one\ntwo\n"),
        Some("one\ntwo\nthree\nfour\n"),
        1,
    );
    let edit = change(
        "edit",
        "tip",
        Some("one\ntwo\nthree\nfour\n"),
        Some("one\nTWO\nthree\nFOUR\n"),
        2,
    );
    let projection = project_file_chain(&[&create, &append, &edit]);
    assert_eq!(projection.kind, FileChangeKind::Created);
    assert_eq!(
        projection.content.as_deref(),
        Some("one\nTWO\nthree\nFOUR\n")
    );
    assert_eq!(projection.change_ids, ["create", "append", "edit"]);
    let diff = projection.diff.unwrap();
    assert!(diff.contains("+TWO\n+three\n+FOUR\n"));
    assert!(!diff.contains("-two"));
}

#[test]
fn edits_compare_against_original_not_previous_edit() {
    let first = change("first", "tip", Some("a\nb\n"), Some("A\nb\n"), 0);
    let second = change("second", "tip", Some("A\nb\n"), Some("A\nB\n"), 1);
    let projection = project_file_chain(&[&first, &second]);
    let patch = diffy::Patch::from_str(projection.diff.as_deref().unwrap()).unwrap();
    assert_eq!(diffy::apply("a\nb\n", &patch).unwrap(), "A\nB\n");
}

#[test]
fn returning_to_baseline_or_deleting_a_created_file_has_no_net_change() {
    let edit = change("edit", "tip", Some("a\n"), Some("b\n"), 0);
    let restore = change("restore", "tip", Some("b\n"), Some("a\n"), 1);
    assert_eq!(
        project_file_chain(&[&edit, &restore]).kind,
        FileChangeKind::Unchanged
    );
    let create = change("create", "tip", None, Some("a\n"), 0);
    let delete = change("delete", "tip", Some("a\n"), None, 1);
    assert_eq!(
        project_file_chain(&[&create, &delete]).kind,
        FileChangeKind::Unchanged
    );
}

#[test]
fn delete_then_recreate_an_existing_file_is_an_edit() {
    let delete = change("delete", "tip", Some("a\n"), None, 0);
    let create = change("create", "tip", None, Some("b\n"), 1);
    assert_eq!(
        project_file_chain(&[&delete, &create]).kind,
        FileChangeKind::Edited
    );
}

#[test]
fn incomplete_or_drifting_snapshots_do_not_fabricate_a_cumulative_diff() {
    let first = change("first", "tip", Some("a\n"), Some("b\n"), 0);
    let second = change("second", "tip", Some("external\n"), Some("c\n"), 1);
    let projection = project_file_chain(&[&first, &second]);
    assert!(!projection.available);
    assert!(projection.diff.is_none());
    assert_eq!(projection.content.as_deref(), Some("c\n"));
    let mut broken = second;
    broken.new_content_z = Some(vec![0, 1]);
    assert!(!project_file_chain(&[&broken]).available);
}

#[test]
fn ancestry_and_sequence_isolate_siblings_even_with_identical_timestamps() {
    let mut changes = vec![
        change("root", "root", Some("a\n"), Some("b\n"), 3),
        change("left", "left", Some("b\n"), Some("LEFT\n"), 0),
        change("right", "right", Some("b\n"), Some("RIGHT\n"), 0),
    ];
    let parents = HashMap::from([
        ("root".into(), None),
        ("left".into(), Some("root".into())),
        ("right".into(), Some("root".into())),
    ]);
    decorate_file_changes(&mut changes, &parents);
    assert_eq!(
        changes[1].projection.as_ref().unwrap().change_ids,
        ["root", "left"]
    );
    assert_eq!(
        changes[2].projection.as_ref().unwrap().change_ids,
        ["root", "right"]
    );
}

#[test]
fn missing_or_cyclic_checkpoint_ancestry_is_unavailable() {
    let mut changes = vec![change("change", "tip", None, Some("a\n"), 0)];
    decorate_file_changes(&mut changes, &HashMap::new());
    assert!(!changes[0].projection.as_ref().unwrap().available);
    decorate_file_changes(
        &mut changes,
        &HashMap::from([("tip".into(), Some("tip".into()))]),
    );
    assert!(!changes[0].projection.as_ref().unwrap().available);
}

#[test]
fn only_latest_checkpoint_operation_is_enriched_without_losing_history() {
    let mut changes = vec![
        change("create", "tip", None, Some("a\n"), 0),
        change("edit", "tip", Some("a\n"), Some("b\n"), 1),
    ];
    decorate_file_changes(&mut changes, &HashMap::from([("tip".into(), None)]));
    assert!(changes[0].projection.is_none());
    assert_eq!(
        changes[1].projection.as_ref().unwrap().change_ids,
        ["create", "edit"]
    );
    assert_eq!(
        changes[1].projection.as_ref().unwrap().content.as_deref(),
        Some("b\n")
    );
}
