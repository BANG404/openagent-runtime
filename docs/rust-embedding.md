# Embedding OpenAgent in a Rust application

`openagent-runtime` supports source-based integration by Rust applications that
have access to this repository. The crate is Tauri-independent and does not
start a transport, inspect the process environment, choose a global data root,
or install OpenAgent product defaults when constructed with `RuntimeBuilder`.

The crate is public source and remains `publish = false`. Integrators must use a
pinned Git revision, a vendored checkout, or a path dependency under the
project's GPL/commercial licensing terms. There is no crates.io stability or
availability promise while the API remains at `0.1.x`.

Pin an exact source revision in the embedding application's `Cargo.toml`:

```toml
[dependencies]
openagent-runtime = { git = "https://github.com/BANG404/openagent-runtime.git", rev = "<sdk-commit>" }
```

During local development, a path dependency works as well:

```toml
openagent-runtime = { path = "../openagent-runtime/rust/openagent-runtime" }
```

## Supported extension surface

| Concern                  | Integration boundary                                                                                                                                                                |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Completion model         | Implement `model::ModelBackend` and register it by configured provider ID with `RuntimeBuilder::model_backend`                                                                      |
| Tools                    | Build Rig tool registries and pass their handles with `RuntimeBuilder::tool_servers`                                                                                                |
| Workspace                | Pass a fixed path with `workspace` or a shared host-owned cell with `workspace_handle`                                                                                              |
| Permissions              | Set `Config.permission_profile` to managed path entries or explicitly disabled confinement                                                                                          |
| Terminal process sandbox | Implement `process_sandbox::ProcessSandbox` and register it with `RuntimeBuilder::process_sandbox`; managed launches fail when the backend cannot enforce an advertised requirement |
| Persistence              | Run ephemerally, pass `SqliteConversationStore`, or open the built-in store with `sqlite_store`                                                                                     |
| Live output              | Subscribe before submission with `OpenAgentRuntime::subscribe`                                                                                                                      |
| Commands                 | Use `OpenAgentRuntime::facade`; do not call module-level commands as an embedding API                                                                                               |
| Desktop capabilities     | Optionally implement `RuntimeHost`; all methods have host-safe defaults                                                                                                             |

Static host tools implement the re-exported `RuntimeTool` trait and can be
registered with `RuntimeToolRegistry::new().tool(tool).run()`. Dynamic tools
can use `RuntimeDynamicTool`; both routes produce a `RuntimeToolServer` handle
accepted by `RuntimeBuilder::tool_servers`.

The first-party public `openagent-app` crate is not required by the engine. It
owns product directories, configuration, bundled skills, resource and transition
policy. The private server supplies its opaque storage capability port.

`ProcessSandbox` is a trusted command-preparation boundary. The runtime resolves
managed filesystem roots to canonical host paths, checks whether the backend
advertises filesystem and restricted-network enforcement, and uses the same
backend for foreground and background terminal launches, resumed approvals,
and delegated roles. The backend must return a command that actually enforces
those boundaries or return an error; it must never silently prepare an ambient
process. Approvals do not change the request policy.

Direct embedders opt in by registering a backend. The OpenAgent product
composition always registers `NativeProcessSandbox`: Linux uses the pinned Codex
seccomp/Bubblewrap helper, macOS uses `/usr/bin/sandbox-exec`, and Windows uses
the pinned Codex restricted-token/elevated wrapper. Product executables must call
`openagent_app::run_native_process_sandbox_helper_if_requested` before creating
an async runtime or user-facing application state, and construct the native
backend with an explicit durable state root. An unavailable executable or a
policy the selected backend cannot represent fails managed terminal preparation
rather than falling back to an ambient child. Linux product distributions must
bundle the pinned `bwrap` under a sibling `codex-resources` directory so the
helper has its hash-verified fallback when a suitable system Bubblewrap is
unavailable. Release builds must set `CODEX_BWRAP_SHA256` to the digest of the
exact stripped binary they bundle; omitting the digest is a compile error. WSL2
uses the normal Linux path; WSL1 fails before spawn. Windows product
distributions must bundle the pinned `codex-windows-sandbox-setup.exe` and
`codex-command-runner.exe` beside the product executable or in a sibling
`codex-resources` directory. Restricted networking selects Codex's elevated
offline-account backend; first use may request UAC consent to provision the
account and persistent WFP filters, and any setup or helper failure aborts the
launch. An embedder that deliberately
omits a backend retains the legacy process path; built-in read, search, write,
edit, list, and render tools still enforce the same canonical managed
filesystem permissions in-process. Disabled profiles do not invoke the
runtime-owned process backend.

## Configure an injected model

A registered backend is selected by `ProviderConfig.id`, not by the provider
dialect string. The provider entry still owns model discovery, default model,
retry order, and compaction thresholds. API key and base URL are ignored for a
registered backend.

The backend is used anywhere that provider ID is selected, including flash
agents for query rewriting, titles, memory, hook classification, and tool
approval. A host backend should implement both streaming and non-streaming
completion plus structured tool calls. Alternatively, configure flash work on
a different provider binding or disable the optional flash features the host
does not need.

```rust
use openagent_runtime::config::{Config, DefaultModelBinding, ProviderConfig};

let mut config = Config::default();
config.providers = vec![ProviderConfig {
    id: "host-provider".into(),
    name: "Host model".into(),
    provider: "host".into(),
    api_key: String::new(),
    base_url: String::new(),
    enabled: true,
    models: vec!["host-model".into()],
    model_context_compaction_thresholds: Default::default(),
    model_reasoning_efforts: Default::default(),
}];
config.defaults.chat_model = DefaultModelBinding {
    provider_id: "host-provider".into(),
    model: "host-model".into(),
};
```

`ModelBackend::completion_model` supplies a Rig 0.44 native
`DynModel<Completion>`. Return a built-in model or combine a custom `Wire` with
a `Transport` through `Model::new(wire, transport).erase()`. Rig owns decoding,
stream assembly, typed tool identities and the agent loop. OpenAgent supplies
the same projected history, tool registry, approval, cancellation, retry and
checkpoint boundaries used by built-in providers.

```rust
use openagent_runtime::model::{ModelBackend, ModelError};

struct HostBackend {
    model: rig::DynModel<rig::operation::Completion>,
}

impl ModelBackend for HostBackend {
    fn completion_model(
        &self, _model: &str,
    ) -> Result<rig::DynModel<rig::operation::Completion>, ModelError> {
        Ok(self.model.clone())
    }
}
```

Run the minimal example with:

```bash
cargo run -p openagent-runtime --example host_backend
```

The stronger end-to-end reference is
`rust/openagent-runtime/tests/embedded_backend.rs`. It uses a host model, a
host-owned tool, and the built-in SQLite store to run a complete two-step tool
loop without Tauri, HTTP, provider credentials, or global configuration. The
test verifies model/tool invocation, live text events, conversation listing,
and durable checkpoint restoration through `OpenAgentFacade`.

## Construction and lifecycle

```rust
let bootstrap = openagent_runtime::OpenAgentRuntime::builder(config)
    .model_backend("host-provider", host_backend)
    .workspace_handle(workspace)
    .tool_servers(primary_tools, recall_tools)
    .sqlite_store(application_data_root)?
    .build()?;

let runtime = bootstrap.runtime;
let mut events = runtime.subscribe();
let facade = runtime.facade();
```

For durable hosts, call `facade.create_conversation(...)` before the first
submission. The facade also owns conversation listing/paging, metadata updates,
branch creation and selection, deletion, cancellation, interrupts, and
renderable checkpoint restoration. Embedders should not reach through
`OpenAgentRuntime::state()` to call module-level commands.

Subscribe before submitting so the receiver observes the complete live turn.
The event stream is intentionally lossy under receiver lag; reconnecting
consumers must recover from `renderable_checkpoints` before resuming live
events. One runtime instance owns one current workspace and serializes runs per
conversation while allowing independent conversations to execute concurrently.

## Compatibility boundary

- `openagent-protocol` wire types and `OpenAgentFacade` methods are the intended
  integration surface.
- `AppState`, module-level commands, checkpoint SQL, prompt internals, and Rig
  provider implementations are first-party implementation details.
- Pin the SDK Git revision. Breaking Rust API changes may occur before `1.0`.
- Never persist live events as the conversation authority. Durable checkpoint
  snapshots remain authoritative.
- Provider secrets, prompts, reasoning, and Inspector data are outside the
  desktop transport boundary and must remain protected by the embedding host.

Custom persistence engines are not yet a public port. Embedders that need
durable runtime-owned branch, attachment, and checkpoint semantics must use the
built-in SQLite store; ephemeral hosts can own higher-level records externally.
