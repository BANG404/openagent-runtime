# Real-model Runtime authoring gate

Run `bun scripts/test-agent-runtime-model.mjs --base origin/main` before pushing
Runtime changes. The diff classifier skips model calls when no
`rust/openagent-runtime/` path changed. The ignored Rust tests exercise the
production structured Flash tasks, approval output and Flash compaction
with a real provider. Compaction verifies four ordered sections, exact
identifiers and the size budget. Flash and approval tasks use Rig's typed
extractor and `submit` output function.
Only the library's `local_test_model` tests are selected; unrelated integration
executables do not need to be compiled for this gate.

An explicit `OPENAGENT_TEST_MODEL` keeps the environment-based selection:
`OPENAGENT_TEST_PROVIDER` defaults to `openai`, with `OPENAGENT_TEST_API_KEY`,
`OPENAGENT_TEST_BASE_URL` and `OPENAGENT_TEST_OPENAI_API_MODE` as overrides.
The supported test dialects are OpenAI and Anthropic; OpenAI API mode is
`responses` (default) or `chat_completions`.

Without an explicit model, read `~/.openagent-dev/config.toml` using Bun's TOML
parser and select `defaults.flash_model`. Use `defaults.chat_model` only when no
Flash binding is configured. Resolve the matching enabled provider and its
listed model, credential, base URL and OpenAI API mode. A disabled, missing or
unsupported provider, missing credential, or invalid binding fails before
making a request; do not silently select an unrelated configured model.
`OPENAGENT_TEST_CONFIG` selects another dev configuration file. This discovery
ignores `OPENAGENT_HOME`, so an isolated native fixture cannot hide the dev model
and installed release state is never the automatic source. Explicit test key,
base URL and API mode override the selected dev values; a partial provider
override must match that dev provider.

Read the dev file without modifying it. Pass resolved values only in the Cargo
child environment; do not mutate the caller environment, write credentials to
fixtures, or print the key, URL or configuration. TOML parse failures report a
generic diagnostic because detailed parser errors may quote a credential line.
Logs identify only the selection source, model, provider and pass/fail status.
These requests use synthetic task inputs without submitting a conversation or
modifying dev/release configuration, memory, or conversation records.

## Opt-in cache hit-rate measurement

Run `bun scripts/test-agent-runtime-model.mjs --cache-hit-rate` to measure a
real provider's prompt cache. This explicit mode bypasses the diff skip and
selects only the ignored `real_model_cache_hit_rate` library test; the ordinary
authoring gate does not incur these extra requests. Model selection and secret
handling follow the same rules above.

The probe streams three sequential requests through the production completion
model factory and compatibility adapter. Each uses an identical synthetic
512-record context and a 256-token output budget, with no appended history.
A unique run prefix prevents prior probes from warming this run's context; the
first request is a baseline, not a guaranteed cold-cache result. Set
`OPENAGENT_TEST_CACHE_REQUESTS` to an integer from 2 to 10 to change the count.
Each request has a 180-second timeout and is not retried.

Metadata-only output reports normalized input, cache-read, cache-write and output
tokens, elapsed milliseconds, and read percentage per request. The repeat
summary divides the sum of repeated cache reads by their summed input tokens,
excluding the baseline. It does not average percentages or infer hits from
latency. Rig's inclusive input counts cache reads and writes once; their
separately reported subsets are never added again. Unreconciled counters and
missing usage fail; see [Rig usage](rig-integration.md#usage).
The probe passes only when a repeated request reports positive cache reads.
Explicit zero reads fail because caching has not been verified. Missing cache-read
counters fail separately from measured misses, including on the baseline. No
arbitrary minimum hit percentage is imposed across providers.

## Cache mutation and boundary matrix

Run `bun scripts/test-agent-runtime-model.mjs --cache-matrix` explicitly (from the
host: `bun run test:model:cache --cache-matrix`). The small `--cache-hit-rate`
probe and this matrix select different exact ignored tests; neither runs during
ordinary qualification. The default matrix makes **95 requests**: four phases
for each of 23 scenarios plus three concurrent identical requests. Each request
has a 180-second timeout with no retries. A failure is retained while later
scenarios continue; a partial matrix never reports success.

Every scenario gets a distinct run nonce and sends an anchor, a changed request,
an exact repeat of the changed request, then the original anchor again. Output
does not label anchors cold: shared tool prefixes may already have cache reads.
Scenario selections reject duplicates so a prior scenario cannot warm a reused
anchor. Output
reports scenario/phase, inclusive input, reads, writes, elapsed time and read
percentage. Changed and recovery samples are never pooled into the identical
warm-request rate. Only the identical control requires positive reads; other
scenarios measure provider behavior without assuming that a particular mutation
must miss or preserve a particular percentage.

| Dimension                 | Scenarios                                                                                                                                                         |
| ------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Capability and size       | Identical control; 1, 8, 16, 32, 64, 128 and 512 synthetic records. Use reported token counts to interpret provider thresholds; records and bytes are not tokens. |
| System content            | Changes at the start, middle and tail of a long preamble                                                                                                          |
| User and history          | New user tail, send-time metadata, appended history, edited history, reordered complete user/assistant pairs, a summary replacing history                         |
| Tools                     | Add/remove/reorder definitions; change description/schema; change a paired tool result with its original identity                                                 |
| Generation                | Output budget changes with identical input                                                                                                                        |
| Routing under concurrency | Simultaneous identical requests after warm-up; record observations independently                                                                                  |
| Retention                 | Optional delay before the identical anchor's recovery request                                                                                                     |
| Multimodal                | Optional `image_add`, `image_remove`, `image_position` with a synthetic 1-pixel PNG; requires an image-capable binding                                            |

`OPENAGENT_TEST_CACHE_SCENARIOS` selects comma-separated scenario names from
`cache_hit_rate_tests/matrix.rs`; it must include `identical`. The default omits
the three image scenarios. Select them explicitly for each image-capable model;
unsupported image input fails and is never silently counted as verified.
`OPENAGENT_TEST_CACHE_PARALLEL` selects 1–8 concurrent repeats (default 3).
`OPENAGENT_TEST_CACHE_DELAY_SECONDS` selects 0–7200 seconds (default 0), applied
once, after concurrent repeats and before the identical recovery request. For a
retention experiment, select only `identical` and vary the delay across separate
runs; do not infer a TTL from an immediate run. Long retention waits are opt-in.

Repeat the selected matrix for each actual provider/model/API-mode/cache-retention
binding and configured endpoint/account/region. The runner uses the selected
production factory, including its Anthropic prompt-cache policy. It does not
assert cross-model/account cache sharing, prescribe provider minimum token or
TTL values, or infer routing/eviction behavior from latency. Upstream eviction,
load, cache-block/token rounding, model revisions and account isolation are
external experimental dimensions, not deterministic Runtime invariants. No
finite local suite establishes every provider's cache behavior.

Offline coverage validates all scenario requests through OpenAI Responses,
Chat Completions and Anthropic encoders. Deterministic Runtime guards and the
long-conversation lifecycle matrix are documented in
[conversation-performance.md](conversation-performance.md#cache-design-and-invariants).
Usage guards cover missing versus explicit zero, all-read/all-write/mixed input,
subsets exceeding input, inconsistent totals, absent optional output/total,
invalid baseline/repeat samples, empty/single samples, weighted denominators,
baseline exclusion and `u64` overflow. Writes are never counted as reads.
