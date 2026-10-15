# OpenAgent SDK

Private Runtime implementation shared by OpenAgent hosts. The public TypeScript
SDK and desktop/browser client transports live in
[the host repository](https://github.com/BANG404/openagent/tree/main/sdk/typescript).

This repository remains private and is pinned at the host's `runtime/` submodule.
Its Rust implementation and history are not imported into the public repository.

## Packages

- `<public-host>/crates/openagent-protocol`: behavior-free request, command-routing, interrupt,
  model-binding, and protocol-version contracts.
- `<public-host>/crates/openagent-config`: shared public product settings and
  permission declarations, pinned with protocol to an immutable public revision.
- `rust/openagent-runtime`: embeddable Tauri-independent execution engine,
  including chat/flash agents, Rig integrations, tools, checkpoints,
  interrupts, generic plugin capabilities, persistence, events, and host ports.
- `<public-host>/crates/openagent-app`: public product paths, defaults, resources,
  configuration preparation, transition and update policy.
- `rust/openagent-server`: supervised authenticated HTTP/JSON Runtime sidecar
  used by the Tauri desktop host.
- `docs/architecture.md`: protocol boundary and transport invariants.
- `docs/rust-embedding.md`: supported Rust host extension and lifecycle API.

Contributor instructions and private runtime skills live in `AGENTS.md` and
`.agents/skills/`. Keep SDK implementation documentation here rather than
duplicating it in the public host repository.

## Verification

```powershell
cargo test --workspace
```

The desktop host links public App and protocol libraries and supervises the
private server binary over authenticated HTTP. The server binds public policy
to private execution and storage. Other Rust applications can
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
authenticated proxy. The paired Remote Gateway keeps the existing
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

The execution, server and benchmark crates remain private. App, configuration,
protocol and TypeScript clients are public in the host repository. Runtime
releases stamp only private Rust workspace metadata. Distribution of
Runtime sidecar binaries follows the existing GPL/commercial-license policy;
this repository's release workflow does not publish an npm client.
