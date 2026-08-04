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
  installed release's state. Treat a configuration that neither the primary
  file nor its backup can deserialize as a fatal bootstrap error; never expose
  `Config::default()` as a writable recovery snapshot for an existing file.
- `rust/openagent-server/` owns the standalone authenticated HTTP process for
  non-Rust clients. Keep it a thin lifecycle host over the product bootstrap
  and runtime.
- `typescript/` owns the typed client plus Tauri and authenticated HTTP
  transports. Product frontends call this client instead of selecting native
  commands, HTTP routes, or event sources themselves.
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

- Pull requests, `main` pushes, and `release/**` pushes dispatch the public host
  repository's trusted `sdk-ci.yml` workflow at the immutable SDK commit. An
  ordinary pull request selects only changed Rust packages and directly owned
  TypeScript, Harness, host-contract, or platform-sandbox checks; it does not
  run workspace-wide, all-feature, or unrelated downstream compilation. A
  `main` push runs every capability's fast contract as forward integration. A
  `release/**` push, or an explicit full dispatch, runs workspace-wide,
  all-feature, cross-platform qualification. Cargo and CI-router changes remain
  conservative and select every capability even on pull requests. Keep package
  classification in `scripts/sdk-ci-changes.mjs` aligned with crate ownership.
  Keep the pull-request dispatch path limited to classification and dispatch;
  never send SDK paths, source, patches, command output, build artifacts, or
  credentials as dispatch inputs.
- A successful `Public SDK CI` commit status triggers the default branch's
  automatic-merge policy. It squash-merges only one open, owner-authored,
  non-draft pull request targeting `main` at the exact validated head. Run this
  policy from the trusted default-branch workflow, never from PR code, and use
  the repository `GITHUB_TOKEN` without an administrator bypass so branch
  protection remains the final authority for the reporter App-bound status. The
  merge job's least-privileged contract is `contents: write`,
  `pull-requests: read`, and `statuses: read`: it must re-read the exact commit's
  trusted status before merging rather than trusting only the triggering event.
  Superseded, ambiguous, third-party, draft, or policy-blocked pull requests
  remain open for explicit review.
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

Create focused Conventional Commits, stage explicit paths only, and never mix
unrelated host changes into an SDK commit. After committing here, update the
host repository's submodule gitlink in its own focused commit.
