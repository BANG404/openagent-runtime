"""Checkpoint-tool fixture; disk contents deliberately differ from inferred content."""
import argparse
import json
import sqlite3
import tempfile
import time
import tomllib
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--home", required=True)
parser.add_argument("--action", choices=["seed", "drift", "verify"], default="seed")
args = parser.parse_args()
home = Path(args.home).resolve()
assert Path(tempfile.gettempdir()).resolve() in home.parents
path = home / "file-projection-fixture" / "demo.txt"
conv = "file-projection-blackbox"
sentinel = "external edit\n"

def call(identity, name, arguments):
    return [
        {"id": identity + ":call", "role": "assistant", "timestamp": 1,
         "content": [{"type": "tool_use", "id": identity, "name": name, "input": arguments}]},
        {"id": identity + ":result", "role": "user", "timestamp": 1,
         "content": [{"type": "tool_result", "tool_use_id": identity,
                      "content": [{"type": "text", "text": '{"status":"applied"}'}]}]},
    ]

with sqlite3.connect(home / "messages.db") as db:
    if args.action == "seed":
        config = tomllib.loads((home / "config.toml").read_text(encoding="utf-8"))
        workspace = config["workspace"]
        assert not db.execute("SELECT 1 FROM conversations WHERE id = ?", (conv,)).fetchone()
        now = int(time.time())
        db.execute("UPDATE conversations SET is_last_active = 0 WHERE workspace = ?", (workspace,))
        db.execute("INSERT INTO conversations (id,title,workspace,created_at,updated_at,is_last_active,active_tip_checkpoint_id) VALUES (?,?,?,?,?,1,?)", (conv,"File projection regression",workspace,now,now,"fixture-tip"))
        base = call("create","create_file",{"path":str(path),"content":"one\ntwo\n"})
        edits = call("append","edit_file",{"path":str(path),"edits":[{"old_text":"two\n","new_text":"two\nthree\nfour\n"}]})
        edits += call("edit","edit_file",{"path":str(path),"edits":[{"old_text":"two","new_text":"TWO"},{"old_text":"four","new_text":"FOUR"}]})
        sibling = call("sibling","edit_file",{"path":str(path),"edits":[{"old_text":"two","new_text":"sibling"}]})
        for checkpoint,parent,messages in [("fixture-root",None,base),("fixture-tip","fixture-root",base+edits),("fixture-sibling","fixture-root",sibling)]:
            payload = {"format":2,"messages":messages,"file_change_ids":[],"phase":"final_completed","flow":None}
            db.execute("INSERT INTO checkpoints (thread_id,checkpoint_id,parent_checkpoint_id,metadata,checkpoint,created_at) VALUES (?,?,?,'{}',?,?)",(conv,checkpoint,parent,json.dumps(payload),now))
        db.execute("INSERT INTO branches (id,conv_id,head_checkpoint_id,created_at,updated_at) VALUES ('fixture-branch',?,'fixture-tip',?,?)",(conv,now,now))
        db.execute("INSERT INTO branches (id,conv_id,forked_from_checkpoint_id,head_checkpoint_id,created_at,updated_at) VALUES ('fixture-sibling-branch',?,'fixture-root','fixture-sibling',?,?)",(conv,now,now))
        path.parent.mkdir(parents=True)
        path.write_text(sentinel,encoding="utf-8",newline="")
    else:
        assert path.read_text(encoding="utf-8") == sentinel, "branch switch or display changed disk"
        assert db.execute("SELECT COUNT(*) FROM file_changes WHERE conv_id=?",(conv,)).fetchone()[0] == 0
        assert db.execute("SELECT COUNT(*) FROM checkpoints WHERE thread_id=?",(conv,)).fetchone()[0] == 3
print(json.dumps({"action":args.action,"verified":True}))
