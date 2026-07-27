# OpenAgent Runtime

This crate contains Tauri-independent Agent contracts and execution
primitives. It currently owns input routing, structured runtime events, and
per-turn cancellation/disconnect control, and is safe to compile and test
without the desktop application.

Run its unit tests:

```powershell
cargo test --manifest-path rust/openagent-runtime/Cargo.toml
```

Start the loopback-only test API without building or launching Tauri:

```powershell
cargo run --manifest-path rust/openagent-runtime/Cargo.toml `
  --features test-api --bin openagent-runtime-test-api -- --port 0
```

The server prints its selected address as JSON and exposes:

- `GET /v1/health`
- `GET /v1/commands`
- `POST /v1/input/resolve` with `{"text": "/goal ship it"}`

The test API is intentionally deterministic and side-effect free. Provider,
tool, persistence, and streaming execution continue moving behind the same
runtime boundary incrementally.

The application-facing SDK architecture and transport contract are documented
in [`../../docs/architecture.md`](../../docs/architecture.md).

Provider, tool, checkpoint, interrupt, and Goal/Graph integrations are owned by
the sibling private `openagent-app` package and are checked through the host
application manifest.
