---
name: openagent-conversation-runtime
description: Preserve OpenAgent conversation-runtime invariants. Use for changes to chat streaming, checkpoint persistence/restoration, provider-history projection, compaction, tool calls/results, ask_user or approval interrupts, cancellation/failure, branching/editing, message IDs, attachments, or runtime transcript records.
---

# OpenAgent conversation runtime

Explicit local diagnostics follow [conversation trace export](../../../docs/conversation-trace-export.md).

Physical checkpoint storage, shared immutable versions and migrations follow
[checkpoint storage](../../../docs/checkpoint-storage.md).

Plugin session identity follows [content-free context sessions](../../../docs/plugin-context-sessions.md).
Conversation run guards also hold the shared package-activity lease described in
[local plugin refresh](../../../docs/local-plugin-refresh.md); terminal events
must follow release of both leases.

Conversation components follow [conversation-ui.md](../../../docs/conversation-ui.md):
format-2 UI records, provider omission, authenticated upserts and active-writer
lifetime are one durable boundary. Do not encode display-only UI as user input.

Read-only checkpoint tool estimates follow
[file-change-projection.md](../../../docs/file-change-projection.md).

Apply these rules before editing runtime conversation code. Prefer one canonical
state transition over reconciliation or reconstruction heuristics.

Terminal startup, environment refresh, overrides and approval identity follow
[terminal launch environment](references/terminal-environment.md).

## Crate boundary

- Durable conversation behavior and live event production belong in
  `rust/openagent-runtime`; never implement a second execution path in
  `openagent-app`, Tauri, HTTP, or TypeScript adapters.
- Preserve HTTP no-body semantics through the Tauri Runtime proxy. Responses
  with status 204, 205, or 304 must construct the frontend `Response` with a
  null body even when the native proxy represents the empty payload as a
  string; otherwise successful branch and conversation mutations throw before
  the typed HTTP transport can reconcile durable state.
- Keep conversation routing identifiers required in shared typed requests even
  when an embedded adapter can resolve the owning run from in-process state.
  The supervised HTTP transport must receive the same request without adding
  hidden context.
- Serializable request and command-routing types belong in
  `rust/openagent-protocol`. Keep cancellation state, event buses, storage,
  providers, tools, and workspace behavior out of the protocol crate.
- `RuntimeBuilder` construction is explicit and environment-independent.
  OpenAgent directory discovery, default skills, SQLite opening, and launch
  workspace selection belong in the `openagent-app` product composition.

## Sources of truth

- Ollama omits provider tool-call IDs. Its completion-model adapter assigns
  unique IDs before Rig accumulates the response; live approval requests,
  checkpoint tool uses, and tool results must retain that same ID. Empty IDs
  cannot address the supervised HTTP interrupt route, and multiple calls must
  never share an approval identity.

- `CheckpointData.messages` is the durable application-owned message stream.
  Every checkpoint stores a complete snapshot, never a parent-relative delta.
- `conversation_snapshots` is the sole in-memory authority. Frontend rendering
  and provider history are projections of it.
- History restore/clear acquires the ordinary conversation run guard for the
  complete checkpoint read and cache replacement. Reject active runs immediately;
  never queue stale navigation behind execution or replace a live reducer.
  Checkpoint restoration must validate conversation ownership. Local structured
  logs record restore requests, applied message counts/phases, and rejection
  reasons (`active_run`, `foreign_checkpoint`). Terminal persistence logs the
  checkpoint/branch, phase and message counts; warn on `missing_live_snapshot`
  during handoff or `empty_terminal_snapshot`. Keep message content out of logs.
- `conversation_histories` and `FinalResponse.history` are disposable runtime
  projections; never use either as a persistence source.
- Parent checkpoint links describe ancestry only. Never merge or reconstruct a
  snapshot from parents.
- `CheckpointMessage.id` is an application-owned stable UUID allocated when
  the message is appended. Never infer identity from role, payload, or provider
  position.

## Message reduction and persistence

- Allocate one opaque `execution_id` per `ChatLifecycleHook` construction and
  share it across clones and all automation invocations. Separate continuation
  and interrupt-resume executions receive distinct IDs. Hook consumers use it
  for terminal deduplication; Rig `run_id` can remain the conversation ID.

- One `CheckpointMessage` is one logical message with ordered `content`.
  Reduce stream items in event order and coalesce only compatible trailing
  assistant text/reasoning fragments.
- `StreamResponseFinish` is control flow, not content. Do not semantically
  deduplicate, reorder, realign, or retag persisted messages.
- Seed a new user prompt, including its stable display ID, into the canonical
  snapshot before long preflight work or streaming begins.
- Use the same terminal-snapshot path for success, interruption, cancellation,
  and failure. Preserve completed tool rounds even if no `FinalResponse`
  arrives.
- File display derives successful paired editing tools from durable checkpoints,
  including approved calls and interrupted/resumed turns. New runs never populate
  snapshot rows or `file_change_ids`; historical IDs are inert. Parent traversal
  serves file estimation only and must never reconstruct conversation context.
- Emit `chat-done`, `chat-cancelled`, and `chat-interrupted` only after the
  canonical in-memory snapshot is current and the per-conversation run guard is
  released. Clients use terminal events to dispatch queued follow-up turns, so
  observing one must mean that the next ordinary run can acquire the guard.
  Every terminal event carries both the current streamed assistant message ID
  and the stable logical Turn response ID so clients can reject a stale event
  and reconcile an already-hydrated terminal checkpoint without duplication.
- Treat Flash memory, hook, and suggestion agents as background work. Memory and
  hook scheduling may update the single pending/coalescing slot before a terminal
  event, but the slot mutex must be released in an explicit scope before awaiting
  a memory lock, model request, retry delay, or any other Flash execution. A
  completed chat turn must never wait for an earlier Flash batch or a suggestion
  request before emitting its terminal event. Start turn suggestions in a
  separately scoped task as soon as a user-authored message is submitted, key the
  result to that turn's preallocated assistant message, and build its context only
  from all user-authored text on the selected branch plus the new message. Never
  include Agent output, protocol user-role records, or internal continuation
  prompts. An interrupt resume must retain that original logical Turn response
  ID in checkpoint metadata so an early suggestion remains attached to the
  eventual terminal Turn, while each newly appended assistant record and the
  terminal event keep the resume request's distinct message ID. Goal and Graph
  bootstraps must carry the request's preallocated assistant message ID into the
  same scheduling and Turn-metadata path even when their final assistant fallback
  record is not persisted. Persist a successful suggestion result by that stable
  response ID before emitting its live event, and project it with renderable
  checkpoints so reloads, branch switches, and remote history share one durable
  source. After a committed
  title update, derive the new-conversation suggestions from at most the five
  most recently updated top-level titles in that workspace. Persist a successful
  result by workspace and language before emitting its live event so startup,
  workspace switching, locale switching, and paired clients share one durable
  source.
- Keep local lifecycle logs sufficient to diagnose terminal handoff latency
  without inspecting model content: correlate conversation, checkpoint, turn,
  terminal status/event, Flash trigger, queue-lock wait, queue wait, memory-lock
  wait, run duration, and terminal-event handoff delay. Log structured-output
  failures with a stable task/tool/model/attempt/error category; exact prompts,
  completions, and errors remain in the access-controlled task trace rather
  than becoming required log fields.
- Product transcript surfaces load only the conversation-scoped chat usage
  projection needed for cache-utilization footers. Keep full task traces,
  prompts, completions, tools, and system prompts confined to Inspector
  diagnostics and explicit local Debug-mode trace exports; never load their
  unbounded payload during ordinary transcript rendering.
- Emit a bounded `chat-model-usage` runtime event from every Rig
  `ModelTurnFinished` hook when the provider reports usage. Include only the
  conversation ID, turn ordinal, and token counters so live product surfaces can
  update during tool-follow-up streaming without exposing task-trace payloads;
  persisted task usage remains the restore and event-loss fallback.
- Keep the token counters' two meanings separate. Aggregate `input_tokens`,
  `output_tokens`, `total_tokens`, and cache counters sum every provider request
  in one logical Agent turn for cache and cost summaries. `context_tokens` is the
  input size of the latest provider request, including its cached input, and is
  input-only compatibility field. The context-window indicator prefers
  `active_context_tokens`, including the latest generated output. Tool-follow-up
  requests replace the displayed
  context size instead of being added to the prior request's context size. Older
  persisted usage without `context_tokens` remains readable through the frontend
  fallback calculation.
- During startup restoration, scan only conversations owned by the starting
  workspace and atomically recover a run whose latest checkpoint is a linear
  `before_completion` tail descending from the selected branch head. This
  includes first runs with one unheaded branch and later turns that extend the
  current durable tip. Persist the latest complete snapshot through the normal
  cancelled terminal representation and advance the selected branch and
  conversation tips in the same transaction. Exclude conversations whose
  Runtime run lock is currently held: repeated bootstrap can happen while a
  live task is still writing checkpoints, and recovering that task would create
  a sibling cancellation checkpoint from the same parent. Do not scan other
  workspaces, guess between matching branches, or rewrite a completed turn.
- Preserve complete OpenAgent tool error text as the model-visible tool result
  and in checkpoint snapshots. Do not replace it with kind-level feedback;
  callers rely on the original diagnostic to understand and recover from the
  failure.
- Validate each tool's arguments against the current composed registry,
  including dynamically loaded tools, before approval or execution. Missing
  fields, wrong types and unknown arguments return the exact schema diagnostic
  as a paired tool result through Rig's skip action. Preserve the original call
  and feedback in provider history and checkpoints so the model can correct it
  in the same run, even with request retries disabled. Invalid calls do not
  enter individual or batch approval, pre-tool hooks, or tool execution; valid
  peers can execute normally. Unknown tool names use the bounded unavailable
  tool feedback path below. Neither kind consumes the model-request retry budget
  or restores the preceding checkpoint.
- With a durable request checkpoint, rewind a call missing its provider-required
  `call_id`, including absent, empty and whitespace-only IDs. Detect this in an
  accepted tool batch and in Rig's early unavailable-call diagnostic, before a synthetic
  result can contaminate the next request. Regenerate the model call; never
  invent an ID or execute the malformed call. Check the entire accepted tool
  batch's protocol before approval or dispatch. Stop Rig and restore the
  checkpoint before the model generated that batch, then use the
  configured per-request retry count, model queue and cancellation-aware delay.
  Earlier successful tool rounds remain in the restored request and must not
  execute again. Retain rejected output as UI-only retry data; even exhaustion
  restores clean provider history before persisting the final failure.
- Protocol completeness requires a nonempty tool-use identity and tool name,
  plus a nonempty provider `call_id` for OpenAI Responses, ChatGPT and xAI.
  Providers that do not require this field keep accepting its absence. Missing
  tool-use identities/names, permission restrictions and post-dispatch execution
  errors do not enter validation rewind. This guard handles newly generated
  calls; it does not rewrite historical checkpoint payloads. Without a durable
  checkpoint, preserve the ordinary error-result path. Unavailable calls with
  usable identities get a synthetic result naming the rejected tool and the
  allowed set. Keep fail-fast behavior when no tools are allowed and bound
  consecutive synthetic recoveries; a
  dispatched call restores that allowance.
- Record a synthetically answered rejected call as a paired assistant `ToolUse` carrying the provider
  identity recovered from the partial assistant turn. Rig emits no `ToolCall`
  item for a call it rejects, so persisting the synthetic result alone would
  leave the orphan `ToolResult` that Provider projection forbids and make the
  next provider request unprojectable. The call was never dispatched, so its
  result consumes no queued pre-write snapshot.
- Cancellation must add cancellation results for unmatched tool calls, mark
  trailing assistant records aborted, and append the durable UI-only
  `runtime_interrupted` record. Failure appends `runtime_error`, retaining all
  retry/fallback attempts in order.
- Cancelling a conversation must cancel every active descendant identified by
  the persisted `parent_conv_id` tree. Register each child cancellation while
  atomically inspecting its parent's cancellation state before exposing or
  starting the child, so a child created concurrently with Stop cannot escape
  the cascade. Detached child tasks must retain ownership long enough to persist
  their normal cancelled terminal checkpoint and emit `chat-cancelled`.
- Package wake submissions are delayed tasks and can arrive after the sender's
  cancellation request. Bind each wake to a child cancellation that inherits
  the current parent state; never reset a pre-cancelled child flag at the
  ordinary input boundary. Cancellation also discards queued package wakes, and
  a cancelled queue must reject a late enqueue.
- A package continuation queued into an active child must remain owned until the
  package consumes it or releases its run lock. At release, recover only that
  continuation's unique queued prompt and submit it on the package branch.
  Retry a direct wake only when another run acquired the branch between the
  active check and submit; do not replay provider or configuration failures.
- Automatic model recovery retries each distinct provider request against each
  configured model three times by default and waits the configured delay between
  failed attempts; the default delay is 30 seconds. Reset the retry budget after
  a request succeeds and the agent advances to its next provider request instead
  of accumulating attempts across the whole logical turn. Keep the wait
  cancellation-aware, retain explicit user settings, and emit each failed
  attempt in order within the same logical assistant turn. After restoring the
  request checkpoint, append that failed attempt as a durable UI-only checkpoint
  message before entering the retry delay, carrying only the output the restored
  snapshot does not already render: an attempt that failed after an earlier
  round of the same turn was persisted would otherwise display that round twice
  and duplicate its payload. Compare against the current turn's durable messages
  only, and let each durable part cover one stream item, so an earlier turn's
  identical text or repeated tool call cannot hide attempt output that is not
  durable yet. Provider projection must omit the display record, while terminal
  success, failure, or cancellation retains its streamed items, model, attempt
  ordinal, and error for transcript restoration.
- When a provider explicitly rejects a request for exceeding its context window,
  force one checkpoint-backed compaction for that oversized projection and
  replay it immediately. Do not compact its immediate replay again when the
  summary is still too large; require a successfully persisted provider/tool
  advance before another emergency compaction. Do not spend the ordinary delayed
  retry budget resending the original projection, and do not classify unrelated
  provider failures as context-limit errors.
- UI-only records are durable but must be filtered from provider projection.
- Plugin mounting policy and settings precedence live in
  `docs/plugin-mcp-tool-modes.md`. Relay mounting retains plugin ownership and
  live locale; changing to direct must not restore a second deferred copy.
- A successful `load_tool` result persists its selected server and source tool
  names in tool-result metadata. New turns read that metadata before composing
  the role-scoped ToolServer and remount only entries still present in the
  current connection catalog and role/disabled-tool policy. The metadata is
  runtime-only and must never be sent to the model provider.
  Approved calls execute outside the streamed result reducer, so approval
  recovery must attach the same metadata before persisting either an
  intermediate interrupted batch or the final before-completion snapshot.
  Rebuild approved-call and continuation registries from that snapshot; keep
  each result's original provider `call_id`. Verify `load_tool` as both the
  first and last approval in a batch, then approve a loaded tool in the
  continuation. Denied or failed loads must not persist a mount.
- Do not restore the removed built-in webpage search or fetching tools, their
  provider configuration, or their base and delegated-role registrations.

## Provider projection

- Convert `SerializableMessage` / `SerializableContent` to Rig messages only at
  the request boundary.
- Route the built-in OpenAI provider through Rig's Responses API by default.
  Retain Chat Completions only as an explicit per-provider fallback for
  compatible services that do not implement Responses. Normalize a configured
  host, API root, or complete endpoint back to one API root before Rig appends
  `/responses` or `/chat/completions`; keep reasoning parameters and supported
  document inputs aligned with the selected dialect.
- OpenAI connection probes and model discovery use the same normalized API root
  as inference, then append `/models`. A host gains `/v1`; a complete
  `/responses`, `/chat/completions`, or `/models` URL loses its endpoint suffix
  before the catalog suffix is appended. The selected API mode does not change
  the catalog route. Keep other providers' native catalog paths unchanged.
- Normalize OpenAI-compatible Responses _frames_ in the runtime's compatibility
  HTTP client before Rig decodes them, leaving every other byte of the event
  stream untouched. Rig silently skips a frame it cannot decode, and the
  terminal `response.completed` frame carries provider usage, so one undecodable
  frame becomes "the provider reported no usage" and removes the transcript's
  cache-utilization footer. Three shapes require it: an echoed `top_p` number,
  which cannot decode through Rig's flattened `additional_parameters` while this
  build enables `serde_json/arbitrary_precision` (through `starlark`, via the
  pinned Codex helpers); a provider's explicit `null` for array-valued fields
  such as `tools` and `output`; and a completed `function_call` item that
  arrives with empty arguments on `response.output_item.done` before the
  provider streams them, which leaves Rig holding a tool call that would run
  with no arguments. Restore that call from the terminal frame's
  `response.output` item, keyed by item id and then output index. Defer whole
  SSE events rather than individual lines: an SSE parser joins the `data:`
  fields of one event, so a replayed line would corrupt the frame it lands
  beside. Keep the normalization in that compatibility client rather than per
  provider config; cover each shape with a test that decodes a captured provider
  frame through Rig's own Responses decoder, and cover the completed function
  call through the compatibility client so the assembled tool call's arguments
  are asserted.
- Successful non-streaming `/responses` bodies use the same `top_p` and
  null-array repairs before Rig's decoder. Keep the HTTP status, headers,
  unrelated endpoint bodies, provider errors, and lazy-body failure propagation
  intact. Verify typed extraction and provider usage through the HTTP adapter.
- Construct Anthropic models through Rig's fallback-bearing model entry point
  so Anthropic-compatible model names outside Rig's Claude catalog still carry
  the required conservative `max_tokens` value.
- Keep model-facing tool definitions within the portable provider schema subset.
  Every exposed property must resolve to a concrete provider type; omit optional
  mixed-type hints that cannot be represented faithfully instead of emitting an
  unconstrained node that a provider adapter can serialize as an invalid type.
  Exercise the complete built-in registry through each distinct Rig provider
  schema converter so a new tool cannot bypass this contract.
- Add the optional `execution_timeout_secs` argument to every composed Agent
  tool except terminal and interrupt tools. Default it to 60 seconds, reject
  values outside 1 through 600 seconds, remove it before dispatch, and bound the
  underlying tool future. `ask_user` and `render_mermaid` are interrupt tools;
  every `terminal_*` tool keeps its own execution and waiting contract. Apply
  the same composition to primary, resumed, MCP, and delegated-role registries.
- Only external MCP/plugin tool proxies inject the reserved `_openagent`
  conversation, branch, workspace, and locale envelope, after provider argument
  validation. Built-in tool proxies forward only business arguments after
  removing the execution timeout; keep their strict unknown-field rejection.
  Preserve this boundary for both directly mounted and deferred MCP tools.
- Model-neutral file tools and their failure semantics follow
  [file-editing.md](../../../docs/file-editing.md). Register `create_file` and `edit_file` consistently in primary, resumed and delegated
  registries; retain `apply_patch` as an alternative. Retired `read_file`,
  `write_file`, single-replacement `edit_file`, `ls`, `glob`, and `grep` helpers
  have no executable implementations; do not restore a second tool contract.
  Historical checkpoint names remain read-only estimate inputs. Terminal work uses `exec_command`
  plus `write_stdin`; `view_image` returns authorized workspace images. A running
  `exec_command` returns a session id and a temporary observation; subsequent
  polling or stdin writes use `write_stdin` and preserve the existing
  terminal-poll projection contract.
  Register terminal or dispatched-child conditions separately through
  `schedule_chat_hook`, after the source tool returns its identity. The generic
  tool owns one-shot wake registration and continuation; see
  [conversation-hooks.md](references/conversation-hooks.md).
- Keep `apply_patch` provider guidance Codex-compatible. Its description and
  parameter schema must show the literal `*** Add File:`, `*** Update File:`,
  and `*** Delete File:` headers, plus `*** Move to:` and `*** End of File`
  when those forms are supported. Use one operation per path, combine multiple
  edits into one update hunk set, and prefer standard
  `@@ -old_start,old_count +new_start,new_count @@` ranges when repeated context
  could be ambiguous. Matching tries exact lines first and then Codex's bounded
  whitespace-tolerant context search; a stale patch still fails when no bounded
  match exists. Every added line normally carries `+`; the parser also accepts
  Codex's bare blank update-context line.
- Keep website navigation out of the model-facing tool registry and transcript.
  Agents expose websites as ordinary `Url` references, which users open in
  their browser. Do not restore `render_web`, AGUI `Html(...)`, HTML-preview
  configuration, or a general-purpose browser sidebar.
- Keep `ask_user` option schemas as portable string arrays while normalizing the
  common provider-emitted `{ value }`, `{ label }`, and `{ text }` option-object
  shapes into that same string representation before execution. Provider
  tolerance must not widen the persisted interrupt or frontend contract.
- A host-registered `ModelBackend` must receive that same projected Rig request
  and run inside the standard agent driver. Custom models must not bypass tool
  execution, checkpoint writes, interrupts, cancellation, or retry recovery.
- Model-backend task-local state does not cross `tokio::spawn`; explicitly
  re-scope every spawned model task with the owning runtime registry.
- Keep the multi-provider streaming future boxed at the provider-dispatch
  boundary. The concrete Rig provider branches make its debug representation
  large enough to overflow a default Tokio worker stack when polled inline.
- Keep facade submission, plugin wake, and approval-resume futures boxed and
  lazy at their execution boundary. Their concrete debug state is about 50 KiB;
  embedding it through scoped model dispatch, timeout wrappers, and caller
  futures can exhaust the default worker stack. The exposed future stays below
  1 KiB, with submission and approval continuation exercised on default stacks.
  Registry reentry tests time the lock acquisition itself, excluding SQLite
  fixture setup and provider work from the deadlock deadline.
- Before every distinct provider completion, persist the complete recovery
  snapshot. Automatic threshold decisions come from the completed provider
  response; consume them only after its content and tool results are durable.
- Start projection at the newest compaction boundary. Combine consecutive
  trailing protocol `ToolResult` user messages only in the provider projection;
  keep each durable source message unchanged.
- Never send an orphaned `ToolCall` or `ToolResult`. A compacted request may
  contain a ToolResult only when its matching ToolCall remains in that request.
- `write_stdin` is the background-terminal timed incremental read and stdin
  write operation. While its process is running, wait the full
  `yield_time_ms` (default 10000ms, maximum 30000ms) even
  when output arrives, accumulating bytes from the requested cursor; return
  early only on process completion. Every observation includes command/session
  metadata and elapsed execution time; a running observation has `temporary: true` and the
  `terminal_poll` kind. Persist temporary results and every following Agent
  message with the durable `terminal_poll` tag so frontends can project the
  complete activity. A write to a running session continues the same temporary
  contract. While the newest prompt is temporary, require another
  `write_stdin`, keep the provider prefix
  cache-stable by omitting older completed polling call/result rounds only from
  that request, retain the current matching pair without its display-only Agent
  text/reasoning, and skip compaction. Do not trim mixed tool-call batches. A
  terminal-status observation restores the complete
  persisted chain to subsequent provider requests. Keep `tool_choice` automatic
  on temporary terminal-poll continuations because thinking-capable providers
  may reject required or named choices, and keep their advertised tool surface
  identical to every other round: the continuation requirement lives in the
  polling tool's instruction rather than in a narrowed tool set.
- Keep the original system prompt as provider preamble/debug data, not a
  checkpoint message. Ignore provider-echoed system preambles on finalization.
- The fixed system prefix requires `rg` for text search, `fd` for path discovery,
  and `bat` for file reading, in both locales and independently of skill
  visibility. Skill discovery must use the same
  reading convention. Structured file changes retain the file editing tools.
  Contextual terminal metadata uses the same default shell selection and command
  builder as `exec_command`: PowerShell (`pwsh` before `powershell`) on local
  Windows, Bash inside WSL and on other platforms. Measure the version in that
  execution environment with a hidden, noninteractive, three-second probe;
  missing executables, failed commands, malformed output or timeouts produce
  an explicit unknown version without preventing prompt assembly. Never report
  the OS version as the shell version or inject arbitrary startup output.
  Cancellation fixtures budget prompt preparation separately from the existing
  one-second deadline for cancelling an active model stream or retry delay.
- Capture the submitting user's local date and UTC offset in provider-only
  metadata on every user message. Persist it as `CheckpointMessage.metadata`
  so retries and interrupt resumes reuse the send-time environment; restore it
  only as a UI-hidden provider text block at the request boundary. Do not put
  this volatile value, DESIGN.md path probes, or conversation-recall context
  into the system prompt.
- Do put the user-written memory files into the system prompt as contextual
  sections: the global file (`<OPENAGENT_HOME>/memory.md`) in every
  conversation, and the workspace file (`<workspace>/.agents/memory.md`) only
  while that workspace is active. Resolve them through
  `config::global_memory_path` and `config::project_memory_path`. A missing,
  unreadable, or whitespace-only file contributes no section, so an unused
  scope leaves the prompt unchanged. Cap each scope at `MAX_USER_MEMORY_CHARS`
  and append an explicit truncation note when the file exceeds it. State in the
  section itself that the notes are user-authored standing context that the
  current explicit request overrides. Both sections precede the workspace and
  compaction context, so the volatile values there stay after cached content.
  These files are user-authored prompt input; if the agent ever gains write
  access to them, they become model-writable system-prompt text and this trust
  boundary must be revisited.
- Keep recalled memory in a typed `memory` item on the triggering user message.
  Persist that item for deterministic retry and interrupt resume, omit it from
  product rendering, memory maintenance, and compaction transcripts, and map it
  to an explicitly untrusted user text block only at the provider boundary.
- Keep user-selected assistant excerpts in typed `quote` items on the triggering
  user message. Preserve their source message IDs for product rendering and
  branching, project their text as explicitly untrusted reference data before
  the user-authored request, and never flatten them into transcript display
  text or provider-owned message metadata.
- Treat a turn as a projection over the checkpoint stream, not a replacement
  for checkpoint recovery. Every checkpoint created by one user execution
  carries the same response-owned turn id and its current timing/status
  metadata; interrupt resume retains that id, while regeneration allocates a
  new one. Historical turn metadata is reduced from checkpoints on the selected
  branch. Preserve `first_token_at` as the compatibility field name, but record
  it from the first observable model response: non-empty text, reasoning
  (including opaque provider reasoning), or a tool call. Stream connection and
  runtime-only terminal records are not model responses.
- Omit OpenAI image `detail` during provider projection for compatible
  multimodal routing.
- Treat each provider's normalized `model_vision_enabled` map as the authority
  for visual input. Missing, false, and removed-model entries disable visual
  input; reject image attachments before projection and omit `view_image` from
  every primary, retry, resumed, and delegated tool registry unless the exact
  selected model is enabled.
- Keep ChatGPT OAuth reasoning effort in the provider/model configuration, not
  in `openagent-protocol` run inputs. Apply the resulting
  `reasoning.effort` additional parameters to every Rig agent construction
  path (ordinary chat, interrupt resume, and structured flash work); never
  project that provider control to other dialects or registered host backends.
- Structured Flash and approval work uses `rig::extractor::ExtractorBuilder`
  with schema-derived typed responses and Rig's `submit` output tool. Do not
  register task-specific capture tools, stop the stream through a capture hook,
  or accept free-form JSON text as an alternate output path. Prompts must name
  `submit` when they name the output function. Response structs deny unknown
  fields so their generated schemas and typed decoding reject invented keys.
  Keep nullable fields optional or null in task instructions; array defaults
  are arrays, never empty objects. Hook weekdays are an array of day strings.
- Disable the extractor's inner retries; the shared Flash request queue owns
  configured per-model attempts, delays, and fallback ordering. Run the task's
  semantic validator after extraction and retry invalid results through that
  same queue. Benchmark compaction additionally validates its per-case summary
  token budget. Preserve model-backend scoping and reasoning parameters.
  Extraction uses `CompletionModel::completion`; registered backends must
  implement that path as well as the streaming path used by ordinary Chat.
- Structured task traces retain stable task identities independently of the
  common `submit` function, and record its response schema. Classify no-data,
  decoding, semantic validation, and request failures separately in logs.

## Compaction

Provider usage, diagnostic calibration, window headroom and validated summary
budgets follow [context budgets](references/context-budget.md).

- The global context-compaction trigger defaults to 200,000 provider-reported context tokens.
  Preserve an explicit user-configured global threshold, and let a per-model
  threshold override it for that model.
- Estimate inline images with one bounded per-image token allowance. Exclude
  Base64 payload characters from the text heuristic so image encoding size
  cannot trigger compaction by itself; continue counting the surrounding
  message structure and all textual content normally.
- Compaction summaries are concise continuation briefs with four ordered
  sections: current progress, key decisions, constraints and user preferences,
  and next steps. Preserve operationally relevant exact details, connect active
  goals and decisions to recent concrete implementation or verification, merge
  duplicates, and omit obsolete or merely chronological transcript detail.
- A new compaction boundary is one tagged user message containing the compacted
  context and a final untrusted recent checkpoint timeline. In-flight recovery
  includes the still-active prompt before that timeline; completed replies and
  explicit /compact use summary-only boundaries without replaying answered input.
  The timeline retains the configured number of newest
  user-text, tool-call, and assistant-text events, defaults to five, and excludes
  tool results, reasoning, UI-only records, and earlier compaction boundaries.
  Bound oversized individual event fields with an explicit truncation marker so
  supplemental raw context cannot consume the summary budget.
  Keep the current system prompt exclusively in the provider preamble; never
  persist a new compaction system message. Continue reading legacy `system
summary + tagged user replay` boundaries without emitting that shape again.
- The combined boundary is a new application message with its own UUID.
  Preserve the replay's attachment references; never replace or deduplicate the
  original user message.
- User submission does not evaluate automatic compaction thresholds. After a
  completed final response exceeds the provider usage threshold, preserve the
  response and append the summary boundary without generating another reply.
- For in-flight compaction, first persist every observed stream item, then
  append and persist boundary + replay under the snapshot update lock before
  projecting the next request.
- Treat the newest compacted recovery snapshot as an immutable prefix. Append
  only response messages after its exact request boundary.
- Do not immediately recompact a fresh boundary merely because its summary is
  large; require new post-boundary user input or tool-result context.
- Generate automatic, forced and context-limit recovery summaries with the configured
  Flash model through Rig typed extraction and its `submit` output function. Use
  the shared Flash retry/fallback queue and validate the summary budget inside
  each attempt. Persist only the tagged compaction boundary in the transcript;
  structured-task traces stay in Inspector. Failed or cancelled extraction leaves
  the original checkpoint projection unchanged.
- Fail projection when a legacy system boundary is not immediately followed by
  its textual replay. A new inline user boundary is itself the replay; never
  select a protocol ToolResult as a compaction prompt.

## Interrupts, approvals, and branches

- Keep stream pause as transient per-turn control backed by Rig's
  `PauseControl`; gate polling of the canonical multi-turn stream instead of
  dropping chunks or changing durable snapshots. Cancellation must release a
  paused stream immediately, and every new or resumed turn starts unpaused.
- Keep automatic approval-model waits under the active turn's cancellation
  signal. Stop must release a pending approval classifier without waiting for
  its provider request or retry delay to finish. Approval modes must remain
  limited to manual, automatic, and off; filesystem or network confinement is
  represented only by `permission_profile`.
- In automatic mode, classify all tool calls from one accepted model turn in a
  single structured Flash request and key every result by the durable provider
  tool-call ID. Require an exact, duplicate-free result set; any classifier
  failure or ID mismatch must fail closed to manual review for every unresolved
  call. Preserve the provider-to-internal call-ID mapping for both full streamed
  calls and delta-assembled calls before
  Rig invokes per-tool hooks; otherwise a valid batch result can miss its cache
  key and silently regress to per-tool classification. Single remaining calls
  keep the single-decision path, and manual/off modes never invoke the batch
  classifier.
- Match every pending `ToolCall` to its `ToolResult`; do not assume only the
  final call is unresolved. Keep the phase interrupted until none remain.
- Remove synthetic interrupt results. Append the real answer/approval/denial
  result before the resumed provider projection.
- Before accepting a new user turn from an interrupted tip, append durable
  denials for all unmatched calls.
- Serialize resumes per conversation. Advance one selected checkpoint chain,
  reject stale request IDs, and persist the new branch tip before emitting its
  result or starting another provider request.
- Scope the MCP connection-registry guard to tool-server composition. Release
  it before executing an approved tool or polling the resumed model stream:
  tool callbacks and streamed tool UI lookup can re-enter that registry, and
  ordinary conversations also need it to compose their tools. Cover a second
  tool call after approval and another conversation during a pending resume.
- Resume from the explicit frontend branch head, otherwise from the durable
  active tip; never choose by global checkpoint creation time.
- Messaging channels must derive `ask_user` and approval state from the selected
  branch-head checkpoint, bind the reply to the owning peer and conversation,
  and resume it in the selected workspace process with the original model
  binding. Never persist a second pending-interrupt authority in adapter state.
- Editing a historical user message branches from the parent of the first
  checkpoint on the selected recovery path containing that message ID.
  `forked_from_checkpoint_id` must not already contain
  `forked_from_message_id`. Carry the selected branch-head checkpoint in the
  fork request and use that explicit source for ancestry validation and parent
  branch selection; do not re-read the independently mutable global active tip
  to infer which path the user edited. Validate both message ancestry and its
  parent against the same renderable checkpoint projection sent to clients;
  never reintroduce collapsed recovery-node parents from raw checkpoint rows
  while checking a client-selected fork point.

## Filesystem authorization

- Route every model-facing built-in path through the runtime workspace
  authorization gateway before reading, listing, searching, creating, editing,
  or presenting a file. Do not duplicate path-containment logic in individual
  tools or transport adapters.
- Treat approval policy and permissions as independent inputs. Approval decides
  whether a call may run; `Config.permission_profile` decides which filesystem
  and network capabilities it receives. Never infer file access from the
  approval mode.
- Under a managed profile, require an active, canonicalizable workspace and
  fail closed when it cannot be established. Canonicalize existing targets;
  for new targets, canonicalize the nearest existing ancestor before restoring
  the missing suffix so `..` and existing symlink ancestors cannot escape.
- Resolve managed entries using most-specific-path precedence. For equally
  specific entries, `deny` wins over `write`, and `write` wins over `read`;
  write permission includes read permission. No matching entry means deny.
- Keep the built-in workspace profile layered like Codex: the host root that
  contains the workspace is readable, the active workspace is writable, and
  narrower protected or configured paths can reduce access again. This lets
  native commands load host runtimes without granting writes outside the
  workspace.
- Treat `.git`, `.agents`, and `.codex` immediately beneath every managed
  writable root as implicit read-only carve-outs. A more-specific explicit
  write entry may reopen only the subtree it names. Apply this compiled policy
  to both in-process file tools and every native process backend so a terminal
  cannot rewrite repository history or future agent instructions merely from a
  broad workspace grant.
- Sanitize platform loader and shell-startup environment variables on the
  outer native sandbox command. Variables such as `LD_PRELOAD`, `LD_AUDIT`,
  `DYLD_INSERT_LIBRARIES`, `BASH_ENV`, and `ENV` must not load code from a
  managed writable root before the OS boundary is active.
- Approval decides whether one exact tool call may execute. It must never widen
  the filesystem roots available to an in-process file tool. A write outside
  the active workspace remains denied after approval under the built-in
  workspace profile.
- `external` delegates confinement to the embedding host and `disabled`
  explicitly requests ambient access. Keep both distinct from trusted
  application file operations and from managed terminal process isolation. A
  new OS or transport path must declare which boundary owns it instead of
  inheriting ambient access.
- Route every foreground, background, resumed-approval, and delegated-role
  terminal launch through the same optional `ProcessSandbox` registered on
  `RuntimeBuilder`. Resolve managed filesystem rules to canonical host paths
  before calling the backend, validate its filesystem and restricted-network
  capabilities, and fail before spawn if a registered backend cannot enforce
  the request. An approval must never relax the process policy. A package
  cannot widen its own grant either: resolve every Agent Plugin process through
  `plugin_process_policy`, which inherits the session entries and adds exactly
  the plugin's own data root as writable with `TMPDIR`/`TEMP`/`TMP` redirected
  inside it, and downgrades an inherited workspace write to read when no
  workspace is active so a policy anchored on a package keeps it immutable.
  Stamp the plugin identity at package load and resolve the policy at the
  launch, where the current session profile and active workspace are known; the
  identity is `serde(skip)` on `McpServerConfig` so persisted configuration can
  never stand in for a package walk. Prepare every confined plugin process
  through `ManagedPluginProcess::confine_command`, which applies the plugin's
  process environment to the command, creates the scratch root, and lets the
  registered backend fail closed on a profile it cannot enforce; callers must
  apply their platform creation flags afterwards because the backend replaces
  the command. The environment has to be applied while the command is still the
  caller's, before the backend sees it: every backend reads the child's
  environment from the command it is handed — the Windows one serializes it into
  the wrapper invocation — so a value applied to the prepared command instead
  never reaches the child at all. That ordering is security-relevant rather than
  cosmetic, because it leaves the child with the host's environment: its
  credentials, and the host temp directory that the profile's `Tmpdir` write
  grant resolves from, which would make the whole host temp tree a writable root
  for a package. The redirect is therefore part of the confinement, not an extra
  grant, and `<PLUGIN_DATA>/tmp` is the only temp root a confined plugin child
  has; a boundary fixture that lets a plugin child write outside must put its
  escape targets outside the plugin data root, not merely outside the host temp
  directory. A plugin-owned stdio server without an identity fails closed rather
  than spawning unconfined, and an unenforceable profile must be reported against
  the plugin instead of letting a connection disappear. A confined child must not
  inherit the host process's credentials: remove credential-shaped names
  (`*_API_KEY`, `*_ACCESS_KEY`, `*_API_TOKEN`, `*_ACCESS_TOKEN`,
  `*_SECRET_KEY`, the GitHub/AWS token names, and the whole `OPENAI_`,
  `ANTHROPIC_`, and `OPENAGENT_` namespaces except `OPENAGENT_HOME`) with a
  per-key `env_remove`, keeping `PLUGIN_ROOT`, `PLUGIN_DATA`, `OPENAGENT_HOME`,
  `PATH`, `HOME`, and proxy settings so interpreters and package managers still
  run. The removal must be per key rather than `env_clear()`, which the Windows
  command snapshot ignores because it starts from the ambient environment. A
  value the package declared itself is not a host credential and must survive,
  and user-authored MCP entries plus an explicitly host-authorized plugin may
  use the host environment by user choice. This bounds inherited secrets, not reachable
  ones: a managed profile still grants host-root read by user choice, so a
  credential store on disk stays readable. A package `capabilities` declaration
  is a signal and never an input to the resolution: attach it to the identity
  with `with_declared_capabilities`, and let `confine_command` report a declared
  `network` capability that the resolved tier restricts while the tier itself
  stays exactly what the session chose. The report belongs on the process side
  because the profile is a launch-time fact — no load-time diagnostic can say
  whether a declaration was honoured, and an exempt process never has a tier to
  contradict. Carry the same resolved
  policy on the trusted launches a spawn site consumes — plugin-owned
  `McpServerConfig` entries, `InstalledPluginCommand`, and
  `AgentPluginDaemonLaunch` — so a consumer cannot obtain executable package
  content without the policy that governs it; the carriers are not part of the
  serialized launch shape. A plugin command itself is confined by that carrier
  (and therefore still requires an active workspace, because a managed policy
  anchors on one), while user hook commands and automation hooks keep inheriting
  the session profile. A plugin may declare `desktop-control`, `host-access`, or
  `computer-use` to request the real computer environment. The Runtime keeps
  that request separate from authorization: only the user's persisted
  per-plugin host-access grant resolves the plugin to `Unmanaged`, with a
  recorded reason naming the explicit user authorization. Without that grant,
  Cua Driver and every other plugin use the standard managed policy. A
  plugin's executable is resolved from its installed package when
  MCP servers are mounted, so its stored `command` is replaced before any spawn
  and a bare token that only resolved because a host prepended its own directory
  to `PATH` no longer decides which file runs. Resolution reads the same package
  snapshot the package's own servers are merged from and reuses the daemon
  path's canonicalize-and-contain rules, so a reserved client cannot start
  anything outside its package. The daemon launch descriptor carries the
  launcher's own arguments apart from the arguments the package declared for the
  daemon, so a host that starts the same package for a different subcommand —
  stopping the daemon it started — takes the resolved interpreter prefix from
  the kernel instead of re-deriving it from a file extension it no longer sees. An entry whose package, launcher, or daemon
  declaration is missing is disabled with a named `tracing::error!` instead of
  being started, and the settings probe applies the identical substitution so a
  manual test cannot disagree with the mount. The package's writable root is
  exported to that child as `PLUGIN_DATA`, because a launcher that has to fetch
  the program it runs must not write into the package it was loaded from. Product
  bootstrap registers `NativeProcessSandbox` on every supported platform. Linux
  requires a trusted `bwrap` outside writable roots and uses a network namespace
  for restricted profiles; macOS uses the fixed `/usr/bin/sandbox-exec` path and
  a deny-by-default Seatbelt policy. Managed macOS commands must not inherit
  shell startup hooks or dynamic-loader injection variables, and their `TMPDIR`
  must remain inside an allowed scratch root. Keep both `/System/Cryptexes`
  runtime roots and the macOS 26 Preboot system volume readable and
  executable-mappable so dyld can follow versioned layouts and load its shared
  cache. Permit a read-only handle to `/` and metadata-only traversal below it
  for dyld and realpath, while keeping content reads constrained to explicit
  system and permission roots.
  Missing platform executables fail before spawn. Linux converts the canonical
  policy to the immutable Codex Linux helper and self-invokes the product binary
  with `argv[0] = codex-linux-sandbox` before Tokio starts. Preserve Codex's
  `PR_SET_NO_NEW_PRIVS`, seccomp, Bubblewrap namespace, fresh `/proc`, protected
  subtree, system-Bubblewrap preference, hash-verified bundled fallback, and
  WSL1 rejection semantics. Product packaging must place the matching `bwrap`
  under `codex-resources` and set `CODEX_BWRAP_SHA256` to its post-strip digest
  for release compilation; WSL2 follows the ordinary Linux path. Windows
  converts the same canonical policy to the Codex wrapper pinned by immutable
  source revision. The product executable must dispatch its hidden wrapper
  mode before starting Tokio or Tauri. The backend uses capability SIDs, ACL
  overlays, inherited stdio, and a kill-on-close Job Object. Compile narrower
  read-only carve-outs inside writable roots to deny-write ACL overrides;
  reject policy shapes the restricted-token backend cannot represent without
  weakening them. Match Codex's workspace-write profile by granting the
  `TEMP`/`TMP` special target whenever a managed policy has a writable root, so
  runtimes can initialize under the offline account before executing the
  command. Keep global skill code read-only and executable; do not grant its
  directory write access for tool runtime state. Redirect Playwright CLI daemon
  state to the sandbox scratch root unless the caller explicitly selected a
  directory, so global browser skills cannot require writes to the user's cache
  or poison sessions used outside the sandbox. That scratch root is the
  command's own `TMPDIR`/`TEMP`/`TMP` when it declares one, because a caller
  that redirected the command's temporary directory also changed which root the
  profile grants write access to; a confined plugin child is exactly that case,
  and the host temp directory is not one of its writable roots. Network-enabled
  profiles use the non-elevated restricted-token path, which installs no accounts
  and raises no prompt.
  Restricted-network profiles must use Codex's elevated offline-account
  path, whose first launch provisions the account and installs persistent WFP
  filters after UAC consent. A plugin process must never be that first launch:
  `ProcessSandbox::pending_provisioning` answers whether a backend would have to
  provision under a network tier, and `ManagedPluginProcess::confine_command`
  asks it before it creates the scratch root or calls the backend, so an
  unprovisioned backend fails closed with a diagnostic that names the plugin and
  the ordinary agent command that may complete the setup. The ordinary terminal
  path deliberately does not consult it, because a user-initiated command is
  where asking for elevation is acceptable; keep that asymmetry, and never
  resolve an unready backend by retrying the command through the non-elevated or
  ambient path. The Windows answer reads Codex's own readiness marker for the
  same `--codex-home` the launch passes, which makes it authoritative for the
  state it covers rather than a proxy for it. It is coarse: the pinned revision
  does not compare the proxy settings the offline account's filters depend on,
  so a marker left by a previous proxy configuration still reads as provisioned.
  The gate narrows that window instead of closing it, which is why an unready
  backend is reported and never retried through an unconfined path. Product packaging must place the matching
  `codex-windows-sandbox-setup.exe` and `codex-command-runner.exe` beside the
  product executable or under its `codex-resources` directory. Missing helpers,
  declined elevation, stale setup state, or runner startup failure must fail the
  command; never retry it through the non-elevated or ambient path. Preserve
  Codex's secure private-desktop default for every Windows backend rather than
  inheriting the caller's interactive desktop.
  Before the dedicated Windows wrapper enters Codex setup, qualify a bare
  `USERNAME` as `USERDOMAIN\\USERNAME`. Codex resolves that value to protect its
  setup marker; a bare name can resolve to the computer account when the machine
  and login names coincide, leaving the real caller unable to read the marker.
  Do this only in the pre-runtime wrapper process after the target environment
  is serialized, never by mutating the long-lived product process.
- Keep the authoritative Linux runtime tests backed by an installed Bubblewrap
  executable. SDK CI sets `OPENAGENT_BWRAP_INTEGRATION=1`; they must prove a
  managed command can write its workspace while an adjacent host file remains
  readable but immutable, and that a restricted-network child starts before
  seccomp denies socket creation. Do not replace either real boundary with
  argv-only assertions. Ubuntu 24 CI must disable its
  AppArmor-only restriction on unprivileged user namespaces before running the
  test, while still invoking Bubblewrap as the ordinary runner user. Each
  failure stage must emit exactly one fixed
  `OPENAGENT_LINUX_SANDBOX_DIAGNOSTIC=[a-z-]+` category before any private
  detail so public CI can identify the boundary without exposing commands,
  paths, environment values, or SDK source.
- Keep the macOS Seatbelt runtime test in the dedicated public SDK CI job. It
  must prove the workspace-writable/outside-read-only boundary using the fixed
  system `sandbox-exec`; a cross-compile check is not sufficient evidence.
  Public CI may expose only a generic failure because SDK command output is
  private; reproduce a failure in a private environment when sandboxd or crash
  diagnostics are required.
- Keep the authoritative Windows offline-network runtime test behind
  `OPENAGENT_WINDOWS_WFP_INTEGRATION=1`. The public Windows job must build the
  setup and command-runner executables from the same immutable Codex revision,
  place them where the test server can resolve them, enable every Windows
  Firewall profile, and prove both layers of Codex's offline-account boundary:
  after a parent-process reachability preflight, the user-scoped firewall rule
  blocks the same numeric external HTTPS address without DNS, while the
  persistent WFP DNS filter still blocks loopback TCP port 53 when ordinary
  local binding is explicitly allowed. Windows may exempt all same-host traffic
  from ordinary Firewall evaluation, so neither loopback nor the host's own
  interface address is valid evidence for the broad outbound rule. Run the two
  exact tests sequentially because setup reconciles persistent rules for one
  shared offline account. A nonzero
  wrapper exit without the child-start marker is a setup failure, not evidence
  of network isolation. Public CI may expose only
  the test's fixed `OPENAGENT_WFP_DIAGNOSTIC` category; never publish the
  captured SDK build or child-process output. Keep elevated-runner failures
  separated into fixed request-read, child-spawn, ready-write, pipe-close,
  logon, helper-materialization, setup-refresh, pipe-handshake, and timeout
  categories so CI diagnosis never requires exposing the runner message,
  command, paths, or environment. When stderr is empty, distinguish a missing
  materialized runner from a silent handshake failure using only durable setup
  artifacts; never publish their contents. Emit a fixed child-start stdout
  sentinel before the workspace marker so a launched child with broken write
  ACLs is not misclassified as a runner handshake failure. Keep distinct fixed
  categories for an empty wrapper stderr, an unmatched wrapper error, common
  path/ACL/pipe/logon-session/handle failures, protocol, credential, permission,
  token, capability, wrapper-request errors, and setup artifacts; do not
  collapse those states into a generic handshake code. For private runner
  diagnosis, set `OPENAGENT_WINDOWS_WFP_DIAGNOSTIC_ROOT` to an operator-owned
  directory to preserve a unique state root there and a checkout-local workspace
  root for each boundary invocation; ordinary tests must continue using
  automatically deleted temporary roots.
  Prefix network-test categories with `firewall-` or `wfp-dns-` so the failing
  enforcement layer is unambiguous. Detailed wrapper output and
  `setup_error.json` may be emitted only when the private-only
  `OPENAGENT_WINDOWS_NETWORK_PRIVATE_DIAGNOSTIC` switch is explicit; never set
  that switch in a public-log workflow.
  Windows boundary fixtures that grant the Codex `Tmpdir` special target must
  override `TEMP` and `TMP` to a dedicated fixture directory; protected outside
  files must not live beneath that writable temp root.
  Keep elevated workspace fixtures beneath the checkout rather than
  `RUNNER_TEMP`, whose inherited runner-account-only deny ACEs can override the
  capability allow ACE being tested.
- Reclamation of a sandboxed child is measured, not assumed.
  `rust/openagent-server/tests/windows_sandbox_reclamation.rs` (gated by
  `OPENAGENT_WINDOWS_RECLAMATION_INTEGRATION`, run with `--nocapture`) runs a child that
  never reads stdin against three teardown arms and reports one
  `OPENAGENT_RECLAMATION_DIAGNOSTIC` line per arm; keep it a measurement that
  prints the outcome rather than a test that asserts a chosen one, because the
  pinned stdio bridge turns stdin EOF into `close_stdin()` and keeps waiting for
  the child, so which event reclaims the sandbox tree is empirical at each pin.
  On the restricted-token tier terminating the wrapper reclaims the child while
  closing its stdin does not end the wrapper, so termination — never EOF — is the
  reclamation path a host teardown must use. The elevated tier needs provisioned
  sandbox state and its first launch can raise an elevation prompt, so that arm
  reports `provisioned=false` and is never the launch that provisions; an
  operator who has provisioned a state root names it in
  `OPENAGENT_WINDOWS_RECLAMATION_STATE_ROOT`. Record what an unmeasured tier did
  not show rather than treating it as passing, and treat each arm's leftover
  processes as a measurement hazard: reap every recorded pid before the next arm
  and only ones still running, so a recycled pid is never signalled.
- The plugin confinement boundary is exercised end to end, not inferred from its
  parts. `rust/openagent-server/tests/plugin_process_confinement.rs` loads a
  fixture package whose `mcp.json` starts a Node stdio server, and asserts the
  MCP handshake and `tools/list` complete through the confined pipe while the
  child can write its own data root and neither the package nor an outside
  control file. It is declared with `harness = false` because Windows and Linux
  start a confined process by re-running the spawning executable in a hidden
  wrapper mode, and that mode must be dispatched before an async runtime exists.
  Windows needs no gate — the network-enabled tier is the restricted-token
  backend, which provisions nothing — while Linux and macOS are gated by
  `OPENAGENT_BWRAP_INTEGRATION` and `OPENAGENT_SEATBELT_INTEGRATION`. Judge a
  refused write by what the path holds, not by whether it exists: the outside
  control file is written by the parent first, so an existence check would fail
  on a correct run.
  Run the Windows fixture in the signed-in user's interactive session. The
  pinned backend targets `Winsta0`; Session 0 service execution can fail the
  child before `main` with `0xC0000142`. Rerun the unchanged fixture in the
  interactive session and retain its handshake and write-refusal assertions.

## Attachments and compatibility

- Store attachment bytes in content-addressed `attachment_blobs`. Checkpoint
  content stores blob ID, filename, MIME type, and display kind—never source
  paths or inline bytes.
- Hydrate bytes on load and omit them from checkpoint JSON/IPC payloads.
- Keep attachment previews bounded to image data URLs and short plain-text
  excerpts from the explicit lightweight-text allowlist. PDF remains a supported
  model attachment but must return the generic file preview state; never encode
  PDF bytes into a preview response.
- Keep the legacy path-based rendering fallback only for existing checkpoints
  lacking complete display metadata; do not add new compatibility machinery.

## Persistence evolution

- `conversation_memory.rs` exposes storage types and one database-path handle.
  Its child modules own schema opening/migrations, conversation and branch
  queries, checkpoints and orphan recovery, attachment blobs, task usage,
  suggestions, memories, roles, search, and MCP app state. They implement that
  same handle; never introduce another connection or snapshot authority while
  extracting a domain. Storage regression fixtures live under
  `conversation_memory/tests/` and use the shared fixture helpers.

- Treat the explicit configuration version and SQLite `user_version` as one
  product-startup compatibility boundary. Supported older shapes require an
  explicit migration or normalization path. State outside the declared support
  window must be reported before runtime construction; never silently replace
  it or surface writable defaults. An interactive host may create a fresh
  settings or conversation store only after explicit user consent and a durable
  backup of every affected file; non-interactive hosts must stop.
- The unversioned configuration shape (`config_version = 0`) is inside the
  supported window: normalize it atomically while retaining the original bytes
  as `config.toml.pre-v1.bak`. The current conversation store migrates schema
  versions 1 through 10 to version 11. Version 9 stops creating new
  `chat_group_*` tables because Chat Groups owns that state in its plugin data;
  old tables are retained as inert legacy data and are never dropped.
  Version 10 adds subagent configuration storage. Version 11 shares immutable
  checkpoint content and lossless cold trace payloads; see
  [checkpoint storage](../../../docs/checkpoint-storage.md). The migration backup remains the recovery point
  for every populated upgrade.
- Treat SQLite `user_version` as the schema authority. Upgrade only through an
  explicit version step, and reject databases newer than the running build.
- Make every schema step atomic: schema changes, data backfills, and the version
  update commit in one transaction. Never treat an arbitrary `ALTER TABLE`
  failure as evidence that a column already exists.
- Multiple workspace processes share the database. Wait for the SQLite write
  lock and reread `user_version` after acquiring it so a second opener observes
  a migration completed by the first instead of replaying the same step.
  Configure WAL within the same bounded lock budget; SQLite may return
  `BUSY`/`LOCKED` while changing journal mode without invoking the connection's
  busy handler, so retry only those lock errors before inspecting the schema.
- Before upgrading a populated unversioned or older database, create a
  SQLite-consistent backup that includes committed WAL data. Preserve that
  backup if the migration fails.
- Validate all required tables, columns, indexes, FTS tables, and triggers after
  migration and whenever opening a database already stamped with the current
  version. Storage initialization failure must stop runtime bootstrap rather
  than silently disabling persistence.
- Version serialized checkpoint payloads independently from the SQL schema.
  Continue reading the known unversioned payload, and reject a future payload
  version instead of guessing how to restore it.

## Lifecycle automation

Explicit public message projection follows
[plugin-conversation-observations.md](../../../docs/plugin-conversation-observations.md).
Per-call opt-in projection follows [model observations](../../../docs/plugin-model-observations.md).
Ordinary hooks remain metadata-only; never copy provider or Inspector context
into package events.

For the generic wake tool and process/child conditions, read
[conversation-hooks.md](references/conversation-hooks.md).

- Scheduled chat hooks omit `conv_id` to create a fresh conversation for every
  firing. An explicit target must exist in the current workspace at registration
  and again at execution; paths and unknown IDs are rejected without creating
  checkpoints. Restored definitions remain available for cancellation, including
  invalid old targets, but cannot execute against a missing conversation.
- Existing-conversation scheduled wakes wait for the ordinary run guard before
  resolving the selected durable tip and its branch. They never restore the
  newest checkpoint from another branch or abandon an unresolved interrupt.
  Branchless API conversations continue their selected tip; ambiguous branch
  heads fail explicitly. Child targets retain inherited parent cancellation.
- Scheduled wakes re-enter the owning model backend registry and do not launch
  background Flash agents. A fired reminder is not a new user scheduling request
  and must not recursively create duplicate schedules. Hook detection must never
  use workspace paths as conversation IDs.

- `chat_lifecycle.rs` owns the shared hook, checkpoint writer, and their state.
  Its `chat_lifecycle/` modules separate request seeding, snapshot reduction,
  checkpoint persistence, retry output, compaction, automation, unavailable-tool
  recovery, hook construction, and Rig event callbacks. Each module implements
  the same writer or hook; retain one snapshot cache, update lock, cancellation
  handle, and request sequence per run. Tests share fixtures and are grouped
  under `chat_lifecycle/tests/` by recovery, hooks, retries, snapshots, and
  compaction.

- Portable plugin command execution holds the conversation run guard and
  registers its cancellation handle before awaiting the command process. Pass
  both into the model turn without resetting cancellation so Stop during
  command startup still reaches terminal cancellation and package hooks.

- Stop, Interrupt, and SessionEnd hooks receive the terminal checkpoint phase.
  Materialize the live terminal phase before hooks, then persist their tagged
  messages and flow changes in the same final snapshot. Approval resumes use
  this lifecycle too. Hidden plugin control messages never synthesize user
  denial results for outstanding approvals and never restart a cancelled run.

- Persist user-authored lifecycle rules in `Config.automation_hooks`. Runtime
  commands execute in the active workspace and inherit the managed process
  sandbox, but do not request tool approval again because saving the rule is
  the explicit trust boundary.
- Map `SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PermissionRequest`,
  `PreCompact`, `PostCompact`, `Stop`, and `Interrupt` at the chat command
  boundary, and model/tool events through Rig's `AgentHook`. `SubagentStart`
  and `SubagentStop` remain reserved for the graph/subagent execution boundary.
  Command hooks receive a
  structured JSON event on stdin; successful stdout and direct message actions
  become bounded Agent context. Hook failures are advisory diagnostics and must
  not fail or cancel the chat turn.
- Keep pre-tool context correlated by Rig's internal call id so parallel calls
  cannot exchange messages. An after-model message may continue a tool-free
  run only once; lifecycle automation must never create an unbounded model loop.
- Deliver plugin-owned automation messages through their own durable channel.
  A tagged hook result is persisted once with the audience its plugin declared
  and reaches the model as completion-request context, never as an extra part on
  the tool result that triggered it, so tool results keep their structured
  payload. Untagged plain-text hook output keeps the hook-site behavior.
- Invoke a plugin hook through its resolved executable. A plugin hook
  `command` names a file inside the plugin root, not a shell fragment, so the
  Runtime resolves and rechecks the contained path, then starts its native
  program or extension-selected interpreter with separate argv (Node for
  JavaScript, system Cmd for Windows batch files). Never treat a package path
  as a shell fragment; user-authored shell rules keep shell semantics.
  Normalize Windows verbatim paths before process creation. Tool leases and
  inherited development-runner policy are owned by
  `docs/plugin-mcp-tool-modes.md`.

## Verification

Long conversation, compaction and cache performance simulations follow
[conversation performance](../../../docs/conversation-performance.md). Keep
synthetic software load results separate from actual model cache hit rates.

The experimental model/effect fault recorder, Runtime incident CLI and replay
adapters are withdrawn. Their complete design and unfinished implementation
remain on the local `archive/fault-replay-20261010` branch. Ordinary model IO,
approval resumes, scheduled tools and retries execute directly through the
canonical Runtime paths. Existing diagnostic traces and user data remain intact;
withdrawal does not migrate or remove recordings or databases.

Run the smallest relevant Rust/tests first. Then use the
`inspect-conversation-checkpoints` skill on an affected conversation. If the
debug API is running, also run `renderability <conv-id>` and report its
warnings/errors.
For persistence changes, include fixtures for every supported legacy schema,
fresh creation, migration rollback, backup creation, and rejection of future
SQL and checkpoint payload versions.
