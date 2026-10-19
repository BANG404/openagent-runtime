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
ignoring its design. Theme values are declarative data; only declared UI/font files use the shared asset reader.

Declare `theme-v1` or `integration-v1` in `compatibility.features` so an older
Runtime rejects an unsupported package. These features do not change protocol
1 or grant process access. The normal plugin lifecycle and configuration
commands remain authoritative. Clients own document styling and integration
navigation; the Runtime creates no alternate channel implementation.

Qualification covers manifest bounds and unsafe values in the presentation
unit test and actual installed-summary projection in the loader test. Client
types carry the same fields. Host acceptance owns appearance switching,
restoration, channel navigation and configuration interaction.

The version 1 `Config` additively stores `theme_plugin` and `theme_overrides`.
Empty selection and default overrides preserve existing installations. Selection
uses the stable plugin-name validator; unavailable packages do not delete the
preference. Overrides have independent light/dark hex-color palettes, portable
font presets, and optional 10–24 px interface/code sizes. Normalization drops
unsafe colors and unsupported fonts and bounds sizes; malformed typed TOML
fails reload without replacing the last valid configuration. Appearance-only
mutations share the language/theme path that preserves live services. Persistence,
atomic writes and concurrent-setting merges remain in the ordinary config owner;
the client selects and renders one enabled theme before applying overrides.
`theme_overrides.opaque_background` defaults to false in legacy snapshots and
persists the user's native-background switch without changing config version 1.
It shares appearance-only service preservation, atomic saves, and conflict merging.
Clients paint an opaque theme canvas when enabled; explicit theme/user canvas
colors take precedence over native material independently of this switch.
`config::appearance` covers additive defaults, normalization, round-trip and
malformed input; settings tests cover the service-preserving classification.

`theme_overrides.style_contrast` is an optional 0–100 integer in the same
version 1 configuration. The pinned public config crate normalizes and persists
it, including explicit zero; missing values let clients use their default 60.
Runtime forwards the field unchanged through ordinary settings snapshots and
appearance-only saves without refreshing live services. Clients own the final
interaction-fill transformation; package theme tokens remain source data.

## Package fonts

Theme-v1 optionally carries `fonts` descriptors (family, package-relative entry,
weight and style) gated by `theme-fonts-v1`. Manifest validation resolves
containment and bounds before installation/projection: at most 16 unique
family/weight/style faces, 8 MiB per file and 32 MiB total. WOFF2/WOFF/TTF/OTF
require matching signatures. Defaults are normal weight/style; numeric weights
are one/two ascending integers from 1 to 1000. Family names allow Unicode letters
and numbers, spaces, underscore and hyphen within 100 UTF-8 bytes.

`read_agent_plugin_asset` retains installed/enabled/error and declared-entry
authorization; declared theme fonts join UI entries. Reads recheck containment,
size and signature and return base64 content with encoding and font MIME. HTML
responses retain their text shape. Never expose package paths as asset URLs.
Clients own selected-face registration, stale-load cancellation and removal.
Token-only themes need no new feature and remain accepted. An older Runtime
rejects theme-fonts-v1 packages without mutating their installed state.
