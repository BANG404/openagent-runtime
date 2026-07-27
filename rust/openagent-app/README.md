# OpenAgent application backend

This directory owns the complete private Rust backend used by the OpenAgent
desktop host. It intentionally includes the full chat and flash-agent
execution paths, Rig providers and tools, checkpoint persistence/projection,
compaction, interrupts and approvals, Goal/Graph execution, MCP, terminal,
memory, roles, configuration, and Tauri command adapters.

The host repository keeps only its Cargo manifest, build script, configuration,
and two thin binary entry points. Its `[lib]` target points to `src/lib.rs` in
this directory, so the private source is compiled as the host's library without
copying it into the host repository.

Run checks from an authenticated host checkout:

```powershell
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo test --manifest-path src-tauri/Cargo.toml
cargo check --manifest-path src-tauri/Cargo.toml --all-targets
```

