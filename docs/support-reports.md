# Explicit support reports

`submit_problem_report` is an authenticated desktop product operation. It accepts
a nonblank description (at most 20,000 Unicode characters) and an optional exact
conversation ID. A null ID never reads conversation storage. With an ID, Runtime
exports the complete durable snapshot using `export_conversation_trace`; export
failure aborts the report rather than silently omitting its trace. This includes
all recorded branches/checkpoints and model/tool data, not attachment bytes,
provider configuration, unrelated conversations, or child conversations.

Help owns the confirmation: the trace switch starts off each time the dialog
opens, explains the sensitive content, and captures the current conversation ID
when opened. Failed uploads preserve the description for retry. Explicit reports
are independent of the automatic diagnostic collection preference.

Runtime uploads version-1 JSON to
`https://openagentlogs.ibat.ac.cn/v1/support/reports` using the same compiled
ingestion credential as diagnostic logs. `OPENAGENT_SUPPORT_ENDPOINT` overrides
the URL for isolated verification. Maximum request size is 64 MiB; large traces
fail without truncation. Redirects are disabled, transport errors return bounded
codes, and no request/response body enters telemetry or application logs. Only a
201 response containing a UUID `reportId` constitutes success. The server stores
the record atomically and fsyncs it before returning this receipt. It has no public
read/list endpoint. Deployment and retention procedures belong to the host's
`deploy/support-reports/README.md`.

Verify both description-only and trace-attached submissions against an isolated
receiver. Check export failure, oversized reports, failed authentication and
network/storage failures; none may produce a success receipt. Production smoke
tests use synthetic content only and verify the receipt's archive file.
