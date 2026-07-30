use super::*;
use openagent_runtime::{ResumeInterruptRequest, SubmitInterruptResponseRequest};

pub(super) async fn submit_interrupt_response_impl(
    state: &AppState,
    request: SubmitInterruptResponseRequest,
) -> Result<(), String> {
    let SubmitInterruptResponseRequest {
        interrupt_id,
        response,
    } = request;
    let mut channels = state.interrupt_channels.lock().await;
    if let Some(tx) = channels.remove(&interrupt_id) {
        tx.send(response)
            .map_err(|_| "Interrupt channel closed".to_string())?;
        Ok(())
    } else {
        Err(format!("Unknown interrupt_id: {}", interrupt_id))
    }
}

#[tracing::instrument(name = "chat_run", skip_all, fields(
    conv_id = %request.conv_id,
    chat.run.kind = "interrupt",
    session.id = tracing::field::Empty,
    gen_ai.request.model = tracing::field::Empty,
    gen_ai.system = tracing::field::Empty,
    gen_ai.tools = tracing::field::Empty,
    gen_ai.prompt = tracing::field::Empty,
    gen_ai.completion = tracing::field::Empty,
))]
pub(super) async fn resume_interrupted_chat_impl(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    request: ResumeInterruptRequest,
) -> Result<(), String> {
    let ResumeInterruptRequest {
        conv_id,
        interrupt_id,
        response,
        branch_id,
        assistant_message_id,
    } = request;
    // Batched tool calls can expose several approval cards at once. Serialize
    // their resume commands so every caller observes the checkpoint produced
    // by the preceding approval instead of forking siblings from one stale tip.
    let _resume_guard = state.conversation_run_locks.acquire(&conv_id).await;

    let (config, workspace) = {
        let c = state.config.lock().await.clone();
        let w = state.current_workspace.lock().await.clone();
        (c, w)
    };
    let provider_roles = load_provider_role_references(&state, workspace.as_deref()).await;
    let chat_agent = selected_chat_agent(&config, None)?;
    let context_compaction_threshold = selected_chat_compaction_threshold(&config, None);
    if chat_agent.api_key.is_empty() {
        return Err(t(runtime.as_ref(), "api_key_not_configured"));
    }
    let sid = {
        let mut sids = state.session_ids.lock().await;
        let sid = sids
            .entry(conv_id.clone())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        tracing::Span::current().record("session.id", sid.as_str());
        sid
    };

    let (parent_checkpoint_id, checkpoint_data) = {
        let mem = state.conversation_memory.lock().await;
        let cm = mem
            .as_ref()
            .ok_or_else(|| "Conversation memory is not initialised".to_string())?;
        cm.get_interrupt_resume_checkpoint(conv_id.clone(), branch_id.clone())
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Selected branch has no checkpoint to resume".to_string())?
    };

    // Older webviews and the development API do not send a branch id. Resolve
    // that compatibility path from the interrupted checkpoint before advancing
    // the resumed turn, rather than silently leaving its branch head behind.
    let branch_id = if branch_id.is_some() {
        branch_id
    } else {
        let mem = state.conversation_memory.lock().await;
        mem.as_ref()
            .ok_or_else(|| "Conversation memory is not initialised".to_string())?
            .get_branches(conv_id.clone())
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|branch| {
                branch.head_checkpoint_id.as_deref()
                    == Some(parent_checkpoint_id.checkpoint_id.as_str())
            })
            .map(|branch| branch.id)
    };

    if checkpoint_data.phase != Some(CheckpointPhase::Interrupted) {
        return Err("Selected branch checkpoint is not interrupted".to_string());
    }

    let history = messages_from_checkpoint(&checkpoint_data.messages);
    let pending_calls = unresolved_tool_calls(&history);
    // Persisted approval UI uses the tool call id as its request id. Never let
    // a stale/double-clicked approval fall through to a different pending call.
    // Only ask_user uses a generated request id and needs the legacy fallback.
    let tool_call = pending_interrupt_call(&pending_calls, &interrupt_id).ok_or_else(|| {
        format!("Interrupted checkpoint has no pending tool call for request {interrupt_id}")
    })?;

    // An approval resolves the pending tool call itself. The model sees the
    // actual output (or denial), never the raw form response, and does not need
    // to repeat the call.
    let mut resolved_tool_output = response.clone();
    if matches!(tool_call.name.as_str(), "terminal_exec" | "terminal_start") {
        let approved = serde_json::from_str::<serde_json::Value>(&response)
            .ok()
            .and_then(|v| v.get("values")?.get("approved")?.as_bool())
            .unwrap_or(false);
        resolved_tool_output = if approved {
            let args = &tool_call.arguments;
            let command = args.get("command").and_then(|v| v.as_str());
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let shell = args.get("shell").and_then(|v| v.as_str());
            if let Some(command) = command {
                let key = crate::terminal::approval_key_for_conversation(
                    &conv_id,
                    &tool_call.name,
                    command,
                    cwd,
                    shell,
                );
                state.terminal_approval_grants.lock().await.insert(key);
            }
            match crate::tools::ACTIVE_CONV_ID
                .scope(
                    conv_id.clone(),
                    crate::terminal::execute_approved_terminal_call(
                        &tool_call.name,
                        tool_call.arguments.clone(),
                        state.config.clone(),
                        state.current_workspace.clone(),
                        state.terminal_sessions.clone(),
                        state.runtime_handle.clone(),
                        state.terminal_approval_grants.clone(),
                    ),
                )
                .await
            {
                Ok(output) => output,
                Err(error) => format!("Terminal tool failed: {error}"),
            }
        } else {
            "Terminal command denied by the user; it was not executed.".to_string()
        };
    } else if tool_call.name != "ask_user" {
        let approved = serde_json::from_str::<serde_json::Value>(&response)
            .ok()
            .and_then(|v| v.get("values")?.get("approved")?.as_bool())
            .unwrap_or(false);
        resolved_tool_output = if approved {
            let args = serde_json::to_string(&tool_call.arguments)
                .map_err(|error| format!("Failed to serialize approved tool arguments: {error}"))?;
            let tool_server = state.tool_server.lock().await.clone();
            match crate::tools::ACTIVE_CONV_ID
                .scope(
                    conv_id.clone(),
                    crate::tools::APPROVED_TOOL_CALL
                        .scope(true, tool_server.call_tool(&tool_call.name, &args)),
                )
                .await
            {
                Ok(output) => output.to_string(),
                Err(error) => format!("Approved tool call failed: {error}"),
            }
        } else {
            format!(
                "Tool '{}' was denied by the user; it was not executed.",
                tool_call.name
            )
        };
    }

    let prompt_message = tool_result_message(&tool_call, resolved_tool_output.clone());

    // A provider may have emitted several tool calls in one assistant message.
    // Resolve exactly the call the user selected, persist its result, and leave
    // the remaining calls interrupted. Sending the model a new completion with
    // any of them dangling violates both provider tool-use protocols.
    let remaining_calls = pending_calls
        .iter()
        .filter(|call| call.id != tool_call.id)
        .cloned()
        .collect::<Vec<_>>();
    if !remaining_calls.is_empty() {
        let mut checkpoint_payload = checkpoint_data.clone();
        append_serializable_message(
            &mut checkpoint_payload.messages,
            to_serializable(&prompt_message),
        );
        checkpoint_payload.phase = Some(CheckpointPhase::Interrupted);
        let checkpoint_id = uuid::Uuid::new_v4().to_string();
        let step = checkpoint_payload
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count() as i64;
        let metadata_json = serde_json::to_string(&CheckpointMetadataFields {
            step,
            ..Default::default()
        })
        .unwrap_or_default();
        {
            let mem = state.conversation_memory.lock().await;
            if let Some(cm) = mem.as_ref() {
                cm.create_checkpoint(
                    conv_id.clone(),
                    checkpoint_id.clone(),
                    Some(parent_checkpoint_id.checkpoint_id.clone()),
                    metadata_json,
                    &checkpoint_payload,
                )
                .await
                .map_err(|error| error.to_string())?;
                if let Some(branch_id) = branch_id.as_ref() {
                    cm.set_branch_head(branch_id.clone(), checkpoint_id.clone())
                        .await
                        .map_err(|error| error.to_string())?;
                }
                // Each approval can advance an interrupted turn. Keep the
                // selected durable tip on that recovery checkpoint so the
                // next approval and the frontend render the same snapshot.
                cm.set_active_branch_tip(conv_id.clone(), checkpoint_id.clone())
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        state.conversation_histories.lock().await.insert(
            conv_id.clone(),
            checkpoint_agent_messages(&checkpoint_payload.messages),
        );
        state
            .conversation_snapshots
            .lock()
            .await
            .insert(conv_id.clone(), checkpoint_payload);
        // Only acknowledge the approved tool after its complete snapshot and
        // selected branch tip are durable. The tool id lets the frontend update
        // the exact card without relying on optimistic local ordering.
        if tool_call.name != "ask_user" {
            state
                .events
                .emit(
                    "chat-tool-result",
                    serde_json::json!({
                        "conv_id": conv_id,
                        "tool_use_id": tool_call.id,
                        "result": resolved_tool_output
                    }),
                )
                .ok();
        }
        let next = remaining_calls.last().expect("non-empty remaining calls");
        let next_request = if next.name == "ask_user" {
            serde_json::from_value::<AskUserArgs>(next.arguments.clone())
                .ok()
                .map(|args| AskUserRequestPayload {
                    request_id: next.id.clone(),
                    conv_id: Some(conv_id.clone()),
                    kind: Some("ask_user".to_string()),
                    title: args.title,
                    description: args.description,
                    fields: args.fields,
                    submit_label: args.submit_label,
                    cancel_label: args.cancel_label,
                })
        } else {
            Some(AskUserRequestPayload {
                request_id: next.id.clone(),
                conv_id: Some(conv_id.clone()),
                kind: Some("tool_approval".to_string()),
                title: Some("Approve tool call".to_string()),
                description: Some(format!(
                    "Review the exact tool call before allowing it:\n\n{}\n{}",
                    next.name, next.arguments
                )),
                fields: vec![crate::tools::AskUserField::Confirm {
                    name: "approved".to_string(),
                    label: "Approve this tool call once".to_string(),
                    default: Some(false),
                }],
                submit_label: Some("Approve and continue".to_string()),
                cancel_label: Some("Deny".to_string()),
            })
        };
        state
            .events
            .emit(
                "chat-checkpoint",
                serde_json::json!({
                    "conv_id": conv_id,
                    "checkpoint_id": checkpoint_id,
                    "metadata": { "step": step, "tools_used": [] },
                    "file_change_ids": []
                }),
            )
            .ok();
        if let Some(request) = next_request {
            state.events.emit("chat-user-input-request", &request).ok();
        }
        state
            .events
            .emit(
                "chat-interrupted",
                serde_json::json!({
                    "conv_id": conv_id,
                    "request_id": next.id,
                    "kind": if next.name == "ask_user" { "ask_user" } else { "tool_approval" }
                }),
            )
            .ok();
        return Ok(());
    }

    // Every approval is durable before the next request. Once the final call
    // has been approved, Rig receives all results from that tool-call batch as
    // one prompt; the same result messages must not also remain in history.
    let mut approval_checkpoint_payload = checkpoint_data.clone();
    append_serializable_message(
        &mut approval_checkpoint_payload.messages,
        to_serializable(&prompt_message),
    );
    approval_checkpoint_payload.phase = Some(CheckpointPhase::BeforeCompletion);
    let (provider_history, prompt_message) = request_for_provider_from_checkpoint_with_roles(
        &approval_checkpoint_payload.messages,
        &provider_roles,
    )
    .ok_or_else(|| "Resolved checkpoint did not produce a provider request".to_string())?;

    let conversation_recall_enabled = {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            cm.get_conversation(conv_id.clone())
                .await
                .ok()
                .flatten()
                .and_then(|meta| meta.compacted_from_conv_id)
                .is_some()
        } else {
            false
        }
    };
    // An interrupted first turn has a root checkpoint.  Generate its title only
    // once the user has answered and that turn has completed successfully.
    // Compaction-derived conversations inherit their source title instead.
    let should_generate_initial_title =
        parent_checkpoint_id.parent_checkpoint_id.is_none() && !conversation_recall_enabled;

    // The final approval in a batch must be durable before the provider is
    // resumed or the frontend is told that the tool completed. This recovery
    // node also becomes the immutable parent for cancellation/failure paths.
    let approval_checkpoint_id = uuid::Uuid::new_v4().to_string();
    let approval_step = approval_checkpoint_payload
        .messages
        .iter()
        .filter(|message| message.role == "user")
        .count() as i64;
    let approval_metadata = serde_json::to_string(&CheckpointMetadataFields {
        step: approval_step,
        ..Default::default()
    })
    .unwrap_or_default();
    {
        let mem = state.conversation_memory.lock().await;
        let cm = mem
            .as_ref()
            .ok_or_else(|| "Conversation memory is not initialised".to_string())?;
        cm.create_checkpoint(
            conv_id.clone(),
            approval_checkpoint_id.clone(),
            Some(parent_checkpoint_id.checkpoint_id.clone()),
            approval_metadata,
            &approval_checkpoint_payload,
        )
        .await
        .map_err(|error| error.to_string())?;
        if let Some(branch_id) = branch_id.as_ref() {
            cm.set_branch_head(branch_id.clone(), approval_checkpoint_id.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        cm.set_active_branch_tip(conv_id.clone(), approval_checkpoint_id.clone())
            .await
            .map_err(|error| error.to_string())?;
    }
    state.conversation_histories.lock().await.insert(
        conv_id.clone(),
        checkpoint_agent_messages(&approval_checkpoint_payload.messages),
    );
    state
        .conversation_snapshots
        .lock()
        .await
        .insert(conv_id.clone(), approval_checkpoint_payload.clone());
    state
        .events
        .emit(
            "chat-checkpoint",
            serde_json::json!({
                "conv_id": conv_id,
                "checkpoint_id": approval_checkpoint_id,
                "metadata": { "step": approval_step, "tools_used": [] },
                "file_change_ids": approval_checkpoint_payload.file_change_ids
            }),
        )
        .ok();
    if tool_call.name != "ask_user" {
        state
            .events
            .emit(
                "chat-tool-result",
                serde_json::json!({
                    "conv_id": conv_id,
                    "tool_use_id": tool_call.id,
                    "result": resolved_tool_output
                }),
            )
            .ok();
    }

    let cancel_flag = {
        let mut flags = state.cancel_flags.lock().await;
        let flag = flags
            .entry(conv_id.clone())
            .or_insert_with(|| Arc::new(crate::state::ChatCancellation::new()));
        flag.reset();
        flag.clone()
    };
    let active_role = load_conversation_role(&state, &conv_id).await;
    let system_prompt = build_system_prompt(
        workspace.as_deref(),
        &[],
        &config,
        conversation_recall_enabled,
        Some(cancel_flag.clone()),
        active_role.as_ref(),
    )
    .await;
    {
        let span = tracing::Span::current();
        span.record("gen_ai.request.model", chat_agent.model.as_str());
        span.record("gen_ai.system", system_prompt.as_str());
        span.record("gen_ai.prompt", response.as_str());
    }
    let tool_server_handle = if conversation_recall_enabled {
        state.recall_tool_server.lock().await.clone()
    } else {
        state.tool_server.lock().await.clone()
    };
    let prompt_checkpoint_writer = crate::chat_lifecycle::PromptCheckpointWriter::new(
        state.conversation_memory.clone(),
        state.conversation_histories.clone(),
        state.conversation_snapshots.clone(),
        conv_id.clone(),
        Some(approval_checkpoint_id.clone()),
        Vec::new(),
    )
    .with_branch_id(branch_id.clone())
    .with_assistant_message_id(Some(assistant_message_id.clone()))
    .with_provider_roles(provider_roles.clone());
    prompt_checkpoint_writer.adopt_existing_snapshot().await;
    let chat_lifecycle_hook = crate::chat_lifecycle::ChatLifecycleHook::new(
        state.config.clone(),
        state.current_workspace.clone(),
        state.runtime_handle.clone(),
        state.events.clone(),
        conv_id.clone(),
        Some(prompt_checkpoint_writer.clone()),
        false,
        context_compaction_threshold,
        cancel_flag.clone(),
    );
    let tool_defs = tool_server_handle
        .get_tool_defs(None)
        .await
        .unwrap_or_default();
    let available_tools = serde_json::to_string_pretty(&tool_defs).unwrap_or_else(|_| "[]".into());
    {
        let span = tracing::Span::current();
        let names = tool_defs
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        span.record("gen_ai.tools", names.as_str());
    }
    let checkpoint_id = uuid::Uuid::new_v4().to_string();
    let mut snapshot_q: VecDeque<Option<(String, Option<String>, String)>> = VecDeque::new();
    let mut pending_fc: Vec<FileChange> = Vec::new();
    let mut tools_used: Vec<String> = Vec::new();
    let request_trace = serde_json::to_string_pretty(&serde_json::json!({
        "run_kind": "interrupt",
        "messages": provider_history
            .iter()
            .map(to_serializable)
            .chain(std::iter::once(to_serializable(&prompt_message)))
            .collect::<Vec<_>>(),
    }))
    .unwrap_or_else(|_| response.clone());
    let request_trace_id = persist_chat_request_trace(
        &conv_id,
        &sid,
        &checkpoint_id,
        &chat_agent.model,
        &system_prompt,
        &available_tools,
        request_trace,
        now_secs(),
    )
    .await;

    let (
        full_response,
        was_cancelled,
        runtime_was_compacted,
        _runtime_compacted_history,
        stream_error,
        interrupt,
        _stream_items,
        _usage,
    ) = crate::tools::ACTIVE_CONV_ID
        .scope(
            conv_id.clone(),
            crate::tools::ACTIVE_CHECKPOINT_WRITER.scope(prompt_checkpoint_writer.clone(), async {
                match chat_agent.provider.as_str() {
                    "openai" => {
                        let client = make_openai_client(&chat_agent.api_key, &chat_agent.base_url)?;
                        let agent = client
                            .agent(chat_agent.model.as_str())
                            .preamble(system_prompt.as_str())
                            .add_hook(chat_lifecycle_hook.clone())
                            .tool_server_handle(tool_server_handle)
                            .build();
                        stream_chat_agent_tracked!(
                            runtime.as_ref(),
                            &conv_id,
                            agent,
                            prompt_message.clone(),
                            response.as_str(),
                            provider_history.iter().cloned(),
                            cancel_flag,
                            snapshot_q,
                            pending_fc,
                            tools_used,
                            &checkpoint_id,
                            config::configured_agent_max_turns(&config),
                            &config,
                            &chat_agent,
                            &system_prompt,
                            context_compaction_threshold,
                            prompt_checkpoint_writer
                        )
                    }
                    _ => {
                        let client = make_anthropic_client(&chat_agent.api_key)?;
                        let model = client
                            .completion_model(chat_agent.model.as_str())
                            .with_automatic_caching();
                        let agent = rig::agent::AgentBuilder::new(model)
                            .preamble(system_prompt.as_str())
                            .add_hook(chat_lifecycle_hook.clone())
                            .tool_server_handle(tool_server_handle)
                            .build();
                        stream_chat_agent_tracked!(
                            runtime.as_ref(),
                            &conv_id,
                            agent,
                            prompt_message.clone(),
                            response.as_str(),
                            provider_history.iter().cloned(),
                            cancel_flag,
                            snapshot_q,
                            pending_fc,
                            tools_used,
                            &checkpoint_id,
                            config::configured_agent_max_turns(&config),
                            &config,
                            &chat_agent,
                            &system_prompt,
                            context_compaction_threshold,
                            prompt_checkpoint_writer
                        )
                    }
                }
            }),
        )
        .await?;

    if runtime_was_compacted {
        emit_compaction_progress(Some(&state.events), Some(&conv_id), "done", None);
    }
    persist_chat_request_result(
        request_trace_id,
        &full_response,
        was_cancelled,
        &interrupt,
        &stream_error,
        _usage,
    )
    .await;

    let persisted_response = if let Some(ref err) = stream_error {
        if full_response.is_empty() {
            format!("Error: {err}")
        } else {
            format!("{full_response}\n\nError: {err}")
        }
    } else {
        full_response.clone()
    };
    tracing::Span::current().record("gen_ai.completion", persisted_response.as_str());

    let file_change_ids: Vec<String> = pending_fc.iter().map(|c| c.id.clone()).collect();
    {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            for change in &pending_fc {
                let _ = cm.insert_file_change(change.clone()).await;
            }
        }
    }

    // StreamItems have already appended the resumed response to the snapshot.
    let phase = if interrupt.is_some() {
        CheckpointPhase::Interrupted
    } else if was_cancelled {
        CheckpointPhase::FinalCancelled
    } else if stream_error.is_some() {
        CheckpointPhase::FinalFailed
    } else {
        CheckpointPhase::FinalCompleted
    };
    if was_cancelled {
        for call in unresolved_tool_calls(&prompt_checkpoint_writer.live_history().await) {
            prompt_checkpoint_writer
                .append_stream_message(to_serializable(&tool_result_message(
                    &call,
                    format!(
                        "Tool '{}' did not complete because the chat run was cancelled.",
                        call.name
                    ),
                )))
                .await;
        }
    }
    let (emitted_checkpoint_id, checkpoint_payload, step) = prompt_checkpoint_writer
        .persist_terminal_snapshot(
            phase,
            stream_error.clone(),
            file_change_ids.clone(),
            tools_used.clone(),
        )
        .await?;

    {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            if let Some(branch_id) = branch_id.as_ref() {
                cm.set_branch_head(branch_id.clone(), emitted_checkpoint_id.clone())
                    .await
                    .map_err(|error| error.to_string())?;
            }
            // Resumed turns bypass `submit_agent_input`, so advance the active
            // durable tip here instead of relying on the frontend event handler.
            cm.set_active_branch_tip(conv_id.clone(), emitted_checkpoint_id.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
    }

    state
        .events
        .emit(
            "chat-checkpoint",
            serde_json::json!({
                "conv_id": conv_id,
                "checkpoint_id": emitted_checkpoint_id,
                "metadata": { "step": step, "tools_used": tools_used },
                "file_change_ids": file_change_ids,
            }),
        )
        .ok();
    if was_cancelled {
        state
            .events
            .emit("chat-cancelled", serde_json::json!({ "conv_id": conv_id }))
            .ok();
    } else if let Some(ref intr) = interrupt {
        state
            .events
            .emit(
                "chat-interrupted",
                serde_json::json!({
                    "conv_id": conv_id,
                    "request_id": intr.request.request_id,
                    "kind": "ask_user"
                }),
            )
            .ok();
    } else {
        state
            .events
            .emit(
                "chat-done",
                serde_json::json!({
                    "conv_id": conv_id,
                    "asst_msg_id": assistant_message_id,
                    "error": stream_error
                }),
            )
            .ok();
    }
    state.conversation_histories.lock().await.insert(
        conv_id.clone(),
        checkpoint_agent_messages(&checkpoint_payload.messages),
    );
    state
        .conversation_snapshots
        .lock()
        .await
        .insert(conv_id.clone(), checkpoint_payload.clone());

    // `ask_user` pauses a turn by checkpointing it, then this command resumes
    // the model with the user's answer as that tool call's result.  Do not run
    // flash agents for an unfinished (or failed) resumed turn, but do schedule
    // them once it reaches the same successful terminal state as a normal turn.
    if !was_cancelled && interrupt.is_none() && stream_error.is_none() {
        let cfg = config.clone();
        let ws = workspace.clone();
        let cm_arc = state.conversation_memory.clone();
        let runtime_handle = state.runtime_handle.clone();
        let history_snap = messages_from_checkpoint(&checkpoint_payload.messages);
        let skip_hook_agent = tools_used.iter().any(|name| name == "schedule_chat_hook");

        if should_generate_initial_title && cfg.flash_agents.title.enabled {
            schedule_title_flash_agent(
                cfg.clone(),
                history_snap.clone(),
                conv_id.clone(),
                cm_arc,
                runtime_handle,
                state.title_versions.clone(),
                state.title_tasks.clone(),
                "interrupt_resumed",
            )
            .await;
        }

        schedule_flash_agents(
            &state,
            cfg,
            history_snap,
            ws,
            skip_hook_agent,
            Some(conv_id.clone()),
            "interrupt_resumed",
        )
        .await;
    }

    Ok(())
}
