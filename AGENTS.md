# OpenAgent Runtime contributor guide

The private `BANG404/openagent-runtime` repository owns OpenAgent's execution
Runtime, conversation storage, and server transport implementations. It is checked out as the public host's `runtime/`
submodule. The public TypeScript SDK belongs to the host's `sdk/typescript/`;
keep Runtime implementation knowledge, diagnostics, and invariants here.

## Read the relevant SDK skill first

| Change area                                                                                                                     | Required skill                     |
| ------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------- |
| Chat streaming, checkpoints, compaction, interrupts, approvals, branches, provider projection, attachments, or runtime failures | `openagent-conversation-runtime`   |
| Package-owned orchestration, generic flow projections, hidden continuation turns, child conversations, or subagent events       | `openagent-goal-graph`             |
| Debugging conversation/checkpoint records                                                                                       | `inspect-conversation-checkpoints` |
| Driving or diagnosing the running debug app/API                                                                                 | `openagent-dev-chat`               |

The skills live under `.agents/skills/` in this repository. If a change also
touches the host application's transcript UI, read the host repository's
`openagent-chat-frontend` skill as well.

## Packages and ownership

- `<public-host>/crates/openagent-protocol/` is the behavior-free contract boundary for raw
  input, slash commands, model binding, interrupts, submission routing, and
  protocol versioning. Keep it free of execution, providers, persistence,
  workspace state, and host capabilities.
- `openagent-config` is the public canonical settings and permission-declaration
  implementation. Pin public crates to one immutable host revision in workspace
  dependencies. Keep provider generation projection and policy enforcement here.
  Release metadata resolves protocol constants from that exact public revision
  with `node scripts/public-protocol.mjs`; it requires public GitHub access.
- `rust/openagent-runtime/` owns the reusable Rust execution engine: chat and
  flash agents, Rig integrations, prompt context,
  persistence, checkpoints, interrupts, tools, terminal sessions, MCP, skills,
  roles, compaction, tracing, the development API, and remote gateway. Product
  domain state and tools live in standard Agent Plugin packages; Runtime only
  hosts the common plugin capability bridge, agent execution, checkpoints,
  cancellation, permissions, and events. It must remain Tauri-independent.
  `RuntimeBuilder` must not inspect
  process environment, choose application directories, install defaults, start
  transports, or otherwise apply OpenAgent product policy.
- `<public-host>/crates/openagent-app/` owns product paths, settings preparation,
  bundled skills, resource installation, transition decisions and startup plugin
  update policy. The server binds its opaque storage and package-operation ports
  to the engine. No private App or protocol copy is maintained. Product safety
  and confirmation policy belongs to the public configuration owner.
- `rust/openagent-server/` owns the supervised authenticated HTTP process for
  the Tauri desktop. Keep it a thin lifecycle host over the product bootstrap
  and runtime. Its versioned `--desktop-bootstrap inspect|apply-transition`
  JSON command is the desktop's startup boundary: public App policy uses the
  engine storage adapter to inspect compatibility and apply a user-confirmed
  persistence transition, and returns behavior-free launch inputs before the
  supervised Runtime starts.
  Transition application holds the same primary process lock as the running
  server; an active writer prevents maintenance before any backup or reset.
- `rust/openagent-benchmark/` owns the private, offline-first model benchmark
  CLI, JSONL fixture contract, deterministic graders, and aggregate reports. It
  must exercise Flash tasks through the runtime benchmark facade and Chat
  through `submit_agent_input`; never duplicate provider adapters or agent
  execution. Benchmark runs use isolated state, and committed fixtures and
  shareable reports must not contain provider secrets, raw prompts, or raw
  completions. Keep metadata-only progress/trace separate from local sensitive
  per-case diagnostics, join them with stable diagnostic IDs, and retain only
  checkpoint-chain metadata rather than checkpoint message contents. An
  explicit provider/runtime rejection of image input may mark the effective
  multimodal binding unsupported for that run; later multimodal cases must be
  skipped without model calls and excluded from score and latency denominators.
  Transient and generic invalid-request failures must not infer unsupported
  capability.
  Keep `fixtures/chat-regression.jsonl` and its coverage-guard test aligned with
  the complete Chat matrix in `docs/model-benchmarks.md`. The benchmark grades
  model capability only: instruction following, tool choice and arguments,
  stateful tool effects, context use, multimodal input, and autonomous-mode
  tool selection. Runtime lifecycle invariants such as approval allow/deny,
  cancellation, checkpoint persistence, branch ownership, and compaction
  belong to `openagent-runtime` software tests and must not affect model scores.
- The public host's `sdk/typescript/` owns the behavior-free typed client and
  browser/Tauri transports. Update that source and its callers alongside private
  wire-contract changes. Never copy private execution, prompts, provider payloads,
  persistence, or diagnostics into it. Runtime releases inherit the declared workspace package version;
  public SDK validation and distribution use the host checkout.
- Public-host builds use verified Runtime binaries and never link private SDK
  Rust crates or require their source. Explicit authorized source development
  builds the server separately. Product bootstrap uses its command boundary;
  the Tauri host links public App and protocol crates. The public host owns the Tauri
  Builder, command/event adapters, signed Runtime-resource installation,
  desktop-local capabilities, and process lifecycle; do not copy agent runtime
  implementation into it.

## Runtime and transport rules

- Plugin update checks and activation share the static release-feed resolver;
  read [plugin release index](docs/plugin-release-index.md) for source routing,
  cache freshness, stale handling and verification.
  Runtime/plugin contract admission and recoverable candidate replacement follow
  [plugin compatibility](docs/plugin-runtime-compatibility.md).
- The server evaluates public App's signed compatibility policy before bootstrap
  inspection, transition application and ordinary startup. Follow
  [product compatibility admission](docs/compatibility-policy.md); execution
  construction remains policy-source independent.
- Local-source associations, content refresh, task leases and host daemon
  preparation follow [local plugin refresh](docs/local-plugin-refresh.md).

- `submit_agent_input` is the single route for ordinary chat, `/compact`, and
  every package-provided slash command. The Runtime resolves a package command
  only from the installed manifest and never selects a domain implementation.
  Adapters must not choose the package implementation themselves.
- Package schedulers use the authenticated Host Bridge for conversation and
  branch ownership, `agent.submit`/`agent.wake`, role discovery, opaque flow
  projections, and namespaced events. A package keeps its reducer, wake target
  rules, child-message model, and completion policy in its own process; the
  Runtime provides no group, graph, or goal-specific operation.
- Each desktop window owns one supervised Runtime and one mutable
  `current_workspace`. Ordinary workspace- and conversation-targeted navigation
  switches that Runtime and current shell in place. Only an explicit user-created
  New window launches another process; only the primary process owns scheduled
  hooks and the development inspector/API. Workspace processes launched by another
  desktop process retain a private parent-control pipe. Closing the primary process
  through the product quit path signals every descendant window to run its own
  bounded Runtime cleanup, then reaps any child that does not exit in time. EOF on
  the same pipe also closes descendants after an abnormal parent exit.
- A supervised server treats control-stdin EOF as loss of its desktop owner and
  shuts down. The primary server acquires `desktop-primary.lock` under the
  selected application-data root before runtime bootstrap; a second primary
  must fail before opening durable state. Non-primary workspace servers retain
  their separate, database-compatible lifecycle.
- Treat a workspace as actionable only while its path is an existing directory.
  Startup falls back from a removed or renamed configured path, omits unavailable
  recent entries, and still recovers every existing workspace represented by
  durable conversations. Runtime workspace switches must reject paths that have
  disappeared since bootstrap.
- Quick chat is owned by the primary process only as a launcher. It creates the
  durable conversation, switches the current Runtime to the selected workspace,
  and dispatches the first turn locally. The desktop selects that conversation
  and reveals its existing main window after acceptance; no separate workspace
  process or registration handshake is required.
- Resolve workspace file paths through the existing safe resolver.
- Keep stable provider-prompt content first and byte-stable. Append volatile
  time, memory, workspace, and compaction context later.
- Automatic per-turn memory retrieval is opt-in. Keep it disabled for fresh or
  missing configuration while leaving `search_agent_memory` available so the
  chat agent can retrieve long-term memory when the turn needs recalled
  context. Preserve an explicit user opt-in.
- Update Rust commands, command registration, TypeScript contracts/adapters,
  and host frontend call sites together when an IPC contract changes.
- Keep conversation routing identifiers required in shared typed requests.
  The supervised HTTP transport must receive them without adding hidden context.
- Keep desktop-only operations behind the explicit local-capability bridge.
  Promote cross-frontend product operations to the typed operation map.
- Keep the remote preference response and TypeScript contract aligned with the
  shared transcript presentation settings used by paired browsers: theme,
  language, message layout, responsive two-column threshold, and book-mode font
  size. Additive client fields remain optional so a newer browser can retain
  canonical defaults when connected to an older gateway.
- Host-registered `ModelBackend` implementations must enter through the Rig
  completion-model adapter. They receive the canonical provider projection and
  tool definitions; never give a custom backend a parallel turn loop or let it
  persist conversation state directly.
- Match registered model backends by configured provider ID. Provider dialect
  names are not unique host registration keys. Keep built-in provider fallback
  behavior when no backend is registered.
- Tokio task-local model registries do not propagate through `tokio::spawn`.
  Any background title, suggestion, memory, hook, skill, approval, or compaction task that
  can invoke a model must explicitly re-enter `scope_model_backends` with the
  owning runtime's registry.
- The OTLP diagnostic log batch processor owns a dedicated non-Tokio worker
  thread. Its HTTP exporter must use the blocking Reqwest client; attaching an
  async client makes DNS resolution call Tokio outside a runtime and turns a
  recoverable diagnostic into a process-ending panic.

## Commands

From the SDK repository:

```bash
cargo test --workspace
```

The private workspace supplies execution, server composition and benchmark packages:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo test -p openagent-server --test desktop_bootstrap
cargo run -p openagent-benchmark -- validate --cases rust/openagent-benchmark/fixtures/smoke.jsonl --cases rust/openagent-benchmark/fixtures/chat-regression.jsonl
bun scripts/test-agent-runtime-model.mjs --base origin/main
```

The last command checks the Git diff and runs ignored real-provider tests only
when a path under `rust/openagent-runtime/` changed. Configure the local test
model with explicit `OPENAGENT_TEST_MODEL` overrides, or automatically use the
configured dev Flash model from `~/.openagent-dev/config.toml`. Selection,
credentials and API-mode rules live in [docs/runtime-model-tests.md](docs/runtime-model-tests.md).
Changes outside the agent
runtime print an explicit skip and consume no model resources.

For changes to the Tauri adapter, also run the authenticated host checkout:

```bash
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo test --manifest-path src-tauri/Cargo.toml
cargo check --manifest-path src-tauri/Cargo.toml --all-targets
```

## Safety and verification

- Keep platform-specific helpers behind the same `cfg` boundary as their
  consumers so native builds remain warning-free on every host platform.
- This private repository uses direct, focused pushes to `main`; it does not use
  pull requests or run CI for ordinary `main` updates. Local verification is the
  authoring gate, so run the affected commands above before each push.
- Host-driven SDK releases use `[workspace.package].version` as the independent
  Runtime SemVer, inherited by the engine, server and internal benchmark package.
  Internal `publish = false` packages have no independent release flow. Conventional Commits after
  the newest ancestor `sdk-v*` tag enforce the minimum required bump; authors
  update source version and lockfile before qualification. Release tags must
  equal that declared version. Publication reuses qualified binaries, verifies
  their `--version-json` identity and never stamps versions after compilation.
  A commit with no release-worthy changes reuses its newest ancestor release. SDK release
  tags, nightly schedules, and manual dispatches with `full` selected send the
  immutable SDK commit to the host repository's trusted `sdk-ci.yml`
  workflow with every capability and the full cross-platform tier selected.
  Manual dispatches may clear `full` to classify the requested commit against
  its first parent so unrelated platform sandboxes are skipped. Keep `full`
  enabled by default until every external release caller passes it explicitly.
  Host-driven releases explicitly dispatch current `main` SDK CI with the
  immutable commit SHA and `full=true`, then dispatch SDK release staging with
  the immutable `sdk-v*` tag as explicit input. Staging builds and validates the
  release metadata but publishes neither an npm client nor a GitHub Release; it
  exposes the release-qualified Runtime binaries, checksums, and
  machine-readable manifest together as one short-lived private workflow
  artifact. Desktop packaging must reuse those exact bytes rather than compile
  the pinned Runtime again. After every desktop candidate is attached to its
  draft and the remaining desktop publication gates pass, the host explicitly
  dispatches SDK publication for the same tag. Independent SDK tag and manual
  releases continue to publish directly. CI validates
  that the requested commit belongs to `main`; publication checks out and
  verifies the immutable tag. Automation fixes can therefore safely retry an
  older unpublished tag without rewriting it. Never rely on a tag pushed
  by `GITHUB_TOKEN` to start another workflow.
  Nightly schedules continue to dispatch qualification for the current private
  `main` commit.
  The SDK Release workflow must observe the exact commit's successful
  `Public SDK full validation passed` status before any build or publish job.
  Publication reuses that exact-SHA source qualification instead of rerunning
  formatting, lint, workspace tests, or client tests. The private control,
  preparation, and release-finalization jobs run on the repository-scoped
  `openagent-sdk` self-hosted runner. The host's full workflow
  owns the four platform server builds; private publication waits for that exact
  workflow run to complete successfully and downloads its short-lived Runtime
  artifacts instead of rebuilding them in the private repository. Metadata
  builds remain private publication gates. Qualification and artifact-run
  requests retry transient GitHub API failures
  within the existing bounded polling loops. A failed request is never evidence
  of successful qualification; failed exact-run conclusions still stop release.
  Standard-package publication dispatches the public workflow and tracks its
  exact SHA-bearing title and dispatch time through REST API queries, including
  bounded retries for lookup and status requests. Do not depend on optional
  `gh run list` filters installed on the private runner. Only a successful
  exact public run allows core publication.
  The cross-repository
  reader token inherits the dispatcher App installation permissions for the
  explicitly selected public host repository; do not request a narrower
  permission override that can disagree with the installed App grant.
  Linux server publication builds the pinned Codex Bubblewrap helper first,
  embeds the SHA-256 of those exact stripped bytes, and publishes the helper and
  checksum beside the server artifact. Linux artifact jobs must install
  `binutils`, `libcap-dev`, and `pkg-config` before preparing the helper; a
  release Linux build without that digest remains a compile-time failure.
  Nightly and explicit full runs may additionally refresh development Runtime
  and public-host TypeScript-client artifacts for debugging; each manifest
  must identify the exact immutable SDK commit, and tag-triggered validation
  must not overwrite the development channel.
  Keep package classification in `scripts/sdk-ci-changes.mjs` aligned with crate
  ownership. Full qualification forces every capability; manual validation with
  `full` cleared uses the classifier without sending private paths outside this repository.
  Never send SDK paths, source, patches, command output, build
  artifacts, or credentials as dispatch inputs.
- Public logs intentionally contain only generic pass/fail diagnostics. When a
  public SDK job fails, reproduce the named stage with the commands above in a
  private checkout to inspect its full output.

- Use `tokio::fs` for async file I/O and `spawn_blocking` for synchronous SQLite
  or directory walks.
- Treat checkpoints, attachment blobs, reverse diffs, traces, and Inspector
  records as user data. Evolve formats carefully and test restoration/rollback.
- After a runtime change, use `inspect-conversation-checkpoints` on an affected
  record. When a debug instance is available, also run `renderability
<conversation-id>` through `openagent-dev-chat` and report warnings/errors
  without exposing prompts or unrelated transcript content.
- Keep provider secrets out of source control. Do not edit generated output.

## Git workflow

Create focused Conventional Commits, stage explicit paths only, push them
directly to `main`, and never mix unrelated host changes into an SDK commit.
After committing here, update the host repository's submodule gitlink in its
own focused commit.
