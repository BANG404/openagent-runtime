# Local plugin source refresh

Explicit local-directory installation records schema-1 source associations in
`<application-root>/plugin-local-sources/<id>.json`, outside plugin-writable data.
Existing packages can be associated by selecting their same-ID source again.
Old packages remain readable without associations; no source paths are inferred.
Archive/release installs never associate temporary extraction directories.

Product bootstrap starts Runtime's source watcher; RuntimeBuilder stays inert.
Other hosts explicitly opt in via `start_local_plugin_source_watcher` from an
async execution context. Runtime scans associated sources every two seconds. `refresh_local_agent_plugins`
accepts an optional ID and returns `updated`, `deferred`, and per-ID `errors`.
Both paths use the same content digest, full staging and manifest/containment
validation, then a serialized mutation. Source instability, missing files,
identity changes, invalid manifests and escaping links retain the installed copy.
`.git` is excluded; source scans bound entries at 20,000 and bytes at 512 MiB.
Source hashes include paths, directories and file bytes, so deletion and changes
without version bumps are detected. Digests advance only after activation.
Peers observe changed registered digests and reload their own MCP/hooks at the
next idle scan, without copying or activating the same package again.

Every conversation run guard holds a shared package-activity file lease. Local
activation takes a nonblocking exclusive lease plus the in-process write gate,
so it defers during runs in any Runtime sharing the same package root and blocks
new submissions during mutation. Terminal handoff releases both conversation and
package leases before notifying clients. Source preparation precedes this gate.

MCP reload stays excluded while target connections stop and the staged package
replaces the old one. Host-owned daemons use `agent-plugin-refresh-prepare` with a
one-use opaque token; the desktop stops its owned daemon and acknowledges through
`complete_local_plugin_refresh_preparation`. No acknowledgement means no mutation.
`agent-plugin-refresh-resume` re-resolves the native-only launch descriptor and
restarts only the daemon this host released, after activation or rollback. Removing
a daemon declaration leaves it stopped. Both phases use the same one-use reply
operation. Host acknowledgement failures leave the event relay connected.
The event contains an ID/token, never private configuration. Successful activation
refreshes MCP/hooks and emits `agent-plugins-changed`; failures reconnect old MCP
connections and retain the last installed package/data/settings. Trusted source
associations are removed at uninstall, while plugin data survives.

The filesystem transaction lease covers staging and activation so catalog
recovery cannot remove live staging. Registration failure rolls the package back;
orphan backups follow ordinary installation recovery. Never mutate an installed
copy from a file watcher or infer a source from a manifest-controlled path.

Associated plugins use their local source instead of release-feed updates. Release
checks exclude them and release activation requests direct the user to Refresh.

All package MCP connections are identified by `plugin:<id>:<server>`. There
are no reserved package executable substitutions or bare-ID connections.
Persisted plugin-owned projections are retained as configuration data but are
not executed; validated package mcp.json is the only source for their launch.
Ordinary user MCP entries remain independent, even with a matching display name
or bare ID. CUA uses this same path and owns its direct embedded runtime.
