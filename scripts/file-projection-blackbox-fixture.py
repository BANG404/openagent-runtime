"""Deterministic snapshot fixture for the host's native Files acceptance test."""
import argparse
import difflib
import hashlib
import json
import sqlite3
import tempfile
import time
import tomllib
from pathlib import Path


def compressed(text):
    raw = text.encode("utf-8")
    assert len(raw) < 256
    return bytes.fromhex("28b52ffd20") + bytes([len(raw)]) + ((len(raw) << 3) | 1).to_bytes(3, "little") + raw


parser = argparse.ArgumentParser()
parser.add_argument("--home", required=True)
parser.add_argument("--action", choices=["seed", "drift", "restore", "verify"], default="seed")
args = parser.parse_args()
home = Path(args.home).resolve()
assert Path(tempfile.gettempdir()).resolve() in home.parents, "fixture requires temporary application data"
path = home / "file-projection-fixture" / "demo.txt"
latest = "one\nTWO\nthree\nFOUR\n"
drift = "external edit\n"
if args.action == "drift":
    assert path.read_text() == latest
    path.write_text(drift, newline="")
elif args.action == "restore":
    assert path.read_text() == drift, "failed revert overwrote the external edit"
    path.write_text(latest, newline="")
else:
    with sqlite3.connect(home / "messages.db") as db:
        conv = "file-projection-blackbox"
        if args.action == "verify":
            assert not path.exists(), "cumulative revert did not remove the created file"
            assert db.execute("SELECT COUNT(*) FROM file_changes WHERE conv_id = ?", (conv,)).fetchone()[0] == 5
            tip = db.execute("SELECT active_tip_checkpoint_id FROM conversations WHERE id = ?", (conv,)).fetchone()[0]
            assert tip != "fixture-tip"
            parent, payload = db.execute("SELECT parent_checkpoint_id, checkpoint FROM checkpoints WHERE checkpoint_id = ?", (tip,)).fetchone()
            assert parent == "fixture-tip"
            assert len(json.loads(payload)["file_change_ids"]) == 1
            assert db.execute("SELECT COUNT(*) FROM checkpoints WHERE thread_id = ?", (conv,)).fetchone()[0] == 4
        else:
            config = tomllib.loads((home / "config.toml").read_text(encoding="utf-8"))
            workspace = config["workspace"]
            assert not db.execute("SELECT 1 FROM conversations WHERE id = ?", (conv,)).fetchone(), "use a fresh fixture home"
            now = int(time.time())
            db.execute("UPDATE conversations SET is_last_active = 0 WHERE workspace = ?", (workspace,))
            db.execute("INSERT INTO conversations (id, title, workspace, created_at, updated_at, is_last_active, active_tip_checkpoint_id) VALUES (?, ?, ?, ?, ?, 1, ?)", (conv, "File projection regression", workspace, now, now, "fixture-tip"))
            operations = [
                ("fixture-create", "fixture-root", 0, None, "one\ntwo\n"),
                ("fixture-append", "fixture-tip", 0, "one\ntwo\n", "one\ntwo\nthree\nfour\n"),
                ("fixture-edit", "fixture-tip", 1, "one\ntwo\nthree\nfour\n", latest),
                ("fixture-sibling-edit", "fixture-sibling", 0, "one\ntwo\n", "one\nsibling\n"),
            ]
            for change_id, checkpoint, seq, before, after in operations:
                reverse = None if before is None else "".join(difflib.unified_diff(after.splitlines(True), before.splitlines(True), fromfile="original", tofile="modified"))
                db.execute("INSERT INTO file_changes (id, conv_id, checkpoint_id, path, operation, old_patch, old_content_z, new_content_z, new_hash, seq, created_at) VALUES (?, ?, ?, ?, 'apply_patch', ?, ?, ?, ?, ?, ?)", (change_id, conv, checkpoint, str(path), reverse, compressed(before) if before is not None else None, compressed(after), hashlib.sha256(after.encode()).hexdigest(), seq, now))
            for checkpoint, parent in [("fixture-root", None), ("fixture-tip", "fixture-root"), ("fixture-sibling", "fixture-root")]:
                payload = {"format": 2, "messages": [], "file_change_ids": [op[0] for op in operations if op[1] == checkpoint], "phase": "final_completed", "flow": None}
                db.execute("INSERT INTO checkpoints (thread_id, checkpoint_id, parent_checkpoint_id, metadata, checkpoint, created_at) VALUES (?, ?, ?, '{}', ?, ?)", (conv, checkpoint, parent, json.dumps(payload), now))
            db.execute("INSERT INTO branches (id, conv_id, head_checkpoint_id, created_at, updated_at) VALUES ('fixture-branch', ?, 'fixture-tip', ?, ?)", (conv, now, now))
            path.parent.mkdir(parents=True)
            path.write_text(latest, newline="")
print(json.dumps({"action": args.action, "verified": True}))
