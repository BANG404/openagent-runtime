# Multi-Agent V2

Codex V2 child agents are durable child conversations coordinated by a live
runtime registry. `spawn_agent` allocates the child conversation and branch,
persists `flow_kind = subagent_v2` with its running status, registers inherited
cancellation before emitting `subagent-started`, and starts the child turn in a
background task. The registry hydrates unloaded children from conversation
metadata and branch records after restart; terminal flow status is persisted
when a turn completes, errors, or is interrupted. This is a built-in Runtime
capability; it is not an installable or user-manageable Agent Plugin.

The enablement switch is `multi_agent_v2.enabled` in Runtime configuration.
It is independent of `agent_plugins_enabled`; Runtime normalization removes the
old `multi-agent-v2` map entry so a stale plugin setting cannot hide the tools.
The provider prompt advertises this capability on root, child, follow-up, and
interrupt-resume turns. `spawn_agent` has no saved-role selector and does not inherit a parent
conversation's saved role binding. Its durable child has `role_id = null`;
workspace, Runtime configuration and requested history forks remain available.
Role-bound plugin participants are ordinary conversations created through
`conversation.create` with `role_id` and a real `parent_conv_id`, then run through
`agent.wake`. A Runtime task never becomes a plugin participant implicitly.

The V2 tool surface is `spawn_agent`, `list_agents`, `wait_agent`,
`interrupt_agent`, `send_message`, and `followup_task`. Every child has a
canonical path such as `/root/research/parser`; targets may use a direct task
name, an agent id, a canonical path, or an ancestor-relative path such as
`../reviewer`. Resolution is restricted to the caller's agent tree. `list_agents`
keeps the caller's direct-child view and accepts canonical path prefixes.

Parents may register a one-shot child lifecycle condition with the shared
`schedule_chat_hook` tool, then end their turn instead of calling `wait_agent`.
The conversation runtime owns this generic wake boundary; see its
[condition contract](../../openagent-conversation-runtime/references/conversation-hooks.md).

`send_message` queues input for the next model boundary without starting a
turn; `followup_task` queues while a child is running and starts a new turn
when it is idle. `wait_agent` subscribes to generation-safe child activity, so
completion, interruption, and queued mailbox messages cannot be lost between
the snapshot and the wait. It never returns child transcript content. A
follow-up or queued message to an unloaded child hydrates its durable branch
and recreates inherited cancellation state. Model and reasoning overrides are
persisted with the child config and are retained across restart and follow-ups;
an omitted model inherits the current configured chat model. Message Board
channels and post operations are separate and are intentionally not part of
this contract.

`task_name` is unique among a parent conversation's direct children. The
configured concurrent-child limit is enforced before persistence. `fork_turns`
accepts `none`, `all`, or a positive integer string; the latest live parent
snapshot is preferred when creating a history fork, and copied file-change
ownership is cleared so the child can create its own terminal records. A
parent cancellation must cancel every registered descendant through the
existing cancellation map, including children entering spawn or follow-up at
the same time.
