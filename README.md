# OpenAgent SDK

Private transport and runtime contracts shared by OpenAgent clients.

This repository is intentionally private. The desktop application consumes it
as a pinned Git submodule so SDK source and history do not become part of the
public application repository.

## Packages

- `rust/openagent-runtime`: Tauri-independent input and runtime contracts.
- `rust/openagent-app`: standalone Rust application-runtime crate, including
  chat/flash agents, Rig integrations, checkpoints, interrupts, and Goal/Graph.
- `rust/openagent-server`: standalone authenticated HTTP/JSON runtime binary for
  Python, JavaScript, Java, Go, and other non-Rust clients.
- `typescript`: typed client plus Tauri and authenticated HTTP transports.
- `docs/architecture.md`: protocol boundary and transport invariants.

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

The desktop host consumes `openagent-app` as a path dependency. The SDK
workspace can compile and test the runtime without using the host manifest.

## Standalone server

Build or run the language-neutral HTTP runtime without Tauri:

```powershell
cargo run -p openagent-server -- --workspace C:\path\to\workspace
```

The process prints its loopback URL and one-time pairing code. Clients pair via
`POST /api/pair`, retain the returned session cookie and CSRF token, and then
use the authenticated `/api/*` JSON and event-stream endpoints. Network access,
allowed workspaces, providers, and models continue to use the normal OpenAgent
configuration under `~/.config/openagent/`.

