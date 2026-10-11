# Plugin presentation types

`extensions.openagent.type` is `agent` (default), `theme`, or `integration`.
The manifest validator rejects unknown/non-string types. The installed summary
projects `plugin_type` and optional `theme` to all typed clients; built-ins and
invalid packages use the default type. Discovery categories remain independent.

Theme declarations require `theme.version: 1` and at least one custom property
across `tokens`, `light`, and `dark`. Other package types cannot carry theme
configuration. There are at most 256 entries in total, keys are `--` followed by
a lowercase letter and lowercase letters/digits/hyphens (80 characters maximum
after the prefix), and values are nonempty strings of at most 512 bytes.
Control characters, semicolons, braces, markup, at signs, escapes, comments,
URL/expression functions and `!important` reject the declaration. Unknown
theme members and unsupported versions reject the package rather than silently
ignoring its design. This is declarative data, with no asset-reading endpoint.

Declare `theme-v1` or `integration-v1` in `compatibility.features` so an older
Runtime rejects an unsupported package. These features do not change protocol
1 or grant process access. The normal plugin lifecycle and configuration
commands remain authoritative. Clients own document styling and integration
navigation; the Runtime creates no alternate channel implementation.

Qualification covers manifest bounds and unsafe values in the presentation
unit test and actual installed-summary projection in the loader test. Client
types carry the same fields. Host acceptance owns appearance switching,
restoration, channel navigation and configuration interaction.
