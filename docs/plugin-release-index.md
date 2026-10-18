# Static plugin update metadata

`agent_plugins/release_index.rs` owns the public static release-feed resolver.
Update checks, update activation, and first installation from an official
GitHub repository subscription enter this resolver before
any GitHub API request. The feed is
`https://github.com/BANG404/openagent/releases/download/plugin-index/plugin-releases.json`;
the public host's dedicated index workflow owns collection and publication every
10 minutes. This fixed Release-asset URL follows public download redirects without
REST discovery or client credentials. The rolling `plugin-index` channel stays a
prerelease and is never the latest application release. The publisher backs up the
previous bytes before replacement and attempts restoration on upload failure;
Release assets have a brief replacement window, so request failures use the same
stale-snapshot rules below. There is no Pages fallback.

Schema version 1 carries Unix-seconds `generated_at` and `repositories`, a map
from lowercase `owner/repo` to stable release records. Preserve tag, release URL,
publisher protocol comment, archive name, HTTPS GitHub download URL and SHA-256.
Select the highest version accepted by this Runtime's plugin protocol. Empty
covered histories mean no compatible published release, never direct API fallback.
Repositories absent from a successful snapshot use the existing GitHub resolver.

Bound streamed input to 4 MiB and validate repository identity, URL containment,
digests, schema and timestamp before saving the snapshot. Cache a complete feed
for two minutes in derived `plugin-release-index-cache.json`. The same freshness
window applies to the per-repository GitHub cache. Refresh rejects a
feed older than 48 hours; a failed refresh retains the prior snapshot for at most
seven days with its failure and stale marker. Stale metadata cannot authorize an
update or first installation. On cold failure no direct API fan-out occurs. Unknown or malformed cache
content is discarded; cache-write failures do not invalidate a successful fetch.
The per-repository GitHub cache remains separate so its ETags cannot be used for
the static feed. Client requests never carry credentials.

Archive download, digest verification, manifest identity/version validation,
atomic activation and plugin-data preservation remain on the common updater.
Tests in `agent_plugins/tests/release_index.rs` exercise the production check and
shared resolution with loopback servers: one feed request, cached reuse,
protocol selection, explicit empty histories, third-party checks, expired or
malformed feed handling, and no API requests on feed failure.

Official catalog repository URLs subscribe to compatible stable Releases;
they never clone an unqualified default branch during installation. The
`release_install` module downloads through the updater's SHA-256 verifier,
validates package name, version/tag, protocol and repository, and uses the common
atomic installer. A temporary extraction directory never becomes a trusted
local-source association. Explicit archive and third-party marketplace sources
retain their declared source semantics. Package releases and source checkouts
advance independently of the public host's commit and desktop release.
