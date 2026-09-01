# OpenAgent SDK

Private runtime implementation shared by OpenAgent hosts, plus the source for
the deliberately thin public harness client.

This repository is intentionally private. The desktop application consumes it
as a pinned Git submodule so SDK source and history do not become part of the
public application repository.

## Packages

- `rust/openagent-protocol`: behavior-free request, command-routing, interrupt,
  model-binding, and protocol-version contracts.
- `rust/openagent-runtime`: embeddable Tauri-independent execution engine,
  including chat/flash agents, Rig integrations, tools, checkpoints,
  interrupts, Goal/Graph, persistence, events, and host capability ports.
- `rust/openagent-app`: thin OpenAgent product composition that resolves the
  application directory, installs bundled skills, opens SQLite, and builds the
  runtime with product defaults.
- `rust/openagent-server`: standalone authenticated HTTP/JSON runtime binary for
  Python, JavaScript, Java, Go, and other non-Rust clients.
- `typescript`: private typed client source plus Tauri and authenticated HTTP
  transports consumed by pinned OpenAgent frontends; it is not published to npm.
- `harness-typescript`: publishable, Tauri-free `@bang404/openagent-harness`
  client. It contains protocol DTOs, SSE parsing, and Node/Bun process lifecycle
  helpers, but no agent execution logic.
- `docs/architecture.md`: protocol boundary and transport invariants.
- `docs/rust-embedding.md`: supported Rust host extension and lifecycle API.

Contributor instructions and private runtime skills live in `AGENTS.md` and
`.agents/skills/`. Keep SDK implementation documentation here rather than
duplicating it in the public host repository.

## Verification

```powershell
cargo test --workspace
cd typescript
bun install --frozen-lockfile
bun test
bun run check
```

The desktop host consumes `openagent-app` for product bootstrap and
`openagent-runtime` for its Rust execution API. Other Rust applications can
depend on the runtime directly and construct it with `RuntimeBuilder`.

## Private core and public harness boundary

The Rust crates are private implementation packages and set `publish = false`.
Third-party harnesses consume only `@bang404/openagent-harness` and communicate
with the checksummed `openagent-server` process over the versioned `/v1` HTTP/SSE
contract. Provider requests, prompts, reasoning, tool payload history,
checkpoints, persistence schemas, and Inspector records are never part of that
contract.

Ordinary debug and release desktop applications run one supervised
`openagent-server` process as
the sole durable-state Runtime. The typed Tauri transport keeps native
capabilities local and routes product operations through a Rust-owned
authenticated proxy. The source-level embedded adapter is available only via
the explicit diagnostic command. The paired Remote Gateway keeps the existing
cookie/CSRF authentication flow; the process Bearer token is retained by the
host and is never exposed to WebView JavaScript.
Runtime resource verification accepts the Base64-wrapped minisign detached
signature emitted by the Tauri signer while continuing to validate the exact
manifest bytes before installation.

## Standalone harness server

Build or run the language-neutral HTTP runtime without Tauri:

```powershell
$env:OPENAGENT_HARNESS_TOKEN = '<at-least-32-random-bytes>'
cargo run -p openagent-server -- `
  --workspace C:\path\to\workspace `
  --listen 127.0.0.1:0 `
  --output json
```

The first stdout line is a stable `ready` JSON object containing the ephemeral
loopback endpoint, process ID, server version, and supported protocol range.
The token is accepted only as `Authorization: Bearer ...`; it is never printed.
The server rejects non-loopback listeners and workspaces not supplied at
startup. Standalone Harness launches expose only the public `/v1` contract;
private product `/api` paths return `404`. A supervising OpenAgent desktop host
explicitly enables those typed product operations with `--desktop-api` during
Runtime process extraction. Browser pairing and Cookie/CSRF authentication
remain disabled in this server mode.

Node and Bun callers normally let the package own the process:

```ts
import { spawnOpenAgent } from "@bang404/openagent-harness/node";

const agent = await spawnOpenAgent({ workspace: process.cwd() });
const [workspace] = await agent.client.listWorkspaces();
const session = await agent.client.createSession(workspace.id);
const result = await agent.client.runToCompletion(session.session_id, {
  input: "Fix the failing tests",
});
await agent.stop();
```

## CI and releases

Ordinary changes are pushed directly to `main` after local verification; pull
requests and per-push CI are intentionally not part of the private SDK flow.
The nightly schedule and manual CI dispatch run complete qualification through
the public host's trusted runners.

Run **Prepare SDK Release** with an exact SemVer to push the synchronized
version commit directly to `main`, then create immutable tag `sdk-vX.Y.Z` at
that commit. The tag dispatches complete public qualification. The Release
workflow waits for that exact full result before it stamps the artifact
versions, synchronizes the workspace package entries in `Cargo.lock`,
publishes only `@bang404/openagent-harness` through npm Trusted Publishing, builds
checksummed private server binaries for Windows, Linux, and macOS, and creates
a release in this private repository. Each release includes
`openagent-sdk-manifest.json`, which records the protocol range, target files,
byte sizes, and SHA-256 digests used by the Node installer and other supervised
hosts. Windows x64, Linux x64, macOS arm64, and macOS x64 are first-class binary
targets.

Before the first automated npm release, reserve
`@bang404/openagent-harness` with one manual publish, create the `npm` GitHub
environment, and configure npm Trusted Publishing for
`.github/workflows/release.yml`. The npm publication job runs on a GitHub-hosted
runner with a pinned Trusted Publishing-compatible npm CLI, grants OIDC only to
that job, and uses `npm publish --tag` as the sole npm mutation. Existing-version
retries verify the expected dist-tag instead of requiring token-authenticated
`npm dist-tag` writes. Package publishing access disallows bypass tokens, and no
long-lived npm publish secret is retained after the OIDC relationship succeeds.

The three Rust crates remain non-publishable. External distribution of core
binaries must use the project's existing GPL/commercial-license policy. Because
this source repository is private, npm does not attach public provenance even
when OIDC Trusted Publishing is configured; move only `harness-typescript` to a
public devkit repository if public source provenance becomes a requirement.

