# Local conversation trace export

`export_conversation_trace` is a production desktop diagnostic operation invoked
explicitly from Debug mode. It returns a version-1 JSON string containing one
conversation's metadata, branches, every raw checkpoint (including internal
before-completion and interrupted snapshots), task traces and follow-up suggestions.
Rows are scoped by exact conversation ID without pagination limits and read in
one read-only SQLite transaction. Unknown conversations and unreadable records
fail the export; no partial file is reported as successful.

Persisted JSON columns remain strings so diagnostic payloads and unknown fields
are preserved exactly. Model prompts, completions, reasoning, tool definitions,
arguments/results and usage remain available where recorded. This operation
does not load provider configuration or credentials, attachment bytes, unrelated
conversations or child conversations. Attachment locators remain in checkpoints.
An active run yields the durable snapshot as of the read transaction; future
output requires another export. This is a diagnostic artifact, not a restore backup.
Keep its content out of ordinary application logs and remote telemetry. Explicit
Help problem reports may attach this snapshot only when the user enables the
trace option and confirms upload; see [support reports](support-reports.md). The host
owns saving the returned UTF-8 text locally through its native download capability.
