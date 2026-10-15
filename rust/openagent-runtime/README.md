# OpenAgent runtime

This crate is the reusable, Tauri-independent OpenAgent execution engine. It
owns chat and flash-agent execution, Rig providers and tools, canonical
conversation snapshots, checkpoints, compaction, interrupts and approvals,
the generic Agent Plugin bridge, MCP, terminal sessions, memory, configuration
and the transport-neutral application facade. Package domain workflows are
implemented by plugins and are never registered as Runtime features.

Native MCP configuration supports a persisted per-server `disabled_tools`
policy. MCP servers retain their own live Rig registries so list-change
notifications continue to update discovery, while each Agent turn composes a
dispatchable registry that excludes disabled names.

MCP tools are exposed through a bounded two-step surface: `tool_search` returns
complete MCP server tool sets (server id plus every available tool's name,
description, and input schema); `tool_call` validates the supplied JSON against
the selected schema before dispatching to the live MCP registry and returns the
complete upstream result or an actionable error.
Plugin-owned MCP entries are the exception: their tools are registered directly
as Rig tools for every role, while user MCP entries remain unavailable until a
search result is selected. This keeps the normal provider tool list compact
without hiding trusted plugin capabilities.

Rust applications that own their configuration and lifecycle construct it with
`RuntimeBuilder`. The builder does not inspect environment variables, select an
application directory, install bundled skills, open a database implicitly, or
start a transport. Persistent storage and a workspace are explicit builder
inputs; a runtime without conversation storage is valid for focused embedded
and test scenarios.

Portable Agent Plugins are opt-in through
Agent Plugin packages are no longer loaded by the runtime. The runtime keeps
installed packages under `plugins/` and persistent per-plugin writable state
under `plugin-data/` beneath that explicit root. It validates the locally
supported Agent Plugins 1.0.0 contract without fetching schemas at load time,
enforces filesystem-resolved package containment, discovers immediate-child
Agent Skills, and isolates invalid skill and MCP entries. Portable MCP supports
stdio and Streamable HTTP; legacy HTTP+SSE entries are reported and skipped.
Plugin package removal deliberately preserves `plugin-data/`.

Product hosts may explicitly call `channels::start_channel_supervisor` after
construction. Messaging adapters enter through `OpenAgentFacade`, so channel
turns retain the same durable conversation and execution semantics. QR login
material remains in the runtime's local-only channel status and is never sent
through the shared event bus.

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

The facade is the stable Rust entry point for creating, listing, paging,
updating, branching, and deleting conversations; submitting and cancelling
runs; restoring renderable checkpoints; and resuming interrupts. Module-level
commands and `AppState` exist for the first-party adapters and are not the
embedding boundary.

Chat request traces always use the `ConversationMemory` store injected by the
builder; an isolated runtime must never reopen the product-default
`~/.openagent/messages.db`. Cancellation is registered immediately after the
per-conversation run guard is acquired so preflight work cannot lose an early
cancel request. Manual approval cards must resume the exact pending tool call:
streaming providers may expose the durable `tool_call.id` separately from the
optional provider `call_id`, so the runtime correlates streaming deltas and the
current checkpoint before emitting the approval request ID.

Embedding hosts can supply a completion implementation with
`RuntimeBuilder::model_backend`, replace the ordinary and recall tool
registries with `tool_servers`, share mutable workspace ownership with
`workspace_handle`, and explicitly choose ephemeral or built-in SQLite
persistence. See [`../../docs/rust-embedding.md`](../../docs/rust-embedding.md)
and the compiling `tests/embedded_backend.rs` reference.

`openagent-app` is the OpenAgent product composition layer. It applies the
cross-platform application-data root, configuration, bundled skills, resources
and launch-workspace policy. The private server binds it to engine-owned SQLite
and delegates construction to this crate. `OPENAGENT_HOME` overrides that complete root. Tauri and HTTP
hosts select transports outside the runtime. The Tauri debug composition opts
into `~/.openagent-dev` when the override is absent. Product bootstrap stops
when both the primary configuration and its backup are unreadable, preserving
the files instead of substituting a writable default configuration.

## Application diagnostics

`tracing_setup` keeps application events separate from model-context traces.
OpenAgent and `openagent_lib` events are written as daily JSONL files under the
product log directory with a 15-file retention limit. Only events explicitly
targeted at `openagent::diagnostics` are eligible for remote OTLP export; Rig
events, prompts, completions, tool arguments, configuration values, and secrets
must never use that target.

Remote export uses OTLP/HTTP protobuf. Product hosts set the persisted
`diagnostic_log_collection_enabled` value before initialization and call
`set_diagnostic_log_collection_enabled` after configuration changes. The
exporter requires `OPENAGENT_LOGS_INGEST_TOKEN`; release Runtime artifact builds
inject it at compile time, while development hosts may provide it at runtime.
A missing credential leaves remote diagnostics disabled and is reported by the
local initialization record. The authenticated `report_frontend_diagnostic`
product operation normalizes every field against Runtime-owned allowlists,
records without an enclosing agent span, and shares the collection switch and
exporter with other Runtime diagnostics. Desktop adapters must forward the event
instead of recording it only through host-local tracing. The endpoint
defaults to `https://openagentlogs.ibat.ac.cn/v1/logs` and can be overridden with
`OPENAGENT_LOGS_ENDPOINT` for controlled deployments. The diagnostics exporter
must receive an explicit blocking HTTP client on its dedicated batch thread.
Construct that client on a plain worker thread too: initialization inside the
server's Tokio startup context can panic before any export. Langfuse and
diagnostics activate async and blocking reqwest features in the same Cargo
graph, so `opentelemetry-otlp` cannot auto-select the client.

Run standalone SDK checks from the repository root:

```powershell
cargo fmt --workspace -- --check
cargo test --workspace
bun scripts/test-agent-runtime-model.mjs --base origin/main
```

The real-model command runs only when `rust/openagent-runtime/` changed and
requires `OPENAGENT_TEST_MODEL` plus local provider credentials. It otherwise
prints an explicit skip without making a provider request.

Explicit Help problem reports use the separate `submit_problem_report` operation
and write-only support receiver. They require an intentional upload and a
separate opt-in for the complete current-conversation trace; they do not pass
through or depend on automatic diagnostic logging. See
[Support reports](../../docs/support-reports.md). The diagnostic collection
preference uses a dynamic per-event tracing filter so disabling or re-enabling
it applies immediately even to previously registered event callsites.
