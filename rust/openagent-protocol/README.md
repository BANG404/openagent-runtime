# OpenAgent protocol

This crate owns the transport-independent, serializable contract shared by the
Rust execution engine, desktop transport, authenticated HTTP transport, and
external clients. It contains raw input and slash-command resolution, model
binding, interrupt, submission, and protocol-version types. It has no provider,
tool, persistence, workspace, event-bus, or desktop dependency.

Run its unit tests:

```powershell
cargo test --manifest-path rust/openagent-protocol/Cargo.toml
```

Start the deterministic loopback contract API without an execution engine:

```powershell
cargo run --manifest-path rust/openagent-protocol/Cargo.toml `
  --features test-api --bin openagent-protocol-test-api -- --port 0
```

The application-facing architecture and versioning rules are documented in
[`../../docs/architecture.md`](../../docs/architecture.md).
