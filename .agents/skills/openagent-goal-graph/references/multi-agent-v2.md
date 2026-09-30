# Multi-Agent V2

Codex V2 child agents are durable child conversations coordinated by an
ephemeral runtime registry. `spawn_agent` allocates the child conversation and
branch, registers inherited cancellation before emitting `subagent-started`,
and starts the child turn in a background task. The registry is only a live
coordination index; checkpoints and conversation metadata remain authoritative
for restore.

The V2 tool surface is `spawn_agent`, `list_agents`, `wait_agent`,
`interrupt_agent`, `send_message`, and `followup_task`. `send_message` queues
input for the next model boundary; `followup_task` queues while a child is
running and starts a new turn when it is idle. `wait_agent` waits for a live
registry update and never returns child transcript content. Message Board
channels and post operations are separate and are intentionally not part of
this contract.

`task_name` is unique among a parent conversation's direct children. The
configured concurrent-child limit is enforced before persistence. `fork_turns`
accepts `none`, `all`, or a positive integer string; forked history is copied
into the child checkpoint before its task message. A parent cancellation must
cancel every registered descendant through the existing cancellation map.
