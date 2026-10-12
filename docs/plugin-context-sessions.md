# Content-free context sessions

`context-sessions-v1` is an additive required plugin feature under protocol 1.
Every checkpoint-backed lifecycle hook carries `event.context_session` with
`version: 1`, opaque ASCII `id` (64 hex characters), optional `previous_id`, and
optional `compaction_message_id`. No context bodies or workspace paths are exposed.

The identity hashes a domain separator, conversation ID, selected branch ID and
the latest durable Runtime-tagged compaction summary message ID. Before the first
compaction the boundary is null. Ordinary turns, tools, retries, approval resumes
and restoration reuse that identity. Forked branches and child conversations are
independent. The previous ID hashes the same branch with its preceding summary
boundary (or null), so a new context stage remains linked to its predecessor.

Read the canonical complete snapshot, never a provider history, hook counter,
summary text hash or event timestamp. Legacy system summaries count once; their
tagged user replay and UI notice do not add boundaries. Authored text mentioning
the summary marker does not count. A staged or failed checkpoint write must not
advance the session; in-flight compaction serialization protects the hook read.
Manual, preflight and provider-limit compaction are recognized from the persisted
boundary, independent of the existing PreCompact/PostCompact scheduling signals.

One execution may span several context stages. Export separate traces for those
stages, retain one execution ID in metadata and propagate each session to all its
observations. Trace IDs must include the stage identity so deterministic retries
do not merge distinct stages. New packages require the feature rather than
silently guessing context from an older Runtime. Existing queued plugin records
without context metadata retain their original IDs and explicitly remain unknown.
