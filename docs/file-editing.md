# Model-neutral file editing

Every primary, resumed and delegated registry exposes `create_file`
and `edit_file`. These ordinary JSON tools are the file-editing interface;
`apply_patch` has no executable implementation or registry entry.
There is no provider-name heuristic that changes editing semantics.

The retired `read_file`, `write_file`, single-replacement `edit_file`, `ls`,
`glob` and `grep` implementations are removed. File discovery and text reads
use installed commands through `exec_command`; there is one `edit_file`
implementation and one JSON replacement contract. Historical tool names in
saved checkpoints remain inputs to read-only file estimates.
The patch parser and in-memory patch application serve those saved estimates
only; they cannot write files or register a callable tool.

Read source through `exec_command` and follow-up `write_stdin` sessions. `create_file` rejects existing files. `edit_file` accepts a nonempty
`edits` array of `old_text` / `new_text` replacements against one original file.
Each target must be nonempty, exact and unique. Overlapping targets and unchanged
output fail before writing. Errors identify the failed edit and explain how to
read again or disambiguate it. No automatic punctuation or indentation rewrite
is performed; unrelated source bytes and line endings remain unchanged.

Runtime applies workspace authorization before accessing files. Built-in file
mutations use canonical-path process-local coordination; this does not lock
external editors. Edits reread the source before writing and reject observed
drift. Temporary write names are unique, avoiding fixed-name collisions. The
existing Windows replacement fallback is not an all-or-nothing transaction.

The model-facing success result reports applied status, path and operation, not
full-file snapshots. Checkpoint tool input and its paired result are the source
for inferred modification display. File restoration is not an editing-tool
responsibility. Verify exact original-source replacement, ambiguous targets,
overlap, no-op, permissions and concurrent mutations in `file_tools::tests`.
