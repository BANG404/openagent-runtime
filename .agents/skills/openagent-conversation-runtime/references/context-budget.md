# Context budgets

Automatic compaction is checked by the shared completion hook against the actual
provider history and prompt, including attachments, system preamble and selected
tool definitions. Do not add a separate character-only preflight in a command
handler. Two messages make history compactable; a first oversized input cannot be
made smaller by summarizing preceding history that does not exist.

Provider input usage calibrates an exact request prefix. The next request charges
that measured input plus estimated message growth (including generated output and
tool results) and the change in preamble/tool overhead. Without valid usage, use
the Unicode-aware local estimate and bounded image allowance. Missing usage must
not erase a valid sample. Samples carry hashes, counts and the provider/model/API
identity, never prompt text, and are stored with task usage. Restore at most the
newest 64 conversation-scoped samples; only a matching model and exact request
prefix may calibrate a request. Rollback, edits, model changes and compaction must
never reuse a nonmatching sample. Product usage queries omit calibration data.

`context_tokens` remains the latest input-only measurement. Additive
`active_context_tokens` carries latest input plus output, or the shared hook's
pre-request estimate, for product context occupancy. Aggregate token/cache fields
still describe cost across all provider requests, not window occupancy. Existing
usage JSON without the additive fields remains readable without migration.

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
leave the uncompacted checkpoint intact. A fresh boundary does not immediately
compact again; new user input or tool results make it eligible again.

Automatic, manual and context-limit recovery compaction use the configured Flash
binding, Rig typed extraction and the shared Flash retry/fallback queue. The Chat
binding determines context accounting and thresholds; it does not generate the
summary. Prefer a provider's reported total minus output when normalizing cached
input so cache reads are not charged twice.

Coverage: `context_compaction::usage::tests`, the model threshold normalization
test, conversation-scoped usage projection tests, and the `embedded_backend`
compaction fixture. Preserve full durable transcripts and tool linkage while
replacing only the provider projection.
