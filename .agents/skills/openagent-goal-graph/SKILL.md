---
name: openagent-goal-graph
description: Preserve OpenAgent Goal and Graph plugin integration invariants. Use for changes to /goal or /graph routing, package projections, package-owned Graph reducers, child conversations, plugin MCP tools, subagent-started, or plugin progress events.
---

# OpenAgent Goal and Graph

Treat Goal and Graph as examples of standard Agent Plugins, never as Runtime
features. The package owns domain state, prompts, completion rules, graph
reducers, MCP tools, and wake scheduling. Runtime exposes the same host bridge
to every package and only provides generic agent execution, checkpoint
persistence, cancellation, and permissions.

The optional generic local embedding capability follows
[plugin-embedding](../../../docs/plugin-embedding.md). Package authors own source
versions and verified protocol ranges; evaluate contract compatibility with code,
tests and documentation in the same change. Optional detectable capabilities keep
the existing plugin protocol, while incompatible contract changes advance it.

## Durable state

- Plugin `PLUGIN_DATA` is the authoritative source for package state.
  `CheckpointData.flow` stores only the package's display projection; older
  `goal`/`graph` payloads remain opaque legacy data.
- Persist the plugin projection and `CheckpointData.messages` together in every
  recovery and terminal checkpoint.
- The package, rather than Runtime, defines completion and dependency rules.
- Treat an absent or blank `update_goal` To-Do result as no result. Models
  should omit `result` until concrete evidence exists; the Goal package trims
  and persists only non-empty results so placeholder strings cannot reject the
  surrounding atomic To-Do update.
- Projection badges project the selected active-tip checkpoint. Events are transient
  notifications, never state authority.
- Project the complete current package projection through every
`plugin-flow-updated` event. Emit after each package state update or serialized Graph
  reducer update so live clients can render progress; durable checkpoint
  restoration remains authoritative after streaming.
- Persist the same complete projection with the generic
  `conversation.flow.set` capability after each package mutation. The host
  stores the opaque projection on the current branch checkpoint while idle or
  merges it into the active run's final snapshot; `PLUGIN_DATA` remains the
  package authority.

## Provider boundary and continuation

- Hidden package continuations cannot abandon an interrupted turn or reset a
  cancelled conversation. Apply this generic execution boundary under the
  conversation run guard before changing checkpoints or cancellation state.
- Terminal automation receives the turn's `phase`, including approval resumes.
  Package Stop hooks wait on `interrupted`, stop on `final_cancelled`, and decide
  normal continuation only from current, serialized package state. A progress
  tool must not queue a competing turn before the owning turn finishes.

- Portable command argument contracts support `none`, `required_text`, and
  `optional_text`. Optional text admits both bare and parameterized input; the
  package interprets subcommands and Runtime passes the argument unchanged.
- Unknown slash input is passed through submit_agent_input and resolved only when an enabled package owns the command. A package named goal or graph may expose a same-ID command as /goal or /graph through the generic short-alias rule; the alias selects that package entry point and never selects a Runtime implementation. A missing package is an installation or configuration error.
- The package command returns the first-turn prompt. The package then owns the complete domain loop in its MCP or daemon process and uses the common host bridge (conversation.*, branch.*, agent.submit/agent.wake, roles.list, and event.emit) to persist state, create children, and wake Agents. Runtime must not add a builtin-specific bridge branch when another package needs the same host capabilities.
- Every package executable receives the same authenticated environment and generic lifecycle context as every other plugin, including the selected branch when one exists. Runtime must not add a Goal/Graph-specific hook payload or wake path.
- Keep the original prefixed user text in checkpoints. Hidden continuation messages are ordinary package control records tagged through the generic plugin audience path; their visibility is package-selected and their content is never interpreted by Runtime.

## Graph execution

- The generic `conversation.create` bridge accepts an optional saved `role_id`
  and real `parent_conv_id`. Validate that both exist and are available in the
  requested workspace before saving anything; a plugin-owned group/run ID is
  never a conversation parent. See Multi-Agent V2 for Runtime task identity.
- The package starts each graph node in its own child conversation/branch with
  its own package-owned prompt and hidden tagged bootstrap message, using
  `conversation.create`, `branch.create`, and `agent.wake`.
- Background node branches update their own durable heads without selecting a
  new conversation tip. Call `branch.active.set` with a branch id only when
  the package intentionally wants that branch to become the visible branch;
  the Runtime must never let a completed child wake move the parent selection
  implicitly.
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
and child tips, hidden control messages, and package projection.

For Codex V2 child-agent semantics, read
`references/multi-agent-v2.md`.
