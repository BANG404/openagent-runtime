# Public conversation observations

`conversation-observations-v1` is an additive required Runtime feature under
plugin protocol 1. Older Runtimes reject packages requiring it before execution.
Declare `extensions.openagent.conversation_observations` as
`{"version":1,"consent_field":"capture-messages"}`. Unknown members, unsupported
versions and missing fields reject the manifest. The referenced configuration
field must be a boolean with an explicit false default and no MCP binding.
`configuration-v1` remains required for configuration itself.

Only a saved boolean true grants consent. A manifest default, process
environment, another package's settings or an ordinary user automation rule
cannot grant it. At each command-hook launch, resolve its installed package
identity and reread its private configuration. Missing, invalid or unreadable
settings fail closed. Serialize the optional top-level `observation` only into
that package's stdin envelope; routing and tool fields retain their existing
shape. No operation, sidebar context or host diagnostic receives this projection.

Only Stop carries `observation`, including completed, failed, cancelled and
interrupted phases. Shape:

```json
{"version":1,"messages":[{"id":"opaque-id","role":"user","text":"authored input","truncated":false},{"id":"opaque-id","role":"assistant","text":"visible reply","truncated":false}],"truncated":false}
```

The shared checkpoint writer supplies this execution's original authored
display input and canonical assistant text beginning at its fresh assistant
message ID. Never reconstruct a transcript from provider history or infer a
resume boundary from the latest historical user message. Approval resumes have
no new authored input and expose only their new assistant segment. Exclude
plugin-tagged/internal messages, system prompts, reasoning, quoted/recalled
context, attachment bytes, tool data and UI records. Empty output stays absent.
The projection is bounded to 32 messages, 8192 UTF-8 bytes per message and
32768 text bytes total; truncation preserves character boundaries and is explicit.

Package exporters must independently honor their live switch when saving and
exporting queued content. Revocation prevents later uploads of previously
captured message bodies, and enablement cannot retroactively enrich old records.
This feature grants message projection only, never permission to bypass process
or network policy or to read Inspector/provider traces.

Verify manifest refusal, owner isolation, live revocation, UTF-8 limits,
exclusion of non-text content, current-execution boundaries and real terminal
hook readback. Keep fixtures isolated and credentials out of evidence.
