# Plugin presentation and locale contracts

The Runtime owns `extensions.openagent.i18n` validation in `plugin_i18n.rs`.
The behavior-free protocol `PluginI18n` carries `supported_locales`,
`default_locale`, and per-locale flat `translations` maps. The loader and typed
client expose this object as summary `i18n` and command `plugin_i18n`.

Declarations use well-formed BCP 47 tags, normalized to lowercase. Reject an
empty or duplicate list, unsupported default, missing/extra translation locales,
empty strings, mismatched keys or interpolation parameters, or invalid presentation keys. Limits are 32
locales, 256 keys per locale, 128 bytes per locale identifier, and 4096 UTF-8
bytes per translated string. Required keys are `display_name`, `description`
when present, `commands.<id>.label` / `.description`, and `sidebar.<id>.title`.
Operational notices use `notice.<key>`. Model-facing Skills and tool instructions
are outside this presentation contract. Invalid declared metadata rejects the
package; existing packages without a declaration remain readable with unknown
language support and must not be advertised as fully localized.

Resolve an exact requested tag, then its supported base language, then the
declared default. Frontends carry the normalized metadata and apply that rule
on every application locale change without replacing package state. They must
not change routing IDs, stored messages, or user-authored content.

Every authenticated package can call Host Bridge `locale.get` with `{}`.
It returns `{ "version": 1, "locale": "<resolved application locale>" }`
from the live configuration on every request. Daemons, hooks and MCP processes
query it before producing an independent process notice; startup environment is not
a live locale source. Direct product and model-proxied plugin MCP calls inject
the live locale into transient `_openagent` context immediately before each
call. Plugin connection sources retain the shared configuration handle rather
than a language snapshot; deferred tool mounting carries that same handle.
Packages prefer this request context so network-restricted tools can work without
calling a loopback bridge. That context is never persistent
package data or authenticated agent identity. The host's system-language
resolution and the platform locale set must change together when adding a
platform language.

Saving or externally reloading a configuration whose only changes are language
and/or theme keeps MCP connections and plugin automation mounted. Every other
configuration change retains the normal refresh path. The process locale handle
reads the new configuration live; locale switching must not force a reconnect.

Qualification covers invalid declarations, complete component keys, descriptor
projection, command labels, live process notices, base/default fallback, and
unchanged data across locale changes. The public plugin-kit mirrors these rules
and offers `--require-i18n` and `--locales=<platform set>` authoring/release gates.
