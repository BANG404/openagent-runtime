# Conversation software performance

`embedded_backend::performance::conversation_performance_matrix` is an ignored,
offline software load test, separate from model capability scores. It drives
ordinary `submit_agent_input`, registered model backends, real tools, streaming
reduction, checkpoints and SQLite. It never calls an external provider or opens
installed application data. Synthetic usage triggers the production automatic
compaction path; manual input uses `/compact` through the same submission route.

From the host checkout run `bun run test:perf:conversation --profile smoke`, then
`--profile standard` or `--profile stress`. Profiles contain respectively
8/200/1,000 turns **per scenario**, 256/1,024/4,096 payload bytes per user/tool/reply,
and compaction intervals of 2/10/20 turns. Every ordinary turn executes one tool
and an eight-chunk answer. Runtime payloads use seeded varied ASCII, avoiding
unrealistic storage gains from identical repeated characters. Each run covers uncompacted growth, repeated automatic
and manual compaction, one failed summary attempt followed by retry, exhausted
summary failure, missing provider usage, and provider context-limit recovery.
All scenarios restart the Runtime halfway through and continue from the saved tip.

The runner creates a unique temporary output directory. `--output` chooses the
artifact parent; each scenario refuses an existing store. `--turns` (4–10,000),
`--payload` (128–65,536), and `--compact-every` (2–turn count) override sizes.
The ignored test requires `OPENAGENT_PERF_OUTPUT` and supports corresponding
`OPENAGENT_PERF_TURNS`, `OPENAGENT_PERF_PAYLOAD_BYTES` and
`OPENAGENT_PERF_COMPACT_EVERY` variables for the focused verification wrapper.

`runtime.json` is incrementally saved after each completed scenario and marked
`passed` only after the entire matrix passes. The host runner retains verification
logs and writes `report.json` with source revisions and platform. Reports contain
only synthetic fixture metadata, latency samples/distributions and local database
paths. Databases remain available for the read-only checkpoint inspection skill.
Turn latency includes submission, tool execution, checkpoint writes and inline
compaction. Compaction-turn latency is reported separately from all turns; summary
backend latency is only the scripted backend's work, not full compaction latency.
Storage samples include SQLite, WAL and other files beneath the scenario store.
Process samples before/after each scenario report Windows RSS, lifetime peak RSS
and cumulative CPU seconds; Linux reports RSS and lifetime peak RSS. Unsupported
metrics are null. Lifetime peaks include prior scenarios in the same process,
and snapshots do not establish a scenario's peak allocation. Attach an OS
profiler for allocation/CPU attribution. These debug-build results are not release benchmarks.

## Cache design and invariants

`conversation_snapshots` mirrors the durable complete checkpoint. The
`conversation_histories` cache is derived from that snapshot. Cache restoration
must preserve message IDs and tool linkage; it cannot reconstruct history from
parents or retain a projection from a different selected tip. The load test
compares cached histories with `checkpoint_agent_messages`, restores an older
checkpoint before the current tip, clears both caches through the canonical
restore command, then reloads and continues. Every probe checks full authored
history, unique identities, exactly-once tools and expected compaction counts.

Product checkpoint reads load one selected complete body and metadata for the
remaining visible tree. Test this boundary with `get_checkpoint_view`, never the
Inspector's all-body API. The first and repeated view timings measure access
order, **not** guaranteed cold and warm OS page caches. Restart timings include
Runtime construction and selected-history restoration, not a machine cold boot.
Do not flush machine caches or mutate installed data to obtain a cold label.

Model prompt caching has a separate ownership boundary: stable system content
precedes volatile context; complete original messages remain durable while
compaction replaces only the provider projection. The load backend records the
minimum common system-prefix length, provider history sizes, and synthetic cache
counters. Synthetic counters verify accounting only and are never an observed
hit rate. For real provider cache behavior use the opt-in probe in
[runtime-model-tests.md](runtime-model-tests.md#opt-in-cache-hit-rate-measurement).
That probe measures identical repeated requests; it does not establish long-chat
or post-compaction hit rates. A real long-chat experiment must separately record
provider-reported input/cache reads, model binding, compaction boundaries and
prefix changes. Never infer caching from shorter latency.

The ordinary `performance::cache_boundaries_survive_all_conversation_lifecycles`
test runs all seven workloads at four turns, including tool follow-ups, backward
checkpoint selection, cache clear/reload and process-local Runtime reconstruction.
Both it and the opt-in load run require the **entire** system preamble and ordered
tool definitions (including schemas and descriptions) to remain identical across
requests. A nonempty shared prefix alone is insufficient: it would pass after
an accidental edit near the beginning of the prompt. The synthetic usage tests
still establish only accounting/persistence, never provider hit probability.

Prompt-layer guards cover English/Chinese, repeat assembly, missing/blank/invalid
UTF-8 memory, global/project memory edits, workspace and git-branch changes,
skills discovery/body/name edits, role instructions and locale changes. They
require byte identity before the changed layer, and require actual content
updates when the layer changes. DESIGN.md content and the recall enable flag do
not enter the system preamble. Existing projection/terminal-poll tests retain
send-time metadata, tool identities and multimodal inputs and omit UI-only
records; those tests do not claim provider cache hits. See the explicit
[cache mutation matrix](runtime-model-tests.md#cache-mutation-and-boundary-matrix)
for measured input-size, mutation, concurrent, delayed and image experiments.

## Comparing runs

Compare the same source mode, machine, profile and payload, with idle hardware
and multiple repetitions. Inspect turn samples against storage growth and
compaction turns; a median can conceal tail degradation. The optional
`--max-turn-p95-ms` threshold fails after saving the report. Default runs enforce
correctness without an arbitrary hardware-dependent latency gate. A failed test,
missing usage or partial report must never be presented as a complete pass.
