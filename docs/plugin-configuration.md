# Plugin configuration and OAuth ownership

The Runtime validates `extensions.openagent.configuration` (version 1) and
requires `configuration-v1` in `compatibility.features`. Recognized features
include `configuration-v1` and `plugin-oauth-v1`; unknown features fail admission.
Explicit message consent follows [conversation observations](plugin-conversation-observations.md).
Existing protocol-1 packages without features keep their previous behavior.
Older Runtimes reject new feature declarations instead of silently omitting setup.

`agent_plugins/configuration.rs` owns typed fields, validation, private storage,
opaque compare-and-swap revisions and process/HTTP bindings. Values are stored
at `plugin-settings/<id>.json`, outside packages and writable plugin data.
`secret_store.rs` provides atomic persistence, Windows current-user DPAPI,
Unix 0700 directories/0600 files and link rejection. Existing plaintext OAuth
JSON remains readable and is upgraded on its next successful write. Responses
expose ordinary values, secret presence and invalid/missing field names, never
secret values. Invalid old values remain repairable after schema changes;
removed declarations do not delete stored data. Reinstallation retains values.

Bindings apply only to the installed package's trusted process identity.
Stdio MCP, command, hook and daemon launches resolve the same configuration
environment. Reserved process/Host Bridge/loader variables cannot be overridden.
HTTP bindings only target `oauth_client_id`, `oauth_scope` or secret
`bearer_token` on an existing server in that package; endpoints remain manifest
owned. A changed binding disconnects local authorization before MCP reconnection.
Saving reloads hooks; already-running daemons need an explicit restart.

The typed desktop operation map and embedded adapter expose configuration
read/save and HTTP connector test/begin/status/disconnect. They receive package
and server identities, resolve installed endpoints in Runtime and reject
connection/authentication for disabled packages. Status/disconnection remain
available when disabled. `mcp_oauth.rs` owns discovery, PKCE, registration,
callbacks, private tokens and refresh. Token/provider failure bodies must not
be returned to users. Local disconnection does not revoke the provider grant.
Confidential-client secrets and CIMD are not configuration fields.

Focused tests cover declarations, private redaction, durability, opaque conflicts,
repair after updates, owner-bound environment/MCP mapping and late token writes
after cancellation. Native host qualification exercises forms and browser
authorization with an isolated mock provider. Actual provider-account operations
require separate evidence; setup status and local mocks do not prove them.
