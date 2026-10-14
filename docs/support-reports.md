# Explicit support reports

`submit_problem_report` is an authenticated desktop product operation. It accepts
a nonblank description (at most 20,000 Unicode characters) and an optional exact
conversation ID. A null ID never reads conversation storage. With an ID, Runtime
exports the complete durable snapshot using `export_conversation_trace`; export
failure aborts the report rather than silently omitting its trace. This includes
all recorded branches/checkpoints, model/tool data and referenced attachment bytes, not
provider configuration, unrelated conversations, or child conversations.

Help owns the confirmation: the trace switch starts off each time the dialog
opens, explains the sensitive content, and captures the current conversation ID
when opened. Failed uploads preserve the description for retry. Explicit reports
are independent of the automatic diagnostic collection preference.

Every explicit report also reads the two latest dated files in each of the
Runtime (`openagent.<date>.jsonl`) and desktop-host
(`openagent-host.jsonl.<date>`) log families beneath the selected application
home's `logs/` directory. Other files, directories and symlinks are excluded.
Each attachment contains its basename, a UTF-8 tail of at most 1 MiB aligned to
complete JSONL records, and a truncation flag. Reads use an initial file size so
an active writer cannot grow the upload without bound. Missing logs produce an
empty list; an unreadable selected log aborts with `report_logs_unavailable`.
Original files are never modified. Logs are included independently of the
automatic diagnostic preference and the conversation-trace option, only after
the Help confirmation explains that error details and local paths are uploaded.

Runtime writes version-2 JSON, including the `logs` array, through gzip into a
private anonymous temporary file on a blocking worker. It uses the same logical
trace writer as local export, traversing SQLite rows within a single read
transaction rather than collecting all rows, formatting a string and reparsing
the complete trace. Individual rows and attachment blobs are still materialized;
peak memory depends on the largest record, bounded logs and referenced blob IDs,
not the whole trace. The frontend sends only description and optional ID and
receives only the receipt; no report body crosses frontend IPC.

Runtime uploads that file in 64 KiB asynchronous reads, with an exact
`Content-Length`, `Content-Type: application/json`, `Content-Encoding: gzip`, and
an attachment filename `openagent-report.json.gz`, to
`https://openagentlogs.ibat.ac.cn/v1/support/reports` using the same compiled
ingestion credential as diagnostic logs. `OPENAGENT_SUPPORT_ENDPOINT` overrides
the URL for isolated verification. Both ends enforce 64 MiB compressed and
256 MiB expanded limits; an encoded JSON string is limited to 16 MiB to bound
parser allocations. Before materialization, scoped SQLite length checks reject
raw/cold provider records and logical checkpoints above 16 MiB, and referenced
blobs whose base64 representation exceeds that budget. Large referenced payloads
are rejected before loading or decompression. Budgets are checked during generation, including compressor
finalization, and large traces fail without truncation. At most two preparations
and uploads run concurrently; extra submissions fail for retry. Temporary files
close and disappear after success or failure. No persistent queue, resume after
application exit, progress protocol or cancellation operation is provided.
Redirects are disabled, the network request has a 120-second timeout, transport errors return bounded
codes, and no request/response body enters telemetry or application logs. Only a
201 response containing a UUID `reportId` constitutes success. The server stores
the compressed record atomically and fsyncs it before returning this receipt. It has no public
read/list endpoint. Deployment and retention procedures belong to the host's
`deploy/support-reports/README.md`.

Verify both description-only and trace-attached submissions against an isolated
receiver. Check export failure, oversized reports, failed authentication and
network/storage failures; none may produce a success receipt. Production smoke
tests use synthetic content only and verify the receipt's archive file.
