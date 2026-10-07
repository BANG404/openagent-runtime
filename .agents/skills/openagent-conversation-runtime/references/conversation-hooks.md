# Conversation wake hooks

`schedule_chat_hook` is the model-facing wake tool for both durable time
schedules and runtime-local, one-shot conditions. `exec_command` has no `hooks`
argument. Start a process or dispatch a child, then register a condition with
its returned identity. Registration inspects retained state before waiting, so
a source that finishes between those two calls still fires once.

```json
{"message":"Review the build result", "condition":{"kind":"terminal","session_id":"SESSION_ID","event":"exit"}}
```

```json
{"message":"Combine the research result", "condition":{"kind":"subagent","target":"research","event":"completed"}}
```

Terminal conditions accept `exit` or `output`. Output requires a bounded Rust
regex; exit can use the same regex as a filter. Match combined retained stdout
and stderr, capped at 256 KiB. Killed processes never wake. The terminal's
active wake count controls temporary polling metadata and returns to zero on
completion, exhaustion, cancellation, or failure, including overlapping rules.

Subagent conditions accept `started`, `completed`, `interrupted` (waiting for
input/approval), `cancelled`, `errored`, or `stopped` (any terminal state). They
support V2 task names, IDs and paths, plus `dispatch_role` child conversation
IDs, restricted to the registering conversation's descendants. Subscribe to
events before resolving the child and inspecting its durable phase; recheck
after receiver lag. A paused V2 execution must remain interrupted in both its
registry and durable flow status, never completed.

Child turn startup emits the generic `agent-execution-started` signal, including
follow-ups and interrupt resumes. Delegated roles persist their lifecycle status
and emit `subagent-stopped` even when startup fails before a checkpoint exists.
Live listeners ignore unrelated streaming chunks without querying SQLite.
V2 spawn/follow-up and role dispatch explicitly re-enter the Runtime model
backend registry in their background tasks so child execution and parent wake
use the same registered provider boundary.

Conditions always target the current conversation and registering branch;
reject a different target, time fields, or role rebinding. Acquire the ordinary
conversation guard before resolving that branch's latest head. A wake cannot
abandon an interrupt, restart a cancelled conversation, cross workspaces, or
select another branch. Re-enter the owning model backend registry and run one
ordinary Agent turn without background Flash detection. Persist the trigger
as model-only `hook_wake` input; original `terminal_wake` checkpoint records
remain readable. The live start event hides input too. Agent responses remain
ordinary visible transcript records.

Conditions are not durable reminders and are not included in the scheduled
reminder list or JSON file. Stop and Runtime teardown cancel pending conditions;
the existing hook cancellation operation also accepts their returned IDs.
Once a hook starts ordinary execution, Stop owns cancellation of that run;
cancelling its registration must never drop an active run future.

Time schedules retain their existing persistence and targeting semantics.
Agents manage existing hooks through `manage_chat_hooks`: `action: "list"`
returns durable scheduled definitions including trigger conversation IDs;
`action: "cancel", id: "HOOK_ID"` delegates to the same cancellation operation
as desktop management, aborts future firings, and persists removal. Condition
IDs are cancellable too, but runtime-local conditions are not listed as durable
reminders. Use the exact hook ID, never a checkpoint or conversation ID.
Unknown IDs fail explicitly with an `Error:` result marker so generic transcript
cards preserve the failure live and after reload. Do not edit the JSON file through terminal tools:
the running registry would retain and later persist the schedule again.
Primary, resumed and delegated agents expose the management tool. Turns that
create or manage hooks skip background Flash hook detection so cancellation
cannot recreate a schedule from earlier transcript context. Cancelling leaves
prior conversations and already running Agent turns intact.

`conv_id: "current"` resolves the active conversation at registration; omitting
it still creates a fresh conversation on each time-based firing. Restored
reminders resolve the stored ID rather than an ambient active conversation.

Verify with the `embedded_backend` condition-hook integration tests and
`conversation_hooks` unit tests, including queued wakes, fast completion,
output mismatch/kill, cancellation, foreign ownership, branch continuation,
and all child terminal phases. Inspect an affected fixture checkpoint using
`inspect-conversation-checkpoints`; the public host's terminal-hooks black-box
runner checks live/reloaded visibility through the generic tool.
