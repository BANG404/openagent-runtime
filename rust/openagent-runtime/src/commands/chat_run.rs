use super::*;
use crate::cancellation::register_child_cancellation;
use crate::checkpoint::normalize_message_metadata_for_provider;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatAttemptFailure {
    attempt: usize,
    max_attempts: usize,
    model: String,
    error: String,
}

fn tool_available_for_run(run_kind: &str, tool_name: &str, supports_vision: bool) -> bool {
    let _ = run_kind;
    supports_vision || tool_name != "view_image"
}

fn is_context_window_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("context_length_exceeded")
        || error.contains("context size has been exceeded")
        || error.contains("maximum context length")
        || error.contains("context window exceeded")
        || error.contains("context window is too large")
        || error.contains("prompt is too long")
        || error.contains("input is too long")
        || error.contains("too many tokens")
}

fn should_attempt_context_recovery(
    error: &str,
    request_sequence: i64,
    last_compaction_sequence: Option<i64>,
) -> bool {
    is_context_window_error(error)
        && last_compaction_sequence.is_none_or(|last| request_sequence > last + 1)
}

fn terminal_failure_reason(failures: &[ChatAttemptFailure]) -> Option<String> {
    match failures {
        [] => None,
        [failure] => Some(failure.error.clone()),
        failures => Some(
            failures
                .iter()
                .map(|failure| {
                    format!(
                        "[{}/{}] {}\n{}",
                        failure.attempt, failure.max_attempts, failure.model, failure.error
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
    }
}

async fn wait_for_chat_retry(
    delay: std::time::Duration,
    cancellation: &Arc<crate::state::ChatCancellation>,
) -> bool {
    if delay.is_zero() {
        return cancellation.is_cancelled();
    }

    let mut cancellation_rx = cancellation.subscribe();
    tokio::select! {
        _ = tokio::time::sleep(delay) => cancellation.is_cancelled(),
        _ = cancellation_rx.wait_for(|cancelled| *cancelled) => true,
    }
}

/// Persist the model-facing request separately from the checkpoint. Checkpoints
/// are resumable state snapshots and may be compacted; this record is the exact
/// application-owned context handed to a particular provider attempt.
pub(super) async fn persist_chat_request_trace(
    state: &AppState,
    conv_id: &str,
    session_id: &str,
    checkpoint_id: &str,
    model: &str,
    system_prompt: &str,
    tools: &str,
    request: String,
    created_at: i64,
) -> String {
    let trace_id = uuid::Uuid::new_v4().to_string();
    let trace = TaskTrace {
        id: trace_id.clone(),
        conv_id: Some(conv_id.to_string()),
        session_id: Some(session_id.to_string()),
        checkpoint_id: Some(checkpoint_id.to_string()),
        task_kind: "chat_request".to_string(),
        model: model.to_string(),
        system_prompt: system_prompt.to_string(),
        tools: tools.to_string(),
        prompt: request,
        completion: None,
        status: "requested".to_string(),
        error: None,
        usage: None,
        created_at,
    };
    let trace_store = state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|memory| ConversationMemory {
            db_path: memory.db_path.clone(),
        });
    if let Some(trace_store) = trace_store {
        if let Err(error) = trace_store.save_task_trace(trace).await {
            tracing::warn!(error = %error, "failed to persist chat request trace");
        }
    } else {
        tracing::warn!("chat request trace skipped because conversation storage is unavailable");
    }
    trace_id
}

pub(super) async fn persist_chat_request_result(
    state: &AppState,
    trace_id: String,
    completion: &str,
    was_cancelled: bool,
    interrupt: &Option<ChatInterrupt>,
    error: &Option<String>,
    usage: rig::completion::Usage,
    context_usage: rig::completion::Usage,
) {
    let status = if was_cancelled {
        "cancelled"
    } else if error.is_some() {
        "failed"
    } else if interrupt.is_some() {
        "interrupted"
    } else {
        "completed"
    };
    let usage = usage.has_values().then(|| {
        crate::checkpoint::TaskTokenUsage::with_context_usage(
            crate::checkpoint::TaskTokenUsage::from(usage),
            context_usage,
        )
    });
    let trace_store = state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|memory| ConversationMemory {
            db_path: memory.db_path.clone(),
        });
    if let Some(trace_store) = trace_store {
        if let Err(update_error) = trace_store
            .update_task_trace_result(
                trace_id,
                (!completion.is_empty()).then(|| completion.to_string()),
                status.to_string(),
                error.clone(),
                usage,
            )
            .await
        {
            tracing::warn!(error = %update_error, "failed to update chat request trace");
        }
    } else {
        tracing::warn!(
            "chat request trace result skipped because conversation storage is unavailable"
        );
    }
}

pub(super) async fn send_chat_message_inner(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    run_kind: &'static str,
    text: String,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    backend_persistence: BackendChatMessagePersistence,
    user_message_id: Option<String>,
    flow_override: Option<FlowState>,
    tool_choice: Option<ToolChoice>,
) -> Result<ChatTurnOutcome, String> {
    send_chat_message_inner_with_profile(
        runtime,
        state,
        conv_id,
        run_kind,
        text,
        parent_checkpoint_id,
        branch_id,
        attachment_paths,
        contexts,
        model_binding,
        backend_persistence,
        user_message_id,
        flow_override,
        tool_choice,
        ChatRunProfile::default(),
    )
    .await
}

async fn branch_should_select_active_tip(
    state: &AppState,
    conv_id: &str,
    branch_id: Option<&str>,
    plugin_owned: bool,
) -> Result<bool, String> {
    let Some(branch_id) = branch_id else {
        return Ok(true);
    };
    let memory = state.conversation_memory.lock().await;
    let Some(memory) = memory.as_ref() else {
        return Err("Conversation storage is unavailable".to_string());
    };
    let active_tip = memory
        .get_active_branch_tip(conv_id.to_string())
        .await
        .map_err(|error| error.to_string())?;
    let branches = memory
        .get_branches(conv_id.to_string())
        .await
        .map_err(|error| error.to_string())?;
    let branch = branches
        .iter()
        .find(|branch| branch.id == branch_id)
        .ok_or_else(|| "agent request branch was not found".to_string())?;

    if !plugin_owned {
        // A user-created fork is selected by the composer before submission;
        // its first turn should become the visible head just like an ordinary
        // active branch.
        return Ok(true);
    }

    // A normal conversation starts with one root branch whose head and active
    // tip are both empty. A package child branch also starts empty, but its
    // fork metadata identifies it as a background branch and keeps it from
    // taking over the selected parent tip.
    Ok(match (&active_tip, &branch.head_checkpoint_id) {
        (Some(active), Some(head)) => active == head,
        (None, None) => {
            branch.parent_branch_id.is_none()
                && branch.forked_from_checkpoint_id.is_none()
                && branches.len() == 1
        }
        _ => false,
    })
}

#[tracing::instrument(name = "chat_run", skip_all, fields(
    conv_id = %conv_id,
    chat.run.kind = run_kind,
    session.id = tracing::field::Empty,
    gen_ai.request.model = tracing::field::Empty,
    gen_ai.system = tracing::field::Empty,
    gen_ai.tools = tracing::field::Empty,
    gen_ai.prompt = tracing::field::Empty,
    gen_ai.completion = tracing::field::Empty,
))]
pub(crate) async fn send_chat_message_inner_with_profile(
    runtime: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    run_kind: &'static str,
    text: String,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    backend_persistence: BackendChatMessagePersistence,
    _user_message_id: Option<String>,
    flow_override: Option<FlowState>,
    tool_choice: Option<ToolChoice>,
    mut run_profile: ChatRunProfile,
) -> Result<ChatTurnOutcome, String> {
    let conv_id = conv_id;
    let parent_checkpoint_id = parent_checkpoint_id;
    let branch_id = branch_id;
    let select_active_tip = branch_should_select_active_tip(
        state,
        &conv_id,
        branch_id.as_deref(),
        run_profile.plugin_owned || run_profile.control_tag.is_some(),
    )
    .await?;
    let _run_guard = if let Some(guard) = run_profile.run_guard.take() {
        guard
    } else {
        state
            .conversation_run_locks
            .try_acquire(&conv_id)
            .await
            .map_err(|_| "A chat run is already active for this conversation".to_string())?
    };
    // Package control input cannot abandon approval or restart a stopped run.
    // Inspect the selected branch under the ordinary conversation run guard.
    if (run_profile.plugin_owned && run_profile.plugin_message.is_some())
        || run_profile.control_tag.is_some()
    {
        if state
            .cancel_flags
            .lock()
            .await
            .get(&conv_id)
            .is_some_and(|flag| flag.is_cancelled())
        {
            return Err("Plugin continuation cannot restart a cancelled chat run".to_string());
        }
        let memory = state.conversation_memory.lock().await;
        if let Some(memory) = memory.as_ref() {
            if let Some((_, snapshot)) = memory
                .get_interrupt_resume_checkpoint(conv_id.clone(), branch_id.clone())
                .await
                .map_err(|error| error.to_string())?
            {
                if snapshot.phase == Some(CheckpointPhase::Interrupted) {
                    return Err(
                        "Plugin continuation is waiting for the interrupted turn to be resolved"
                            .to_string(),
                    );
                }
            }
        }
    }
    state
        .active_run_branches
        .lock()
        .await
        .insert(conv_id.clone(), branch_id.clone());
    // Register this turn's cancellation immediately after acquiring its run
    // guard. Stop can arrive as soon as submit_agent_input is dispatched; no
    // configuration, role, storage, or provider preflight may open a race in
    // which that request observes no cancellation handle.
    let cancel_flag = if let Some(parent_conv_id) = run_profile.parent_conv_id.as_deref() {
        register_child_cancellation(&state.cancel_flags, Some(parent_conv_id), &conv_id).await
    } else {
        let mut flags = state.cancel_flags.lock().await;
        if let Some(cancellation) = run_profile.cancellation.as_ref() {
            flags.insert(conv_id.clone(), cancellation.clone());
            cancellation.clone()
        } else {
            let flag = flags
                .entry(conv_id.clone())
                .or_insert_with(|| Arc::new(crate::state::ChatCancellation::new()));
            flag.reset();
            flag.clone()
        }
    };
    if run_profile.cancel_on_start {
        cancel_flag.cancel();
    }
    if run_profile.control_tag == Some(AgentMessageTag::TerminalWake) {
        if let (Some(user), Some(assistant_id)) = (
            backend_persistence.user_msg.as_ref(),
            backend_persistence.assistant_msg_id.as_deref(),
        ) {
            emit_chat_run_started(
                state,
                &conv_id,
                "",
                &user.id,
                assistant_id,
                "terminal_hook",
                false,
            )
            .await?;
        }
    }
    let (config, workspace) = {
        let c = state.config.lock().await.clone();
        let w = state.current_workspace.lock().await.clone();
        (c, w)
    };
    let attachment_store = state
        .conversation_memory
        .lock()
        .await
        .as_ref()
        .map(|memory| ConversationMemory {
            db_path: memory.db_path.clone(),
        });
    let active_role = load_conversation_role(state, &conv_id).await;
    let provider_roles = load_provider_role_references(
        state,
        workspace.as_deref(),
        active_role.as_ref().map(|role| role.id.as_str()),
    )
    .await;

    let mut chat_agent = selected_chat_agent(&config, model_binding.as_ref())?;
    if let Some(reasoning_effort) = run_profile.reasoning_effort_override {
        chat_agent.reasoning_effort = Some(reasoning_effort);
        chat_agent.supports_reasoning_effort = true;
    }
    let context_compaction_threshold =
        selected_chat_compaction_threshold(&config, model_binding.as_ref());
    tracing::info!(
        target: "openagent::app",
        parent: None,
        agent = "chat_agent",
        trigger = run_kind,
        model = %chat_agent.model,
        conversation_id = %conv_id,
        "agent triggered"
    );
    let (attempt_agents, attempts_per_model) =
        chat_model_attempt_plan(&config, chat_agent.clone(), model_binding.as_ref());
    let retry_delay = std::time::Duration::from_millis(config.model_retry.retry_delay_ms);

    if !crate::model::model_credentials_available(&chat_agent) {
        return Err(t(runtime.as_ref(), "api_key_not_configured"));
    }

    // The explicitly selected parent checkpoint is the sole source of agent
    // context. The in-memory map is only a cache: retaining it across a branch
    // change must never make a new request continue from a different branch.
    //
    // In particular, `None` means this is a root turn. Do not fall back to the
    // conversation's newest checkpoint here: a re-execution of the first user
    // message also has no parent, and that fallback would leak the currently
    // selected branch's transcript into the newly-created root branch.
    {
        let mut histories = state.conversation_histories.lock().await;
        let mem = state.conversation_memory.lock().await;
        let restored_snapshot = if let Some(ref cm) = *mem {
            let checkpoint = match parent_checkpoint_id.as_ref() {
                Some(id) => cm.get_checkpoint(id.clone()).await.ok().flatten(),
                None => None,
            };
            checkpoint.map(|(_, data)| data)
        } else {
            None
        };
        let restored = restored_snapshot
            .as_ref()
            .map(|data| checkpoint_agent_messages(&data.messages))
            .unwrap_or_default();
        histories.insert(conv_id.clone(), restored);
        if let Some(snapshot) = restored_snapshot {
            state
                .conversation_snapshots
                .lock()
                .await
                .insert(conv_id.clone(), snapshot);
        } else {
            state.conversation_snapshots.lock().await.remove(&conv_id);
        }
    }
    if let Some(flow) = flow_override {
        let mut snapshots = state.conversation_snapshots.lock().await;
        snapshots
            .entry(conv_id.clone())
            .or_insert_with(|| CheckpointData {
                messages: Vec::new(),
                file_change_ids: Vec::new(),
                phase: None,
                flow: None,
            })
            .flow = Some(flow);
    }

    let mut stored_messages = state
        .conversation_snapshots
        .lock()
        .await
        .get(&conv_id)
        .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
        .unwrap_or_default();
    let mut stored_history = messages_from_serializable(&stored_messages);
    if run_profile.schedule_flash_agents && backend_persistence.user_msg.is_some() {
        if let Some(assistant_message_id) = backend_persistence.assistant_msg_id.clone() {
            let mut user_messages = state
                .conversation_snapshots
                .lock()
                .await
                .get(&conv_id)
                .map(|snapshot| checkpoint_user_authored_texts(&snapshot.messages))
                .unwrap_or_default();
            user_messages.push(text.clone());
            schedule_follow_up_suggestions_flash_agent(
                config.clone(),
                user_messages,
                conv_id.clone(),
                assistant_message_id,
                state.runtime_handle.clone(),
            );
        }
    }
    // A user may continue an interrupted conversation without answering its
    // approval form. Resolve every outstanding tool call explicitly before the
    // next provider request; otherwise OpenAI/Anthropic reject the dangling
    // tool-use protocol sequence. Check only the provider projection: calls
    // before a compaction boundary remain durable UI history, but are not part
    // of the next request and their denial result would be orphaned.
    let provider_history = messages_for_provider_from_serializable(&stored_messages);
    let abandoned_calls = unresolved_tool_calls(&provider_history);
    if !abandoned_calls.is_empty() {
        let denial_results = abandoned_calls
            .into_iter()
            .map(|call| tool_result_message(
                &call,
                format!(
                    "Tool '{}' was not approved because the user continued the conversation. It was not executed.",
                    call.name
                ),
            ))
            .collect::<Vec<_>>();
        let snapshot = {
            let mut snapshots = state.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .entry(conv_id.clone())
                .or_insert_with(|| CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: None,
                    flow: None,
                });
            for result in denial_results {
                append_serializable_message(&mut snapshot.messages, to_serializable(&result));
            }
            snapshot.clone()
        };
        stored_messages = checkpoint_agent_messages(&snapshot.messages);
        stored_history = messages_from_serializable(&stored_messages);
        state
            .conversation_histories
            .lock()
            .await
            .insert(conv_id.clone(), stored_messages.clone());
    }
    let conversation_recall_enabled = {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            cm.get_latest_checkpoint(conv_id.clone())
                .await
                .ok()
                .flatten()
                .is_some_and(|(_, data)| {
                    checkpoint_has_tag(&data.messages, AgentMessageTag::ContextCompaction)
                })
        } else {
            false
        }
    };

    // A summary stays in the same thread, so it does not affect root-title logic.
    let should_generate_initial_title = parent_checkpoint_id.is_none();
    if run_profile.schedule_flash_agents
        && should_generate_initial_title
        && config.flash_agents.title.enabled
    {
        schedule_title_flash_agent(
            config.clone(),
            vec![Message::user(text.clone())],
            conv_id.clone(),
            state.conversation_memory.clone(),
            state.runtime_handle.clone(),
            state.title_versions.clone(),
            state.title_tasks.clone(),
            run_kind,
        )
        .await;
    }

    // Ensure session_id exists for the effective thread.
    {
        let mut sids = state.session_ids.lock().await;
        sids.entry(conv_id.clone())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string());
    }

    let sid = state
        .session_ids
        .lock()
        .await
        .get(&conv_id)
        .cloned()
        .unwrap_or_default();

    tracing::Span::current().record("session.id", sid.as_str());

    // The frontend tells us where this turn attaches in the checkpoint tree.
    // For a re-execution the parent is the original turn's parent (creating a sibling);
    // for normal extension it's the tip of the currently-active path; for the first turn
    // in a fresh conversation it's None.

    // Generate the checkpoint_id upfront so it can be embedded in FileChange records
    let checkpoint_id = uuid::Uuid::new_v4().to_string();

    let mut search_scopes = vec!["global".to_string()];
    if let Some(ref wp) = workspace {
        if wp != "global" {
            search_scopes.push(wp.clone());
        }
    }

    let agent_memories = if config.memory_retrieval_enabled {
        let mut skip_rx = cancel_flag.subscribe_memory_retrieval_skip();
        let (memories, terminal_stage) = 'retrieval: {
            state
                .events
                .emit(
                    "chat-memory-retrieval",
                    serde_json::json!({ "conv_id": conv_id, "stage": "query_rewrite" }),
                )
                .ok();
            let memory_search_query = tokio::select! {
                biased;
                _ = skip_rx.wait_for(|skipped| *skipped) => {
                    break 'retrieval (Vec::<AgentMemoryEntry>::new(), "skipped");
                }
                query = rewrite_memory_search_query(&config, &text) => query,
            };

            state
                .events
                .emit(
                    "chat-memory-retrieval",
                    serde_json::json!({ "conv_id": conv_id, "stage": "embedding" }),
                )
                .ok();
            let query_embedding: Option<Vec<f32>> = tokio::select! {
                biased;
                _ = skip_rx.wait_for(|skipped| *skipped) => {
                    break 'retrieval (Vec::<AgentMemoryEntry>::new(), "skipped");
                }
                embedding = async {
                    let model_opt = state.embedding_model.lock().await.clone();
                    if let Some(model) = model_opt {
                        let query_clone = memory_search_query.clone();
                        tokio::task::spawn_blocking(move || {
                            model
                                .embed(vec![query_clone.as_str()], None)
                                .ok()
                                .and_then(|v| v.into_iter().next())
                        })
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    }
                } => embedding,
            };

            state
                .events
                .emit(
                    "chat-memory-retrieval",
                    serde_json::json!({ "conv_id": conv_id, "stage": "searching" }),
                )
                .ok();
            let memories = tokio::select! {
                biased;
                _ = skip_rx.wait_for(|skipped| *skipped) => {
                    break 'retrieval (Vec::<AgentMemoryEntry>::new(), "skipped");
                }
                result = async {
                    let mem = state.conversation_memory.lock().await;
                    if let Some(ref cm) = *mem {
                        cm.hybrid_search_agent_memories(
                            &memory_search_query,
                            query_embedding,
                            search_scopes,
                            3,
                        )
                        .await
                        .unwrap_or_default()
                    } else {
                        Vec::<AgentMemoryEntry>::new()
                    }
                } => result,
            };
            if cancel_flag.is_memory_retrieval_skipped() {
                break 'retrieval (Vec::<AgentMemoryEntry>::new(), "skipped");
            }
            (memories, "completed")
        };
        state
            .events
            .emit(
                "chat-memory-retrieval",
                serde_json::json!({ "conv_id": conv_id, "stage": terminal_stage }),
            )
            .ok();
        memories
    } else {
        Vec::<AgentMemoryEntry>::new()
    };

    let memory_entries = agent_memories
        .iter()
        .map(|memory| memory.content.clone())
        .collect::<Vec<_>>();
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
        let subagent = matches!(run_kind, "subagent_v2" | "subagent_v2_followup");
        let hint = crate::multi_agent_v2::usage_hint(config.language.as_str(), subagent);
        system_prompt.push_str("\n\n");
        system_prompt.push_str(hint);
    }
    if let Some(suffix) = run_profile.system_prompt_suffix.as_deref() {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(suffix);
    }
    let prompt_checkpoint_writer = crate::chat_lifecycle::PromptCheckpointWriter::new(
        state.conversation_memory.clone(),
        state.conversation_histories.clone(),
        state.conversation_snapshots.clone(),
        conv_id.clone(),
        parent_checkpoint_id.clone(),
        backend_persistence
            .user_msg
            .as_ref()
            .map(CheckpointMessage::from_chat_record)
            .into_iter()
            .collect(),
    )
    .with_branch_id(branch_id.clone())
    .with_select_active_tip(select_active_tip)
    .with_assistant_message_id(backend_persistence.assistant_msg_id.clone())
    .with_provider_roles(provider_roles.clone());
    let _ui_writer = crate::conversation_ui::ActiveUiWriter::register(
        state.active_ui_writers.clone(),
        conv_id.clone(),
        prompt_checkpoint_writer.clone(),
    );
    let preflight_compaction_needed = if config.context_compaction_enabled {
        let runtime_messages = stored_history
            .iter()
            .map(to_serializable)
            .collect::<Vec<_>>();
        let provider_history = messages_for_provider_from_serializable(&runtime_messages);
        let provider_messages = provider_history
            .iter()
            .map(to_serializable)
            .collect::<Vec<_>>();
        plan_compaction(&provider_messages, &text, context_compaction_threshold).is_some()
    } else {
        false
    };
    let initial_user_prompt = if preflight_compaction_needed {
        let prompt = build_user_prompt(
            runtime.as_ref(),
            &text,
            &memory_entries,
            &contexts,
            &attachment_paths,
            &chat_agent.provider,
            chat_agent.openai_api_mode,
            &chat_agent.model,
            chat_agent.supports_vision,
            workspace.as_deref(),
            attachment_store.as_ref(),
        )
        .await?;
        // The user command is durable before the potentially long-running
        // pre-flight compaction task starts. Compaction still summarizes only
        // the preceding history; `text` remains a separate pending prompt for
        // token budgeting and is replayed after the new boundary.
        prompt_checkpoint_writer
            .seed_initial_prompt(prompt.durable_message)
            .await;
        if let Some(tag) = run_profile.control_tag {
            prompt_checkpoint_writer.tag_latest_text_user(tag).await;
        }
        if let Some(plugin_message) = run_profile.plugin_message.clone() {
            prompt_checkpoint_writer
                .tag_latest_text_user_with_plugin(
                    plugin_message.tag,
                    plugin_message.user_visible,
                    plugin_message.model_visible,
                )
                .await;
        }
        prompt_checkpoint_writer
            .persist(&prompt.provider_message, &stored_history)
            .await
            .map_err(|error| format!("Failed to persist user prompt checkpoint: {error}"))?;
        Some(prompt.provider_message)
    } else {
        None
    };
    // Keep the complete application history available until a pre-flight
    // compaction has written its recovery checkpoint. The compacted return
    // value below is only the provider projection.
    let history_before_compaction = stored_history.clone();
    let (mut history, was_compacted, compaction_was_cancelled, _compaction_error) =
        compact_history_middleware(
            Some(&state.events),
            Some(&conv_id),
            &config,
            &chat_agent,
            stored_history,
            &system_prompt,
            &text,
            false,
            context_compaction_threshold,
            Some(cancel_flag.clone()),
        )
        .await;

    {
        let span = tracing::Span::current();
        span.record("gen_ai.request.model", chat_agent.model.as_str());
        span.record("gen_ai.system", system_prompt.as_str());
    }

    let tool_server_handle = if let Some(tool_server) = run_profile.tool_server.clone() {
        tool_server
    } else {
        let base = if conversation_recall_enabled {
            state.recall_tool_server.lock().await.clone()
        } else {
            state.tool_server.lock().await.clone()
        };
        let connections = state.mcp_join_handles.lock().await;
        let allowed_mcp = active_role
            .as_ref()
            .map(|role| role.mcp_server_ids.as_slice());
        let restored_tool_mounts = persisted_tool_loads(&stored_messages);
        crate::mcp::compose_tool_server_for_role_with_embedding_and_mounts(
            base,
            &connections,
            allowed_mcp,
            state.embedding_model.clone(),
            &restored_tool_mounts,
        )
        .await
    };
    // A compaction before this turn's first provider request has no tool hook
    // through which to persist itself. Write the complete recovery snapshot
    // now, before making that request, then restore its provider projection.
    // This makes the tagged user boundary containing the summary and replayed
    // prompt durable even if the request is cancelled or fails before FinalResponse.
    let mut initial_compacted_prompt = None;
    if was_compacted {
        let replayed_prompt = initial_user_prompt
            .clone()
            .ok_or_else(|| "Pre-flight compaction did not preserve its user prompt".to_string())?;
        let summary = history
            .iter()
            .rev()
            .find(|message| matches!(message, Message::User { .. }))
            .cloned()
            .ok_or_else(|| "Compacted history did not contain a user boundary".to_string())?;
        let mut durable_history = history_before_compaction;
        durable_history.push(summary);
        prompt_checkpoint_writer
            .persist_compacted(&replayed_prompt, &durable_history)
            .await
            .map_err(|error| format!("Failed to persist compacted checkpoint: {error}"))?;
        prompt_checkpoint_writer.adopt_existing_snapshot().await;
        let Some((projected_history, projected_prompt)) =
            prompt_checkpoint_writer.latest_request().await?
        else {
            return Err("Compacted checkpoint did not produce a provider projection".to_string());
        };
        history = projected_history;
        initial_compacted_prompt = Some(projected_prompt);
        emit_compaction_progress(Some(&state.events), Some(&conv_id), "done", None);
    }
    let tool_defs = tool_server_handle
        .get_tool_defs(None)
        .await
        .unwrap_or_default();
    let mut chat_lifecycle_hook = crate::chat_lifecycle::ChatLifecycleHook::new(
        state.config.clone(),
        state.runtime_handle.clone(),
        state.events.clone(),
        conv_id.clone(),
        Some(prompt_checkpoint_writer.clone()),
        run_kind == "debug_context_compaction",
        context_compaction_threshold,
        cancel_flag.clone(),
        state.current_workspace.clone(),
        state.process_sandbox.clone(),
    )
    .with_plugin_roots(state.agent_plugin_roots.clone())
    .with_conversation_context(
        run_profile.parent_conv_id.clone(),
        active_role.as_ref().map(|role| role.id.clone()),
    )
    .with_mcp_app_context_store(state.mcp_app_model_context.clone());
    // ── Per-turn file-tracking state ──────────────────────────────────────────

    // Queue: positional match between tool-call and tool-result events.
    // Element = None (non-file tool) | all path snapshots for one file-changing tool call.
    let mut snapshot_q: VecDeque<Option<Vec<(String, Option<String>, String)>>> = VecDeque::new();
    let mut pending_fc: Vec<FileChange> = Vec::new();
    let mut tools_used: Vec<String> = Vec::new();
    let mut full_response = String::new();
    let mut was_cancelled = compaction_was_cancelled;
    let mut stream_error: Option<String> = None;
    let mut interrupt: Option<ChatInterrupt> = None;
    let mut runtime_compacted_history: Option<Vec<Message>> = None;
    let mut final_prompt_message: Option<Message> = if compaction_was_cancelled {
        initial_user_prompt.clone()
    } else {
        None
    };
    let max_turns = config::configured_agent_max_turns(&config);
    let total_attempts = attempt_agents.len().saturating_mul(attempts_per_model);
    let mut retry_request: Option<(Vec<Message>, Message)> = None;
    let mut final_attempt_history = history.clone();
    let mut attempt_failures = Vec::new();
    let mut model_index = 0;
    let mut retry_index = 0;
    let mut failed_request_sequence = None;
    let mut last_context_compaction_sequence = None;

    // Make conv_id available to tools (e.g. `ask_user`) that need to scope events
    // to a specific conversation without taking conv_id as an explicit argument.
    'attempts: while let Some(attempt) = attempt_agents.get(model_index) {
        if was_cancelled {
            break;
        }
        let attempt_agent = &attempt.agent;
        chat_lifecycle_hook.set_context_compaction_threshold(attempt.context_compaction_threshold);
        let active_tool_defs = tool_defs
            .iter()
            .filter(|tool| {
                tool_available_for_run(run_kind, &tool.name, attempt_agent.supports_vision)
                    && crate::agent_plugins::builtin_tool_enabled(&config, &tool.name)
            })
            .collect::<Vec<_>>();
        let active_tool_names = active_tool_defs
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        tracing::Span::current().record("gen_ai.tools", active_tool_names.join(",").as_str());
        let available_tools =
            serde_json::to_string_pretty(&active_tool_defs).unwrap_or_else(|_| "[]".to_string());
        chat_lifecycle_hook = chat_lifecycle_hook
            .with_active_tools(active_tool_names)
            .with_tool_server_handle(tool_server_handle.clone());
        let restoring_checkpoint = retry_request.is_some();
        let request_restored_from_compaction =
            !restoring_checkpoint && initial_compacted_prompt.is_some();
        snapshot_q.clear();
        if !restoring_checkpoint {
            pending_fc.clear();
            tools_used.clear();
        }
        let mut attempt_number = model_index * attempts_per_model + retry_index + 1;
        let (attempt_history, prompt_message) = if let Some(request) = retry_request.take() {
            request
        } else {
            let prompt = if let Some(prompt) = initial_compacted_prompt.take() {
                prompt
            } else {
                match build_user_prompt(
                    runtime.as_ref(),
                    &text,
                    &memory_entries,
                    &contexts,
                    &attachment_paths,
                    &attempt_agent.provider,
                    attempt_agent.openai_api_mode,
                    &attempt_agent.model,
                    attempt_agent.supports_vision,
                    workspace.as_deref(),
                    attachment_store.as_ref(),
                )
                .await
                {
                    Ok(message) => {
                        prompt_checkpoint_writer
                            .seed_initial_prompt(message.durable_message)
                            .await;
                        message.provider_message
                    }
                    Err(error) if attempt_number < total_attempts => {
                        stream_error = Some(error.clone());
                        attempt_failures.push(ChatAttemptFailure {
                            attempt: attempt_number,
                            max_attempts: total_attempts,
                            model: attempt_agent.model.clone(),
                            error: error.clone(),
                        });
                        state
                            .events
                            .emit(
                                "chat-retry",
                                serde_json::json!({
                                    "conv_id": conv_id,
                                    "attempt": attempt_number + 1,
                                    "max_attempts": total_attempts,
                                    "model": &attempt_agent.model,
                                    "error": error,
                                    "restored_checkpoint": false,
                                }),
                            )
                            .ok();
                        if retry_index + 1 < attempts_per_model {
                            retry_index += 1;
                        } else {
                            model_index += 1;
                            retry_index = 0;
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            };
            (history.clone(), prompt)
        };
        // Every outer agent request uses the same checkpoint projection as
        // interruption recovery and automatic retry. This is idempotent
        // for ordinary textual prompts and aggregates a trailing batch of
        // durable ToolResult messages when present.
        let request_messages = attempt_history
            .iter()
            .chain(std::iter::once(&prompt_message))
            .map(to_serializable)
            .collect::<Vec<_>>();
        if !restoring_checkpoint && !request_restored_from_compaction {
            if let Some(prompt) = request_messages.last().cloned() {
                prompt_checkpoint_writer.seed_initial_prompt(prompt).await;
                if let Some(tag) = run_profile.control_tag {
                    prompt_checkpoint_writer.tag_latest_text_user(tag).await;
                }
                if let Some(plugin_message) = run_profile.plugin_message.clone() {
                    prompt_checkpoint_writer
                        .tag_latest_text_user_with_plugin(
                            plugin_message.tag,
                            plugin_message.user_visible,
                            plugin_message.model_visible,
                        )
                        .await;
                }
            }
        }
        // Re-project from the canonical checkpoint snapshot after applying
        // generic plugin-flow tags. Package prompts stay in the package step;
        // the host never rewrites the stored user-authored command.
        let checkpoint_request_messages = state
            .conversation_snapshots
            .lock()
            .await
            .get(&conv_id)
            .map(|snapshot| checkpoint_agent_messages(&snapshot.messages))
            .unwrap_or_default();
        let request_messages = if checkpoint_request_messages.is_empty() {
            request_messages
        } else {
            checkpoint_request_messages
        };
        let (trace_history, trace_prompt) =
            serializable_request_for_provider_with_roles(&request_messages, &provider_roles)
                .ok_or_else(|| "Checkpoint did not produce a provider request".to_string())?;
        let mut attempt_history = messages_from_serializable(&trace_history);
        let prompt_message = messages_from_serializable(std::slice::from_ref(&trace_prompt))
            .pop()
            .ok_or_else(|| "Checkpoint provider prompt was empty".to_string())?;
        normalize_message_metadata_for_provider(
            attempt_agent.provider.as_str(),
            &mut attempt_history,
        );
        final_attempt_history = attempt_history.clone();

        // Capture this before streaming: it is the request context for this
        // provider attempt, rather than a checkpoint built after the turn.
        let request_trace = serde_json::to_string_pretty(&serde_json::json!({
            "run_kind": run_kind,
            "messages": attempt_history.iter()
                .map(to_serializable)
                .chain(std::iter::once(to_serializable(&prompt_message)))
                .collect::<Vec<_>>(),
        }))
        .unwrap_or_else(|_| text.clone());
        let request_started_at = now_secs();

        // Persist before the provider call so Inspector shows the exact
        // live request even while the agent is still streaming.
        let request_trace_id = persist_chat_request_trace(
            state,
            &conv_id,
            &sid,
            &checkpoint_id,
            &attempt_agent.model,
            &system_prompt,
            &available_tools,
            request_trace,
            request_started_at,
        )
        .await;

        let attempt_result = crate::tools::ACTIVE_CONV_ID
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
                                    attempt_agent,
                                    Some(runtime.state().events.clone()),
                                    |model| {
                                        let agent_builder = rig::agent::AgentBuilder::new(model)
                                            .preamble(system_prompt.as_str())
                                            .add_hook(chat_lifecycle_hook.clone())
                                            .tool_server_handle(tool_server_handle.clone());
                                        let agent_builder = if let Some(params) =
                                            attempt_agent.reasoning_additional_params()
                                        {
                                            agent_builder.additional_params(params)
                                        } else {
                                            agent_builder
                                        };
                                        let agent_builder =
                                            if let Some(tool_choice) = tool_choice.clone() {
                                                agent_builder.tool_choice(tool_choice)
                                            } else {
                                                agent_builder
                                            };
                                        let agent = agent_builder.build();
                                        stream_chat_agent_tracked!(
                                            runtime.as_ref(),
                                            &conv_id,
                                            agent,
                                            prompt_message.clone(),
                                            text.as_str(),
                                            attempt_history.iter().cloned(),
                                            cancel_flag.clone(),
                                            snapshot_q,
                                            pending_fc,
                                            tools_used,
                                            &checkpoint_id,
                                            max_turns,
                                            &config,
                                            attempt_agent,
                                            &system_prompt,
                                            attempt.context_compaction_threshold,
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

        full_response = attempt_result.0;
        was_cancelled = attempt_result.1;
        let _runtime_was_compacted = attempt_result.2;
        runtime_compacted_history = attempt_result.3;
        stream_error = attempt_result.4;
        interrupt = attempt_result.5;
        let attempt_stream_items = attempt_result.6;
        persist_chat_request_result(
            state,
            request_trace_id,
            &full_response,
            was_cancelled,
            &interrupt,
            &stream_error,
            attempt_result.7,
            attempt_result.8,
        )
        .await;
        final_prompt_message = Some(prompt_message);

        if let Some(error) = stream_error.as_ref() {
            let request_sequence = prompt_checkpoint_writer.retry_request_sequence().await;
            if failed_request_sequence != Some(request_sequence) {
                failed_request_sequence = Some(request_sequence);
                retry_index = 0;
                attempt_number = model_index * attempts_per_model + 1;
            }
            attempt_failures.push(ChatAttemptFailure {
                attempt: attempt_number,
                max_attempts: total_attempts,
                model: attempt_agent.model.clone(),
                error: error.clone(),
            });

            if config.context_compaction_enabled
                && should_attempt_context_recovery(
                    error,
                    request_sequence,
                    last_context_compaction_sequence,
                )
            {
                last_context_compaction_sequence = Some(request_sequence);
                let Some((mut history_to_compact, boundary_prompt)) =
                    prompt_checkpoint_writer.latest_request().await?
                else {
                    return Err(
                        "Context-limit recovery checkpoint did not produce a provider request"
                            .to_string(),
                    );
                };
                if !history_to_compact
                    .last()
                    .is_some_and(|message| messages_match(message, &boundary_prompt))
                {
                    history_to_compact.push(boundary_prompt);
                }
                let durable_uncompacted = history_to_compact.clone();
                let (compacted, did_compact, compaction_was_cancelled, compaction_error) =
                    compact_history_middleware(
                        Some(&state.events),
                        Some(&conv_id),
                        &config,
                        attempt_agent,
                        history_to_compact,
                        &system_prompt,
                        "",
                        true,
                        attempt.context_compaction_threshold,
                        Some(cancel_flag.clone()),
                    )
                    .await;
                if compaction_was_cancelled {
                    was_cancelled = true;
                    break 'attempts;
                }
                if let Some(compaction_error) = compaction_error {
                    tracing::warn!(
                        conv_id,
                        error = compaction_error,
                        "context-limit recovery compaction failed"
                    );
                } else if did_compact {
                    let replayed_prompt = prompt_checkpoint_writer
                        .latest_text_user_prompt()
                        .await
                        .ok_or_else(|| {
                            "Context-limit recovery lost the turn's user prompt".to_string()
                        })?;
                    let summary = compacted.first().cloned().ok_or_else(|| {
                        "Context-limit recovery returned an empty summary history".to_string()
                    })?;
                    let mut durable_history = durable_uncompacted;
                    durable_history.push(summary);
                    prompt_checkpoint_writer
                        .persist_compacted(&replayed_prompt, &durable_history)
                        .await
                        .map_err(|error| {
                            format!("Failed to persist context-limit recovery: {error}")
                        })?;
                    retry_request = prompt_checkpoint_writer.latest_request().await?;
                    if retry_request.is_some() {
                        emit_compaction_progress(Some(&state.events), Some(&conv_id), "done", None);
                        continue 'attempts;
                    }
                }
            }
        }
        let should_retry = stream_error.is_some()
            && !was_cancelled
            && interrupt.is_none()
            && attempt_number < total_attempts;
        if should_retry {
            retry_request = match prompt_checkpoint_writer.latest_request().await {
                Ok(request) => request,
                Err(error) => {
                    tracing::warn!(
                        conv_id,
                        error,
                        "failed to restore prompt checkpoint for automatic retry"
                    );
                    None
                }
            };
            if retry_request.is_some() {
                prompt_checkpoint_writer
                    .restore_latest_checkpoint_snapshot()
                    .await?;
                prompt_checkpoint_writer
                    .append_retry_attempt(
                        attempt_stream_items,
                        attempt_number,
                        total_attempts,
                        &attempt_agent.model,
                        stream_error.as_deref().unwrap_or_default(),
                    )
                    .await?;
            }
            if retry_request.is_none() {
                revert_uncommitted_file_changes(&pending_fc).await;
            }
            state
                .events
                .emit(
                    "chat-retry",
                    serde_json::json!({
                        "conv_id": conv_id,
                        "attempt": attempt_number + 1,
                        "max_attempts": total_attempts,
                        "model": &attempt_agent.model,
                        "error": stream_error.as_deref(),
                        "restored_checkpoint": retry_request.is_some(),
                    }),
                )
                .ok();
            if wait_for_chat_retry(retry_delay, &cancel_flag).await {
                was_cancelled = true;
                break 'attempts;
            }
            if retry_index + 1 < attempts_per_model {
                retry_index += 1;
            } else {
                model_index += 1;
                retry_index = 0;
            }
            continue;
        }

        break 'attempts;
    }

    let prompt_message = final_prompt_message
        .clone()
        .ok_or_else(|| "No model attempt was executed".to_string())?;

    let persisted_response = if let Some(ref err) = stream_error {
        if full_response.is_empty() {
            format!("Error: {err}")
        } else {
            format!("{full_response}\n\nError: {err}")
        }
    } else {
        full_response.clone()
    };
    {
        let span = tracing::Span::current();
        // Serialize full conversation (history + current message) so Langfuse shows
        // complete context rather than only the latest turn.
        let mut full_messages = final_attempt_history.clone();
        full_messages.push(prompt_message.clone());
        let prompt_json = serde_json::to_string(&full_messages).unwrap_or_else(|_| text.clone());
        span.record("gen_ai.prompt", prompt_json.as_str());
        span.record("gen_ai.completion", persisted_response.as_str());
    }

    let file_change_ids: Vec<String> = pending_fc.iter().map(|c| c.id.clone()).collect();

    // ── Build the new history ────────────────────────────────────────────────

    // StreamItems have already reduced the turn into the canonical snapshot.

    // ── Write checkpoint ──────────────────────────────────────────────────────

    // The complete snapshot includes the prompt and every observed StreamItem.
    // Terminal persistence only assigns the phase and writes this snapshot.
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
    let lifecycle_run_id = conv_id.clone();
    if interrupt.is_some() {
        let _ = chat_lifecycle_hook
            .run_terminal_automation_event(
                crate::config::AutomationHookEvent::Interrupt,
                &lifecycle_run_id,
                final_attempt_history.len(),
                Some(phase),
            )
            .await;
    }
    let _ = chat_lifecycle_hook
        .run_terminal_automation_event(
            crate::config::AutomationHookEvent::Stop,
            &lifecycle_run_id,
            final_attempt_history.len(),
            Some(phase),
        )
        .await;
    let _ = chat_lifecycle_hook
        .run_terminal_automation_event(
            crate::config::AutomationHookEvent::SessionEnd,
            &lifecycle_run_id,
            final_attempt_history.len(),
            Some(phase),
        )
        .await;
    let (emitted_checkpoint_id, checkpoint_data, step) = prompt_checkpoint_writer
        .persist_terminal_snapshot(
            phase,
            terminal_failure_reason(&attempt_failures).or_else(|| stream_error.clone()),
            file_change_ids.clone(),
            tools_used.clone(),
        )
        .await?;
    let terminal_turn = checkpoint_turn_metadata(
        &checkpoint_data.messages,
        backend_persistence.assistant_msg_id.as_deref(),
        phase,
        now_millis(),
    );

    persist_terminal_file_changes(state, &mut pending_fc, &emitted_checkpoint_id).await;

    let checkpoint_agent_snapshot = checkpoint_agent_messages(&checkpoint_data.messages);

    if was_compacted || runtime_compacted_history.is_some() {
        emit_compaction_progress(Some(&state.events), Some(&conv_id), "done", None);
    }

    {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            if let Some(branch_id) = branch_id.as_ref() {
                let _ = cm
                    .set_branch_head(branch_id.clone(), emitted_checkpoint_id.clone())
                    .await;
            }
            // Keep the durable selected tip in lockstep with the branch head
            // only when this run started on the selected branch. Plugin-owned
            // child branches update their own head without moving the
            // conversation's visible branch underneath the user.
            if select_active_tip {
                let _ = cm
                    .set_active_branch_tip(conv_id.clone(), emitted_checkpoint_id.clone())
                    .await;
            }

            let _ = cm
                .update_conversation(
                    conv_id.clone(),
                    ConvPatch {
                        title: None,
                        title_source: None,
                        pinned: None,
                        updated_at: Some(now_secs()),
                    },
                )
                .await;
        }
    }

    // ── Emit events ───────────────────────────────────────────────────────────

    state
        .events
        .emit(
            "chat-checkpoint",
            serde_json::json!({
                "conv_id": conv_id,
                "checkpoint_id": emitted_checkpoint_id,
                "branch_id": branch_id,
                "metadata": {
                    "step": step,
                    "tools_used": tools_used,
                    "turn": terminal_turn,
                },
                "file_change_ids": file_change_ids,
            }),
        )
        .ok();

    // ── Update in-memory history ──────────────────────────────────────────────

    state
        .conversation_histories
        .lock()
        .await
        .insert(conv_id.clone(), checkpoint_agent_snapshot.clone());
    state
        .conversation_snapshots
        .lock()
        .await
        .insert(conv_id.clone(), checkpoint_data.clone());

    let terminal_event_name = if was_cancelled {
        "chat-cancelled"
    } else if interrupt.is_some() {
        "chat-interrupted"
    } else {
        "chat-done"
    };
    let terminal_status = if was_cancelled {
        "cancelled"
    } else if interrupt.is_some() {
        "interrupted"
    } else if stream_error.is_some() {
        "failed"
    } else {
        "completed"
    };
    let terminal_turn_id = terminal_turn
        .as_ref()
        .map(|turn| turn.id.as_str())
        .unwrap_or("");
    let terminal_response_message_id = terminal_turn
        .as_ref()
        .map(|turn| turn.response_message_id.as_str());
    let terminal_assistant_message_id = backend_persistence.assistant_msg_id.as_deref();
    let terminal_duration_ms = terminal_turn
        .as_ref()
        .and_then(|turn| turn.duration_ms)
        .unwrap_or(-1);
    let terminal_ready_at = std::time::Instant::now();
    tracing::info!(
        target: "openagent::app",
        parent: None,
        conversation_id = %conv_id,
        checkpoint_id = %emitted_checkpoint_id,
        turn_id = terminal_turn_id,
        status = terminal_status,
        terminal_event = terminal_event_name,
        duration_ms = terminal_duration_ms,
        "chat terminal state ready"
    );

    if run_profile.schedule_flash_agents
        && !was_cancelled
        && interrupt.is_none()
        && stream_error.is_none()
    {
        // ── Trigger memory agent ──────────────────────────────────────────────────

        let cfg = config.clone();
        let ws = workspace.clone();
        let history_snap = messages_from_checkpoint(&checkpoint_data.messages);
        let flash_conv_id = conv_id.clone();
        let skip_hook_agent = tools_used.iter().any(|name| name == "schedule_chat_hook");

        schedule_flash_agents(
            state,
            cfg,
            history_snap,
            ws,
            skip_hook_agent,
            Some(flash_conv_id),
            run_kind,
        )
        .await;
    }

    // Terminal events are the client's handoff signal for a queued follow-up.
    // Release the per-conversation guard first so an event handler can submit
    // that follow-up immediately without colliding with this completed run.
    emit_after_run_guard_released(_run_guard, || {
        let emit_result = if was_cancelled {
            state.events.emit(
                "chat-cancelled",
                serde_json::json!({
                    "conv_id": conv_id,
                    "asst_msg_id": terminal_assistant_message_id,
                    "turn_id": terminal_response_message_id,
                }),
            )
        } else if let Some(ref intr) = interrupt {
            state.events.emit(
                "chat-interrupted",
                serde_json::json!({
                    "conv_id": conv_id,
                    "request_id": intr.request.request_id,
                    "kind": "ask_user",
                    "asst_msg_id": terminal_assistant_message_id,
                    "turn_id": terminal_response_message_id,
                }),
            )
        } else {
            state.events.emit(
                "chat-done",
                serde_json::json!({
                    "conv_id": conv_id,
                    "asst_msg_id": terminal_assistant_message_id,
                    "turn_id": terminal_response_message_id,
                    "error": stream_error,
                }),
            )
        };
        let handoff_delay_ms = terminal_ready_at.elapsed().as_millis() as u64;
        match emit_result {
            Ok(()) => tracing::info!(
                target: "openagent::app",
                parent: None,
                conversation_id = %conv_id,
                checkpoint_id = %emitted_checkpoint_id,
                turn_id = terminal_turn_id,
                status = terminal_status,
                terminal_event = terminal_event_name,
                handoff_delay_ms,
                "chat terminal event emitted"
            ),
            Err(error) => tracing::warn!(
                target: "openagent::app",
                parent: None,
                conversation_id = %conv_id,
                checkpoint_id = %emitted_checkpoint_id,
                turn_id = terminal_turn_id,
                status = terminal_status,
                terminal_event = terminal_event_name,
                handoff_delay_ms,
                error = %error,
                "chat terminal event emission failed"
            ),
        }
    });

    Ok(ChatTurnOutcome {
        conv_id,
        persisted_response,
        was_cancelled,
        stream_error,
        interrupted: interrupt.is_some(),
    })
}

pub struct BackgroundChatHookResult {
    pub conv_id: String,
    pub title: String,
    pub triggered_at: i64,
}

#[cfg(test)]
mod plugin_continuation_tests {
    use super::*;

    #[tokio::test]
    async fn hidden_wake_preserves_approval_checkpoint_and_cancelled_flag() {
        let root = tempfile::tempdir().unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .sqlite_store(root.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        let conv_id = "waiting-plugin".to_string();
        runtime
            .facade()
            .create_conversation(openagent_protocol::CreateConversationRequest {
                id: conv_id.clone(),
                title: "Waiting".to_string(),
                workspace: String::new(),
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .unwrap();
        let snapshot = CheckpointData {
            messages: Vec::new(),
            file_change_ids: Vec::new(),
            phase: Some(CheckpointPhase::Interrupted),
            flow: None,
        };
        {
            let memory = runtime.state().conversation_memory.lock().await;
            let memory = memory.as_ref().unwrap();
            memory
                .create_checkpoint(
                    conv_id.clone(),
                    "approval".to_string(),
                    None,
                    "{}".to_string(),
                    &snapshot,
                )
                .await
                .unwrap();
            memory
                .set_active_branch_tip(conv_id.clone(), "approval".to_string())
                .await
                .unwrap();
        }
        for cancelled in [false, true] {
            let flag = Arc::new(crate::state::ChatCancellation::new());
            if cancelled {
                flag.cancel();
            }
            runtime
                .state()
                .cancel_flags
                .lock()
                .await
                .insert(conv_id.clone(), flag.clone());
            let result = send_chat_message_inner_with_profile(
                runtime.clone(),
                runtime.state(),
                conv_id.clone(),
                "chat",
                "hidden wake".to_string(),
                Some("approval".to_string()),
                None,
                Vec::new(),
                Vec::new(),
                None,
                BackendChatMessagePersistence {
                    user_msg: None,
                    assistant_msg_id: None,
                },
                None,
                None,
                None,
                ChatRunProfile {
                    plugin_owned: true,
                    plugin_message: Some(PluginMessageProfile {
                        tag: "plugin:fixture:control".to_string(),
                        user_visible: false,
                        model_visible: true,
                    }),
                    ..Default::default()
                },
            )
            .await;
            assert!(result.unwrap_err().contains(if cancelled {
                "cancelled"
            } else {
                "interrupted"
            }));
            assert_eq!(flag.is_cancelled(), cancelled);
            let memory = runtime.state().conversation_memory.lock().await;
            let memory = memory.as_ref().unwrap();
            assert_eq!(
                memory.get_active_branch_tip(conv_id.clone()).await.unwrap(),
                Some("approval".to_string())
            );
            let (_, unchanged) = memory
                .get_checkpoint("approval".to_string())
                .await
                .unwrap()
                .unwrap();
            assert!(unchanged.messages.is_empty());
            assert_eq!(unchanged.phase, Some(CheckpointPhase::Interrupted));
        }
    }
}

pub async fn run_background_chat_hook(
    runtime: Arc<OpenAgentRuntime>,
    conv_id: Option<String>,
    role_id: Option<String>,
    text: String,
) -> Result<BackgroundChatHookResult, String> {
    let state = runtime.state();
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let now = now_secs();

    let (target_conv_id, is_new) = if let Some(id) = conv_id.filter(|id| !id.trim().is_empty()) {
        (id, false)
    } else {
        (uuid::Uuid::new_v4().to_string(), true)
    };

    if !is_new {
        if let Some(role_id) = role_id.clone() {
            let mem = state.conversation_memory.lock().await;
            if let Some(cm) = mem.as_ref() {
                cm.set_conversation_role(target_conv_id.clone(), Some(role_id))
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
    }

    let parent_checkpoint_id = {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            cm.get_latest_checkpoint(target_conv_id.clone())
                .await
                .ok()
                .flatten()
                .map(|(meta, _)| meta.checkpoint_id)
        } else {
            None
        }
    };

    let user_msg_id = uuid::Uuid::new_v4().to_string();
    let assistant_msg_id = uuid::Uuid::new_v4().to_string();
    let title: String = text.chars().take(48).collect();
    let message_timestamp = now_millis();
    let user_msg = ChatMessageRecord {
        id: user_msg_id.clone(),
        conv_id: target_conv_id.clone(),
        checkpoint_id: None,
        role: "user".to_string(),
        content: text.clone(),
        items: None,
        aborted: false,
        timestamp: message_timestamp,
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: Vec::new(),
        plugin_tags: Vec::new(),
    };
    {
        let mem = state.conversation_memory.lock().await;
        if let Some(ref cm) = *mem {
            if is_new {
                cm.create_conversation(ConversationMeta {
                    id: target_conv_id.clone(),
                    title: if title.is_empty() {
                        "Scheduled chat".to_string()
                    } else {
                        title.clone()
                    },
                    workspace: workspace.clone(),
                    created_at: now,
                    updated_at: now,
                    pinned: false,
                    is_last_active: false,
                    parent_conv_id: None,
                    compacted_from_conv_id: None,
                    flow_kind: None,
                    flow_status: None,
                    role_id: role_id.clone(),
                })
                .await
                .map_err(|e| e.to_string())?;
            }
        }
    }

    emit_chat_run_started(
        state,
        &target_conv_id,
        &text,
        &user_msg_id,
        &assistant_msg_id,
        "hook",
        is_new,
    )
    .await
    .ok();

    send_chat_message_inner(
        runtime.clone(),
        state,
        target_conv_id.clone(),
        "hook",
        text,
        parent_checkpoint_id,
        None,
        Vec::new(),
        Vec::new(),
        None,
        BackendChatMessagePersistence {
            user_msg: Some(user_msg),
            assistant_msg_id: Some(assistant_msg_id),
        },
        Some(user_msg_id),
        None,
        None,
    )
    .await?;
    let conversation_title = {
        let mem = state.conversation_memory.lock().await;
        if let Some(cm) = mem.as_ref() {
            cm.get_conversation(target_conv_id.clone())
                .await
                .ok()
                .flatten()
                .map(|conversation| conversation.title)
                .unwrap_or(title)
        } else {
            title
        }
    };
    Ok(BackgroundChatHookResult {
        conv_id: target_conv_id,
        title: conversation_title,
        triggered_at: now_secs(),
    })
}

#[cfg(test)]
mod retry_delay_tests {
    use super::{
        is_context_window_error, should_attempt_context_recovery, terminal_failure_reason,
        tool_available_for_run, wait_for_chat_retry, ChatAttemptFailure,
    };
    use crate::state::ChatCancellation;
    use std::{sync::Arc, time::Duration};

    #[tokio::test]
    async fn retry_delay_returns_immediately_when_cancelled() {
        let cancellation = Arc::new(ChatCancellation::new());
        cancellation.cancel();

        let result = tokio::time::timeout(
            Duration::from_millis(100),
            wait_for_chat_retry(Duration::from_secs(60), &cancellation),
        )
        .await;

        assert_eq!(result, Ok(true));
    }

    #[tokio::test]
    async fn retry_delay_completes_when_not_cancelled() {
        let cancellation = Arc::new(ChatCancellation::new());

        assert!(!wait_for_chat_retry(Duration::from_millis(1), &cancellation).await);
    }

    #[test]
    fn context_window_errors_trigger_recovery_compaction() {
        for error in [
            "ProviderResponseError: Context size has been exceeded.",
            "context_length_exceeded",
            "This model's maximum context length is 32768 tokens",
            "Prompt is too long for this model",
            "Too many tokens in the input",
        ] {
            assert!(
                is_context_window_error(error),
                "unrecognized error: {error}"
            );
        }

        assert!(!is_context_window_error("request timed out"));
        assert!(!is_context_window_error(
            "provider is temporarily unavailable"
        ));
    }

    #[test]
    fn context_recovery_does_not_recompact_its_immediate_replay() {
        let error = "Context size has been exceeded.";
        assert!(should_attempt_context_recovery(error, 7, None));
        assert!(!should_attempt_context_recovery(error, 8, Some(7)));
        assert!(should_attempt_context_recovery(error, 9, Some(7)));
    }

    #[test]
    fn terminal_failure_reason_preserves_a_single_error() {
        let failures = vec![ChatAttemptFailure {
            attempt: 1,
            max_attempts: 1,
            model: "primary".into(),
            error: "request failed".into(),
        }];

        assert_eq!(
            terminal_failure_reason(&failures).as_deref(),
            Some("request failed")
        );
    }

    #[test]
    fn terminal_failure_reason_keeps_every_model_attempt() {
        let failures = vec![
            ChatAttemptFailure {
                attempt: 1,
                max_attempts: 2,
                model: "primary".into(),
                error: "upstream unavailable".into(),
            },
            ChatAttemptFailure {
                attempt: 2,
                max_attempts: 2,
                model: "fallback".into(),
                error: "invalid image payload".into(),
            },
        ];

        assert_eq!(
            terminal_failure_reason(&failures).as_deref(),
            Some(
                "[1/2] primary\nupstream unavailable\n\n\
                 [2/2] fallback\ninvalid image payload"
            )
        );
    }

    #[test]
    fn package_runs_do_not_hide_package_tools() {
        assert!(tool_available_for_run(
            "plugin",
            "plugin:alpha:update",
            false
        ));
        assert!(tool_available_for_run("plugin", "plugin:beta:read", false));
        assert!(tool_available_for_run("chat", "plugin:gamma:send", false));
        assert!(!tool_available_for_run("chat", "view_image", false));
        assert!(tool_available_for_run("chat", "view_image", true));
    }
}
