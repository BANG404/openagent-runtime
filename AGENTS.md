# OpenAgent SDK contributor guide

This private repository owns OpenAgent's reusable runtime, application backend,
typed client, and transport implementations. It is normally checked out as the
host application's `sdk/` submodule. Keep SDK implementation knowledge,
diagnostics, and runtime invariants in this repository.

## Read the relevant SDK skill first

| Change area | Required skill |
| --- | --- |
| Chat streaming, checkpoints, compaction, interrupts, approvals, branches, provider projection, attachments, or runtime failures | `openagent-conversation-runtime` |
| `/goal`, `/graph`, package projection integration, hidden continuation turns, child conversations, or subagent events | `openagent-goal-graph` |
| Debugging conversation/checkpoint records | `inspect-conversation-checkpoints` |
| Driving or diagnosing the running debug app/API | `openagent-dev-chat` |

The skills live under `.agents/skills/` in this repository. If a change also
touches the host application's transcript UI, read the host repository's
`openagent-chat-frontend` skill as well.

## Packages and ownership

- `rust/openagent-protocol/` is the behavior-free contract boundary for raw
  input, slash commands, model binding, interrupts, submission routing, and
  protocol versioning. Keep it free of execution, providers, persistence,
  workspace state, and host capabilities.
- `rust/openagent-runtime/` owns the reusable Rust execution engine: chat and
  flash agents, Rig integrations, configuration types, prompt context,
  persistence, checkpoints, interrupts, tools, terminal sessions, MCP, skills,
  roles, compaction, tracing, the development API, and remote gateway. Product
  domain state and tools live in standard Agent Plugin packages; Runtime only
  hosts the common plugin capability bridge, agent execution, checkpoints,
  cancellation, permissions, and events. It must remain Tauri-independent.
  `RuntimeBuilder` must not inspect
  process environment, choose application directories, install defaults, start
  transports, or otherwise apply OpenAgent product policy.
- `rust/openagent-app/` is the thin OpenAgent product composition. It owns
  application-directory discovery, product config/default skill setup, SQLite
  opening, launch-workspace selection, and calls
  `RuntimeBuilder`; do not move agent execution back into this crate.
  User-scoped state defaults to the cross-platform `~/.openagent` root and may
  be relocated only through `OPENAGENT_HOME`; keep configuration, SQLite,
  logs, and other durable product state beneath that one root. Migrate the
  former platform configuration directory only when the new default root does
  not exist, and never merge two populated roots automatically.
  The Tauri debug composition uses `~/.openagent-dev` unless
  `OPENAGENT_HOME` is explicit, so development schemas cannot rewrite an
  installed release's state. Persist an explicit configuration version and
  inspect configuration plus SQLite compatibility before runtime bootstrap.
  An interactive product host may replace incompatible state only after the
  user confirms the reported transition and the SDK has durably backed up every
  file in the affected settings/conversation scope. Non-interactive hosts must
  stop with an actionable transition-required error. Never expose
  `Config::default()` as a writable recovery snapshot for existing state before
  that backup-and-consent boundary. First-run onboarding completion is durable
  product configuration; keep it in the versioned config beneath the selected
  application root rather than in host- or WebView-local storage.
- `rust/openagent-server/` owns the standalone authenticated HTTP process for
  non-Rust clients. Keep it a thin lifecycle host over the product bootstrap
  and runtime. Its versioned `--desktop-bootstrap inspect|apply-transition`
  JSON command is the desktop's startup boundary: the server inspects private
  configuration and database compatibility, applies only a user-confirmed
  persistence transition, and returns behavior-free launch inputs before the
  supervised Runtime starts.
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
- `typescript/` owns the private, behavior-free typed client plus Tauri and
  authenticated HTTP transports. Product frontends call this client instead of
  selecting native commands, HTTP routes, or event sources themselves. Its
  source may expose contracts and transport adapters to pinned product builds
  and development snapshots but must not be published as
  `@bang404/openagent-sdk`. It never contains runtime implementation, prompts,
  persistence, provider payloads, or diagnostics.
- `harness-typescript/` owns the publishable, Tauri-free third-party client and
  the `/v1` OpenAPI contract. It must remain behavior-free and must not expose
  prompts, reasoning, provider payloads, checkpoint records, or Inspector data.
- Ordinary public-host builds do not link private SDK Rust crates. They compile
  the server first, package it as a sidecar, and obtain product bootstrap inputs
  through the server command boundary. `openagent-app`, `openagent-runtime`, and
  `openagent-protocol` remain optional host dependencies used only by the
  explicit `embedded-runtime` diagnostic. The public host owns the Tauri
  Builder, command/event adapters, signed Runtime-resource installation,
  desktop-local capabilities, and process lifecycle; do not copy agent runtime
  implementation into it.

## Runtime and transport rules

- `submit_agent_input` is the single route for ordinary chat, `/compact`, and
  package-owned commands such as a plugin-provided `/goal` or `/graph`.
  Adapters must not choose the package implementation themselves.
- Agent chat-group sends persist explicit member IDs from the `mentions`
  parameter; their message content is never parsed for wake targets. The
  special `all` value expands to every member, and target order is preserved
  for sequential wake-ups. User-authored group messages retain the composer
  `@role` wake behavior. `chat_group_start.roles` persists a saved role roster
  but creates no conversation, branch, or group member, while the first group
  message remains non-waking. The first explicit role target or `all` in
  `chat_group_send_message` materializes the selected roles and starts their
  wake-up; manually created groups still require members to be added before
  Agent messages can target them. Later mentions always continue that member branch
  with its latest checkpoint as the parent. Legacy or manually added members
  without a branch receive one lazily on their first wake-up.
  A role that sends a group message is never included in that message's wake
  targets, even when it mentions itself. A woken role's final answer is visible
  in the group only after it explicitly calls `chat_group_send_message`; sending
  a group reply is optional. Wake-up turns still expose the tool-capable model
  request, and queued wake-ups retain that capability for their next model
  round, but the model may finish with private assistant text when no group
  reply is useful.
  Agent `@role` text remains ordinary group content and does not create
  children or wake roles. A successful `chat_group_send_message` call records
  the message and its explicit wake targets before dispatching the delayed role
  turns.
  Reading members also reconciles role conversations that already authored group
  messages, so older groups remain inspectable without rewriting their message
  log.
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
  durable conversation and routes the first turn through the selected
  workspace's registered process; that workspace process owns execution,
  stream events, and the visible transcript.
- Resolve workspace file paths through the existing safe resolver.
- Keep stable provider-prompt content first and byte-stable. Append volatile
  time, memory, workspace, and compaction context later.
- Automatic per-turn memory retrieval is opt-in. Keep it disabled for fresh or
  missing configuration while leaving `search_agent_memory` available so the
  chat agent can retrieve long-term memory when the turn needs recalled
  context. Preserve an explicit user opt-in.
- Update Rust commands, command registration, TypeScript contracts/adapters,
  and host frontend call sites together when an IPC contract changes.
- Keep conversation routing identifiers required in shared typed requests even
  when an embedded adapter can resolve the owning run from in-process state.
  The supervised HTTP transport must receive the same request without adding
  hidden context.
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
cd typescript && bun install --frozen-lockfile
cd typescript && bun test
cd typescript && bun run check
cd harness-typescript && bun install --frozen-lockfile
cd harness-typescript && bun run check && bun run check:openapi && bun test
```

The SDK workspace supplies the application package and dependencies:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo run -p openagent-benchmark -- validate --cases rust/openagent-benchmark/fixtures/smoke.jsonl --cases rust/openagent-benchmark/fixtures/chat-regression.jsonl
bun scripts/test-agent-runtime-model.mjs --base origin/main
```

The last command checks the Git diff and runs ignored real-provider tests only
when a path under `rust/openagent-runtime/` changed. Configure the local test
model with `OPENAGENT_TEST_MODEL`, optional `OPENAGENT_TEST_PROVIDER`, and
`OPENAGENT_TEST_API_KEY` / `OPENAGENT_TEST_BASE_URL`. Changes outside the agent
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
- Host-driven SDK releases calculate the next independent SDK SemVer from
  Conventional Commits after the newest ancestor `sdk-v*` tag, then tag the
  exact immutable gitlink commit without creating a version-only source commit.
  Release jobs stamp package metadata in their build worktrees; a SHA with no
  release-worthy SDK commits reuses its newest ancestor release. SDK release
  tags, nightly schedules, and manual dispatches with `full` selected send the
  immutable SDK commit to the public host repository's trusted `sdk-ci.yml`
  workflow with every capability and the full cross-platform tier selected.
  Manual dispatches may clear `full` to classify the requested commit against
  its first parent so unrelated platform sandboxes are skipped. Keep `full`
  enabled by default until every external release caller passes it explicitly.
  Host-driven releases explicitly dispatch current `main` SDK CI with the
  immutable commit SHA and `full=true`, then dispatch SDK release staging with
  the immutable `sdk-v*` tag as explicit input. Staging builds and validates the
  release metadata and Harness package but publishes neither npm nor a GitHub
  Release; it exposes the release-qualified Runtime binaries, checksums, and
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
  Publish only `@bang404/openagent-harness` through npm Trusted Publishing
  from the dedicated GitHub-hosted publication job. Grant `id-token: write`
  only to that job, pin an
  npm CLI version that supports OIDC, and retain no `NODE_AUTH_TOKEN` or npm
  publication secret. Use `npm publish --tag` as the sole registry mutation;
  retries of an existing version verify its dist-tag instead of attempting a
  token-authenticated `npm dist-tag` write. Every published package must declare
  the exact private GitHub repository URL required by the npm trust relationship.
  Nightly schedules continue to dispatch qualification for the current private
  `main` commit.
  The SDK Release workflow must observe the exact commit's successful
  `Public SDK full validation passed` status before any build or publish job.
  Publication reuses that exact-SHA source qualification instead of rerunning
  formatting, lint, workspace tests, or client tests. The private control,
  preparation, and release-finalization jobs run on the repository-scoped
  `openagent-sdk` self-hosted runner. Harness npm publication runs on the
  dedicated GitHub-hosted OIDC job. The public full workflow
  owns the four platform server builds; private publication waits for that exact
  workflow run to complete successfully and downloads its short-lived Runtime
  artifacts instead of rebuilding them in the private repository. Metadata and
  npm package builds remain private publication gates. The cross-repository
  reader token inherits the dispatcher App installation permissions for the
  explicitly selected public host repository; do not request a narrower
  permission override that can disagree with the installed App grant.
  Linux server publication builds the pinned Codex Bubblewrap helper first,
  embeds the SHA-256 of those exact stripped bytes, and publishes the helper and
  checksum beside the server artifact. Linux artifact jobs must install
  `binutils`, `libcap-dev`, and `pkg-config` before preparing the helper; a
  release Linux build without that digest remains a compile-time failure.
  Nightly and explicit full runs may additionally refresh public development
  Runtime and TypeScript-client artifacts for external frontend debugging; each
  manifest must identify the exact immutable SDK commit, and tag-triggered
  validation must not overwrite the development channel.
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
