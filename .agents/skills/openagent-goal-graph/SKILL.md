---
name: openagent-goal-graph
description: Preserve OpenAgent Goal and Graph execution invariants. Use for changes to /goal or /graph routing, CheckpointData.flow, Goal continuation, Graph nodes and reducers, child conversations, branch-local flow state, flow badges, goal tools, subagent-started, or goal-loop-iteration-started events.
---

# OpenAgent Goal and Graph

Treat Goal/Graph execution as checkpoint-owned branch state, not a separate
service or event-derived state machine.

## Durable state

- `CheckpointData.flow` is the only durable authority for branch-local Goal and
  Graph state. Do not add or consult a separate goal-run table.
- Persist flow and `CheckpointData.messages` together in every recovery and
  terminal checkpoint.
- Derive a Goal as completed only when its To-Do list is non-empty and every
  item is completed.
- Treat an absent or blank `update_goal` To-Do result as no result. Models
  should omit `result` until concrete evidence exists; the runtime trims and
  persists only non-empty results so placeholder strings cannot reject the
  surrounding atomic To-Do update.
- Flow badges project the selected active-tip checkpoint. Events are transient
  notifications, never state authority.
- Project the complete current `FlowState` through every `goal-run-updated`
  event. Emit after each Goal tool mutation and each serialized parent Graph
  node reduction so live clients can render the checkpoint-owned in-memory
  state; durable checkpoint restoration remains authoritative after streaming.

## Provider boundary and continuation

- Route `/goal` and `/graph` through `submit_agent_input`.
- When ordinary chat creates a checkpoint Goal with `create_goal`, the runtime
  releases the current turn guard and starts the same hidden continuation loop;
  the Goal must not remain `running` solely because the model ended its first
  ordinary response.
- A `/goal` run starts with checkpoint Goal state already initialized. Exclude
  `create_goal` from every provider request in that run while keeping
  `update_goal` and the rest of the shared tool registry available; do not
  mutate the process-wide tool server to implement per-run availability.
- Keep the original prefixed user text in checkpoints. Replace only its textual
  content with the host-built Goal/Graph instruction at provider projection.
- Reuse the submitted turn's preallocated assistant message ID for the initial
  Goal/Graph bootstrap so Turn metadata, live streaming, and follow-up
  suggestions share one stable response identity.
- Continue an unfinished Goal with a new tagged, agent-visible user control
  message that is durable but hidden from transcript rendering.
- Every hidden continuation round emits `goal-loop-iteration-started` with its
  new preallocated assistant message ID.

## Graph execution

- Start each graph node in its own child conversation/branch with its own
  checkpoint Goal and hidden tagged bootstrap message.
- Register every Graph node with the shared inherited child-cancellation path
  before emitting `subagent-started` or starting its run. Stopping the parent
  Graph conversation must therefore cancel active nodes and nodes concurrently
  entering execution through the same descendant cascade as delegated roles.
- `create_goal_graph` starts node execution in a runtime-owned background task
  and returns its run id immediately. It does not expose the generic tool
  execution timeout because that timeout cannot bound the detached Graph.
  `graph_read` observes the ephemeral run incrementally by cursor while
  `CheckpointData.flow` remains the only durable Graph authority. A running
  read waits its full requested duration even when node updates arrive, and
  returns early only when the Graph becomes terminal.
  Treat running `graph_read` results as temporary polling rounds: require a
  follow-up read and omit older polling pairs only from the active provider
  request while preserving them in checkpoints.
- Persist the runtime-local run id in the active Graph flow so lifecycle tools
  cannot mutate a newer run in the same conversation. `cancel_goal_graph`
  cancels descendant node conversations and atomically marks the Graph plus
  every unfinished node `cancelled`; late node reductions must not overwrite
  that terminal state. Parent-conversation Stop uses the same transition. Drain
  every already-started node task after signalling cancellation so each child
  can persist its cancelled terminal checkpoint and emit `chat-cancelled`; do
  not abort or drop the Graph node task set during that cleanup.
- `delete_goal_graph` accepts only a terminal active run. It removes the Graph
  from the new active checkpoint and releases the ephemeral session without
  deleting earlier checkpoints. Retain terminal sessions for a short final-read
  window, then remove them by identity so delayed cleanup cannot delete a newer
  session with the same key.
- The parent Graph stores topology, node status, dependency results, and child
  conversation/checkpoint references; do not duplicate child Goal state.
- Reduce parallel node results through one serialized parent reducer so they
  cannot create competing parent states. Persist each reduced node before
  exposing its incremental `graph_read` update.
- Goal To-Dos may be added, updated, or explicitly removed by `update_goal`.
  Graph topology may be mutated through `update_goal_graph`, but only nodes
  that have not started may be changed or removed; every mutation revalidates
  the DAG and is checkpointed before more nested work starts.
- Graph execution marks nodes started before spawning child conversations and
  skips completed/started nodes when a mutated graph is executed again. Persist
  and emit the complete parent Graph immediately after marking a runnable batch
  started and before spawning its child conversations, so live clients can
  distinguish active nodes from pending nodes throughout execution. This
  preserves completed work while allowing newly discovered nodes to run.
- Persist each Graph advance to both the selected branch head and conversation
  active tip before starting more nested work.
- Emit `subagent-started` with the node's preallocated assistant message ID and
  branch ID so the frontend can mount its live row before content arrives.
- Treat the active role as the current conversation's execution identity, not a
  reusable role candidate. Exclude it from role search, state that boundary in
  the active-role system prompt and tool descriptions, and reject dispatch to
  the same role before creating a child conversation. Role persistence is owned
  by `create_role`; `dispatch_role` only resolves an existing saved role and
  starts its child conversation.

## Verification

Run focused Goal/Graph tests, then the relevant Rust/frontend checks. Inspect an
affected conversation with `inspect-conversation-checkpoints`; verify parent
and child tips, hidden control messages, and flow projection.

For Codex V2 child-agent semantics, read
`references/multi-agent-v2.md`.
