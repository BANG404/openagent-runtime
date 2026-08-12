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
- `typescript`: typed client plus Tauri and authenticated HTTP transports.
- `dotnet/OpenAgent.Sdk`: private C# product client with the complete
  bearer-authenticated HTTP/SSE transport and `openagent-server` lifecycle for
  native Windows hosts.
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
cd ..
dotnet run --project dotnet/OpenAgent.Sdk.Tests/OpenAgent.Sdk.Tests.csproj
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

The desktop application embeds `openagent-runtime`, obtains the standard
product configuration from `openagent-app`, and uses the typed Tauri transport.
Its paired Remote Gateway keeps the existing cookie/CSRF authentication flow.
A separately started server process accepts its process-scoped Bearer token on
the public `/v1` Harness contract and, for trusted product clients such as the
private C# SDK, on the complete `/api` product contract. Browser assets,
pairing, and cookies remain disabled in headless mode.
Native administration operations for memory, roles, skills, and configuration
live under `/api/native/*`; they accept only that process credential and are
never exposed to paired Remote Gateway browser sessions.
The C# process wrapper also exposes persistence inspection and approval helpers
for interactive native hosts. Inspection is read-only; approval applies the
SDK-owned backup/reset plan before a Runtime is started.

Normal `OpenAgentRuntimeProcess` startup selects the server's native-client
mode. In that mode the standalone process starts channel supervision, restores
scheduled hooks, connects configured MCP servers, and loads the bundled
embedding model without making the C# host reproduce Runtime lifecycle logic.
Packaged hosts put the model at
`resources/models/all-MiniLM-L6-v2-q` beside `openagent-server`; development
launchers can provide the same directory through
`OPENAGENT_EMBEDDING_MODEL_DIR`.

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
startup. Product hosts may pass `--shutdown-on-stdin-close` and keep the child
standard-input pipe open so closing that pipe performs an orderly runtime and
gateway shutdown.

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
workflow waits for that exact full result before it rebuilds and tests the
source, publishes the thin npm client through npm Trusted Publishing, builds
checksummed private server binaries for Windows, Linux, and macOS, and creates
a release in this private repository.

Before the first automated npm release, reserve
`@bang404/openagent-harness` with one manual publish, create the `npm` GitHub
environment, and configure npm Trusted Publishing for
`.github/workflows/release.yml`. Remove any long-lived publish token after the
OIDC relationship succeeds.

The three Rust crates remain non-publishable. External distribution of core
binaries must use the project's existing GPL/commercial-license policy. Because
this source repository is private, npm does not attach public provenance even
when OIDC Trusted Publishing is configured; move only `harness-typescript` to a
public devkit repository if public source provenance becomes a requirement.

