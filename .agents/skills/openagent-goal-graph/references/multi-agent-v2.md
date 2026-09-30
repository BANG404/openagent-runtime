# Multi-Agent V2

Codex V2 child agents are durable child conversations coordinated by a live
runtime registry. `spawn_agent` allocates the child conversation and branch,
persists `flow_kind = subagent_v2` with its running status, registers inherited
cancellation before emitting `subagent-started`, and starts the child turn in a
background task. The registry hydrates unloaded children from conversation
metadata and branch records after restart; terminal flow status is persisted
when a turn completes, errors, or is interrupted.

The V2 tool surface is `spawn_agent`, `list_agents`, `wait_agent`,
`interrupt_agent`, `send_message`, and `followup_task`. `send_message` queues
input for the next model boundary; `followup_task` queues while a child is
running and starts a new turn when it is idle. `wait_agent` waits for a live
registry update and never returns child transcript content. A follow-up to an
unloaded child recreates its cancellation handle and resumes its existing
branch. Model and reasoning overrides are persisted with the child config and
are retained across restart and follow-ups. Message Board
channels and post operations are separate and are intentionally not part of
this contract.

`task_name` is unique among a parent conversation's direct children. The
configured concurrent-child limit is enforced before persistence. `fork_turns`
accepts `none`, `all`, or a positive integer string; forked history is copied
into the child checkpoint before its task message. A parent cancellation must
cancel every registered descendant through the existing cancellation map.
