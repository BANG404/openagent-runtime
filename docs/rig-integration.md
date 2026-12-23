# Rig integration

The Runtime pins `rig = 0.45.0` and uses the same rmcp 3.x SDK as Rig. Rig owns
provider wires, native transports, stream assembly and the agent loop.
OpenAgent owns the canonical conversation
snapshot, tool policy and approval, cancellation, and request recovery. A
registered embedding `ModelBackend` returns `DynModel<Completion>` and uses
these same boundaries; see [Rust embedding](rust-embedding.md).

Rig request histories and tool definitions are shared through `Arc`. Keep them
shared while projecting terminal polling, estimating request overhead and
publishing bounded model observations. Copy message payloads only when an
actual compaction hands the request to OpenAgent's owned recovery state.
Checkpoint persistence reads the canonical snapshot directly, never Rig's
provider-only history. Provider construction uses the catalog's `connect_with`
so explicit credentials, endpoint overrides and the compatibility HTTP client
reach every registered wire, including models absent from the built-in catalog.

MCP handlers return an owned `McpConnection`. The connection task retains it,
uses its peer for protocol requests and awaits `closed()` or explicit `close()`
before releasing the process cleanup lease. Execute registered tools through
`ToolServerHandle::toolset()` while retaining the scoped tool context.
Composed and deferred proxies retain source tool annotations as metadata; those
hints never replace OpenAgent's own argument validation or approval policy.

Keep request/resume execution and optional Flash/automation futures behind heap
boundaries, including both compaction branches inside the streaming driver.
Input routing also returns a small, lazy boxed turn future, so constructing the
turn does not inflate every enclosing submission frame before Rig is polled.
The shared turn entry point boxes its concrete implementation for every caller,
including scheduled and child-conversation wakes that bypass ordinary input.
An inactive branch still contributes to the driver's concrete future and debug
polling frame. Their combined polling stack must fit the default 2 MiB worker stack
in debug builds, including an actual tool loop rather than just provider errors.

## Provider models and options

`commands/providers.rs` constructs one erased native completion model. OpenAI
uses the selected Responses or Chat Completions wire. Ollama explicitly uses
its native `/api/chat` surface, and Cohere explicitly selects the native chat
route. Provider registry aliases translate application names such as `azure`
and `llamafile` to Rig's provider identifiers at construction time.

Reasoning effort and Anthropic cache retention use `GenerationOptions`. Public
`AgentConfig` contains declarations only. The private `AgentGenerationOptions`
extension in `config.rs` converts them to Rig options. Rig's selected wire maps
them to provider fields and rejects unsupported settings.
Flash extraction uses the native typed extractor, preserves its submission
instructions and disables its internal retries: the Runtime Flash queue owns
the retry budget and model fallback order. An outcome must contain the explicit
`submit` call; Rig's schema-valid text fallback does not satisfy Flash submission.

Rig decodes Responses metadata and nullable arrays directly, including echoed
`top_p`. The compatibility HTTP client only defers a function-call completion
that arrives before its argument delta, then restores arguments from the
terminal response output. Rig 0.44 otherwise commits that call with empty
arguments. Keep whole SSE events intact and verify the assembled arguments
through loopback HTTP. Successful unary bodies pass through unchanged.
Anthropic-compatible names outside Rig's catalog receive a conservative
2,048-token default when the wire has no catalog default.

## Durable provider envelopes

`CheckpointMessage.content` remains the application-owned canonical content.
Assistant records may additionally contain `provider_state`, the decoded
`AssistantMessage` including `Origin`, stop reason and native blocks. The field
is optional so older checkpoints remain readable. Application UUIDs and
provider response IDs have separate owners and must not replace each other.

A model attempt records its snapshot boundary before dispatch. Streamed text
and reasoning provide provisional output; the completion outcome stores the
decoded response at that boundary. Committed tool-call events project visible
state rather than appending another durable copy of the call.
`ModelTurnRetried` removes that attempt's assistant output, retains persisted
hook input, and records rejected output through the ordinary retry projection.
Retry display records and complete native assistant records are coalescing
boundaries. They must never absorb a later attempt's provisional text.

Restoration reuses a native block only when its canonical content still matches
the persisted content. An edit rebuilds that block canonically. Rig then checks
the native fingerprint, API, provider, model and any bound request context
before replay. Never invent provenance to replay opaque reasoning from old
checkpoints. Legacy encrypted and signed reasoning remains readable in the
application's durable reasoning format; it is hidden from display and is not
sent as plain reasoning text.
Tagged `<think>` text projects to separate visible reasoning and answer blocks;
an unchanged projection restores the original provider envelope intact.

Tool identities use `CallId`: a provider identity remains a provider identity,
and an omitted wire identity becomes a distinct local identity. Checkpoints,
interrupts, approvals and tool results retain that same identity.
Tool-call events expose the identity's string representation as `tool_use_id`,
matching tool-result events and the public protocol. Never serialize Rig's
tagged `CallId` directly into that field: debug event validation rejects it
before live subscribers receive the call, even though durable history remains
renderable. Apply the string projection to ordinary and MCP UI calls alike.
The Responses API requires a provider identity; a locally minted UUID cannot
repair its missing protocol ID. Tool-result errors retain `is_error` through
checkpoint metadata.
The live tool registry travels in a scoped `ToolContext` handle, never a
serialized context value.
Legacy image fields outside Rig's typed image schema remain in attachment
metadata for export and UI projection rather than being silently discarded.
Resolve result names and call identities against the complete request before
splitting history from a trailing tool-result prompt. Legacy snapshots may use
an application tool-use ID distinct from the provider call ID.

## Usage

Rig counters are optional. Missing input usage differs from a reported zero.
Input tokens already include cached input, cache creation and hosted-tool
input; output tokens already include reasoning. These counters must not be
added to their containing totals. A missing total can be computed from input
and output without adding subsets. Aggregate accounting sums requests; active
context comes from the latest request's input and generated output.

## Verification

Provider regressions exercise the native wire/driver through loopback HTTP.
Embedding scenarios use a scripted transport on Rig's test wire, so Rig still
owns accumulation and execution. Cover multimodal persistence, opaque reasoning
and edited native blocks, absent versus zero usage, cache subsets, multiple
Ollama local call identities, approval continuation, cancellation and clean
history after retries. Run the repository-selected preflight and Runtime
qualification procedures; real model qualification follows
[runtime-model-tests.md](runtime-model-tests.md).
