# OpenAgent SDK

Private transport and runtime contracts shared by OpenAgent clients.

This repository is intentionally private. The desktop application consumes it
as a pinned Git submodule so SDK source and history do not become part of the
public application repository.

## Packages

- `rust/openagent-runtime`: Tauri-independent input and runtime contracts.
- `typescript`: typed client plus Tauri and authenticated HTTP transports.
- `docs/architecture.md`: protocol boundary and transport invariants.

## Verification

```powershell
cargo test --workspace
cd typescript
bun install --frozen-lockfile
bun test
bun run check
```

