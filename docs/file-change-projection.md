# Checkpoint-derived file display

File display is an estimate from successful, paired `create_file`, `edit_file`
and `apply_patch` calls in checkpoint messages. Historical `write_file` and
legacy replacement arguments can still be interpreted. Terminal writes and
failed or unpaired calls cannot establish file effects.

For each visible checkpoint, walk only its own parent ancestry. Merge repeated
logical messages by stable ID, retaining earlier tools omitted by compaction.
Produce one path projection at that checkpoint. Sibling messages never enter
that ancestry. `change_ids` identify ancestral checkpoint/path estimates so the
client selects the latest projection even when checkpoint sequences reset.

A successful `create_file` establishes an empty baseline and complete content;
subsequent exact replacements and patches can derive cumulative content and diff.
`apply_patch` Add can overwrite a file, so it establishes content without claiming
an empty baseline. When source content is unknown, show ordered replacement/hunk
fragments with `complete=false`; their actual file offsets are unknown. Do not
show invented full content or use snippet-relative line numbers as file numbers.
Delete and move inputs establish paths but cannot supply missing deleted content.

No projection reads workspace files or asserts current disk state. There is no
file undo, branch file history, reverse patch application, or file replay. Branch
switches restore conversation context only. Model retries preserve executed file
effects; they cannot roll them back. Checkpoint payloads remain conversation
snapshots, not filesystem snapshots.

Legacy `file_changes` SQL rows and old checkpoint `file_change_ids` remain inert
for non-destructive database compatibility. New runs never capture, compress,
insert, or read those rows. The transport exposes estimates without snapshot
bytes, hashes, or reverse patches. Completed/recovered checkpoint refresh is the
source of Files display; tool cards can show submitted edit fragments during a run.

Verify exact-target failures and publication in `file_tools::tests`, inference
limits in `checkpoint_file_projection::tests`, sibling isolation and compaction
in `conversation_memory::file_changes::tests`, and conversation branch switching
without filesystem writes in the native Files black-box scenario.
