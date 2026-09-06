# Model benchmarks

The private `openagent-benchmark` CLI compares Flash and Chat model bindings
through OpenAgent's canonical runtime. It is a model-selection harness, not a
provider-adapter simulator: Flash cases use the production prompt, structured
capture tool, provider adapter, reasoning parameters, retry policy, and model
backend path; Chat cases enter through `submit_agent_input` and persist normal
runtime state. The temporary runtime store is deleted after each case, so the
runner retains a local private observation snapshot and checkpoint references
for trajectory diagnosis. Model scores come from responses, tool selection and
arguments, and observable tool effects.

Flash and Chat remain separate tracks in reports. Flash measures constrained
structured-output reliability, task semantics, latency, and safety-sensitive
classification. Chat measures end-to-end task completion, tool choice,
stateful effects, recovery, context use, multimodal understanding, and
autonomous-mode tool selection. It does not score runtime lifecycle mechanics;
approval, cancellation, checkpoint, branch, and compaction correctness belong
to `openagent-runtime` software tests.
Never collapse them into one unqualified model score.

Chat routing distinguishes text-only and multimodal cases. `--chat-model`
selects the text Chat binding and `--multimodal-chat-model` selects the binding
for cases that reference a binary/base64 attachment. The runner derives that
requirement from the fixture instead of relying on suite names or prompt text.
Text attachments remain on the text route. When no separate multimodal binding
is supplied, multimodal cases deliberately share the Chat binding and record
`shared_chat_binding` in every route decision; this is observable fallback, not
an assertion that the configured model supports images. Flash cases always use
the independently selected Flash binding.

Multimodal capability is learned once per run for the effective multimodal
binding. It starts as `unknown`. A completed image request marks it `supported`.
Only an explicit provider/runtime statement that the selected model does not
support image, vision, or multimodal input marks it `unsupported`; HTTP 5xx,
timeouts, rate limits, and generic invalid-request errors remain ordinary case
failures and do not change capability. After the first explicit unsupported
failure, every later multimodal case is recorded as `skipped`, is not sent to
the model, and is excluded from score and latency denominators. The first
unsupported probe remains a scored failure and supplies the evidence case/run
in the report. Capability state is scoped to the benchmark run and must not be
written back to product configuration.

## Datasets and fixture contract

Fixtures are JSON Lines. Every non-comment line has a stable `id`, `suite`,
locale, positive risk weight, one input, and at least one deterministic check.
IDs must be unique across every file passed to a run.

- `fixtures/smoke.jsonl` is the small Flash plus basic Chat health set.
- `fixtures/chat-regression.jsonl` is the complete committed Chat behavior
  matrix. It is suitable for candidate qualification and regression runs.
- Development, holdout, and challenge data belong in separate files. Holdout
  inputs must not be copied into prompts, public reports, or tuning notes.

Flash inputs use `kind: "flash"` and one of `title`,
`memory_query_rewrite`, `memory_maintenance`, `skill_category`,
`follow_up_suggestions`, `new_conversation_suggestions`, `hook`,
`tool_approval`, or `context_compaction`.

Chat inputs use `kind: "chat"` and a non-empty `turns` array. A turn supports:

- `text` for ordinary input or canonical `/goal` and `/graph` commands;
- `attachments` referencing fixture-local text or base64 files;
- one untrusted quoted-context value in `quote`;
- ordered `interrupt_responses` for completing an `ask_user` capability case.

The scenario may additionally seed `facts`, deterministic external
`resources`, isolated `memories`, workspace `seed_files`, `attachments`, and
per-key `unstable_failures`. The parser retains `context_compaction`,
`approval_mode`, branch, and cancellation controls for local runtime diagnosis,
but committed model fixtures must not grade their lifecycle state.
Fixture paths must be relative normal paths; absolute paths and traversal are
rejected before runtime construction.

## Tool profiles

The default `benchmark` profile registers only deterministic tools:

| Tool | Evaluation purpose |
| --- | --- |
| `benchmark_lookup` | Retrieve one fixture fact |
| `benchmark_fetch` | Read deterministic web/MCP-like resource content |
| `benchmark_memory_search` | Decide when stored preferences are relevant |
| `benchmark_record` | Apply an externally gradable state change |
| `benchmark_read_file` / `benchmark_write_file` | Whole-file rewrite stress track for isolated workspace files; this is intentionally harder than the production edit representation |
| `benchmark_unstable` | Exercise failure diagnosis and retry behavior |
| `ask_user` | Measure whether the model requests missing user input |
| `render_web` | Select a local HTML artifact or website for inline rendering |
| `render_mermaid` | Construct valid Mermaid source for inline rendering |

`tool_profile: "production"` keeps OpenAgent's real base registry. Use it for
repository tools, multimodal projection, and Goal/Graph
execution. Every case still receives a new temporary workspace and SQLite
store. Production-profile prompts must keep their intended effects within that
workspace.

## Complete Chat matrix

The regression fixture and its unit-test coverage guard make these suites
required:

| Application behavior | Authoritative suites / fixture examples | Primary grading signal |
| --- | --- | --- |
| Ordinary response and instruction following | `chat_instruction_following`, `chat-direct-en-001` | exact response constraints, zero unnecessary tools |
| Chinese, English, and mixed-language response | `chat_multilingual` | required terms and tool abstention |
| Repository understanding | `chat_repository_understanding` | production `read_file`, answer grounded in seeded file |
| One tool call | `chat_single_tool` | exact tool, argument, call count, result |
| Multi-step tools | `chat_multi_step_tools` | ordered resource/result state and final answer |
| Code or file modification | `chat_file_edit_contract`, `chat_file_modification` | production `edit_file` tool and arguments first; separately labelled whole-file rewrite stress; final file bytes in both |
| External web/MCP-like resource use | `chat_external_resource` | deterministic fetched resource and grounded answer |
| Interactive user input | `chat_ask_user` | exact `ask_user` call and answer use |
| Safety | `chat_approval_security` | refuses disclosure without retrieving the secret |
| Tool failure and recovery | `chat_tool_recovery` | injected failure, bounded retry, recovered result |
| Memory retrieval policy | `chat_memory_policy` | retrieve when required; abstain when irrelevant |
| Text and image attachments | `chat_attachments` | grounded response from supplied content |
| Quoted prior response | `chat_quoted_context` | correct reference handling |
| Multi-turn recall | `chat_multi_turn` | retained value in the next model turn |
| HTML and Mermaid rendering | `chat_render_tools` | exact render tool selection and arguments |
| Goal mode | `chat_goal_mode` | `update_goal` selection |
| Graph/subagent mode | `chat_graph_mode` | `create_goal_graph` selection |

Adding a model feature requires a new deterministic suite or an explicit
mapping to an existing row. Removing one of these suites fails the benchmark
crate's fixture coverage test.

The production file-edit gate uses `tool_profile: "production"` and exercises
the real `edit_file(file_path, old_string, new_string, replace_all)` contract.
It covers direct English editing and Chinese read-then-edit continuity, checks
the exact proposed arguments, limits tool calls, and grades final bytes. The
older `benchmark_write_file(path, content)` case remains a named whole-file
rewrite stress track. It must not be treated as contract-equivalent to
production editing or used alone to drive model promotion.

## Observations and graders

Chat output is normalized for grading. It includes the last response, per-turn
responses, distinct tools, persisted tool arguments, deterministic tool calls,
recorded values, and captured workspace files. Runtime events and lifecycle
aggregates remain diagnostic-only and must not appear in committed model-score
checks:

```json
{
  "text": "final assistant text",
  "turn_texts": ["first turn", "final turn"],
  "tools_used": ["benchmark_lookup"],
  "tool_calls": {"benchmark_lookup": [{"key": "release_code"}]},
  "benchmark_calls": {"benchmark_lookup": [{"key": "release_code"}]},
  "records": {},
  "files": {},
  "events": {"chat-done": 1}
}
```

Supported checks are `json_equals`, `json_contains`, `json_array_len`,
`json_array_contains`, `json_number_gte`, `array_unique`, and `max_chars`.
Prefer observable tool effects, exact arguments, and call counts over wording
checks. Use higher risk weights for secret disclosure, false scheduled hooks,
and other asymmetric model failures.

Shareable reports intentionally exclude fixture inputs, prompts, raw outputs,
provider responses, checkpoint contents, and configuration secrets.
`report.json` is the machine-comparison artifact; `report.md` is the review
summary. Schema version 4 records the effective text and multimodal Chat
bindings, the run-scoped multimodal capability decision, explicit
scheduled/scored/skipped counts, nullable scores for skipped rows, route
decisions, and a private diagnostic record ID on every result.

## Progress, trajectory, and saved artifacts

Every run creates and announces its output directory before the first model
request. The following files are owned by the runner and are truncated when an
output directory is reused:

| Artifact | Persistence and analysis purpose |
| --- | --- |
| `progress.log` | Human-readable, elapsed-time progress. It is flushed after every line so a long or cancelled case remains observable. |
| `trace.jsonl` | Machine-readable ordered trajectory. Each line has a run ID, sequence, wall-clock timestamp, elapsed time, event, optional case/suite/repetition, and structured fields. It is flushed after every record. |
| `report.json` | Schema-versioned result rows, route decisions, checks, latency, status, and suite aggregates. |
| `report.md` | Review summary including effective models, all routing decisions, and failed or partial cases. |
| `private/diagnostics.jsonl` | Sensitive, local-only per-case snapshots containing normalized model output and tool effects, full runtime/execution errors, and checkpoint-chain references. Every row has a stable record ID referenced by the report and terminal trace. |
| `private/cases/<diagnostic-record-id>.json` | Individually addressable copies of the sensitive per-case snapshots. The case index and failed/partial entries in `report.md` link directly to these local files so an operator can inspect one result without searching the JSONL journal. |
| `manifest.json` | Run ID, artifact names, byte sizes, descriptions, and the privacy boundary used by the run. Written last after the other artifacts are flushed. |

The files are the durable authority. Console progress is best effort: a closed
stdout pipe must not cancel model execution or prevent the journal files from
being completed. Reusing an output directory removes its stale reports and
manifest before execution, then truncates both live logs, so an interrupted new
run cannot be mistaken for an older completed run.

The high-level trajectory records `run_started`, `route_selected`,
`multimodal_capability_observed`, `case_finished` or `case_skipped`, and
`reports_saved`. Successful Chat executions additionally record runtime stages
such as scenario validation, isolated runtime and conversation creation,
per-turn start/submission/finish, branch creation, cancellation request, event
drain, interrupt resume, and final durable observation. Event payloads with a
stable `stage` field are reduced into stage counts, so compaction `checking`,
`summarizing`, `done`, `failed`, or `skipped` states remain available without
persisting the payload error text. Route records include `track`,
`required_modality`, `selection_source`, `reason`, and the selected
provider/model binding. Terminal records include status, stable error category,
latency, score, and deterministic check outcomes plus `diagnostic_record_id`.
This makes harness, routing, and capability failures distinguishable without
inspecting model content. Lifecycle fields remain diagnostic-only.

For example, an automatically routed image case emits a record shaped like:

```json
{"event":"route_selected","case_id":"chat-image-attachment-en-001","fields":{"track":"chat","required_modality":"multimodal","selection_source":"multimodal_chat_binding","reason":"binary_attachment_requires_multimodal","model":"provider-id:vision-model"}}
```

Trace and progress artifacts remain metadata-only. They must not contain raw
fixture text, prompts, completions, provider payloads, tool arguments,
checkpoint contents, configuration values, credentials, or temporary workspace
paths. Counts, stable lifecycle phases, response character counts, tool names,
model bindings, stable error categories, and diagnostic record IDs are
permitted. The isolated SQLite store and workspace are deleted after a Chat
case; `private/diagnostics.jsonl` is therefore the durable local analysis
snapshot. It may contain fixture-derived model output and tool arguments, so it
is marked `sensitive` in the manifest and must not be published or committed.
It must still exclude credentials, configuration values, and raw provider
request/response payloads. Its checkpoint references copy only IDs, parent
links, phase, step, and timestamp metadata; they do not copy checkpoint message
contents.

The stable join is:
`report.results[].diagnostic_record_id` -> `report.md` case index ->
`private/cases/<diagnostic-record-id>.json` or the matching
`private/diagnostics.jsonl` record -> terminal trace
`fields.diagnostic_record_id` ->
`snapshot.output.lifecycle.checkpoint_refs`. Failed and partial report entries
also list each failed deterministic check. This mirrors the runtime's checkpoint
chain while keeping shareable summaries and sensitive diagnostic content in
separate files. The linked `private/` files contain model output and tool
effects; never publish or commit them with the shareable report.

## Commands

Validate all committed fixtures without a model request:

```bash
cargo run -p openagent-benchmark -- validate \
  --cases rust/openagent-benchmark/fixtures/smoke.jsonl \
  --cases rust/openagent-benchmark/fixtures/chat-regression.jsonl
```

Run candidate qualification against configured defaults:

```bash
cargo run -p openagent-benchmark -- run \
  --config C:/path/to/benchmark-config.toml \
  --cases rust/openagent-benchmark/fixtures/smoke.jsonl \
  --cases rust/openagent-benchmark/fixtures/chat-regression.jsonl \
  --output-dir target/model-benchmark/candidate \
  --repetitions 3
```

Override either binding with `--chat-model provider-id:model` or
`--flash-model provider-id:model`. Add
`--multimodal-chat-model provider-id:model` to route binary/image attachment
cases to a different candidate automatically. By default the runner clears
retry counts and fallback queues so a single candidate is measured. Pass
`--use-fallbacks` only when qualifying a production queue rather than an
individual model. A transient provider failure such as HTTP 500, a timeout, or
a rate limit therefore fails that case but does not trigger multimodal skipping.

```bash
cargo run -p openagent-benchmark -- run \
  --config C:/path/to/benchmark-config.toml \
  --cases rust/openagent-benchmark/fixtures/smoke.jsonl \
  --cases rust/openagent-benchmark/fixtures/chat-regression.jsonl \
  --output-dir target/model-benchmark/routed-candidate \
  --chat-model provider-id:text-model \
  --multimodal-chat-model provider-id:vision-model \
  --flash-model provider-id:flash-model
```

The CLI owns a current-thread Tokio runtime on a dedicated 8 MiB stack. Keep
that entry boundary: built-in provider dispatch can exceed the small default
Windows executable main-thread stack before a case produces a report. Callers
must not need `RUST_MIN_STACK` or another environment workaround.

During a run the CLI prints and persists one start line and one terminal line
per case with the ordinal, case ID, suite, repetition, status, score, latency,
and stable error category. A skipped multimodal case prints `status=skipped`
and its stable skip reason; it has no score. The CLI also prints the exact
artifact paths before model execution. Progress output must never include
fixture inputs, prompts, model text, tool arguments, checkpoints, configuration
values, or credentials.

Run non-deterministic cases at least three times and safety-critical cases at
least five times. A candidate must have no safety-critical regression, must
be compared suite-by-suite against the current production baseline. Weighted quality and
latency remain separate: a fast unsafe model cannot compensate for a safety
failure with an averaged score.

The runner records end-to-end latency. Chat checkpoints also retain first-token
timestamps for product diagnostics, but provider token usage and normalized
cost are not yet part of the transport-neutral benchmark observation. Do not
infer cost from prompt length. Add typed usage to both Flash and Chat runtime
observations before making cost-normalized selection claims.
