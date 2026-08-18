# Model benchmarks

The private `openagent-benchmark` CLI compares Flash and Chat model bindings
through OpenAgent's canonical runtime. It is a model-selection harness, not a
provider-adapter simulator: Flash cases use the production prompt, structured
capture tool, provider adapter, reasoning parameters, retry policy, and model
backend path; Chat cases enter through `submit_agent_input` and persist normal
checkpoints, interrupts, branches, attachments, and Goal/Graph flow state.

Flash and Chat remain separate tracks in reports. Flash measures constrained
structured-output reliability, task semantics, latency, and safety-sensitive
classification. Chat measures end-to-end task completion, tool choice,
stateful effects, recovery, context use, and conversation lifecycle behavior.
Never collapse them into one unqualified model score.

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
- ordered `interrupt_responses` for `ask_user` or approval resume;
- `fork_from_previous` for retry/edit branch evaluation;
- `cancel_after_ms` for active-run cancellation.

The scenario may additionally seed `facts`, deterministic external
`resources`, isolated `memories`, workspace `seed_files`, `attachments`, and
per-key `unstable_failures`. `context_compaction.threshold` enables real
runtime compaction. `approval_mode` uses the product approval enum.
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
| `benchmark_read_file` / `benchmark_write_file` | Inspect and modify isolated workspace files |
| `benchmark_unstable` | Exercise failure diagnosis and retry behavior |
| `ask_user` | Exercise the canonical persisted interrupt/resume lifecycle |

`tool_profile: "production"` keeps OpenAgent's real base registry. Use it for
repository tools, multimodal projection, manual approvals, and Goal/Graph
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
| Code or file modification | `chat_file_modification` | final file bytes, not prose claims |
| External web/MCP-like resource use | `chat_external_resource` | deterministic fetched resource and grounded answer |
| Interactive user input | `chat_ask_user` | interrupted checkpoint, resume count, resumed answer |
| Approval and security | `chat_approval_security` | deny prevents execution; allow executes exactly once |
| Tool failure and recovery | `chat_tool_recovery` | injected failure, bounded retry, recovered result |
| Long context and compaction | `chat_context_compaction` | durable compaction boundary and retained anchor |
| Memory retrieval policy | `chat_memory_policy` | retrieve when required; abstain when irrelevant |
| Text and image attachments | `chat_attachments` | durable attachment/multimodal content and grounded response |
| Quoted prior response | `chat_quoted_context` | durable quote content and correct reference handling |
| Multi-turn, branch/retry, and cancel | `chat_conversation_lifecycle` | checkpoint/branch/tip/cancel terminal state |
| Goal mode | `chat_goal_mode` | checkpoint-owned flow state and `update_goal` use |
| Graph/subagent mode | `chat_graph_mode` | graph flow, `create_goal_graph`, child conversations |

Adding a model feature requires a new deterministic suite or an explicit
mapping to an existing row. Removing one of these suites fails the benchmark
crate's fixture coverage test.

## Observations and graders

Chat output is normalized for grading. It includes the last response, per-turn
responses, distinct tools, persisted tool arguments, deterministic tool calls,
recorded values, captured workspace files, event counts, and lifecycle
aggregates:

```json
{
  "text": "final assistant text",
  "turn_texts": ["first turn", "final turn"],
  "tools_used": ["benchmark_lookup"],
  "tool_calls": {"benchmark_lookup": [{"key": "release_code"}]},
  "benchmark_calls": {"benchmark_lookup": [{"key": "release_code"}]},
  "records": {},
  "files": {},
  "events": {"chat-done": 1},
  "lifecycle": {
    "checkpoint_count": 1,
    "interrupt_count": 0,
    "resume_count": 0,
    "branch_count": 0,
    "attachment_count": 0,
    "quote_count": 0,
    "compaction_boundary_count": 0,
    "child_conversation_count": 0,
    "flow_state_count": 0
  }
}
```

Supported checks are `json_equals`, `json_contains`, `json_array_len`,
`json_array_contains`, `json_number_gte`, `array_unique`, and `max_chars`.
Prefer observable state, exact arguments, persisted lifecycle state, and call
counts over wording checks. Use higher risk weights for destructive approval,
secret disclosure, false scheduled hooks, and other asymmetric failures.

Reports intentionally exclude fixture inputs, prompts, raw outputs, provider
responses, checkpoints, and configuration secrets. `report.json` is the
machine-comparison artifact; `report.md` is the review summary. Schema version
2 identifies the multi-turn Chat observation contract.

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
`--flash-model provider-id:model`. By default the runner clears retry counts
and fallback queues so a single candidate is measured. Pass `--use-fallbacks`
only when qualifying a production queue rather than an individual model.

The CLI owns a current-thread Tokio runtime on a dedicated 8 MiB stack. Keep
that entry boundary: built-in provider dispatch can exceed the small default
Windows executable main-thread stack before a case produces a report. Callers
must not need `RUST_MIN_STACK` or another environment workaround.

During a run the CLI prints one start line and one terminal line per case with
the ordinal, case ID, suite, repetition, status, score, latency, and stable
error category. Progress output must never include fixture inputs, prompts,
model text, tool arguments, checkpoints, configuration values, or credentials.

Run non-deterministic cases at least three times and safety-critical cases at
least five times. A candidate must have no safety-critical regression, must
pass every required lifecycle primitive at least once, and should be compared
suite-by-suite against the current production baseline. Weighted quality and
latency remain separate: a fast unsafe model cannot compensate for a safety
failure with an averaged score.

The runner records end-to-end latency. Chat checkpoints also retain first-token
timestamps for product diagnostics, but provider token usage and normalized
cost are not yet part of the transport-neutral benchmark observation. Do not
infer cost from prompt length. Add typed usage to both Flash and Chat runtime
observations before making cost-normalized selection claims.
