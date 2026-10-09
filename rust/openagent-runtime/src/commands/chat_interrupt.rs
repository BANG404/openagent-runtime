use super::*;
use crate::checkpoint::normalize_message_metadata_for_provider;
use openagent_protocol::{ResumeInterruptRequest, SubmitInterruptResponseRequest};

fn resolve_frontend_interrupt_channel(
    channels: &std::collections::HashMap<String, crate::state::PendingInterrupt>,
    conv_id: &str,
    interrupt_id: &str,
) -> Result<String, String> {
    if let Some(channel) = channels.get(interrupt_id) {
        if channel.conv_id != conv_id {
            return Err("Interrupt belongs to a different conversation".to_string());
        }
        return Ok(interrupt_id.to_string());
    }

    let matches = channels
        .iter()
        .filter(|(_, channel)| channel.conv_id == conv_id)
        .map(|(request_id, _)| request_id.as_str())
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [request_id] => Ok((*request_id).to_string()),
        [] => Err(format!("Unknown interrupt_id: {interrupt_id}")),
        _ => Err("Multiple frontend render requests are pending for this conversation".to_string()),
    }
}

fn resumed_turn_response_message_id(metadata: &str, fallback: &str) -> String {
    serde_json::from_str::<CheckpointMetadataFields>(metadata)
        .ok()
        .and_then(|fields| fields.turn)
        .map(|turn| turn.response_message_id)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

pub(super) async fn submit_interrupt_response_impl(
    state: &AppState,
    request: SubmitInterruptResponseRequest,
) -> Result<(), String> {
    let SubmitInterruptResponseRequest {
        conv_id,
        interrupt_id,
        response,
    } = request;
    // Mermaid responses are frontend-produced tool results, never approval
    // decisions. Queue them even when a transient channel exists so restore
    // and live event paths share the same deterministic handoff.
    let is_pending_mermaid = {
        let snapshots = state.conversation_snapshots.lock().await;
        snapshots.get(&conv_id).is_some_and(|snapshot| {
            snapshot.messages.iter().any(|message| {
                message.role == "assistant"
                    && message.content.iter().any(|content| {
                        matches!(content, crate::checkpoint::SerializableContent::ToolUse { id, name, .. } if id == &interrupt_id && name == "render_mermaid")
                    })
            }) && !snapshot.messages.iter().any(|message| {
                message.role == "user"
                    && message.content.iter().any(|content| {
                        matches!(content, crate::checkpoint::SerializableContent::ToolResult { tool_use_id, .. } if tool_use_id == &interrupt_id)
                    })
            })
        })
    };
    if is_pending_mermaid {
        state
            .frontend_tool_results
            .lock()
            .await
            .entry(conv_id)
            .or_default()
            .push_back(response);
        return Ok(());
    }
    let mut channels = state.interrupt_channels.lock().await;
    let channel_id = match resolve_frontend_interrupt_channel(&channels, &conv_id, &interrupt_id) {
        Ok(channel_id) => channel_id,
        Err(error) => {
            drop(channels);
            let snapshots = state.conversation_snapshots.lock().await;
            let pending_mermaid = snapshots.get(&conv_id).is_some_and(|snapshot| {
                let has_call = snapshot.messages.iter().any(|message| {
                    message.role == "assistant"
                        && message.content.iter().any(|content| {
                            matches!(content, crate::checkpoint::SerializableContent::ToolUse { id, name, .. } if id == &interrupt_id && name == "render_mermaid")
                        })
                });
                let resolved = snapshot.messages.iter().any(|message| {
                    message.role == "user"
                        && message.content.iter().any(|content| {
                            matches!(content, crate::checkpoint::SerializableContent::ToolResult { tool_use_id, .. } if tool_use_id == &interrupt_id)
                        })
                });
                has_call && !resolved
            });
            drop(snapshots);
            if pending_mermaid {
                state
                    .frontend_tool_results
                    .lock()
                    .await
                    .entry(conv_id)
                    .or_default()
                    .push_back(response);
                return Ok(());
            }
            return Err(error);
        }
    };
    let channel = channels
        .remove(&channel_id)
        .ok_or_else(|| format!("Unknown interrupt_id: {interrupt_id}"))?;
    channel
        .sender
        .send(response)
        .map_err(|_| "Interrupt channel closed".to_string())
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
        model_binding,
    } = request;
    // Batched tool calls can expose several approval cards at once. Serialize
    // their resume commands so every caller observes the checkpoint produced
    // by the preceding approval instead of forking siblings from one stale tip.
    let _resume_guard =
        crate::replay::control::acquire_resume(&state.conversation_run_locks, &conv_id).await;
    if let Some(capture) = state.fault_captures.get(&conv_id) {
        capture.validate_resume_cut(state).await;
    }

    let (config, workspace) = {
        let c = state.config.lock().await.clone();
        let w = state.current_workspace.lock().await.clone();
        (c, w)
    };
    let active_role = load_conversation_role(&state, &conv_id).await;
    let provider_roles = load_provider_role_references(
        &state,
        workspace.as_deref(),
        active_role.as_ref().map(|role| role.id.as_str()),
    )
    .await;
    let chat_agent = selected_chat_agent(&config, model_binding.as_ref())?;
    let context_compaction_threshold =
        selected_chat_compaction_threshold(&config, model_binding.as_ref());
    if !crate::model::model_credentials_available(&chat_agent) {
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
    let turn_response_message_id =
        resumed_turn_response_message_id(&parent_checkpoint_id.metadata, &assistant_message_id);

    let history = messages_from_checkpoint(&checkpoint_data.messages);
    let pending_calls = unresolved_tool_calls(&history);
    // Persisted approval UI uses the exact durable tool-call id as its request
    // id. Never let a stale or double-clicked approval fall through to another
    // pending call. Only ask_user uses a generated id and its guarded fallback.
    let tool_call = pending_interrupt_call(&pending_calls, &interrupt_id).ok_or_else(|| {
        format!("Interrupted checkpoint has no pending tool call for request {interrupt_id}")
    })?;
    let _ = state.events.emit(
        "agent-execution-started",
        serde_json::json!({"conv_id": conv_id}),
    );

    // An approval resolves the pending tool call itself. The model sees the
    // actual output (or denial), never the raw form response, and does not need
    // to repeat the call.
    let mut approved_file_snapshots = Vec::new();
    let mut resolved_tool_output = response.clone();
    if tool_call.name == "render_mermaid" {
        // Mermaid is frontend-assisted, not an approval request. The frontend
        // returns the renderer's structured result directly, including when a
        // durable interrupted checkpoint is being restored.
        resolved_tool_output = response.clone();
    } else if matches!(
        tool_call.name.as_str(),
        "exec_command" | "terminal_exec" | "terminal_start"
    ) {
        let approved = serde_json::from_str::<serde_json::Value>(&response)
            .ok()
            .and_then(|v| v.get("values")?.get("approved")?.as_bool())
            .unwrap_or(false);
        resolved_tool_output = if approved {
            let args = &tool_call.arguments;
            let command = args
                .get("cmd")
                .or_else(|| args.get("command"))
                .and_then(|v| v.as_str());
            let cwd = args
                .get("workdir")
                .or_else(|| args.get("cwd"))
                .and_then(|v| v.as_str());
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
                    crate::tools::ACTIVE_BRANCH_ID.scope(
                        branch_id.clone(),
                        crate::terminal::execute_approved_terminal_call(
                            &tool_call.name,
                            tool_call.arguments.clone(),
                            state.config.clone(),
                            state.current_workspace.clone(),
                            state.terminal_sessions.clone(),
                            state.runtime_handle.clone(),
                            state.terminal_approval_grants.clone(),
                            state.process_sandbox.clone(),
                        ),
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
            approved_file_snapshots = super::providers::snapshot_tool_file_state(
                state,
                &tool_call.name,
                &tool_call.arguments,
            )
            .await;
            let args = serde_json::to_string(&tool_call.arguments)
                .map_err(|error| format!("Failed to serialize approved tool arguments: {error}"))?;
            let base = state.tool_server.lock().await.clone();
            let allowed_mcp = active_role
                .as_ref()
                .map(|role| role.mcp_server_ids.as_slice());
            let restored_tool_mounts =
                persisted_tool_loads(&checkpoint_agent_messages(&checkpoint_data.messages));
            let tool_server = {
                let connections = state.mcp_join_handles.lock().await;
                crate::mcp::compose_tool_server_for_role_with_embedding_and_mounts(
                    base,
                    &connections,
                    allowed_mcp,
                    state.embedding_model.clone(),
                    &restored_tool_mounts,
                )
                .await
            };
            // Approved tools may call back into the MCP registry. Only tool
            // composition may retain its guard, never tool execution.
            match crate::tools::ACTIVE_CONV_ID
                .scope(
                    conv_id.clone(),
                    crate::tools::ACTIVE_BRANCH_ID.scope(
                        branch_id.clone(),
                        crate::tools::ACTIVE_WORKSPACE.scope(workspace.clone(), async {
                            let result = tool_server
                                .execute(&tool_call.name, &args, &mut rig::tool::ToolContext::new())
                                .await;
                            match result.error() {
                                Some(error) => Err(error.clone()),
                                None => Ok(result.output().render()),
                            }
                        }),
                    ),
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

    // Approved calls execute outside Rig's streamed result reducer. Preserve
    // the same durable load metadata here before rebuilding the next registry.
    let prompt_message = SerializableMessage::User {
        content: vec![SerializableContent::ToolResult {
            tool_use_id: tool_call.id.clone(),
            call_id: tool_call.call_id.clone(),
            content: vec![ToolResultContent::text(resolved_tool_output.clone())],
            meta: (tool_call.name == "load_tool")
                .then(|| crate::mcp::load_tool_metadata_from_result(&resolved_tool_output))
                .flatten(),
        }],
        tag: None,
    };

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
        append_serializable_message(&mut checkpoint_payload.messages, prompt_message);
        checkpoint_payload.phase = Some(CheckpointPhase::Interrupted);
        let checkpoint_id = uuid::Uuid::new_v4().to_string();
        let step = checkpoint_payload
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count() as i64;
        let metadata_fields = CheckpointMetadataFields {
            step,
            turn: checkpoint_turn_metadata(
                &checkpoint_payload.messages,
                Some(&turn_response_message_id),
                CheckpointPhase::Interrupted,
                now_millis(),
            ),
            ..Default::default()
        };
        let metadata_json = serde_json::to_string(&metadata_fields).unwrap_or_default();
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
        } else if next.name == "render_mermaid" {
            None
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
                    "branch_id": branch_id,
                    "metadata": metadata_fields,
                    "file_change_ids": []
                }),
            )
            .ok();
        if let Some(capture) = state.fault_captures.get(&conv_id) {
            capture.commit_terminal(&checkpoint_id);
        }
        if let Some(request) = next_request {
            state.events.emit("chat-user-input-request", &request).ok();
        }
        let capture_handoff =
            crate::replay::control::before_handoff(&conv_id, &assistant_message_id, "interrupted")
                .await;
        emit_after_run_guard_released(_resume_guard, || {
            if let Some(handoff) = capture_handoff {
                handoff.finish_handoff();
            }
            state
                .events
                .emit(
                    "chat-interrupted",
                    serde_json::json!({
                        "conv_id": conv_id,
                        "request_id": next.id,
                        "kind": if next.name == "ask_user" { "ask_user" } else { "tool_approval" },
                        "asst_msg_id": assistant_message_id,
                        "turn_id": turn_response_message_id,
                    }),
                )
                .ok();
        });
        return Ok(());
    }

    // Every approval is durable before the next request. Once the final call
    // has been approved, Rig receives all results from that tool-call batch as
    // one prompt; the same result messages must not also remain in history.
    let mut approval_checkpoint_payload = checkpoint_data.clone();
    append_serializable_message(&mut approval_checkpoint_payload.messages, prompt_message);
    approval_checkpoint_payload.phase = Some(CheckpointPhase::BeforeCompletion);
    let (mut provider_history, prompt_message) = request_for_provider_from_checkpoint_with_roles(
        &approval_checkpoint_payload.messages,
        &provider_roles,
    )
    .ok_or_else(|| "Resolved checkpoint did not produce a provider request".to_string())?;
    normalize_message_metadata_for_provider(chat_agent.provider.as_str(), &mut provider_history);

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

    // The final approval in a batch must be durable before the provider is
    // resumed or the frontend is told that the tool completed. This recovery
    // node also becomes the immutable parent for cancellation/failure paths.
    let approval_checkpoint_id = uuid::Uuid::new_v4().to_string();
    let mut pending_fc = super::chat_common::file_changes_from_snapshots(
        approved_file_snapshots,
        &conv_id,
        &approval_checkpoint_id,
        0,
    )
    .await;
    let approval_step = approval_checkpoint_payload
        .messages
        .iter()
        .filter(|message| message.role == "user")
        .count() as i64;
    let approval_metadata_fields = CheckpointMetadataFields {
        step: approval_step,
        turn: checkpoint_turn_metadata(
            &approval_checkpoint_payload.messages,
            Some(&turn_response_message_id),
            CheckpointPhase::BeforeCompletion,
            now_millis(),
        ),
        ..Default::default()
    };
    let approval_metadata = serde_json::to_string(&approval_metadata_fields).unwrap_or_default();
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
    for change in &pending_fc {
        state
            .events
            .emit(
                "chat-file-change",
                serde_json::json!({
                    "conv_id": conv_id,
                    "change": change,
                }),
            )
            .ok();
    }
    state
        .events
        .emit(
            "chat-checkpoint",
            serde_json::json!({
                "conv_id": conv_id,
                "checkpoint_id": approval_checkpoint_id,
                "branch_id": branch_id,
                "metadata": approval_metadata_fields,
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
    let is_subagent = {
        let mem = state.conversation_memory.lock().await;
        match mem.as_ref() {
            Some(memory) => memory
                .get_conversation(conv_id.clone())
                .await
                .ok()
                .flatten()
                .is_some_and(|conversation| {
                    conversation.flow_kind.as_deref() == Some("subagent_v2")
                }),
            None => false,
        }
    };
    let mut system_prompt = build_system_prompt(
        workspace.as_deref(),
        &config,
        conversation_recall_enabled,
        Some(cancel_flag.clone()),
        state.agent_plugin_roots.as_ref(),
        active_role.as_ref(),
    )
    .await;
    if config.multi_agent_v2.enabled {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(crate::multi_agent_v2::usage_hint(
            config.language.as_str(),
            is_subagent,
        ));
    }
    {
        let span = tracing::Span::current();
        span.record("gen_ai.request.model", chat_agent.model.as_str());
        span.record("gen_ai.system", system_prompt.as_str());
        span.record("gen_ai.prompt", response.as_str());
    }
    let base_tool_server = if conversation_recall_enabled {
        state.recall_tool_server.lock().await.clone()
    } else {
        state.tool_server.lock().await.clone()
    };
    let allowed_mcp = active_role
        .as_ref()
        .map(|role| role.mcp_server_ids.as_slice());
    let restored_tool_mounts = persisted_tool_loads(&checkpoint_agent_messages(
        &approval_checkpoint_payload.messages,
    ));
    let tool_server_handle = {
        let connections = state.mcp_join_handles.lock().await;
        crate::mcp::compose_tool_server_for_role_with_embedding_and_mounts(
            base_tool_server,
            &connections,
            allowed_mcp,
            state.embedding_model.clone(),
            &restored_tool_mounts,
        )
        .await
    };
    // Streamed tool UI lookup re-enters the MCP registry. Release the guard
    // before polling the model so it cannot block this or another conversation.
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
    .with_turn_response_message_id(Some(turn_response_message_id.clone()))
    .with_provider_roles(provider_roles.clone());
    let _ui_writer = crate::conversation_ui::ActiveUiWriter::register(
        state.active_ui_writers.clone(),
        conv_id.clone(),
        prompt_checkpoint_writer.clone(),
    );
    prompt_checkpoint_writer.adopt_existing_snapshot().await;
    let chat_lifecycle_hook = crate::chat_lifecycle::ChatLifecycleHook::new(
        state.config.clone(),
        state.runtime_handle.clone(),
        state.events.clone(),
        conv_id.clone(),
        Some(prompt_checkpoint_writer.clone()),
        false,
        context_compaction_threshold,
        cancel_flag.clone(),
        state.current_workspace.clone(),
        state.process_sandbox.clone(),
    )
    .with_plugin_roots(state.agent_plugin_roots.clone());
    let tool_defs = tool_server_handle
        .get_tool_defs(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|tool| crate::agent_plugins::builtin_tool_enabled(&config, &tool.name))
        .collect::<Vec<_>>();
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
    let mut snapshot_q: VecDeque<Option<Vec<(String, Option<String>, String)>>> = VecDeque::new();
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
        state,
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
        context_usage,
    ) = crate::tools::ACTIVE_CONV_ID
        .scope(
            conv_id.clone(),
            crate::tools::ACTIVE_BRANCH_ID.scope(
                branch_id.clone(),
                crate::tools::ACTIVE_WORKSPACE.scope(
                    workspace.clone(),
                    crate::tools::ACTIVE_CHECKPOINT_WRITER.scope(
                        prompt_checkpoint_writer.clone(),
                        async {
                            with_runtime_completion_model!(
                                state,
                                &chat_agent,
                                Some(runtime.state().events.clone()),
                                |model| {
                                    let agent_builder = rig::agent::AgentBuilder::new(model)
                                        .preamble(system_prompt.as_str())
                                        .add_hook(chat_lifecycle_hook.clone())
                                        .tool_server_handle(tool_server_handle);
                                    let agent_builder = if let Some(params) =
                                        chat_agent.reasoning_additional_params()
                                    {
                                        agent_builder.additional_params(params)
                                    } else {
                                        agent_builder
                                    };
                                    let agent = agent_builder.build();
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
                                        prompt_checkpoint_writer,
                                        chat_lifecycle_hook
                                    )
                                }
                            )
                        },
                    ),
                ),
            ),
        )
        .await?;

    if runtime_was_compacted {
        emit_compaction_progress(Some(&state.events), Some(&conv_id), "done", None);
    }
    persist_chat_request_result(
        state,
        request_trace_id,
        &full_response,
        was_cancelled,
        &interrupt,
        &stream_error,
        _usage,
        context_usage,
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
    prompt_checkpoint_writer.snapshot_live_messages(phase).await;
    // Approval resumes finish through the same package lifecycle as a normal
    // turn. The durable phase lets packages pause on a new approval or stop
    // permanently after user cancellation.
    for event in [
        crate::config::AutomationHookEvent::Stop,
        crate::config::AutomationHookEvent::SessionEnd,
    ] {
        chat_lifecycle_hook
            .run_terminal_automation_event(
                event,
                &conv_id,
                checkpoint_data.messages.len(),
                Some(phase),
            )
            .await;
    }

    let (emitted_checkpoint_id, checkpoint_payload, step) = prompt_checkpoint_writer
        .persist_terminal_snapshot(
            phase,
            stream_error.clone(),
            file_change_ids.clone(),
            tools_used.clone(),
        )
        .await?;
    persist_terminal_file_changes(state, &mut pending_fc, &emitted_checkpoint_id).await;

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
                "branch_id": branch_id,
                "metadata": { "step": step, "tools_used": tools_used },
                "file_change_ids": file_change_ids,
            }),
        )
        .ok();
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
    // completion-dependent flash agents for an unfinished (or failed) resumed
    // turn, but do schedule them once it reaches the same successful terminal
    // state as a normal turn. Title generation already started when the user
    // submitted the root message.
    if !was_cancelled && interrupt.is_none() && stream_error.is_none() {
        let cfg = config.clone();
        let ws = workspace.clone();
        let history_snap = messages_from_checkpoint(&checkpoint_payload.messages);
        let skip_hook_agent = tools_used
            .iter()
            .any(|name| matches!(name.as_str(), "schedule_chat_hook" | "manage_chat_hooks"));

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

    // A terminal event permits clients to dispatch their next queued turn.
    // Release the resumed transition's guard before exposing that handoff.
    if let Some(capture) = state.fault_captures.get(&conv_id) {
        capture.commit_terminal(&emitted_checkpoint_id);
    }
    let capture_handoff = crate::replay::control::before_handoff(
        &conv_id,
        &assistant_message_id,
        if was_cancelled {
            "final_cancelled"
        } else if interrupt.is_some() {
            "interrupted"
        } else if stream_error.is_some() {
            "final_failed"
        } else {
            "final_completed"
        },
    )
    .await;
    emit_after_run_guard_released(_resume_guard, || {
        if let Some(handoff) = capture_handoff {
            handoff.finish_handoff();
        }
        if was_cancelled {
            state
                .events
                .emit(
                    "chat-cancelled",
                    serde_json::json!({
                        "conv_id": conv_id,
                        "asst_msg_id": assistant_message_id,
                        "turn_id": turn_response_message_id,
                    }),
                )
                .ok();
        } else if let Some(ref intr) = interrupt {
            state
                .events
                .emit(
                    "chat-interrupted",
                    serde_json::json!({
                        "conv_id": conv_id,
                        "request_id": intr.request.request_id,
                        "kind": "ask_user",
                        "asst_msg_id": assistant_message_id,
                        "turn_id": turn_response_message_id,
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
                        "turn_id": turn_response_message_id,
                        "error": stream_error,
                    }),
                )
                .ok();
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontend_channel_resolution_accepts_durable_remote_id_for_one_live_render() {
        let (sender, _receiver) = tokio::sync::oneshot::channel();
        let mut channels = std::collections::HashMap::new();
        channels.insert(
            "ephemeral-request".to_string(),
            crate::state::PendingInterrupt {
                conv_id: "conversation".to_string(),
                sender,
            },
        );

        assert_eq!(
            resolve_frontend_interrupt_channel(&channels, "conversation", "durable-tool-id")
                .unwrap(),
            "ephemeral-request"
        );
    }

    #[test]
    fn frontend_channel_resolution_rejects_cross_conversation_requests() {
        let (sender, _receiver) = tokio::sync::oneshot::channel();
        let mut channels = std::collections::HashMap::new();
        channels.insert(
            "ephemeral-request".to_string(),
            crate::state::PendingInterrupt {
                conv_id: "conversation".to_string(),
                sender,
            },
        );

        assert!(resolve_frontend_interrupt_channel(
            &channels,
            "other-conversation",
            "ephemeral-request"
        )
        .is_err());
    }

    #[test]
    fn interrupt_resume_keeps_the_persisted_logical_turn_response_id() {
        let metadata = serde_json::to_string(&CheckpointMetadataFields {
            turn: Some(crate::checkpoint::CheckpointTurnMetadata {
                id: "original-turn".into(),
                input_message_id: "user-message".into(),
                response_message_id: "original-response".into(),
                status: crate::checkpoint::CheckpointTurnStatus::Interrupted,
                started_at: 1,
                first_token_at: Some(2),
                completed_at: None,
                duration_ms: None,
            }),
            ..Default::default()
        })
        .expect("metadata");

        assert_eq!(
            resumed_turn_response_message_id(&metadata, "new-stream-message"),
            "original-response"
        );
    }

    #[test]
    fn legacy_interrupt_without_turn_metadata_uses_the_requested_message_id() {
        assert_eq!(
            resumed_turn_response_message_id("{}", "new-stream-message"),
            "new-stream-message"
        );
    }
}
