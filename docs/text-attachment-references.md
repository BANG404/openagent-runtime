# Text attachment references

`text-ref:<path>` in an ordinary input's attachment list explicitly requests
file-reference delivery for a UTF-8 `.txt` file. Never infer this from its name
or apply it to ordinary documents. The queue snapshots its bytes as
`text-ref:queue-blob:<digest>:<name>` and preserves the mode during hydration,
updates, steering and dispatch. Gateway containment validation unwraps the mode
before checking the underlying path; it grants no additional file access.

SQLite schema 13 admits the new kind, preserving schema 12 data and its
pre-upgrade backup through the ordinary restart/migration boundary. Older
Runtimes reject this newer store rather than expanding or dropping a reference.
The durable attachment retains the existing blob-backed shape with kind
`text_reference`. No inline bytes or source path enter checkpoint JSON. Initial
submission and checkpoint hydration materialize the checked blob at the current
data root's `pasted-attachments/text-<full-sha256>.txt`. Provider projection emits
only this path and a short instruction to read the file on demand. It never
expands the bytes, including during history restore, retries or compaction.
File tools still enforce the existing permission profile.

Product rendering treats this kind as a document attachment and preserves its
delivery mode when editing or forking. Preview/repair uses the underlying blob
locator. Keep ordinary image, PDF and text-document delivery unchanged.

Verify projection without payload leakage, checkpoint reload and regeneration
of missing materialized files, compaction, queue mode retention, remote
containment, and native paste/send/reload through the host's
`test:blackbox:text-attachments` runner.
