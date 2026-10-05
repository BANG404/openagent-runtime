# Plugin MCP tool mounting

Config `agent_plugins_mcp_tool_modes` stores user overrides keyed by plugin ID.
An override wins over package defaults and server overrides; deleting it restores
the package policy. The additive map defaults to empty for version 1 config and
uses the existing atomic save, conflict handling and service refresh boundary.
Uninstall and package updates preserve it. Reserved daemon clients obey it too.

`extensions.openagent.mcp_tool_mode` selects `direct` or `relay` for the
package's MCP tools, including a reserved daemon client. It defaults to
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

Plugin IDs and translated display names are independent. The i18n `display_name`
key controls presentation; it never changes MCP server IDs, tool names or
checkpoint identities. Public kit validation and templates mirror this contract.
