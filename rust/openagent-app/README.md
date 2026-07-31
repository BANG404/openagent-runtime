# OpenAgent application backend

This directory owns the complete private Rust backend used by the OpenAgent
desktop and standalone hosts. It intentionally includes the full chat and flash-agent
execution paths, Rig providers and tools, checkpoint persistence/projection,
compaction, interrupts and approvals, Goal/Graph execution, MCP, terminal,
memory, roles, configuration, the development API, and authenticated remote
gateway. The crate has no Tauri dependency.

The crate exposes `bootstrap_runtime` for transport-independent construction.
The host owns its own `src-tauri/src/lib.rs`, Tauri Builder, plugins, windows,
event projection, command registration, and process lifecycle.

Application configuration owns portable desktop preferences even when their
effects are host-specific. `quick_chat_shortcut` persists the canonical global
accelerator captured by the desktop UI; missing, modifier-free, duplicated, or
unsupported accelerators normalize to `CommandOrControl+Shift+Space`. The host
remains responsible for registering the accelerator and reporting operating
system conflicts.

All user-scoped persistence resolves through the shared application-data root:
`OPENAGENT_HOME` when set, `~/.openagent` on Linux, or the platform user
configuration directory on Windows and macOS. The legacy
`OPENAGENT_CONFIG_DIR` override remains an alias, and an old Linux
`~/.config/openagent` root is moved once when the canonical root is absent.

Configuration mutation is a locked read-modify-write operation. A process-local
lock orders async callers, `config.lock` coordinates separate workspace
processes, and `config.toml` is replaced from a synchronized same-directory
temporary file. `config.toml.bak` retains the previous valid value. Callers that
submit whole settings snapshots must include their base snapshot so independent
field edits can merge and overlapping edits fail explicitly. Runtime hosts must
run `commands::watch_config`; it keeps the last valid in-memory configuration
when an external file is missing or invalid and emits settings reload events for
transport adapters. A later settings mutation uses that last validated runtime
snapshot as its recovery base when the disk file cannot be loaded.

`../openagent-server` is the reference non-Tauri host. Rust embedders can use
`bootstrap_runtime` directly; other languages can run that binary and use the
HTTP/JSON transport.

Run standalone SDK checks from this repository:

```powershell
cargo fmt --workspace -- --check
cargo test --workspace
```

Run the host manifest checks as an additional integration gate after changing
the Tauri command surface.
