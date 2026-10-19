# Plugin compatibility and Runtime replacement

Runtime SemVer belongs to `[workspace.package].version`; engine and server
inherit it. Qualified binaries expose it with `--version-json`, together with
the SDK transport protocol and plugin contract. Publication compares the
source, tag and binary identities. Hashes identify source/artifact integrity,
never plugin compatibility.
The pinned public App startup policy records successful synchronization by
Runtime release version and plugin protocol, without executable fingerprints.

Plugin releases keep independent package versions. Admission uses the integer
`plugin_protocol` range and every required `features` name. Missing historical
declarations mean protocol 1 with no additional requirements. Protocol-breaking
changes advance the protocol; additive required operations get a versioned
feature. Optional bridge operations are detected and handled by the package.
`runtime.plugin_contract` exposes the current protocol and implemented features
to every enabled authenticated plugin. A protocol number alone never implies
all operations implemented by later releases of that protocol.

Manifest parsing preserves structurally valid, unsupported declarations so an
incompatible installed package can still be repaired from its original release
subscription. Loading, release-feed selection, cached metadata and extracted
replacement validation enforce the same contract. A newer incompatible release
does not hide an older compatible release. Final archive validation remains
authoritative even when historical release notes lack feature metadata.

## Candidate maintenance

The server owns `--runtime-plugin-update prepare|rollback|commit`. The desktop
calls only a signed, verified candidate and keeps its own resource-selection
receipt; it never interprets package transactions or trusts an executable path
from their journal. Online inspection requires desktop lifecycle protocol 1;
older desktop hosts must update before replacing a Runtime that uses this flow.

Preparation inventories package IDs, versions, contracts, enablement and local
source associations. It downloads and validates necessary compatible published
updates without replacing installed packages, writing plugin data or running
package code. An incompatible local source, unavailable release or failed
download prevents activation. Disabled packages do not prevent activation.
Desktop maintenance retains an owner stdin pipe; preparation cancels on EOF.
Windows also binds maintenance to the desktop's kill-on-close lifecycle job.
Neither a crashed desktop nor a cancelled request may leave a download worker
preparing an untracked activation decision.

`resources/runtime-plugin-update/plan.json` is a schema-versioned durable
decision. `Prepared -> Applying -> Applied -> Committed` is the successful path;
uncommitted decisions can enter `RollingBack -> RolledBack`. Journal writes
are atomic and synced. Before Applying, recheck inventory and complete snapshots
of every changed package, its plugin-data and raw encrypted plugin-settings.
Record original absence as well as presence. Retrying a failed snapshot discards
its incomplete derived backup before copying again. Never follow filesystem
links when snapshotting, replacing or recovering packages.

Replacement runs only after the old primary stops and exclusive package activity
and process leases are available. All new Runtime processes hold a shared
process lease, so another workspace prevents package replacement. Ordinary
package mutations refuse an outstanding transaction. The candidate applies the
Prepared decision before creating plugin processes and skips automatic startup
updates until commit. The desktop validates readiness, bootstrap, event reconnect
and resource selection before asking the candidate to commit.

Rollback first validates every package/data/settings snapshot, then restores
packages, data and settings before the old Runtime starts. Backups remain intact
through restoration so recovery after another interruption is idempotent.
Originally absent paths are removed. Missing or malformed snapshots fail closed
and preserve the transaction. A committed candidate requires its journal; an
absent journal cannot be treated as a successful commit.

At desktop startup, recover the resource receipt before persistence inspection:
selected candidate means finish commit; another selection means rollback.
An incomplete Applying/RollingBack decision cannot start an ordinary Runtime.
Unknown journal schemas are preserved and rejected rather than reset.

Verification covers real CLI identity and read-only online inspection, feature
selection, installed incompatible-package repair, changed inventory, live
workspace leases, missing snapshots, package/data/settings rollback, durable
interruption recovery and commit idempotence. Source qualification also runs
the complete workspace suite and release artifact identity checks.
