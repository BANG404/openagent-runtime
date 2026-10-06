# Conversation UI records

Paired browsers use typed `conversation.read_ui_asset` and
`conversation.set_ui_props` operations on conversation-scoped gateway routes.
Require the paired session, same-origin CSRF token and allowed workspace before
reading the selected snapshot's declared asset or forwarding props to that
workspace's owning Runtime. Never grant browser sessions desktop product APIs.
The browser asset response includes an authenticated same-origin document URL.
Serve it with a component-only CSP (inline scripts/styles, no connections/forms)
and same-origin framing; retain the parent SPA's hashed bootstrap policy. Its
response CSP includes `sandbox allow-scripts`, so direct document navigation also
retains an opaque origin. Tauri returns asset bytes for its local srcdoc renderer.

Checkpoint format 2 retains the complete ordered message snapshot and adds
`role: "ui"` records with one `content` entry:

```json
{"type":"ui","ui":{"version":1,"component":"builtin.divider","props":{"title":"Review complete"},"fallback":"Review complete","plugin_id":"demo"}}
```

The message UUID, position, timestamp and component props are durable. UI is
never provider history, authored input, a tool result or a new logical Turn.
New compaction boundaries append a UI divider immediately before their hidden
provider summary/replay. Loading format 0/1 retains provider context and
normalizes display-only tagged plugin notices and compaction markers into the
same UI contract without rewriting stored rows. Unknown component versions
remain readable as fallback text. Future checkpoint format versions fail closed.

Plugins call `conversation.ui.capabilities` before using this optional
protocol-1 capability. An unsupported-operation error means no UI support.
`conversation.ui.set` requires `conv_id`, `branch_id`, stable local `id`, and
the UI object above. Runtime assigns `plugin_id`, namespaces the record ID as
`plugin:<owner>:ui:<id>`, and resolves custom components only from that owner's
validated `extensions.openagent.ui_components`. Callers cannot supply `entry`,
forge an owner, or replace an ordinary message. Repeating the ID replaces its
props/fallback in the original timeline slot; different IDs append independent records.
An existing ID cannot change its component/version or owner. Unknown envelope
fields are rejected on writes; stored future-version fields remain readable for
fallback rendering.
Props must be an object; the complete UI envelope is at most 64 KiB and fallback
is nonempty and at most 4096 UTF-8 bytes. Built-in divider accepts string
`title`, `detail`, `tone`; notice accepts string `title`, `text`, `tone`.
Tone is `neutral` or `danger`. Runtime-owned translation keys are reserved.

Custom components declare `{id, version:1, title, entry}`. IDs are unique portable
IDs; entry must be a contained HTML/HTM file. Invalid components are disabled
individually with a warning. Executable HTML is loaded from the currently enabled
installed package, never embedded in checkpoint JSON. Missing, disabled or
incompatible packages render saved fallback. Documents must be self-contained.

During a run, external UI writes use its registered `PromptCheckpointWriter`,
its snapshot update lock and ordinary checkpoint/select path. They must target
the running branch. Starting/finishing transitions return a retryable error.
The registration lives only as long as the run. Idle writes acquire the ordinary
run guard, load the target branch snapshot, create a child checkpoint and update
that branch; they never mutate an ancestor or switch an inactive sibling.
Emit `chat-checkpoint` only after persistence. Hosts reconcile UI without
replacing optimistic text/tool state, then restore the terminal snapshot normally.

`set_conversation_ui_props` is the typed product operation for frame state.
It resolves the UI on the specified branch, checks package enablement and owner,
and uses the same checkpoint path. The frame cannot change identity, executable
entry, component version, fallback, provider context or another record.

Verify payload bounds, ownership, stable upserts, provider omission, complete
snapshot round trips, old normalization, idle and active branch writes, terminal
reconciliation, cancellation and missing-plugin fallback. Native frame tests
cover opaque origin, scoped postMessage, state save, reload, theme and locale.
