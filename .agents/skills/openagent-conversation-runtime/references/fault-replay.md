# Private fault recording and replay

The Runtime owns `src/replay/`, target payload schemas, private recordings,
model/effect dependencies, and execution qualification. The public host owns
the shared envelope vocabulary and its frontend consumer target. Keep provider
payloads and implementation here. A recording is diagnostic evidence, never a
checkpoint store or production recovery path.

## Current execution boundary

`scope_model_io(ModelIoSession, future)` explicitly arms one executing task.
An unarmed client forwards the existing HTTP behavior. Built-in providers use
the observer underneath the OpenAI compatibility client, preserving lazy-body
failures and streaming chunk order. Capture records request JSON, response
status/content type, exact raw chunks, supported HTTP errors and consumer drop.
Request origins, authentication headers and cookies are never recorded. Do not
wrap Rig's assembled public stream to manufacture a second raw stream: its
private accumulator would change tool identities, metadata or frame semantics.

`ModelIoSession::capture(true)` requires private-content opt-in. Its in-memory
snapshot is bounded to 10,000 records, 16 MiB per payload and 128 MiB aggregate.
No model callback awaits disk. `records()` exports only a closed, validated tape;
missing outcomes, outstanding consumers, unsupported errors, overflow and
credential-shaped fields refuse export. Decode raw body bytes and join chunks
before credential admission, including escaped field names. Malformed JSON
frames remain malformed so the real decoder can exercise the failure.

`seal_model_capture` writes that admitted snapshot asynchronously to a new
private directory, fsyncs and verifies its journal bytes/hash, and atomically
publishes `finalized.json` within a bounded deadline. An unfinalized manifest
cannot pass `read_model_capture`; existing evidence is never overwritten.
The common `runtime` target manifest explicitly has
`scope: sdk-model-consumer-observed` and `runtime_replayable: false`: sealing the
model tape cannot invent a durable execution anchor or observed user actions.
This exporter is a final snapshot sealer, not the required live async producer
journal. A crash before sealing has no durable model tape.

`LiveModelCapture::start(existing_private_root, source_revision, true)` arms a
bounded async journal before entering `scope_model_io(capture.session(), turn)`.
The observer uses nonblocking admission to a 10,000-record / 16 MiB queue; the
session retains the existing 10,000-record / 128 MiB boundary. Queue overflow,
writer failure and unsupported capture inputs invalidate the session. The
worker writes and syncs records, then atomically publishes `watermark.json` with
its actual committed sequence, byte length and SHA-256. No observer callback
awaits file IO. Status and `failure.json` contain bounded reason codes and loss
counts, never private payloads. A source revision is supplied by the caller;
fixture revisions are not proof of incident provenance.

Raw model chunks stay in the bounded observation buffer until all outstanding
model consumers close and the joined bodies pass credential admission. Every
later record waits behind those chunks so the journal preserves producer order.
Request/context/header prefixes can be durable while a stream remains open;
process loss cannot imply that its omitted wire bytes were captured. `finish`
freezes an idle validated observer, drains the actual writer within five seconds,
verifies hash and watermark, and publishes completion only after successful
drain. Dropping the owner before atomic publication or an open consumer prevents
complete qualification. Atomic publication and owner cancellation share one
decision boundary; a completed commit remains a complete tape.
A failed journal remains diagnostic evidence and is never overwritten by a new
session. Private directory/file permissions match the snapshot sealer.

`read_model_journal_prefix` is read-only diagnostic salvage. It validates the
manifest/version and exact watermark prefix, ignores an uncommitted tail and
rejects changed committed bytes. It permits open request prefixes but cannot
make them full model tapes or Runtime cases. `read_model_capture` still requires
finalization and refuses a failure marker. Live model journals retain
`runtime_replayable: false` until user actions and durable execution anchors are
qualified by a capture controller.

`RuntimeCapture::start(runtime, existing_private_root, conversation_id,
source_revision, true)` owns one explicit capture. It holds the canonical run
guard through a read-only SQLite transaction and writer registration; execution
rechecks that same durable cut after acquiring its normal run guard. The anchor
contains the selected terminal checkpoint, all bounded conversation-owned
checkpoints and branches (including unselected siblings), rather than choosing
the newest-created node. Capture refuses active runs, empty/nonterminal anchors,
foreign or cyclic references, attachment/file/package state and unsupported
capabilities. It captures the real ordinary facade input with its parent, branch
and supplied message IDs. Stop is observed at `cancel_chat_message`; its gate
comes from the actual event producer, including the matching occurrence count
when equal deltas repeat. No lossy subscription or wall-clock approximation
establishes that gate. Gate observation never performs disk IO.

The controller's version-2 profile qualifies one ordinary provider-only turn: OpenAI
Responses/Ollama, zero retry delay, disabled Flash, Multi-Agent V2, compaction, retrieval and
automation, no MCP connections/packages, and empty base tool registries. Canonical
composition still advertises its empty-catalog `load_tool` descriptor; any observed
tool call/result invalidates this provider-only profile. Existing model-only effect fixtures keep
their separate qualification. Configuration/workspace changes, branch/history
mutations, dropped submission futures, additional inputs and unsupported Stop
gates invalidate the journal. The controller does not modify or block the
underlying user operation on an observation failure. A terminal checkpoint must
be committed by this captured execution before finalization. Finalization and
ingress share a lifecycle mutex, so an input cannot slip between the idle check
and freeze; atomic runtime publication shares the owner-cancellation boundary.

Private `initial.json` is fsynced and hashed before ingress observation starts.
`runtime-manifest.json` remains unqualified; only `runtime-finalized.json` joins
that anchor with the actual complete journal hash/watermark and session identity.
The independent model manifest remains model-scoped and `runtime_replayable:
false`. Dropping/losing the Runtime owner or failing target qualification cannot
upgrade it into a complete Runtime capture. Retention refuses start at 16 local
capture directories without deleting prior evidence. Source revisions are still
caller-supplied; do not claim independently authenticated build provenance.

The version-3 profile adds scheduled external outcomes for the qualified `echo`
adapter. Start captures its base definition; canonical composition still adds
argument validation and timeout handling. `mcp/proxy.rs` observes the existing
external dispatch after argument/approval validation and timeout removal.
`request.begin` with `operation: tool.effect` retains the business arguments;
its correlated `request.resolve` retains typed text/JSON content and a distinct
success, execution-error or tool-refusal outcome. Error kind, retryability, code,
HTTP status, operator diagnostic and model-visible output remain separate.
Credential-shaped diagnostics/content refuse admission. Images, unknown error
codecs and dispatch abandonment are unsupported. Capture failure invalidates
qualification without changing the ordinary tool result or cancelling the user
operation. Actual tool timeout remains a capture failure until its clock boundary
is recorded; it cannot be reproduced by waiting in the offline runner.

Version 3 requires an anchor/settings/provenance and an empty legacy
`initial.effects` list. Automatic extraction schedules the observed effect
begin/outcome records alongside model outcomes. Replay matches current business
arguments and tool name, opens a one-shot pending outcome, then releases that
typed outcome at the recorded schedule gate. The source future is never polled;
the isolated source callback independently refuses execution. Missing/mismatched
requests, wrong release order, unused outcomes and a closed consumer fail the
run. Runtime tool validation, timeout argument stripping, protocol rewind and
checkpoint persistence still execute. This profile does not qualify arbitrary
tools, host-only result metadata, deferred mounts, plugins, processes, files,
concurrent effect ordering. Approval recording requires the version-4 profile below. Extend the adapter contract and actual
recorded fixtures before admitting those capabilities.

The version-4 approval profile records actual facade resume actions before queue
acquisition, then observes waiting on the conversation mutex, acquisition and
the canonical accepted/rejected result. Registry lookup contention is excluded;
the observer polls the same Tokio lock future without changing FIFO order. The
run handoff opens after durable persistence and resolves after the actual guard
release, before terminal-event emission. Replay schedules that handoff while
actual resume execution produces and verifies its own result. It never supplies
the recorded accepted/rejected result to the command. All submission/resume
lifetimes must close before finalization, and the selected final terminal must
belong to the capture. An intermediate interrupted batch cannot be finalized.

Manual approval preserves the actual response, interrupt, branch, streamed
assistant and logical Turn response identifiers. Automatic approval records the
ordinary classifier's model IO, with an explicitly captured binding and policy;
it does not inject an allow/deny decision. The current profile supports a
classifier on the chat provider, including a distinct model, with no fallback
queue and all other Flash work disabled. Other classifier providers and any
unobserved dependency refuse qualification. The external effect allowlist stays
`echo`; denial produces no effect request. Tools skipped by argument validation
produce neither classifier nor effect request.

Typed effect outcomes also retain which text blocks have no additional
parameters. Rig's flattened JSON decode can turn `None` into an empty object;
approval recovery renders those shapes differently. Preserve explicit empty
parameters as well as plain text rather than normalizing both forms, otherwise
the resumed provider request differs from the actual captured request.

`read_runtime_capture(directory, id, independently_authored_assertions)` verifies
both artifacts and automatically schedules recorded actions and wire outcomes.
It never manufactures actions from checkpoint outcomes, or derives expectations
from captured failures. The private CLI adds `extract --capture <directory>
--assertions <json> --out <new-private-case.json> --id <case-id> --private-reviewed`:
it replays with those assertions before creating a bounded new private file.
An existing output, source-tree destination, failed assertion, unsupported or
incomplete capture refuses extraction. Review acknowledges private content only;
it is not permission to publish. Preserve the complete incident beside minimized
cases and their exact private capture provenance.

The date/offset on submitted messages and external prompt context (memory,
workspace branch and discovered skills) are observed at existing dependency
boundaries. Offline replay supplies these observed facts while current code
still constructs stable prompt rules and identity. It never reads live global
memory, enumerates skills or launches Git for that context. Missing observed
facts leave a sticky failure; ambient values cannot qualify a passing case.
Background task locals do not inherit through `tokio::spawn`. These cases
disable Flash, compaction, retrieval and package scheduling explicitly. A future
capture controller must propagate observation to every declared background
consumer or invalidate that capability, never silently omit its requests.

## Case contract and runner

The private target uses the common version-1 fields `format_version`, `target`,
`target_version`, `id`, `completeness`, `allowed_pending`, `initial`, `records`,
`schedule` and `assertions`. `target` is `runtime`. Target schema version 1 is the
existing empty-store model/effect profile; versions 2 through 5 require the bounded durable
anchor, explicit replay settings and private capture provenance. Version 3 replaces
handwritten effect outcomes with automatically recorded, scheduled dispatch outcomes.
Version 4 adds explicit approval settings and observed resume lifetimes.
Version 5 adds configured chat retry delays and same-provider retry bindings.
Unknown versions
or mismatched capabilities refuse validation; a version-1 case cannot smuggle an
anchor into its empty-store profile.
Record identity, producer sequence/epoch, monotonic offset, correlation and
causal references are validated before execution. Schedule steps use the shared
`action`, `await-request`, `resolve`, `reject`, `deliver`, `drain` and `assert`
vocabulary. Only a current-code request can open its recorded outcome gate.
Version 4 uses `await-observed` for actual approval emission, resume queue/acquire
and resume completion. These are observations, not injected dependency results;
each must be scheduled and consumed exactly once.
Duplicate/unmatched responses, reordered wire releases and unconsumed inputs
fail. Closing a recorded abandoned stream requires the real consumer to close.

The initial profiles contain only provider/model, locale, retry policy, qualified
conversation anchors/settings, tool definitions and scripted effect outcomes.
It accepts one ordinary text submission with supplied message IDs and an
optional canonical cancellation gated on an observed Runtime event. It currently
supports OpenAI Responses and Ollama, no attachments, quoted
contexts, drafts or slash commands. Version 2 restores the qualified terminal
history and branches into a new isolated store before entering the same facade;
its input must reference the captured selected tip and matching branch head.
Unknown capabilities and prefix cases refuse validation. Extend this schema with fixtures and
qualification before accepting another capability.

`run_case` constructs a new temporary workspace and SQLite store, enters
`facade.submit_agent_input`, and drives the original Rig decoder, protocol
validation, checkpoint rewind, tool argument validation and persistence.
The currently qualified effect adapter is `echo`; all other tool names refuse
validation before entering Runtime. Runtime recognizes some built-in names
before dispatch for file tracking, deferred mounts or interrupts, so arbitrary
dynamic registrations cannot imply resource isolation. Declared tools have the
recorded schemas; their callback replaces the external
effect only. Exact arguments must match the next declared outcome. Unrecorded
effects leave a sticky failure and never invoke the source implementation.
No process, plugin, real workspace or provider is available as a fallback.
Capture and replay do not silently change provider protocols or fix blank IDs.

`drain` waits for the actual task and released run lock. Assertions read the
selected durable checkpoint, never a fabricated post-state or arbitrary latest
row. They compare independently authored JSON paths against phase, assistant
text, interruption/error counts, unique message identities and durable messages.
A deadline diagnoses deadlock; it never schedules an outcome or establishes
ordering. Reports contain case/step/assertion IDs, status and codes, never prompt,
completion or expected/actual assertion payloads.

```powershell
cargo run -p openagent-runtime --bin openagent-replay -- validate --case <private-case.json>
cargo run -p openagent-runtime --bin openagent-replay -- replay --case <private-case.json>
```

The CLI bounds input bytes, refuses a symlink/non-file, validates target/version
and reports a nonzero exit on failure. Synthetic public cases may never embed
these private payloads. Explicit local review is required before publishing a
separate sanitized regression fixture.

## Qualification and remaining capture boundary

### Retry clocks

The version-5 profile observes the existing chat retry loop after checkpoint
rewind and durable failed-attempt reduction. `runtime.retry-wait` records the
actual request sequence, failed attempt, budget, provider/model and configured
delay. Its outcome records the canonical wait's cancellation result. Replay
opens a one-shot timer at that same boundary. A scheduled elapsed timer only
releases this dependency; the running command produces and verifies its own
wait result. A cancelled wait outcome is `await-observed`: only ordinary Stop
can produce it. The controller's active wait identity supplies Stop's producer
gate, independent of UI broadcast delivery or wall-clock approximation.

Unarmed waits use the existing Tokio sleep and watch cancellation. Offline
waits never poll that ordinary future, sleep the captured wall time, zero the
configured delay, patch Tokio's global clock or fabricate a checkpoint.
Missing/changed waits, abandoned consumers, unused outcomes and a closed timer
fail qualification. The task-local scope isolates the dependency per execution.
Version 5 captures the explicit same-provider chat queue with each model's
reasoning and vision settings. Current code still builds/deduplicates that
queue and resets the retry budget per distinct provider request. Cross-provider
queues refuse capture. Automatic approval with a nonzero delay refuses capture
until the classifier's own retry clock is instrumented; its timer cannot be
silently omitted from a complete recording.

Qualification covers actual captured completion, exhaustion, Stop before retry
release, a successful tool round followed by a later failed request, and a
fallback-model transition, and retry followed by manual tool approval and
successful resume. Each extracted case replays twenty times, including pairs
executing concurrently in separate sessions, with
independent terminal, retry and paired-tool assertions and unchanged source
provider/effect counters. Wrong assertions, changed timer inputs and an omitted
gate fail. A separate scoped test panics if offline replay polls the ordinary
timer future, including a recorded 60-second delay released without waiting.
These fixtures establish coverage, not historic affected-revision provenance.

For every adapter, declare whether durable state, host-only ToolContext metadata,
deferred mounts and external resource handles affect later behavior. Version 3
does not reproduce them. Filesystem/process/plugin/MCP adapters require their
own contained fixture state and denial checks before expanding the allowlist.
The private common journal may join these producer boundaries by explicit
request/call relationships; elapsed-time proximity and broadcast delivery cannot
prove causal completeness. Public host documentation keeps only the shared
capability and acceptance contracts.

`tests/fault_model_io.rs` records real loopback provider responses through the
actual live journal and canonical Runtime. It reads the persisted admitted tape
back before deriving and replaying cases. It covers completion, HTTP rejection and
retry, partial output followed by Stop, protocol rewind and scripted tool effects.
Replay uses a live sentinel server or unreachable origin to prove zero provider
calls and never executes the original effect callback. Each accepted trajectory
is replayed repeatedly. The Responses adapter test feeds recorded wire frames
through the actual compatibility layer and Rig decoder, asserting restored late
tool arguments independently.

Controller qualification records a real continuation from a selected terminal
anchor with a newer unselected sibling, and Stop after the second identical
delta. Each captured case replays twenty times with no additional source-provider
calls. Opt-in, active-run, duplicate-owner, empty lifecycle, owner drop, foreign
and cyclic anchors, selected-tip substitution, mutation, retention and artifact
tampering reject qualification. A mutation-invalidated capture leaves the
ordinary submission operational and cannot publish Runtime completion.

Version-3 controller qualification also records an invalid provider call identity,
protocol rewind, one actual tool effect, then HTTP failure/retry and completion.
Independent assertions require a single paired durable tool call/result and two
retained retry records. Execution-error and tool-refusal trajectories retain
structured JSON feedback and distinct outcome dispositions. Each of these three
automatically extracted cases replays twenty times without additional live
provider/effect calls. A wrong behavioral assertion fails; a mismatched effect
request and forbidden tool name refuse execution. Outcome codec tests also
cover credential-shaped text, unknown fields/kinds and error metadata fidelity.
These are coverage-only cases; no historic affected revision has been qualified.

Version-4 qualification covers manual allow/deny, a duplicate response queued
behind a real held tool execution, a two-call batch with allow/deny and rejection
of a resolved reply, and classifier allow/deny/manual-review using a distinct
model. Each of these seven actual captured trajectories replays twenty times
without further source-provider or source-effect calls. Independent assertions
check exact tool identity/feedback, paired result count, terminal phase and the
original logical Turn response ID. Wrong assertions and a changed approval
input fail. Ending capture at an unresolved interrupted checkpoint refuses
Runtime publication while ordinary user recovery remains available. Unsupported
reply structure is rejected before action journaling, including a credential
payload that must not appear in the durable prefix. The lock
observer tests exclude registry contention and prove FIFO acquisition.

A scoped tape alone is not a qualified desktop capture. Native arming,
reload/consumer epochs, general persisted branch fixtures, expanded approval adapters, deterministic
classifier and cross-provider retry clocks, failure codecs beyond supported HTTP status, general tool-effect capture,
resource denial and additional target capabilities remain separate required
boundaries. The common host CLI already dispatches qualified Runtime cases to
the current SDK source. The embedded controller qualifies nonempty anchors and
one observed input/Stop lifecycle; desktop arming remains a separate boundary. Do not
claim any of them from a passing model replay. Keep the complete original
recording when minimizing a case; historic regression qualification additionally
requires the same independent assertion to fail on the affected revision.

After Runtime changes, collect the affected checkpoint with the read-only
inspection skill. With a debug Runtime, also run renderability and diagnosis.
Full SDK authoring gates and the real-model gate still apply before pushing.
