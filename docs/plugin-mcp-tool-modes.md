# Plugin MCP tool mounting

`agent_plugins.rs` keeps the public plugin contracts and composes private
package domains under `agent_plugins/`. Manifest and extension validation,
path containment, skill discovery, MCP declarations, process identity and
launches, catalog loading, marketplace sources, archive validation, installation
transactions, release selection, update cache, and update reporting each have
one implementation owner. Extracted domains share the same trusted package
identity and transaction/cache locks; a host must continue calling the public
facade rather than repeating package validation or process-policy decisions.
Regression tests are grouped by those responsibilities under
`agent_plugins/tests/`, with shared filesystem and release-server fixtures.

`mcp.rs` retains public transport types and each connection's shared handle.
Its `mcp/` domains own HTTP/OAuth preparation, stdio confinement and reaping,
connection startup, MCP App resources, explicit server operations, argument
validation, execution proxies, deferred discovery/mounting, tool composition,
and probing. Direct, deferred, and app calls consume the same live mount gate;
extraction must never create an independent registry or relax ownership checks.
The transport's cleanup signal remains joined by probe and connection shutdown.

Config `agent_plugins_mcp_tool_modes` stores user overrides keyed by plugin ID.
An override wins over package defaults and server overrides; deleting it restores
the package policy. The additive map defaults to empty for version 1 config and
uses the existing atomic save, conflict handling and service refresh boundary.
Uninstall and package updates preserve it. All package MCP servers obey it.

`extensions.openagent.mcp_tool_mode` selects `direct` or `relay` for the
package's MCP tools, including desktop-control servers. It defaults to
`direct`. Optional `mcp_tool_modes` maps names from root `mcp.json` to per-server
overrides. Invalid types or values reject the manifest; an override naming no
loaded server produces a diagnostic. The portable MCP transport file keeps its
standard schema and fields.

The loader carries the effective mode through `McpServerConfig`, installed
summaries and connection handles. Mode is separate from plugin ownership:
relay tools retain plugin process identity, sandbox policy, role availability,
disabled-tool filtering, MCP App visibility and the live locale handle.

Direct tools enter the initial model registry. Relay tools enter the existing
deferred catalog and are mounted by `load_tool`; successful loads persist source
server/tool identities through the normal checkpoint metadata. Restored mounts
are revalidated against current connections and policy. A mode change to direct
does not remount the old deferred copy. Ordinary MCP entries still default to
relay; a missing field preserves existing configuration behavior.

Deferred MCP App mounts copy the source UI descriptor and peer to any exposed
tool alias under one short UI-catalog lock. Never reacquire that mutex inside
an `if let` whose scrutinee holds its guard: the temporary guard lives through
the body and deadlocks the loader. Catalog readers for other conversations
and checkpoint restoration share that mutex, so a stalled mount also blocks
their tool assembly. The regression
`mcp::tests::apps::deferred_ui_tool_mounts_leave_the_shared_catalog_available`
covers ordinary and colliding names, subsequent conversation dispatch, and
restored mounts with a bounded deadline.

Plugin IDs and translated display names are independent. The i18n `display_name`
key controls presentation; it never changes MCP server IDs, tool names or
checkpoint identities. Public kit validation and templates mirror this contract.

## Runtime-session tool leases

### Connection refresh diagnostics

MCP refresh reconciles each effective server against its transport configuration
and resolved process policy. Names, discovery summaries and mounting modes do not
restart transports. Unchanged connections retain their identity; an explicit
desktop refresh replaces connections. Refresh and package mutation share one
serializer, while the published connection registry is held only for snapshots
and atomic publication, never handshakes or tool execution. A queued refresh
uses the latest canonical configuration rather than its caller's stale copy.

New connections wait for initialization and catalog discovery before publication
(bounded to ten seconds across concurrent servers). A failed ordinary replacement
retains the healthy published generation; it must not roll back to a revoked
generation. A failed first connection remains explicitly unavailable and repairs
on next use. Turn-scoped direct proxies,
deferred catalogs and native calls hold an explicit connection lease. Ordinary
replacement retires the registry's ownership and lets old turns finish against
their original source; the last lease closes and reaps its transport. The loader
receives the current registry through per-call Rig `ToolContext`, including
approval resumes, and must never capture a strong reference to its own registry.

Disable/removal, changed credentials, disabled tools, process identity or
resolved permissions revoke old leases immediately. OAuth disconnection targets
the affected server even when its persisted config is unchanged. Weak retired
generation records let package replacement/uninstall revoke and reap every
process before replacing package files; they never prolong process ownership.
All proxies check revocation before dispatch. Permission changes also revoke
retained generations. Failed/closed transports reconnect on the next registry
snapshot, with concurrent snapshots sharing one connecting generation and
waiting outside the registry. A dispatched tool call is never replayed after a
transport failure: a CUA action may already have changed the computer.
Product/embedded startup and developer MCP fixtures use
`connect_mcp_servers_for_runtime`, which attaches this same publication serializer,
retired-generation registry and live plugin policy. Standalone SDK consumers can
use `connect_mcp_servers` without product state.

Local application JSONL logs
record a `refresh_id`, a static `source` for each caller, changed top-level config
field names for settings saves/file reloads, active conversation IDs, registry
wait time and old/new connection IDs, including reuse. Publication records must
be correlated with readiness failures rather than assumed successful for every
configured server. Per-connection
records carry `server_id` and `connection_id`, initialization timing, tool count,
initialization/catalog failures, shutdown timing and `disconnect_reason`:
`shutdown_requested`, `shutdown_during_initialize`, or `transport_ended`.

Settings saves with no effective change and presentation-only changes skip
service refresh. Other saves and external config changes reconcile effective
servers; unrelated settings preserve existing connections. Other sources are
MCP saves, explicit desktop refresh, plugin configuration/OAuth/package changes
and local/peer plugin refresh. Catalog classification is scheduled only when
connection identities change. Correlate refresh, publication/reuse, retired
connection and tool-dispatch failure identities before diagnosing a daemon crash.

The real stdio lifecycle fixtures cover old-turn continuity, last-lease process
termination, mode/catalog-only reuse, revocation of retired bindings, disabled
servers, coalesced reconnection and a failed call with an already-applied effect.

These records stay in local logs, outside the remote diagnostics target. Never
log config values, nested user map keys, command/endpoint/environment values,
tool arguments/results, prompts or opaque reasoning. Tool-dispatch failures
record identities and error categories only.

The generic authenticated plugin bridge exposes `mcp.mount`, `mcp.unmount`,
and `mcp.status`. A mount supplies a raw `mcp.json` server key, `mode` and integer
`ttl_secs` in 1..86400. The Runtime validates installed ownership and live
enablement before changing a gate. No operation supplies a new executable,
endpoint, transport, host grant or another plugin's identity. Responses include
version 1, `applies_at: next_tool_assembly`, effective mode and remaining lease
milliseconds. An omitted status server enumerates that package's declarations.

Connection sources share revocable gates across direct and deferred proxies.
Composition excludes unmounted/expired tools; restored relay mounts are
revalidated. Every proxied/app/native tool call repeats the live gate and plugin
switch check, including malformed argument calls. User mode overrides still
win over a lease's requested mode. Mode changes affect the next assembled turn;
they do not interrupt an executing call or kill an MCP transport.

Leases survive an ordinary connection refresh through AppState's registry and
are lost on Runtime restart. Expiry leaves the gate closed until a package
renews it. Disabled/removed servers revoke old gates before registry removal;
re-enablement returns to the manifest baseline. Packages own periodic renewal,
command/hook control and cancellation, with an available control path.

Native package tool dispatch resolves declared servers by the live tool catalog,
not by requiring the server name to equal the package ID. Ambiguous names are
rejected. It releases the registry before catalog inspection and package calls.

`runtime.permissions` exposes only version 1 and the current permission profile
to an authenticated package. Development runners copy that profile to an isolated
test Runtime through its normal settings operation; they never grant host access
or discover production credentials. A restricted-network fixture that lacks
platform sandbox provisioning must fail and retain its diagnostic.

Portable commands and hooks carry a contained executable path, not a shell
fragment. The common automation runner launches the loader's interpreter/program
and argv directly when a plugin policy is present (Node for JavaScript, the
system batch interpreter for Windows `.cmd`/`.bat`), rechecking containment at
dispatch. User-configured shell automation retains its shell semantics. This
keeps package execution independent of Store PowerShell availability under a
managed Windows token while preserving the same environment and process policy.
