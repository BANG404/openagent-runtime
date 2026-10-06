# OpenAgent SDK

Private runtime implementation shared by OpenAgent hosts, plus the source for
the typed desktop and browser transports.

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
- `rust/openagent-server`: supervised authenticated HTTP/JSON Runtime sidecar
  used by the Tauri desktop host.
- `typescript`: private typed client source plus Tauri and authenticated HTTP
  transports consumed by pinned OpenAgent frontends; it is not published to npm.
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

## Runtime and transport boundary

The Rust crates are private implementation packages and set `publish = false`.
The Tauri desktop host starts a checksummed `openagent-server` process as its
supervised Runtime sidecar. The sidecar exposes only the typed internal
`/api/desktop/*` operations over a loopback Bearer-authenticated channel. It is
not a third-party SDK or a public `/v1` service; provider requests, prompts,
reasoning, tool payload history, checkpoints, persistence schemas, and Inspector
records remain inside the desktop boundary.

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

## Supervised desktop Runtime

Automation owners that cannot create child pipes can use
[file ownership control](docs/runtime-server-control.md) with the same
authenticated production API.

The Tauri host supervises the language-neutral Runtime without embedding its
implementation in the native shell:

```powershell
$env:OPENAGENT_DESKTOP_RUNTIME_TOKEN = '<at-least-32-random-bytes>'
cargo run -p openagent-server -- `
  --workspace C:\path\to\workspace `
  --listen 127.0.0.1:0 `
  --desktop-api `
  --output json
```

The first stdout line is a stable `ready` JSON object containing the ephemeral
loopback endpoint, process ID, and server version. The token is accepted only as
`Authorization: Bearer ...`; it is never printed. The server rejects
non-loopback listeners and workspaces that are not existing directories. Browser
pairing continues to use the Remote Gateway's Cookie/CSRF flow, while the
desktop sidecar uses only the internal Bearer-authenticated API.

## CI and releases

Ordinary changes are pushed directly to `main` after local verification; pull
requests and per-push CI are intentionally not part of the private SDK flow.
The nightly schedule and manual CI dispatch run complete qualification through
the host repository's trusted runners.

Run **Prepare SDK Release** with an exact SemVer to push the synchronized
version commit directly to `main`, then create immutable tag `sdk-vX.Y.Z` at
that commit. The tag dispatches complete qualification. The Release workflow
waits for that exact full result before it stamps artifact versions, synchronizes
the workspace package entries in `Cargo.lock`, builds checksummed private Runtime
sidecar binaries for Windows, Linux, and macOS, and creates a release in this
private repository. Each release includes `openagent-sdk-manifest.json`, which
records the SDK protocol version, target files, byte sizes, and SHA-256 digests
used by supervised desktop hosts. Windows x64, Linux x64, macOS arm64, and macOS
x64 are first-class binary targets.

The three Rust crates and the TypeScript client remain private. Distribution of
Runtime sidecar binaries must use the project's existing GPL/commercial-license
policy; the release workflow does not publish an npm client.

