# Context budgets

Automatic compaction thresholds use only the latest completed provider request's
normalized input plus output tokens, including cached input exactly once.
Compare in Rig's ModelTurnFinished hook, never on user submission or against
local token estimates. Missing/zero input usage does not trigger automatic
compaction, and persisted calibration samples do not make that decision.
The pre-request hook still persists recovery snapshots and records diagnostic
request samples, but publishes no estimated usage event.

Accept and persist the response before replacing its provider projection.
For tool turns, let all calls and results finish, then consume the response's
compaction decision before the next completion. For a tool-free final response,
append a summary-only boundary after the reducer saves the reply, without
replaying the answered input or issuing another Chat
request. Fresh boundaries and temporary terminal-poll projections remain
ineligible until ordinary new input/context arrives. Never carry a pending
decision into a new execution, branch, model fallback, cancellation or interrupt.
Manual compaction and provider context-limit recovery remain independent of
usage availability.

`context_tokens` is the latest provider input-only measurement;
`active_context_tokens` is that request's input plus output. Both occupancy
and automatic thresholds use the same provider counters. Aggregate token/cache
fields still describe cost across all provider requests. Existing usage JSON and
private calibration samples remain readable without migration; local estimates
remain for summary budgeting and diagnostic samples only.

Optional `ProviderConfig.model_context_windows` values describe actual model
windows. Normalize only configured models and integer windows from 1,000 through
10,000,000. Missing windows retain the saved threshold. Resolve the effective
threshold as min(model/global threshold, floor(window * 0.9)) without overwriting
user configuration. Empty maps are the additive default for existing config.

Budget summaries after reserving the preamble, replayed prompt with attachments,
tool definitions, compaction envelope and recent event timeline. The output budget
is also capped at one quarter of the effective threshold and 16,000 approximate
tokens. Validate every generated summary before accepting it; empty/oversized
responses use the configured request retry policy. Failed/cancelled summaries
leave the uncompacted checkpoint intact. A failed post-response summary preserves
the completed reply without retrying Chat. A fresh boundary does not immediately
compact again; new user input or tool results make it eligible again.

Automatic, manual and context-limit recovery compaction use the configured Flash
binding, Rig typed extraction and the shared Flash retry/fallback queue. The Chat
binding determines context accounting and thresholds; it does not generate the
summary. Rig's reported input already includes cached input; never add cache
reads or writes again. See [Rig usage](../../../../docs/rig-integration.md#usage).

Compaction plans preserve ordered user images, image-bearing tool results and
hydrated attachments as Rig user content alongside source role/call labels.
Flatten tool results into historical data, never orphan provider tool messages.
Build the extraction input anew for each actual Flash attempt: its normalized
`supports_vision` determines image inclusion, independently of Chat capability.
PDFs additionally require Anthropic, Gemini or OpenAI Responses; portable text documents
become text. Unsupported media and unavailable attachment bytes receive explicit
omission markers and instructions against inventing unseen contents. Audio/video
stay omitted until the model contract can declare their capabilities. Do not
silently discard image-only history. Inspector traces keep media placeholders,
not duplicate binary/base64 payloads, and identify the actual final binding.
Only the validated textual boundary replaces provider history; original media
remain in the durable transcript/blob store for restoration and recall.

Focused coverage: `context_compaction::input::tests` and
`embedded_backend::compaction_multimodal` verify source ordering, exact image
payloads, restored attachments, API gating, per-binding fallback and cancellation.

Coverage: `context_compaction::usage::tests`, the model threshold normalization
test, conversation-scoped usage projection tests, and the `embedded_backend`
compaction fixture. Preserve full durable transcripts and tool linkage while
replacing only the provider projection.
