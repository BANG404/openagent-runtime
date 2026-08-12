# OpenAgent SDK contributor guide

This private repository owns OpenAgent's reusable runtime, application backend,
typed client, and transport implementations. It is normally checked out as the
host application's `sdk/` submodule. Keep SDK implementation knowledge,
diagnostics, and runtime invariants in this repository.

## Read the relevant SDK skill first

| Change area | Required skill |
| --- | --- |
| Chat streaming, checkpoints, compaction, interrupts, approvals, branches, provider projection, attachments, or runtime failures | `openagent-conversation-runtime` |
| `/goal`, `/graph`, Goal/Graph persistence, hidden continuation turns, graph reducers, child conversations, or subagent events | `openagent-goal-graph` |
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
  roles, Goal/Graph, compaction, tracing, the development API, and remote
  gateway. It must remain Tauri-independent. `RuntimeBuilder` must not inspect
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
  and runtime.
- `typescript/` owns the typed client plus Tauri and authenticated HTTP
  transports. Product frontends call this client instead of selecting native
  commands, HTTP routes, or event sources themselves.
- `dotnet/` owns the private C# product client, bearer-authenticated HTTP/SSE
  transport, and standalone server lifecycle used by native Windows hosts. It
  mirrors the shared product operation surface and must not duplicate runtime
  state transitions or expose durable product records through the public
  Harness package. Keep SSE consumption cancellation-aware and asynchronous
  end to end; never probe `StreamReader.EndOfStream` or otherwise perform a
  synchronous network read that can block a native UI synchronization context.
- Native product administration routes live under `/api/native/*`, require the
  process-scoped Bearer credential, and must never authorize paired browser
  sessions. Keep configuration secrets and editable memory/role/skill state on
  this private host boundary.
- Interactive native hosts must inspect persistence through the standalone
  server maintenance mode before startup and may invoke the SDK-owned
  backup/reset transition only after explicit user approval. Do not duplicate
  version inspection or file operations in C#.
- The C# process wrapper starts `openagent-server` in native-client mode. That
  mode owns the product background services normally supplied by a desktop
  host: channel supervision, scheduled-hook restoration, MCP connections, and
  optional bundled embedding initialization. Packaged clients place the model
  below `resources/models/all-MiniLM-L6-v2-q` beside the server, while
  development hosts may set `OPENAGENT_EMBEDDING_MODEL_DIR`.
- `harness-typescript/` owns the publishable, Tauri-free third-party client and
  the `/v1` OpenAPI contract. It must remain behavior-free and must not expose
  prompts, reasoning, provider payloads, checkpoint records, or Inspector data.
- The public host depends on `openagent-app` only for product bootstrap and on
  `openagent-runtime` for execution types and methods. It owns only the Tauri
  Builder, command/event adapters, desktop capabilities, and process lifecycle.
  Do not copy runtime implementation into the host repository.

## Runtime and transport rules

- `submit_agent_input` is the single route for ordinary chat, `/compact`,
  `/goal`, and `/graph`. Adapters must not choose the flow themselves.
- One application process owns one workspace window and `current_workspace`.
  Reuse/focus an existing workspace process; only the primary process owns
  scheduled hooks and the development inspector/API.
- Quick chat is owned by the primary process only as a launcher. It creates the
  durable conversation and routes the first turn through the selected
  workspace's registered process; that workspace process owns execution,
  stream events, and the visible transcript.
- Resolve workspace file paths through the existing safe resolver.
- Keep stable provider-prompt content first and byte-stable. Append volatile
  time, memory, workspace, and compaction context later.
- Update Rust commands, command registration, TypeScript contracts/adapters,
  and host frontend call sites together when an IPC contract changes.
- Keep desktop-only operations behind the explicit local-capability bridge.
  Promote cross-frontend product operations to the typed operation map.
- Host-registered `ModelBackend` implementations must enter through the Rig
  completion-model adapter. They receive the canonical provider projection and
  tool definitions; never give a custom backend a parallel turn loop or let it
  persist conversation state directly.
- Match registered model backends by configured provider ID. Provider dialect
  names are not unique host registration keys. Keep built-in provider fallback
  behavior when no backend is registered.
- Tokio task-local model registries do not propagate through `tokio::spawn`.
  Any background title, memory, hook, skill, approval, or compaction task that
  can invoke a model must explicitly re-enter `scope_model_backends` with the
  owning runtime's registry.

## Commands

From the SDK repository:

```bash
cargo test --workspace
cd typescript && bun install --frozen-lockfile
cd typescript && bun test
cd typescript && bun run check
cd harness-typescript && bun install --frozen-lockfile
cd harness-typescript && bun run check && bun run check:openapi && bun test
dotnet run --project dotnet/OpenAgent.Sdk.Tests/OpenAgent.Sdk.Tests.csproj
```

The SDK workspace supplies the application package and dependencies:

```bash
cargo fmt --workspace -- --check
cargo test --workspace
```

For changes to the Tauri adapter, also run the authenticated host checkout:

```bash
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo test --manifest-path src-tauri/Cargo.toml
cargo check --manifest-path src-tauri/Cargo.toml --all-targets
```

## Safety and verification

- This private repository uses direct, focused pushes to `main`; it does not use
  pull requests or run CI for ordinary `main` updates. Local verification is the
  authoring gate, so run the affected commands above before each push.
- SDK release tags, the nightly schedule, and explicit workflow dispatches send
  the immutable SDK commit to the public host repository's trusted `sdk-ci.yml`
  workflow with every capability and the full cross-platform tier selected.
  The SDK Release workflow must observe the exact commit's successful
  `Public SDK full validation passed` status before any build or publish job.
  Keep package classification in `scripts/sdk-ci-changes.mjs` aligned with crate
  ownership even though these authoritative runs currently force every
  capability. Never send SDK paths, source, patches, command output, build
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
