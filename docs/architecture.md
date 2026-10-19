# OpenAgent SDK and transports

OpenAgent exposes one application contract through multiple transports. A
frontend uses the public host SDK at `sdk/typescript/`, selects a transport once,
and calls `OpenAgentClient`; product code does
not select Tauri commands, HTTP routes, or event sources.

## Release footprint

The SDK workspace owns the standalone Runtime's release profile; the desktop
shell's Cargo profile does not apply to this independent build. Release builds
use size optimization, ThinLTO, one codegen unit and stripped symbols. Keep
panic unwinding: Tokio must continue converting a failed task into a `JoinError`
instead of aborting the entire supervised process. ThinLTO bounds linking cost
while allowing optimization across Rust crates. Prebuilt native libraries are
not rebuilt or optimized by Rust LTO.

Embedding inference loads the verified local model through
`TextEmbedding::try_new_from_user_defined`. Disable fastembed's default
Hugging Face download features; `openagent-app` remains the single owner of
resource downloads, provenance, checksums and installation. Retain the static
ONNX Runtime dependency and the existing model identity and vectors.

Measure changes with `cargo build --locked --release -p openagent-server` on
the same SDK revision, target and toolchain before and after optimization. Use
isolated build output and preserve the baseline executable before rebuilding.
Compare both executable bytes and identically compressed bytes: executable size
alone does not establish installer savings. Validate the optimized release with
isolated desktop bootstrap/startup/shutdown and real bundled-model inference
through the authenticated plugin HTTP scenario documented in
[plugin-embedding.md](plugin-embedding.md). Cargo's test harness retains its own
panic strategy; do not use a debug test alone to qualify release packaging.

## Layers

| Layer               | Location                                             | Responsibility                                                                                                                                                                                             |
| ------------------- | ---------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Protocol contracts  | `<public-host>/crates/openagent-protocol`            | Versioned input, model-binding, interrupt, command-routing, and submission data without execution, provider, persistence, workspace, or host dependencies                                                  |
| Execution runtime   | `rust/openagent-runtime`                             | Embeddable Tauri-free chat/flash Agent execution, providers and tools, persistence, checkpoints, compaction, interrupts, generic plugin capabilities, runtime events, development APIs, and remote gateway |
| Product composition | `<public-host>/crates/openagent-app`                 | Public paths, settings/defaults, launch selection, resource installation, transition and update policies; opaque engine capability ports                                                                   |
| Runtime sidecar     | `rust/openagent-server`                              | Runs the application backend as the Tauri host's supervised authenticated HTTP/JSON process                                                                                                                |
| Client SDK          | `<public-host>/sdk/typescript/src/client.ts`         | Typed product methods and event projection used by desktop and web frontends                                                                                                                               |
| Tauri adapter       | `<public-host>/sdk/typescript/src/tauriTransport.ts` | Maps SDK operations to the host-authenticated Runtime HTTP proxy, while preserving local Tauri capabilities and event names                                                                                |
| HTTP adapter        | `<public-host>/sdk/typescript/src/httpTransport.ts`  | Maps the same SDK operations to the authenticated Remote Gateway REST and SSE API                                                                                                                          |

`OPENAGENT_PROTOCOL_VERSION` and `SDK_PROTOCOL_VERSION` must advance together
when a wire contract changes incompatibly. Additive optional fields do not
require a version increase.

The public host owns the Tauri Builder, plugins, command/event projection, and
thin binary entry points. It links public App and protocol code and supervises
the private Runtime binary; it has no private Rust dependency. The server binds
public product policy to private SQLite maintenance, model loading, package
operations and execution. The Runtime core never depends on App.

`openagent-app` owns the Tauri-independent versioned embedding resource manager:
resource identity, GitHub download location, byte counts, SHA-256 verification,
staging, and atomic activation beneath the selected application-data root. The
supervised `openagent-server` owns the complete desktop lifecycle around that
manager, including status, preparation, Runtime progress events, and loading the
verified model without restarting. Tauri supplies only an optional packaged seed
path and proxies the finite operation and event contract.

Plugins can reuse the loaded encoder through the optional authenticated
[embedding Host Bridge](plugin-embedding.md). Inference remains local and bounded;
resource preparation stays at the host's existing setup boundary.

The Tauri host runs `openagent-server` as a supervised sidecar and uses the
typed desktop operation transport in `<public-host>/sdk/typescript/src/httpTransport.ts`. Paired
browsers use the authenticated Remote Gateway REST/SSE contract through the same
typed client. Rust applications embed `openagent-runtime` directly, construct it
with `RuntimeBuilder`, and attach only the optional `RuntimeHost` capabilities
they support. `RuntimeBuilder` has no environment, application-directory,
default-installation, or transport startup side effects.

Rust embedders use `OpenAgentRuntime::facade()` for conversation creation,
submission, cancellation, durable renderable history, deletion, and interrupt
recovery, and `OpenAgentRuntime::subscribe()` for live projections. The raw
`AppState` and module-level commands remain implementation/integration surfaces;
new embedders must not build their own execution route from them.

Embedding hosts may register a `ModelBackend` by provider ID and replace both
Rig tool-server handles. Registered models receive the same canonical provider
projection and execute inside the same Rig agent loop as built-in providers;
they do not bypass checkpoints, tool-call/result matching, cancellation,
interrupts, retries, or terminal snapshot persistence. See
[`rust-embedding.md`](rust-embedding.md) for the supported source-integration
contract and current distribution limits.

The runtime composes built-in, MCP, and delegated-role Agent tools through one
execution boundary. Non-terminal, non-interrupt tools expose an optional
`execution_timeout_secs` argument (60 seconds by default, 600 seconds maximum),
which the runtime removes before dispatch and enforces around the tool future.
Package-owned orchestration is started by the package command or MCP server and
uses the authenticated host bridge for detached work. The Runtime does not
register a Goal, Graph, Group, or other domain tool and does not run its loop;
ordinary Runtime-owned tools keep the timeout contract above.

Plugin-owned tools are mounted directly into the role-scoped Rig tool definition
set. Ordinary MCP tools remain in a deferred candidate catalog and the initial
provider request receives only the built-ins plus `load_tool`. `load_tool` searches the
catalog by lexical and optional embedding similarity, returns the selected
server/tool definitions, and adds those tools to the same ToolServer. The
selected server and source tool names are also persisted in the `load_tool`
tool-result metadata; a later turn revalidates that metadata against the
current role-scoped catalog before remounting it. The metadata is runtime-only
and is omitted from provider messages. The next provider request therefore
receives the loaded tools as ordinary direct tools; there is no generic
`tool_call` forwarding route. Role MCP allowlists and
per-server disabled-tool settings are applied while building the catalog, while
plugin-owned sources remain available to every role. When two sources expose the
same name, the loaded tool receives a stable server-qualified alias.
Terminal tools retain their process-oriented lifecycle. `terminal_read` waits
for its model-selected duration while a background process is running (up to
600 seconds), returns early when the process exits, and accumulates output from
the supplied cursor.
Each observation includes elapsed execution metadata. Running reads and writes,
plus the Agent messages they trigger,
remain in durable checkpoints for frontend projection, and their tool
instruction asks the next model request to continue through a read, write, or
kill. Older polling rounds and display-only Agent content are omitted only from
active provider requests to preserve their stable cache prefix, and a polling
round advertises the same active tool surface as every other round. Terminal
completion or an explicit kill restores the complete durable chain to the
provider projection.
Interactive product hosts may use the typed desktop operation boundary to list
the Runtime's in-memory background terminal sessions, read buffered output
without waiting, write to stdin, and terminate a selected session. This
boundary never discovers unrelated operating-system processes and does not
persist terminal output beyond the owning Runtime process.

Graph-like orchestration is package-owned. A plugin persists its topology and
reducers under `PLUGIN_DATA`, creates child conversations and branches through
the common host bridge, persists opaque projections through
`conversation.flow.set`, and wakes agents through `agent.wake`. The Runtime only
persists the package's optional display projection, applies inherited
cancellation, and exposes the ordinary agent execution boundary. A plugin may
offer its own polling or read operation; the host does not create a hidden
Graph run state or reducer.

The gateway facade in `commands/remote_gateway.rs` keeps shared request/response
types and the single gateway state. Its `remote_gateway/` owners separate
service routing, network admission, authorization, pairing, frontend serving,
catalogs, conversations, attachments, runs, workspace assets/actions, branches,
conversation routing/projection, interrupt validation, and desktop operations
and lifecycle. Every handler shares the same sessions, pairing lock, drain
barrier, asset grants, and Runtime; module boundaries do not introduce another
workspace or execution owner. Domain test modules retain authentication,
confinement, branch recovery, interrupt projection, and frontend proxy coverage.

The paired gateway owns no listening socket while `remote_gateway.enabled` is
false. When enabled it binds `127.0.0.1:32123`, widening to `0.0.0.0:32123` only
with explicit `allow_lan_access`. Settings saves and accepted configuration-file
reloads reconcile the listener under one mutex, reading the latest in-memory
configuration so concurrent saves cannot apply a stale policy. Disabling or
changing the bind scope closes the old listener and revokes browser sessions and
asset grants; long-lived requests cannot indefinitely delay releasing the port.
A bind failure is reported and leaves the paired listener stopped; saving again
retries. Workspace-only/library runtimes do not initialize this listener. The
paired listener is independent of the authenticated desktop loopback transport.

The supervised desktop process uses a loopback-only server with a process-scoped
Bearer token. Bearer-authenticated product reads and writes use the typed
`/api/desktop/*` operation boundary; they do not create a browser session and do
not require Cookie or CSRF headers. The paired browser gateway continues to
require its existing Cookie, same-origin, and CSRF checks. The desktop path does
not enable browser assets, pairing, LAN access, or unrestricted workspaces.
The authenticated `/api/events` stream projects the transport-neutral Runtime
event bus for the supervising desktop host. A lagged subscriber receives an
explicit `resync` event and must restore durable state before consuming later
live events.
The Bearer-only `/api/desktop/health` route identifies the serving process and
is the supervisor's post-readiness liveness probe. The reported PID must match
the inherited-stdout readiness record before the host accepts the connection.
The Bearer-only `/api/desktop/bootstrap` route returns the complete durable
desktop startup snapshot without making configuration data available to paired
browser sessions. The Tauri adapter selects the external HTTP path only after
the host reports a running supervised process; otherwise the in-process command
adapter remains authoritative during extraction.
The Bearer-only `POST /api/desktop/operations` route carries the finite
`DesktopProductCommandMap` used by the desktop client for product-owned state.
Both the TypeScript client and Rust gateway enumerate supported operation names;
unknown names are rejected rather than dispatched dynamically. Ordinary debug
and release desktop composition both use the supervised external Runtime and
authenticated transport. An explicit embedded debug mode keeps the same typed
calls mapped to their existing Tauri commands for Runtime-local diagnosis.
Development-only Inspector operations cross the authenticated product transport
when the debug Runtime is external and remain unavailable in release Runtime
binaries. The endpoint is unavailable to browser Cookie/CSRF sessions and
contains no native-window, updater, dialog, shell, or process-lifecycle
actions; its finite Inspector operations exist only in debug Runtime binaries.
Path opening preserves that boundary: the Runtime resolves the path against its
active workspace through a finite desktop operation, while the Tauri transport
performs the native OS open. Runtime-issued media and HTML asset grants are
rewritten only by the desktop transport to a host-owned private scheme whose
Rust handler permits authenticated GET/HEAD requests solely for those grant
routes, including byte ranges. The process Bearer token is never returned to
the WebView or embedded in an asset URL.
The Bearer-only `POST /api/desktop/drain` route is the authoritative reload
barrier. It blocks new writes before observing held conversation-run guards,
optionally cancels active conversations, waits up to 15 seconds for those guards
to release, and reports any conversations still running. Component updates use
graceful drain without cancellation. While draining, the
gateway rejects new HTTP writes but keeps reads available for final durable
observation. A timed-out drain reopens writes; a successful drain stays frozen
until the supervisor stops the process or the host releases an aborted or
frontend-only update through the Bearer-only `POST /api/desktop/resume` route.
Runtime diagnostics record the request, active-run count, bounded wait outcome,
and resume transition without recording conversation identifiers or content.
Browser Cookie/CSRF sessions cannot invoke either process-lifecycle operation.

Released server binaries are immutable process resources rather than dynamic
libraries. The release manifest binds one SDK version and protocol version to a
size and SHA-256 for each supported target. Supervising hosts install
into a versioned staging directory, verify all bytes, atomically activate that
directory, and restart the process to load a new runtime. A failed download or
startup restarts the previous verified version. Active runs are not an
ABI boundary and must not be transferred between processes; hosts drain them or
explicitly cancel them before reloading, then restore durable conversations.
The public host runtime-resource module owns the reusable binary installer. It accepts a
host-selected manifest URL, detached Minisign signature URL, trusted public key,
and supported protocol version; verifies the manifest signature before parsing
it; rejects unsafe versions, filenames, platforms, and protocol ranges; streams
the selected binary through declared size and SHA-256 checks; and atomically
installs the complete manifest, signature, and executable beneath
`OPENAGENT_HOME/resources/runtime/<version>/<target>/`. Installation never
activates a candidate or opens durable application state. After the host has
successfully restarted and restored through a candidate, the public host
atomically records its verified version/target in `active.json` while retaining
one previous verified selection. Startup re-verifies the stored signed manifest
and executable and promotes the previous selection when the active resource is
invalid. The supervising host owns drain, stop, startup probe, transport
reconnection, and the decision to commit or roll back that selection. A
supervised server also accepts the single
`shutdown` control line over its inherited stdin pipe. That private lifecycle
signal stops the gateway and flushes tracing before process exit; it is not a
network API and does not weaken Bearer authentication on loopback transports.
Every supervising desktop Runtime starts `openagent-server` with
`--desktop-api`. When the primary desktop additionally passes
`--desktop-primary`, that process also owns the product channel supervisor,
configured remote gateway, scheduled-hook restoration, and MCP connections. Workspace-window
processes omit the flag, so primary-only background services are never
duplicated. The flag changes process composition only; it does not alter the
HTTP authorization or durable-data boundary.
The product composition also exposes a pre-Runtime launch descriptor for thin
desktop supervisors. It validates the configured data root and compatibility
boundary, resolves an existing launch/configured/home workspace, and returns the
initial locale plus the exact conversation, message, or explicit-new-conversation
navigation context without opening SQLite or constructing an in-process Runtime.
The supervisor forwards that context unchanged to `openagent-server`. A supervised
desktop may change the Runtime's selected workspace through the typed product
operation; the desktop gateway authorizes exactly that selected existing
directory rather than a startup allowlist.
Cross-workspace navigation can therefore remain in the current desktop shell. A
fresh `openagent-server` loads the verified persistent embedding resource when
available; a missing or corrupt resource remains an onboarding repair state and
never falls back to unverified model bytes. The same server handles repair and
loads the verified replacement into its live Runtime without process restart.

## Transport capabilities

The shared cross-transport surface currently covers:

- raw Agent input, including canonical chat and package-owned commands, and
  `/compact` routing;
- durable interrupt and approval recovery;
- conversation creation, listing, metadata updates, deletion, cancellation,
  history, branch selection, edit-and-fork, and checkpoint-derived file estimates;
- conversation-scoped chat task usage for transcript cache-utilization footers;
  the complete prompt, completion, tool, and system-prompt trace remains an
  Inspector-only diagnostic surface;
- attachment upload, bounded image and lightweight-text previews, and
  hash-verified blob repair; PDF remains uploadable but has no content preview;
- workspace-scoped file snippets, OS path opening, local media, and HTML
  preview assets used by the shared transcript components;
- chat streaming events for the desktop client;
- authenticated workspace, role, model, command-catalog, theme, and language
  projection for the remote gateway.

## Capability matrix

| Product capability                                                        | Tauri transport               | HTTP transport                                                 |
| ------------------------------------------------------------------------- | ----------------------------- | -------------------------------------------------------------- |
| Chat, `/compact`, and package-owned commands                              | Typed command                 | Authenticated run endpoint                                     |
| Live response and terminal state                                          | Typed Tauri events            | Conversation-scoped SSE                                        |
| Conversation create/list/update/delete/cancel                             | Typed commands                | REST resources                                                 |
| Durable history, branch switching, edit-and-fork                          | Typed commands                | Conversation history and branch endpoints                      |
| `ask_user`, approvals, direct render responses                            | Runtime interrupt commands    | Interrupt resources using the same durable IDs                 |
| Attachment upload, preview, digest-verified repair                        | Local attachment commands     | Authenticated attachment resources                             |
| File rollback, snippets, media, open path                                 | Workspace commands            | Conversation-scoped named capabilities and opaque asset grants |
| Workspace, role, model, command, theme, language discovery                | Local state                   | Read-only authenticated projections                            |
| Desktop configuration, roles, hooks, plugins, memory, and workspace state | Finite typed product commands | Bearer-only finite desktop-operation map                       |
| Browser-local links and downloads                                         | OS opener/download commands   | Browser UI capability; no controlled-PC side effect            |
| Provider secrets, updater, tray, Inspector, unrestricted OS access        | Explicit local bridge         | Intentionally unavailable                                      |

Presentation capabilities are named SDK operations. The host application maps them to the
existing desktop commands; HTTP maps them to conversation-scoped routes. This
lets `MessageList`, AGUI file/media rendering, and tool-result cards use
one component tree without exposing a generic IPC-over-HTTP endpoint.
The desktop product-operation envelope follows the same rule: its command union
is closed in source and each Rust match arm deserializes named arguments into the
existing runtime command types. It must never become an arbitrary command name,
path, method, or untyped value dispatcher.

The public Client SDK's generic client exposes typed Runtime operations and
subscriptions. OS integration, windows, installation, updater, tray and local
events use the separate `tauriClient` entry, with an optional Tauri dependency.
Runtime absence never selects an embedded execution path. Native status reports
starting, ready or unavailable independently of the ordinary HTTP proxy.

Public `openagent-protocol` declarations generate the shared TypeScript request,
queue, resource and event envelope types. Runtime producers reuse public payloads
such as `ChatRunStartedEvent` and `SubmissionOutcome` rather than copying their
fields or transport acceptance tags. Domain projections remain generic at the
public boundary; execution and stored checkpoint representations stay private.
Debug/test event emitters validate known public envelopes against that schema,
so malformed fields or stages fail producer tests. Release streaming retains its
ordinary serialization cost. Package-owned event schemas remain independent.

## Runtime invariants

- Plugin sidebar summaries preserve optional `activation_tools`: a nonempty
  bounded list of exact exposed transcript tool names. Invalid lists disable
  only their view; omission preserves scope-based availability. The Runtime
  validates and transports the declaration, while the frontend owns selected
  branch projection, first activation and collapse/navigation. This optional
  protocol-1 surface fails closed on older loaders (unknown view field); package
  tools and data remain usable without that view.

- Package compatibility is independent of Runtime SemVer and the desktop
  SDK protocol: `openagent_protocol::PLUGIN_PROTOCOL_VERSION` owns the common
  manifest/Host Bridge contract. A manifest may declare
  `extensions.openagent.compatibility.plugin_protocol: { min, max }`; bounds
  are inclusive positive u32 values. Missing declarations mean protocol 1.
  Incompatible installed packages retain update provenance but contribute no
  Skills, commands, MCP, hooks, sidebar or daemon. Local installs and release
  replacements validate this gate before replacing an existing package.
  Release notes can advertise a range in `<!-- openagent-plugin <JSON> -->`;
  metadata checks select a compatible stable release from the latest 100 when
  latest is incompatible, then revalidate the archive manifest and version.
  The derived release cache is reusable only for a compatible protocol.
  Product composition synchronizes installed GitHub subscriptions on release
  Runtime-version changes before bootstrap mounts plugin processes. Only the
  primary desktop performs this under its process lock; debug builds use
  explicit updates. Checks have a 3-second budget and the pass an 8-second
  network budget; each download is limited to the remaining time or 5 seconds.
  The pass defers remaining work when less than a second remains. Failed
  checks/downloads/validation preserve packages and data and leave the derived
  marker unset for a retry on the next startup. RuntimeBuilder does not install
  or update packages. `plugin-runtime-version.json` is derived state containing
  the Runtime package version, executing binary SHA-256 and plugin protocol,
  never user-maintained configuration. A binary replacement triggers a check
  even when release-qualified artifacts retain the same source package SemVer.
  Automatic package activation is filesystem-atomic; plugin state migrations
  remain package-owned and must support any declared protocol range.
- Plugin installs emit `agent-plugin-install-progress` with `plugin_id` and a
  `stage` (`preparing`, `downloading`, `validating`, `installing`, `connecting`,
  `complete`). A phase is emitted when that work starts; no time-based percentage
  is synthesized. `complete` follows package activation and component refresh.
  Archive member names use portable forward-slash relative paths. Reject drive
  prefixes, backslashes, alternate streams, absolute paths, and parent traversal
  on every host before extraction, including Windows syntax on Unix.
  Clients subscribe before invoking an install and use the command result as
  the authoritative success/failure boundary.
  Installs and updates hold a shared OS lock on `plugins/.transactions.lock`
  while writing staging directories and activating packages. Distinct packages
  may stage concurrently, including from different desktop processes. Catalog
  reads attempt exclusive orphan recovery without waiting; if any transaction
  is active they skip recovery, and never expose dot-prefixed staging or backup
  directories as installed packages. A crash releases the OS lock so a later
  catalog read can recover abandoned transactions.
  Marketplace Git runs without an interactive console or credential prompt;
  cancellation kills the launched command instead of leaving it running after
  the install timeout.
- Explicit updates resolve release metadata and download verified archives before
  acquiring the MCP reload lock, allowing different packages to download concurrently
  while their installed MCP processes remain available. Activation rechecks the installed
  version and rejects a package removed or changed during download.
  Update and uninstall drain and await only the target package's MCP connections
  before touching its files. Stdio cleanup has a separately awaited process completion
  signal, including cancelled initialization and aborted connection tasks; a
  finished connection task alone does not prove Windows file locks were released.
  They hold the MCP reload lock through replacement or deletion so a settings
  refresh cannot remount that package during the mutation. A failed shutdown,
  validation, replacement or removal refreshes connections so the
  remaining package can recover while preserving the original error. Persistent
  `plugin-data` and private `plugin-settings` are retained. See [plugin configuration](plugin-configuration.md) for parameter bindings, secret storage and OAuth ownership. Hosts stop their own declared daemons before sending
  a package removal or replacement to Runtime.
  Direct plugin tool calls clone their live peer and release the connection
  registry before invoking package code. Holding that lock across a Host Bridge
  submission deadlocks the Agent's tool assembly and prevents uninstall.
- The native desktop alone can resolve a daemon's OS launch descriptor through
  `/api/desktop/plugin-daemon-launch`. It requires the supervisor Bearer token;
  paired-browser cookies do not authorize it. The response may include a package
  Host Bridge credential and must not be projected to the WebView. Runtime resolves
  package containment, live enablement and process policy; Cua additionally needs
  its explicit per-plugin host-access grant. Managed daemons are rejected by this
  native ambient-process adapter rather than silently losing their sandbox.
  Reserved MCP clients receive a trusted package process identity when their
  executable is resolved, for both normal mounting and explicit connection tests.
  That identity is never accepted from persisted configuration or frontend input.
  Package containment and sandbox identity retain canonical paths. Child launch
  descriptors, `PLUGIN_ROOT`/`PLUGIN_DATA`, placeholder expansion, and MCP working
  directories render ordinary Windows paths without the canonical verbatim
  prefix, so portable forward-slash suffixes work in Node and other children.

- The stable system prompt's compact AGUI contract must mirror the frontend
  parser grammar: string values are double-quoted, positive numbers omit a
  leading `+`, and multi-series charts use `{name, data}` objects whose data
  lengths match the label count. Keep both English and Chinese prompt variants
  aligned whenever the rendered component grammar changes.
- `submit_agent_input` remains the single raw-input route. Adapters never
  choose a package command implementation or domain implementation themselves.
- Group, Goal, and Graph operations are package-owned. Their reducers and
  membership or dependency rules run in the package process; the Runtime only
  validates the authenticated bridge request and persists generic conversation,
  branch, checkpoint, cancellation, and event state.
- Saved roles are global and may narrow their execution resources to selected
  global skills and MCP servers. The save boundary rejects non-global skill
  associations. Both associations are exhaustive allowlists for exactly what a
  role can select: a role with no global skill or MCP server association runs
  with none of them, and one that associates a subset filters the role's skill
  prompt and live MCP registry to that subset. Built-in tools, workspace skills,
  and plugin-owned MCP servers are the agent capability surface rather than a
  role selection, so every role keeps them.
- Roles created from an active delegated role inherit that role's selected
  global skills and MCP servers. Dispatching a child role also carries the
  parent's selected resources forward, merging them with the child role's own
  allowlist without duplicates; this preserves capability continuity through
  nested delegation.
- Product hosts explicitly start channel supervisors after runtime construction.
  Channel adapters use `OpenAgentFacade` for conversation creation and raw input,
  persist only transport login/routing state beneath the product root, and never
  expose credentials or QR login material through the shared runtime event bus.
  Feishu/Lark, Telegram, QQ, WeChat, Discord, and Slack map one external peer to
  one durable conversation in its selected workspace. Shared channel commands
  list and switch model, workspace, and role selections without changing the
  primary process's global workspace; workspace and role changes rotate only
  that peer's conversation. Channel execution is routed to the selected
  workspace process. `ask_user` and manual tool approvals are projected from
  the selected branch-head checkpoint and resumed through the canonical
  interrupt path; adapters never persist a parallel pending-interrupt record.
  `/new` rotates only that peer's mapping.
- `CheckpointData.messages` and `CheckpointData.flow` remain the durable
  authorities. Transport events and SSE snapshots are projections only.
- Remote workspaces execute in their existing workspace process. The gateway
  forwards SDK requests through authenticated loopback IPC and never switches
  the primary process's global workspace.
- Long-running chat and package submissions return `run_accepted` after
  dispatch. Immediate commands such as `/compact` return their canonical
  `immediate_command` outcome so clients cannot remain falsely pending when no
  checkpoint changes.
- HTTP authorization, CSRF, pairing, workspace allowlisting, request limits,
  and secure-cookie behavior belong to the HTTP adapter, not the runtime.
- Desktop-only capabilities must stay behind the local-capability bridge. A
  product operation needed by another frontend should be promoted to a typed
  `OpenAgentOperationMap` entry instead of teaching HTTP about Tauri commands.
- `openagent-protocol` owns serializable contracts only. Cancellation state,
  event fan-out, providers, tools, persistence, and workspace behavior are
  execution concerns owned by `openagent-runtime`.
- Reasoning effort is an optional per-model runtime setting. ChatGPT OAuth
  projects it as Responses API `reasoning.effort`; another model must be
  explicitly marked as supporting the OpenAI-compatible `reasoning_effort`
  field before the runtime projects it through Rig `additional_params`. Both
  forms cover chat, interrupt-resume, retry, and flash-agent paths. The setting
  is not part of public run inputs and is not forwarded to registered host
  backends.
- OpenAgent product bootstrap is one consumer of `RuntimeBuilder`; execution
  code must not depend on `openagent-app` or rediscover product defaults.
- Skill discovery discloses directory paths, visible counts, and names for global,
  workspace, and enabled plugin skills. Role filtering precedes inventory
  formatting. Models inspect candidate SKILL.md frontmatter, complete relevant
  instructions, and only needed references progressively through filesystem
  tools. Name/directory mismatches retain an explicit directory mapping; Windows
  verbatim prefixes are removed from prompt paths. No category lookup tool or
  background skill classifier exists, and discovery never rewrites user files.
  Legacy category metadata is ignored; the retired Flash configuration table
  loads without affecting other settings and disappears on the next save.
- When the bundled `find-skills` skill is available, skill discovery guidance
  is always visible alongside the directory inventory. Agents
  should proactively search only for material capability gaps in specialized,
  complex, or deep work, prefer project installation for repository-specific
  skills, reserve global installation for cross-workspace capabilities, and
  review third-party content before requesting or relying on an installation.
- Product bootstrap fills missing `find-skills` and `terminal-file-tools`
  entrypoints under `~/.agents/skills/` without replacing existing user content.
  The bundled [terminal file tools skill](https://github.com/BANG404/openagent/blob/main/crates/openagent-app/resources/skills/terminal-file-tools/SKILL.md)
  owns task-driven availability checks and installation guidance for `rg`, `fd`,
  and `bat`; bootstrap installs instructions, not command binaries. Both defaults
  use ordinary global discovery and remain subject to role skill associations.
- Tool approval and runtime permissions are independent. Approval is `manual`,
  flash-model `auto`, or `off`; it never selects a confinement boundary. Auto
  classifies each accepted model turn's tool-call batch with one structured
  Flash request, requires one result per durable call ID, and fails closed to
  manual review if the response does not match the batch exactly. The classifier
  reserves manual review for calls whose exact arguments create a meaningful privacy risk or a dangerous,
  destructive, irreversible, security-sensitive, or consequential external
  effect. The
  removed legacy `sandbox` approval value is read once as `off` so the next
  configuration save writes the canonical value. `Config` separately owns a
  canonical `managed` or `disabled` permission profile; managed
  filesystem entries grant `read`, `write`, or `deny` access, with the most
  specific matching path winning and deny winning equal-path conflicts.
  The built-in workspace profile grants host-root read access and workspace
  write access, matching the layered Codex policy while keeping writes outside
  the active workspace denied.
  Model-facing built-in file tools share that authorization gateway, including
  read, write, edit, list, search, and file-presentation tools. Managed paths
  require a canonical active workspace, validate missing targets through their
  nearest existing ancestor, and are not relaxed when a call is approved.
  Disabled profiles explicitly retain ambient host access. Managed profiles
  also declare network access for the terminal process-sandbox layer to enforce.
  Rust embedders can register one shared `ProcessSandbox` through
  `RuntimeBuilder`; foreground terminals, background terminals, resumed
  approvals, and delegated roles retain that same backend. The runtime
  canonicalizes managed roots and rejects a registered backend that lacks a
  required filesystem or restricted-network capability before it prepares a
  child command. On Windows the runtime applies `CREATE_NO_WINDOW` to the final
  terminal command after optional sandbox wrapping, so both direct shells and
  replacement wrappers remain invisible while retaining piped standard I/O,
  cancellation, and exit-status reporting. Broad managed write roots contain
  implicit read-only
  carve-outs for `.git`, `.agents`, and `.codex`; a more-specific explicit
  write entry is required to reopen one of those metadata subtrees. The same
  compiled rules govern in-process file tools and native child processes.
  OpenAgent product bootstrap registers the native backend on every supported
  platform. Linux self-invokes the sandbox helper from the same immutable Codex
  revision used for Windows. The helper applies `PR_SET_NO_NEW_PRIVS`, seccomp,
  and Bubblewrap mount/user/process namespaces; restricted profiles also use an
  isolated network namespace. It prefers a system `bwrap` outside the workspace
  and falls back to the hash-verified `codex-resources/bwrap` bundled with the
  product. OpenAgent removes loader and shell-startup injection variables before
  entering the helper, supports the normal path inside WSL2, and rejects WSL1
  because it cannot create the required user namespaces.
  macOS uses `/usr/bin/sandbox-exec` with a deny-by-default Seatbelt policy;
  managed launches pin `TMPDIR` to an allowed system scratch root and remove
  shell-hook and dynamic-loader injection variables before exec. Seatbelt may
  traverse filesystem metadata for dyld/firmlink resolution, but file contents
  remain limited to system runtime roots and configured readable roots.
  Windows maps the compiled policy to the Codex wrapper pinned at an immutable
  source revision. Network-enabled profiles use its restricted-token backend.
  Restricted-network profiles use its elevated offline-account backend; first
  use provisions the account after UAC consent and installs persistent WFP
  filters bound to that account. The wrapper preserves inherited standard I/O,
  exit status, and termination through the elevated runner protocol. Product
  distributions must bundle the matching setup and command-runner executables;
  missing helpers, declined elevation, or invalid setup state fail the launch
  without falling back. Both backends apply capability SIDs, ACL overlays, and
  a kill-on-close Job Object. OpenAgent dispatches the hidden wrapper mode before
  initializing Tokio or Tauri. Policy shapes the Windows backend cannot
  represent faithfully fail before spawn instead of widening access. The
  native backend keeps global skills read-only and executable. Playwright CLI
  daemon state defaults to the sandbox scratch directory instead of the user's
  cache, while an explicit caller override remains authoritative. This lets a
  global browser skill create its runtime session files without making skill
  source or unrelated user state writable. The
  independently enforced in-process file-tool boundary remains active for
  managed profiles and compiles the same canonical filesystem rules used by the
  terminal process sandbox. Embedding hosts cannot bypass that boundary by
  selecting a separate external-isolation profile.

## Persistence compatibility

`conversation_memory.rs` is the storage facade and shared database-path handle.
The `conversation_memory/` directory separates schema initialization and
migrations, conversations, branches, checkpoint queries, orphan recovery,
attachment blobs, file changes, suggestions, task usage, memories, roles,
hybrid search, and MCP app state. Each domain implements the same handle and
retains its existing transaction boundaries. The facade re-exports schema
inspection and backup operations; callers keep their existing module paths.

`rust/openagent-runtime` owns the SQLite schema and checkpoint payload formats.
SQLite `user_version` records the schema version. Existing databases without a
version are treated as the legacy baseline, backed up with SQLite's own snapshot
machinery, and upgraded to the current schema in one transaction. A migration
commits its schema changes, data backfills, and new version together; failure
rolls the whole step back and prevents runtime startup.

Because workspace processes can open the same application database, migration
acquires the SQLite write lock with a bounded wait and rereads `user_version`
under that lock. A process that waited for another migrator validates the
committed current schema instead of replaying the migration.

Opening storage validates the required tables, columns, indexes, FTS tables,
and triggers even when the database already reports the current version. A
database or checkpoint payload written by a newer format is rejected so an old
runtime cannot mutate state it does not understand. Checkpoint JSON carries its
own format version because compatible SQL does not imply compatible durable
message data. The known unversioned checkpoint representation remains readable
as the legacy payload.

## Adding a transport

Plugin presentation metadata and the live process locale operation are specified
in [plugin i18n](plugin-i18n.md). Keep the Runtime validator, typed descriptor,
public plugin-kit and host cards aligned when changing that contract.

1. Implement `OpenAgentTransport.request` and `subscribe`.
2. Map stable SDK operation and event names to the transport protocol.
3. Reject unsupported operations explicitly; do not add compatibility routing
   inside the frontend.
4. Preserve caller-provided conversation, branch, user-message, and assistant-
   message IDs.
5. Add contract tests for request mapping, event projection, authentication,
   disconnect handling, and unsupported capabilities.
