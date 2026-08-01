# OpenAgent runtime

This crate is the reusable, Tauri-independent OpenAgent execution engine. It
owns chat and flash-agent execution, Rig providers and tools, canonical
conversation snapshots, checkpoints, compaction, interrupts and approvals,
Goal/Graph, MCP, terminal sessions, memory, configuration and the transport-
neutral application facade.

Rust applications that own their configuration and lifecycle construct it with
`RuntimeBuilder`. The builder does not inspect environment variables, select an
application directory, install bundled skills, open a database implicitly, or
start a transport. Persistent storage and a workspace are explicit builder
inputs; a runtime without conversation storage is valid for focused embedded
and test scenarios.

```rust
use openagent_runtime::{config::Config, OpenAgentRuntime};

let bootstrap = OpenAgentRuntime::builder(Config::default())
    .workspace("C:/workspace")
    .build()?;
let runtime = bootstrap.runtime;
let mut events = runtime.subscribe();
let facade = runtime.facade();
# Ok::<(), Box<dyn std::error::Error>>(())
```

The facade is the stable Rust entry point for creating conversations,
submitting input, cancelling runs, loading renderable checkpoints, deleting
conversations, and resuming interrupts. Module-level commands and `AppState`
exist for the first-party adapters and are not the embedding boundary.

`openagent-app` is the OpenAgent product composition layer. It applies the
standard application-data directory, configuration, bundled skills, SQLite
store, and launch-workspace policy before delegating construction to this
crate. Tauri and HTTP hosts select transports outside the runtime.

Run standalone SDK checks from the repository root:

```powershell
cargo fmt --workspace -- --check
cargo test --workspace
```
