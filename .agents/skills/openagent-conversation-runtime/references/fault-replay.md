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
`schedule` and `assertions`. `target` is `runtime`; target schema version is 1.
Record identity, producer sequence/epoch, monotonic offset, correlation and
causal references are validated before execution. Schedule steps use the shared
`action`, `await-request`, `resolve`, `reject`, `deliver`, `drain` and `assert`
vocabulary. Only a current-code request can open its recorded outcome gate.
Duplicate/unmatched responses, reordered wire releases and unconsumed inputs
fail. Closing a recorded abandoned stream requires the real consumer to close.

The initial profile contains only provider/model, locale, retry policy, empty
conversation anchor, tool definitions and explicitly scripted effect outcomes.
It accepts one ordinary text submission with supplied message IDs and an
optional canonical cancellation gated on an observed Runtime event. It currently
supports OpenAI Responses and Ollama, zero retry delay, no attachments, quoted
contexts, drafts, prior checkpoint, branch or slash command. Unknown capabilities
and prefix cases refuse validation. Extend this schema with fixtures and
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

`tests/fault_model_io.rs` records real loopback provider responses through the
actual live journal and canonical Runtime. It reads the persisted admitted tape
back before deriving and replaying cases. It covers completion, HTTP rejection and
retry, partial output followed by Stop, protocol rewind and scripted tool effects.
Replay uses a live sentinel server or unreachable origin to prove zero provider
calls and never executes the original effect callback. Each accepted trajectory
is replayed repeatedly. The Responses adapter test feeds recorded wire frames
through the actual compatibility layer and Rig decoder, asserting restored late
tool arguments independently.

A scoped tape alone is not a qualified desktop capture. Native arming, a
consistent nonempty durable anchor, capture-controller lifecycle,
reload/consumer epochs, persisted branch fixtures, approval/resume, deterministic
retry clocks, failure codecs beyond supported HTTP status, tool-effect capture,
resource denial and additional target capabilities remain separate required
boundaries. The common host CLI already dispatches qualified Runtime cases to
the current SDK source. Do not
claim any of them from a passing model replay. Keep the complete original
recording when minimizing a case; historic regression qualification additionally
requires the same independent assertion to fail on the affected revision.

After Runtime changes, collect the affected checkpoint with the read-only
inspection skill. With a debug Runtime, also run renderability and diagnosis.
Full SDK authoring gates and the real-model gate still apply before pushing.
