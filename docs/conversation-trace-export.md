# Local conversation trace export

`export_conversation_trace` is a production desktop diagnostic operation invoked
explicitly from Debug mode. It returns a version-2 JSON string containing one
conversation's metadata, branches, every raw checkpoint (including internal
before-completion and interrupted snapshots), task traces and follow-up suggestions.
Rows are scoped by exact conversation ID without pagination limits and read in
one read-only SQLite transaction. Unknown conversations and unreadable records
fail the export; no partial file is reported as successful.

Persisted JSON columns remain strings so diagnostic payloads and unknown fields
are preserved exactly. Model prompts, completions, reasoning, tool definitions,
arguments/results and usage remain available where recorded. This operation
does not load provider configuration or credentials, unrelated conversations or
child conversations. Referenced attachment blobs are verified and included once
as base64 in `attachment_blobs`; no filesystem paths or unreferenced blobs are
read. Physical checkpoint and cold trace references are materialized into their
complete logical JSON and provider text. A missing or damaged reference fails
the export rather than silently omitting content. A shared writer traverses rows
one at a time inside the same transaction, including verification and logical
materialization. Local export collects that writer's UTF-8 output for native
saving; support reports write directly through a bounded gzip file writer and
never materialize a complete trace string. Both paths retain format version 2.
An active run yields the durable snapshot as of the read transaction; future
output requires another export. This is a diagnostic artifact, not a restore backup.
Keep its content out of ordinary application logs and remote telemetry. Explicit
Help problem reports may attach this snapshot only when the user enables the
trace option and confirms upload; see [support reports](support-reports.md). The host
owns saving the returned UTF-8 text locally through its native download capability.

Inspector discovery uses `get_task_traces`: keyset-paginated metadata only,
default 100 and maximum 200 records, ordered by `(created_at, id)` descending.
Usage summaries omit calibration details. `get_task_trace` loads and verifies
one selected provider payload. Switching selection discards stale asynchronous
results. Older pages remain explicitly accessible; pagination never deletes
records. Complete conversation export has no pagination cutoff.

Schema 11 stores trace request/completion text in immutable content records via
`task_trace_payloads`. Beneficial records are losslessly Zstandard-compressed;
identical payloads share content. Index metadata and usage remain in `task_traces`.
Saving requests and updating their results publish both metadata and content in
one transaction. Migration retains exact text, including whitespace and null
completions. There is no default destructive trace/history retention. Pre-upgrade
backups remain intact; local explicit exports provide archival copies.
