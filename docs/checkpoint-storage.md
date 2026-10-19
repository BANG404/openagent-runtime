# Checkpoint storage

Product `get_checkpoint_view` returns the complete visible tree's metadata and
only the selected complete snapshot, flagged with `data_loaded`. An explicit
checkpoint selection validates its conversation ownership. Startup and paired
browser history use the same view. The full renderable-history operation stays
available to Inspector; a metadata-only node must never clear a live transcript.
An active long-running tool can select an internal recovery checkpoint. Default
product views follow its metadata ancestry to the nearest visible checkpoint,
loading only that complete body. They never select a newer sibling branch or
decode hidden recovery bodies. With no visible ancestor, all bodies remain
unloaded so the frontend can preserve its live projection. An explicit internal
tip from a plugin UI event returns metadata with every body unloaded, allowing
live refresh to retain the current UI. Every explicit ID must belong to the
conversation; missing or cyclic active ancestry fails explicitly.
Development renderability checks validate an internal active tip through this
same product-view boundary. A hidden recovery tip is valid; corrupt or foreign
ancestry remains a diagnostic error.
Remote fork validation queries immutable message headers for user-message
membership and the visible ancestry, rather than loading every ancestor body.
It preserves the first visible owner, validates the selected branch head and
parent, and rejects ancestry cycles.

The Runtime owns SQLite schema 13, including the [conversation inbox](input-queue.md)
and [text attachment references](text-attachment-references.md). Schema 12 upgrades
without rewriting messages or the inbox, after retaining a consistent pre-upgrade
backup. The version boundary prevents older Runtimes from reading the new
`text_reference` attachment kind.
Every checkpoint remains a logically complete
ordered snapshot. The parent checkpoint describes ancestry and never supplies
missing messages during restore.

Desktop/remote SDK protocol 3 binds these lazy checkpoint and reference-image
projections to the paginated trace response. It advances both Rust and TypeScript
protocol identities together; protocol-2 clients and native hosts must reject the
new combination rather than silently reading an incompatible trace list. Plugin
Host Bridge protocol 1 remains independent. Signed frontend/Runtime manifests
derive the matching protocol range from these source constants.

`checkpoints.checkpoint` stores the application-format header and a versioned
storage descriptor. `checkpoint_messages` supplies the complete ordered list of
immutable message versions. Message descriptors retain stable IDs and all
headers, with independent content and UI-item references. SHA-256 identities
share identical content across snapshots and versions; changed content creates
a new version without rewriting history. Large content records use lossless
Zstandard only when it saves space. Reads validate content length, digest,
message-version digest, ordering and total message count. A missing or damaged
reference fails restoration explicitly.

Supported earlier schemas are backed up through SQLite's consistent snapshot
boundary before one atomic migration. Migration processes one checkpoint at a
time rather than collecting the full conversation. Unknown fields in supported
snapshot formats survive physical migration and explicit diagnostic export.
Unsupported application or storage formats fail closed. All checkpoint writers,
including interrupted-run recovery, insert content and references in the same
transaction as the checkpoint row. Updates retain previous immutable records.
Startup compatibility uses the Runtime's authoritative support window rather
than a duplicated version range. Backups are synchronized and atomically
published; an existing damaged backup blocks migration. After a committed
migration, the active database reclaims pages with VACUUM while retaining the
pre-upgrade backup. Space-reclamation failure is recoverable and logged.
`ConversationSchemaCompatibility::version()` exposes read-only format metadata
to product policy (zero for missing data, unknown for invalid data). It does not
grant migration support or replace the authoritative support-window check.
SDK desktop bootstrap reports `restart_required` for supported database
upgrades. The online replacement path must reject that status before stopping
the old Runtime; the updated desktop performs migration during normal startup.
An older host rejects that bootstrap status instead of attempting an unsafe
old-binary rollback. Incompatible/future stores still require the separate
explicit persistence transition and are never reset by update fallback.
Metadata discovery and startup recovery load only small checkpoint headers;
recovery materializes the selected tail after validating its linear ancestry.
File estimates inspect one ancestor body at a time instead of holding every
recovery snapshot. Explicit conversation deletion removes its references and
reclaims only immutable content unused by all remaining checkpoints and traces.

Tool image results use the same SHA-256 `attachment_blobs` store as uploaded
user attachments. The tool result retains ordinary content plus ordered image
references in Runtime metadata. Each reference retains its original position,
source kind, media type, detail and provider-specific parameters; hydrated bytes
are never serialized. Live output stores blobs before publishing references,
without rewriting Rig's active tool output or replaying a call. Provider restore
loads and verifies selected image blobs and reconstructs their original positions.
Compaction uses that same hydrated projection. Missing, damaged or reordered
references fail model restoration; history discovery can still show the text
and let the preview report an unavailable image. Legacy inline tool images are
externalized within the backed-up schema migration, one snapshot at a time.
Legacy inline user image content is externalized to `image_attachment` using
the same store and exact provider metadata. URL/FileId sources retain their
original representation. Inline byte references never masquerade as provider
URLs. Validate ordered image positions while decoding snapshots so malformed
metadata fails before model or product projection.

Ordinary reads materialize only requested application snapshots. Explicit trace
export reconstructs self-contained checkpoint JSON, retaining internal recovery
records; it must never export bare descriptors without referenced data.
The same immutable content store retains losslessly compressed trace bodies;
their indexing, explicit detail access and archival export are owned by
[conversation trace export](conversation-trace-export.md).

Focused coverage lives in `conversation_memory::tests::content_store`: unchanged
content sharing, revised message versions, recovery without an available parent,
consistent pre-upgrade backups, atomic rollback and corruption rejection.
