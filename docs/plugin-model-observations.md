# Public model observations

`model-observations-v1` is an independently consented protocol-1 feature. Declare
`extensions.openagent.model_observations` with version 1 and a configuration
boolean consent field defaulting to false, distinct from chat consent, with no MCP binding. Validate it
before loading; unsupported Runtime features fail before execution.

BeforeModel projects the current canonical provider history plus prompt after
compaction and terminal-poll normalization. AfterModel projects that response's
assistant text and tool calls, including an empty text reply with tool calls.
Both carry a fresh `event.model_request_id`; provider retry attempts never share
identity. Report configured provider/model and provider-reported token counts.
Do not infer costs or usage. A failed/cancelled pair remains incomplete.

The top-level version-1 `model_observation` has `messages` in OpenAI format,
`model`, `provider`, optional `usage`, and `truncated`. System messages, reasoning,
attachments, private metadata and injected non-message context are omitted. This
is a provider-neutral message projection, not raw provider wire input. Retain
the newest 128 messages, at most 8192 UTF-8 bytes per text/arguments field and
32768 serialized message bytes per side. Oversized argument objects become
`{"truncated":true}` to preserve valid JSON. Preserve tool call/result identities.

Only independently saved owner consent grants a package command hook access.
Reread private settings at launch, fail closed, and never serialize content into
ordinary user hooks, sidebar frames or public product events. Do not read
Inspector traces or databases. Exporters separately honor live consent before
retaining or sending queued bodies; disabled-to-enabled changes cannot recover
old content. Existing chat-message projection remains scoped to Stop.

Verify manifest refusal, owner isolation, UTF-8 bounds, system/reasoning exclusion,
retry identities and actual model/tool/model trace readback.
