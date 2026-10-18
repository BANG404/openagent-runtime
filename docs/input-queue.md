# Conversation input queues

Runtime owns one durable inbox per conversation. Schema 12 adds the inbox and
receipt tables through the existing backed-up, transactional migration from
schema 11. Older supported migrations create the same tables before stamping
12. Malformed queue tables and unsupported payload versions fail closed; no
accepted input is silently discarded. Public protocol types are behavior-free.

An input freezes its stable user/assistant IDs, selected model, branch, text,
quotes and content-addressed attachment bytes at acceptance. A reused ID with a
different payload is a conflict. Completed/cancelled receipts remain available
for idempotency. An acceptance digest is stored atomically with the receipt so
retries do not need the original attachment files. Edits invalidate that digest.
The default model binding is resolved at acceptance too. Explicit conversation
deletion removes its pending inputs and receipts in the same transaction.
Edits and exact permutations require the observed revision and
are allowed only for waiting next-turn inputs. Snapshot reads are transactional.

The process owning a workspace runs the dispatcher. It queries conversations
with actionable inbox rows, takes a filesystem lease per conversation and the
ordinary run guard, then transactionally claims one input. The receipt remains
starting/running until the actual execution result confirms completion, failure
or cancellation. The selected branch's latest head is resolved at dispatch;
queued follow-ups cannot attach to the stale head from acceptance. Queuing never
sets the package continuation flag and never cuts off a text delta.

Stop pauses the queue and cancels the current run, preserving waiting inputs.
A failed execution pauses rather than advancing. Restart under the process lease
turns ambiguous starting/running receipts into retryable failures, never automatic
replay. Interrupted approval/question checkpoints block next-turn dispatch until
resolved. Explicit retry, removal and resume are user decisions. A failed steering
receipt retries as an ordinary next turn. Ordinary queue dispatch never overwrites
a frontend composer draft.

Steering is a separate delivery mode. Acceptance requires the expected active
run ID, its active branch, an open input gate and no model override; slash and
client commands cannot steer. The same gate serializes acceptance with the final
model boundary. After dispatched tools have all returned, the runner appends the
full authored input with its stable user ID and an authored timestamp to the canonical
checkpoint, persists it, acknowledges the receipt and rebuilds the provider
projection. A final text response performs the same check before ending. Late
requests conflict; accepted inputs left by cancellation/failure become explicit
retryable failures. Resume opens a new gate using that execution's assistant ID.
Package continuation messages retain their independent hidden control mailbox.
After persisting an authored steering input and completing its receipt, Runtime
emits `chat-input-consumed` with the conversation, owning run ID and canonical
checkpoint message, before provider continuation. Acceptance emits no such
event. Clients render steering only from that notification; rejected, deleted
and cleared inputs never become authored transcript rows. The event preserves
the durable message ID, timestamp, attachment references and quoted context.

Desktop and remote use the same authenticated queue endpoints. They require
an existing conversation in an authorized workspace, including a new
conversation with no branches or checkpoints. Queue reads and controls never
require or create a branch. Runtime resolves the selected branch at acceptance
when available; branchless execution continues from the canonical active checkpoint tip.
Gateway writes retain pairing, CSRF, workspace routing, model validation and uploaded-path
checks. Existing queue blob references are reusable only by their owning input.
Stale revisions, reused input identities and unavailable steering targets return
HTTP 409 with a stable conflict reason; clients refresh before retrying edits.
Paired conversation SSE includes queue state; desktop change events are hints
and clients reconcile from snapshots. Clients never own dispatch.

Qualification covers backed-up migration rollback, concurrent claims, retained
receipts, stale edits/reordering, cancellation, crash recovery, ordered execution
through the real Runtime turn loop and steering before provider continuation.
Native `test:blackbox:input-queue` covers the shared controls and composer in all
light/dark and English/Chinese combinations using isolated state and a local
scripted provider. Keep model contexts and attachment contents out of diagnostics.
