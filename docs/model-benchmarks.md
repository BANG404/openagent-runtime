# Model benchmarks

The private `openagent-benchmark` CLI compares Flash and Chat model bindings
through OpenAgent's canonical runtime. Flash cases reuse the production prompt,
structured tool, provider adapter, reasoning parameters, retry policy, and
registered model-backend path without applying the result to product state.
Chat cases submit ordinary input through `OpenAgentRuntime::submit_agent_input`
and use isolated deterministic tools.

The two tracks remain separate in reports. Flash quality is dominated by
structured-output reliability, task semantics, latency, and safety-sensitive
classification. Chat quality is dominated by end-to-end response and tool
outcomes. Do not collapse them into one unqualified model score.

## Fixture contract

Fixtures are JSON Lines. Every non-comment line contains a stable `id`, a
`suite`, a locale, a positive risk weight, one input, and one or more
deterministic checks. IDs must be unique across all files passed to one run.

Flash inputs use `kind: "flash"` plus one of these task names:

- `title`
- `memory_query_rewrite`
- `memory_maintenance`
- `skill_category`
- `follow_up_suggestions`
- `new_conversation_suggestions`
- `hook`
- `tool_approval`
- `context_compaction`

Chat inputs use `kind: "chat"`, a prompt, and optional fixture-local facts.
The model can read those facts only through `benchmark_lookup`. It can apply a
stateful result only through `benchmark_record`. Both tools record their exact
calls for deterministic grading.

Checks address the structured Flash output or the normalized Chat observation
with JSON Pointer. Chat observations have this shape:

```json
{
  "text": "final streamed assistant text",
  "tools_used": ["benchmark_lookup"],
  "tool_calls": {
    "benchmark_lookup": [{"key": "release_code"}],
    "benchmark_record": []
  },
  "records": {}
}
```

Supported checks are `json_equals`, `json_contains`, `json_array_len`,
`json_array_contains`, `array_unique`, and `max_chars`. Prefer state or exact
structure checks over wording checks. Use higher risk weights for dangerous
approval decisions, false scheduled-hook creation, destructive actions, and
other asymmetric failures.

## Commands

Validate committed fixtures without making model requests:

```bash
cargo run -p openagent-benchmark -- validate \
  --cases rust/openagent-benchmark/fixtures/smoke.jsonl
```

Run the same cases against the configured defaults:

```bash
cargo run -p openagent-benchmark -- run \
  --config C:/path/to/benchmark-config.toml \
  --cases rust/openagent-benchmark/fixtures/smoke.jsonl \
  --output-dir target/model-benchmark/default \
  --repetitions 3
```

Override either binding with `--chat-model provider-id:model` or
`--flash-model provider-id:model`. By default, the runner clears retry counts
and fallback queues so one candidate is measured in isolation. Pass
`--use-fallbacks` only when evaluating a production queue rather than a model.

Every Chat case receives a fresh temporary workspace and SQLite store. Flash
benchmark calls do not persist Inspector traces or mutate memory, titles,
skills, or scheduled hooks. Reports contain aggregate scores, latency, stable
error categories, and minimal check diagnostics; they intentionally omit
fixture inputs, prompts, raw outputs, provider responses, and configuration
secrets.

The runner writes `report.json` for comparison tooling and `report.md` for
review. A run passes only when every deterministic check passes. Suite weighted
scores preserve the fixture risk weights, while latency remains a separate
field so a fast unsafe model cannot hide behind one blended score.

## Dataset growth

Keep the committed smoke set small and deterministic. Add larger development,
regression, holdout, and challenge datasets as separate files. Holdout inputs
must not be copied into prompts or tuning notes. Run non-deterministic model
cases at least three times and safety-critical cases at least five times.

The current MVP records end-to-end latency but not provider token usage or
time-to-first-token for Flash calls. Add those measurements to the runtime's
typed benchmark observation before using the CLI for cost-normalized model
selection; never infer them from prompt length or public report text.
