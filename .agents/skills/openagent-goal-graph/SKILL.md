---
name: openagent-goal-graph
description: Preserve OpenAgent Goal and Graph plugin integration invariants. Use for changes to /goal or /graph routing, plugin Flow checkpoints, package-owned Graph reducers, child conversations, flow badges, plugin MCP tools, subagent-started, or plugin-flow events.
---

# OpenAgent Goal and Graph

Treat Goal and Graph as examples of standard Agent Plugins, never as Runtime
features. The package owns domain state, prompts, completion rules, graph
reducers, MCP tools, and wake scheduling. Runtime exposes the same host bridge
to every package and only provides generic agent execution, checkpoint
persistence, cancellation, and permissions.

## Durable state

- Plugin `PLUGIN_DATA` is the authoritative source for package state.
  `CheckpointData.flow` stores only the package's display projection; older
  `goal`/`graph` payloads remain opaque legacy data.
- Persist the plugin projection and `CheckpointData.messages` together in every
  recovery and terminal checkpoint.
- The package, rather than Runtime, defines completion and dependency rules.
- Treat an absent or blank `update_goal` To-Do result as no result. Models
  should omit `result` until concrete evidence exists; the runtime trims and
  persists only non-empty results so placeholder strings cannot reject the
  surrounding atomic To-Do update.
- Flow badges project the selected active-tip checkpoint. Events are transient
  notifications, never state authority.
- Project the complete current plugin `FlowState` through every
  `plugin-flow-updated` event. Emit after each package step or serialized Graph
  reducer update so live clients can render progress; durable checkpoint
  restoration remains authoritative after streaming.

## Provider boundary and continuation

- Unknown slash input is passed through `submit_agent_input` and resolved only
  when an enabled package owns the command or flow. A package named `goal` or
  `graph` may expose a same-ID flow as `/goal` or `/graph` through the generic
  short-alias rule; the alias selects that package entry point and never
  selects a Runtime implementation. A missing package is an installation or
  configuration error.
- A Flow is only the package's declared process entry point. It is not an
  internal Goal/Graph implementation or a permission grant: the package owns
  the complete domain loop and may use the common plugin host bridge
  (`conversation.*`, `branch.*`, `agent.submit`/`agent.wake`, `roles.list`, and
  `event.emit`) to create children and wake agents. Runtime must not add a
  builtin-specific bridge branch when another package needs the same host
  capabilities.
- Keep the original prefixed user text in checkpoints. The package step returns
  each provider prompt and its own optional display projection.
- Reuse the submitted turn's preallocated assistant message ID for the initial
  plugin Flow bootstrap so Turn metadata, live streaming, and follow-up
  suggestions share one stable response identity.
- Continue an unfinished Flow with a new tagged, agent-visible user control
  message that is durable but hidden from transcript rendering.
- Every hidden continuation round emits `plugin-flow-iteration-started` with its
  new preallocated assistant message ID.

## Graph execution

- The package starts each graph node in its own child conversation/branch with
  its own package-owned prompt and hidden tagged bootstrap message, using
  `conversation.create`, `branch.create`, and `agent.wake`.
- Register every node with the shared inherited child-cancellation path before
  emitting `subagent-started` or starting its run. Stopping the parent
  conversation must therefore cancel active nodes and nodes concurrently
  entering execution through the same descendant cascade as delegated roles.
- `create_goal_graph` starts node execution in the package's background task
  and returns its run id immediately. `graph_read` observes package-owned state
  incrementally by cursor and waits for new updates until its timeout or a
  terminal state.
- The package serializes parent graph mutations. `cancel_goal_graph` cancels
  descendant node conversations and marks the Graph plus every unfinished node
  `cancelled`; late node reductions must not overwrite that terminal state.
- `delete_goal_graph` accepts only a terminal run and removes the package state
  file. Earlier conversation checkpoints remain immutable history.
- The package's parent state stores topology, node status, dependency results, and child
  conversation/checkpoint references; do not duplicate child Goal state.
- Reduce parallel node results through the package's serialized parent reducer
  so they cannot create competing parent states. Persist each reduced node
  before exposing its incremental `graph_read` update.
- Goal To-Dos and Graph topology are mutated only through package MCP tools;
  Graph updates revalidate the DAG before more nested work starts.
- Graph execution marks nodes started before spawning child conversations and
  skips completed/started nodes when a mutated graph is executed again. Persist
  and emit the complete parent Graph immediately after marking a runnable batch
  started and before spawning its child conversations, so live clients can
  distinguish active nodes from pending nodes throughout execution. This
  preserves completed work while allowing newly discovered nodes to run.
- Persist each Graph advance in the package state before starting more nested
  work; the Runtime checkpoint stores only the display projection.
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
