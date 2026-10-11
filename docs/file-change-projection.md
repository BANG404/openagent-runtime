# File change projections and rollback

Runtime owns file history. SQLite retains immutable per-operation compressed
before/after snapshots and reverse patches. `FileChange.projection` is derived,
not a schema column: ancestry and checkpoint-local sequence determine each
prefix, including internal recovery checkpoints. Each read decodes snapshots
once and enriches only the latest operation per path/checkpoint; earlier raw
records remain available for tool history without redundant cumulative payloads. Timestamps cannot order
branches. The cumulative forward diff compares the earliest baseline with the
latest recorded content; create then edit stays created. Delete/recreate and
return-to-baseline have explicit net kinds. Corrupt snapshots, missing/cyclic
ancestry, and discontinuous before/after chains disable cumulative diff and
rollback while retaining independently decodable latest content.

Durable reads and live `chat-file-change` events share this projection. Pending
snapshots extend the active run's durable recovery path. Render historical
content from snapshots, never from the current filesystem. Tool cards use the
raw operation reverse patch; file surfaces use the cumulative forward patch.

Whole-file revert requires the latest operation on the selected path, an idle
conversation run lock, a continuous chain, and exact current filesystem text
matching the recorded latest snapshot. External drift is an actionable error.
A reversal restores the baseline, then transactionally adds a child checkpoint,
its operation, branch head, and selected tip. Original checkpoints and siblings
remain immutable. The child carries the complete recovery payload and the new
file ID as its checkpoint-local operation list; branch switching can replay/revert
the reversal in ancestry order even when timestamps tie and sequences reset. Persistence failure
compensates the filesystem only when it still matches our written baseline.
The caller refreshes both the checkpoint tree and file list after success.

`apply_patch` prefers contextual `@@` hunks. Explicit numeric ranges stay strict
and report expected versus observed content rather than silently moving the
edit. Empty hunks explain how to retry. Logical lines preserve untouched bytes
and mixed LF/CRLF/CR terminators, and inserted lines use the first observed
terminator. Matching tolerates trailing/context whitespace without replacing
unchanged context with the model's spelling. An absent EOF blank context line
must never consume a nonexistent line or panic.

Coverage: `file_change_projection::tests`, cumulative revert tests in
`commands::conversation_store::tests`, and patch regressions in
`tools::agent_tool_surface_tests` and `patch_text::tests`. Use the host's
`verify-runtime.mjs` focused command before workspace qualification. Desktop
and remote full-file rendering are verified by their shared frontend projection
tests and the native Files black-box scenario.

The host persistent Files black-box runner uses
`scripts/file-projection-blackbox-fixture.py` on fresh temporary application
data. It seeds raw SQLite operations only, with identical timestamps and
checkpoint-local sequence resets; Runtime must derive the projected transport
content. The fixture also verifies external drift is retained and rollback
creates a child without deleting history. No model or user state is involved.
