use super::*;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ChatRunStartedEvent {
    pub conv_id: String,
    pub message: String,
    pub msg_id: String,
    pub asst_msg_id: String,
    pub workspace: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub pinned: bool,
    pub parent_conv_id: Option<String>,
    pub compacted_from_conv_id: Option<String>,
    pub flow_kind: Option<String>,
    pub flow_status: Option<String>,
    pub role_id: Option<String>,
    pub source: &'static str,
    pub is_new: bool,
    pub user_visible: bool,
}

/// Announce a turn that was started outside the desktop composer.
///
/// Runtime stream events intentionally stay transport-neutral. This leading
/// event gives desktop projections enough durable identity and metadata to
/// create the sidebar row before the first model chunk arrives.
pub(crate) async fn emit_chat_run_started(
    state: &AppState,
    conv_id: &str,
    message: &str,
    msg_id: &str,
    asst_msg_id: &str,
    source: &'static str,
    is_new: bool,
) -> Result<(), String> {
    let conversation = {
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?
            .get_conversation(conv_id.to_string())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Conversation not found".to_string())?
    };
    state
        .events
        .emit(
            "chat-run-started",
            ChatRunStartedEvent {
                conv_id: conversation.id,
                message: if source == "condition_hook" {
                    String::new()
                } else {
                    message.to_string()
                },
                msg_id: msg_id.to_string(),
                asst_msg_id: asst_msg_id.to_string(),
                workspace: conversation.workspace,
                title: conversation.title,
                created_at: conversation.created_at,
                updated_at: conversation.updated_at,
                pinned: conversation.pinned,
                parent_conv_id: conversation.parent_conv_id,
                compacted_from_conv_id: conversation.compacted_from_conv_id,
                flow_kind: conversation.flow_kind,
                flow_status: conversation.flow_status,
                role_id: conversation.role_id,
                source,
                is_new,
                user_visible: source != "condition_hook",
            },
        )
        .map_err(|error| error.to_string())
}

/// A tool call for which the durable conversation stream does not yet contain
/// a matching tool result.  Provider protocols require every tool call to be
/// resolved before the next user prompt is sent.
#[derive(Clone, Debug)]
pub(super) struct PendingToolCall {
    pub id: String,
    pub call_id: Option<String>,
    pub name: String,
    pub arguments: serde_json::Value,
}

pub(super) fn unresolved_tool_calls(history: &[Message]) -> Vec<PendingToolCall> {
    let resolved_ids = history
        .iter()
        .filter_map(|message| match message {
            Message::User { content } => Some(content),
            _ => None,
        })
        .flat_map(|content| content.iter())
        .filter_map(|content| match content {
            UserContent::ToolResult(result) => Some(result.id.clone()),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();

    history
        .iter()
        .filter_map(|message| match message {
            Message::Assistant { content, .. } => Some(content),
            _ => None,
        })
        .flat_map(|content| content.iter())
        .filter_map(|content| match content {
            AssistantContent::ToolCall(call) if !resolved_ids.contains(&call.id) => {
                Some(PendingToolCall {
                    id: call.id.clone(),
                    call_id: call.call_id.clone(),
                    name: call.function.name.clone(),
                    arguments: call.function.arguments.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

/// Match a persisted approval request to its exact provider tool call. Only
/// ask_user uses a generated request id and may fall back to the latest pending
/// call; a stale tool-approval id must never approve a different call.
pub(super) fn pending_interrupt_call(
    pending_calls: &[PendingToolCall],
    interrupt_id: &str,
) -> Option<PendingToolCall> {
    pending_calls
        .iter()
        .find(|call| call.id == interrupt_id)
        .or_else(|| pending_calls.last().filter(|call| call.name == "ask_user"))
        .cloned()
}

pub(super) fn tool_result_message(call: &PendingToolCall, output: String) -> Message {
    Message::User {
        content: OneOrMany::one(if let Some(call_id) = call.call_id.clone() {
            UserContent::tool_result_with_call_id(
                call.id.clone(),
                call_id,
                OneOrMany::one(ToolResultContent::text(output)),
            )
        } else {
            UserContent::tool_result(
                call.id.clone(),
                OneOrMany::one(ToolResultContent::text(output)),
            )
        }),
    }
}

pub(super) fn messages_match(a: &Message, b: &Message) -> bool {
    serde_json::to_value(to_serializable(a)).ok() == serde_json::to_value(to_serializable(b)).ok()
}

enum CompactionRequestOutcome<T> {
    Completed(Result<T, String>),
    Cancelled,
}

async fn await_compaction_request<T, F>(
    request: F,
    cancellation: Option<&Arc<crate::state::ChatCancellation>>,
) -> CompactionRequestOutcome<T>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let Some(cancellation) = cancellation else {
        return CompactionRequestOutcome::Completed(request.await);
    };
    let mut cancel_rx = cancellation.subscribe();
    let _active_model_request = cancellation.begin_model_request();
    if cancellation.is_cancelled() {
        return CompactionRequestOutcome::Cancelled;
    }
    tokio::pin!(request);
    tokio::select! {
        biased;
        changed = cancel_rx.changed() => {
            if changed.is_ok() && *cancel_rx.borrow() {
                CompactionRequestOutcome::Cancelled
            } else {
                CompactionRequestOutcome::Completed(request.await)
            }
        }
        result = &mut request => CompactionRequestOutcome::Completed(result),
    }
}

pub(super) async fn compact_history_middleware(
    events: Option<&crate::RuntimeEventEmitter>,
    conv_id: Option<&str>,
    config: &Config,
    fallback_agent: &AgentConfig,
    history: Vec<Message>,
    system_prompt: &str,
    pending_text: &str,
    force: bool,
    context_compaction_threshold: usize,
    cancellation: Option<Arc<crate::state::ChatCancellation>>,
) -> (Vec<Message>, bool, bool, Option<String>) {
    let runtime_messages = history.iter().map(to_serializable).collect::<Vec<_>>();
    let provider_history = messages_for_provider_from_serializable(&runtime_messages);
    if !force && !config.context_compaction_enabled {
        return (provider_history, false, false, None);
    }
    let threshold = if force {
        1
    } else {
        context_compaction_threshold
    };
    if force {
        emit_compaction_progress(events, conv_id, "checking", None);
    }
    // The checkpoint model stays complete. Only the provider projection starts
    // at the newest compacted-summary boundary; old tool rounds remain in the
    // durable transcript rather than being replaced by this request context.
    let provider_messages = provider_history
        .iter()
        .map(to_serializable)
        .collect::<Vec<_>>();
    let recent_timeline = crate::context_compaction::format_recent_checkpoint_timeline(
        &provider_messages,
        config.context_compaction_recent_message_count,
    );
    let plan = if force {
        plan_forced_compaction(&provider_messages)
    } else {
        plan_compaction(&provider_messages, pending_text, threshold)
    };
    let Some(_plan) = plan else {
        if force {
            emit_compaction_progress(events, conv_id, "skipped", None);
        }
        return (provider_history, false, false, None);
    };
    if !force {
        emit_compaction_progress(events, conv_id, "checking", None);
    }

    let summary_agent = fallback_agent.clone();
    if !crate::model::model_credentials_available(&summary_agent) {
        emit_compaction_progress(
            events,
            conv_id,
            "failed",
            Some("No compaction model configured"),
        );
        return (
            history,
            false,
            false,
            Some("No compaction model configured".to_string()),
        );
    }

    emit_compaction_progress(events, conv_id, "summarizing", None);
    let summary_budget = crate::context_compaction::summary_token_budget(
        system_prompt,
        pending_text,
        &recent_timeline,
        context_compaction_threshold,
    );
    if summary_budget == 0 {
        let error = "Context compaction has no room after the system prompt";
        tracing::warn!("{error}");
        emit_compaction_progress(events, conv_id, "failed", Some(error));
        return (provider_history, false, false, Some(error.to_string()));
    }
    let task = format!(
        "{}\n\nMaximum summary size: {summary_budget} estimated tokens.\nReturn the summary directly as Markdown; do not call tools or add commentary.",
        crate::context_compaction::build_summary_instruction(
            &config.language,
            &config.context_compaction_prompt,
        )
    );
    let attempts = config.model_retry.retry_count.saturating_add(1).max(1);
    let mut result = CompactionRequestOutcome::Completed(Err(String::new()));
    for attempt in 0..attempts {
        let request = crate::commands::request_chat_compaction_summary(
            &summary_agent,
            system_prompt,
            &provider_history,
            &task,
        );
        let request = async move {
            match conv_id {
                Some(conv_id) => {
                    crate::tools::ACTIVE_CONV_ID
                        .scope(conv_id.to_string(), request)
                        .await
                }
                None => request.await,
            }
        };
        result = await_compaction_request(request, cancellation.as_ref()).await;
        if matches!(result, CompactionRequestOutcome::Cancelled) {
            break;
        }
        if matches!(&result, CompactionRequestOutcome::Completed(Ok(_))) {
            break;
        }
        if attempt + 1 < attempts && config.model_retry.retry_delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                config.model_retry.retry_delay_ms,
            ))
            .await;
        }
    }

    match result {
        CompactionRequestOutcome::Cancelled => {
            emit_compaction_progress(events, conv_id, "done", None);
            (provider_history, false, true, None)
        }
        CompactionRequestOutcome::Completed(Ok(response)) => {
            match parse_summary_response(&response) {
                Some(summary) => (
                    messages_from_serializable(&build_compacted_history(summary, recent_timeline)),
                    true,
                    false,
                    None,
                ),
                None => {
                    let error = "Compaction model returned an empty summary";
                    tracing::warn!("{error}");
                    emit_compaction_progress(events, conv_id, "failed", Some(error));
                    (provider_history, false, false, Some(error.to_string()))
                }
            }
        }
        CompactionRequestOutcome::Completed(Err(error)) => {
            tracing::warn!("Context compaction failed: {error}");
            emit_compaction_progress(events, conv_id, "failed", Some(&error));
            (provider_history, false, false, Some(error))
        }
    }
}

pub(super) fn emit_compaction_progress(
    events: Option<&crate::RuntimeEventEmitter>,
    conv_id: Option<&str>,
    stage: &str,
    error: Option<&str>,
) {
    let (Some(events), Some(conv_id)) = (events, conv_id) else {
        return;
    };
    events
        .emit(
            "context-compaction-progress",
            serde_json::json!({
                "conv_id": conv_id,
                "stage": stage,
                "error": error,
            }),
        )
        .ok();
}

/// Append a durable compaction boundary to the latest checkpoint. Older
/// checkpoints stay in the normal chain for rendering, editing, and rollback;
/// provider requests resume from the newest tagged summary.
pub(super) async fn persist_compacted_history(
    state: &AppState,
    conv_id: &str,
    history: &[Message],
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    let Some(cm) = mem.as_ref() else {
        return Ok(());
    };
    let Some((meta, mut previous)) = cm
        .get_latest_checkpoint(conv_id.to_string())
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let mut summary_messages: Vec<_> = history.iter().map(to_serializable).collect();
    if !crate::checkpoint::tag_context_compaction_boundary(&mut summary_messages) {
        return Err("Compacted history did not contain a user boundary".to_string());
    }
    for message in summary_messages {
        append_serializable_message(&mut previous.messages, message);
    }
    let updated = cm
        .update_checkpoint_data(meta.checkpoint_id, &previous)
        .await
        .map_err(|e| e.to_string())?;
    if !updated {
        return Err("Latest checkpoint disappeared while persisting compaction".to_string());
    }
    Ok(())
}

pub(super) async fn compact_conversation(
    runtime: &OpenAgentRuntime,
    state: &AppState,
    conv_id: String,
    model_binding: Option<ChatModelBinding>,
) -> Result<bool, String> {
    let config = state.config.lock().await.clone();
    let workspace = state.current_workspace.lock().await.clone();
    let chat_agent = selected_chat_agent(&config, model_binding.as_ref())?;
    let context_compaction_threshold =
        selected_chat_compaction_threshold(&config, model_binding.as_ref());
    if !crate::model::model_credentials_available(&chat_agent) {
        return Err(t(runtime, "api_key_not_configured"));
    }

    let stored_messages = {
        let mut histories = state.conversation_histories.lock().await;
        if !histories.contains_key(&conv_id) {
            let mem = state.conversation_memory.lock().await;
            let loaded = if let Some(ref cm) = *mem {
                cm.get_latest_checkpoint(conv_id.clone())
                    .await
                    .ok()
                    .flatten()
                    .map(|(_, data)| checkpoint_agent_messages(&data.messages))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            histories.insert(conv_id.clone(), loaded);
        }
        histories.get(&conv_id).cloned().unwrap_or_default()
    };
    let history = messages_from_serializable(&stored_messages);

    let cancel_flag = {
        let mut flags = state.cancel_flags.lock().await;
        let flag = flags
            .entry(conv_id.clone())
            .or_insert_with(|| Arc::new(crate::state::ChatCancellation::new()));
        flag.reset();
        flag.clone()
    };
    let active_role = load_conversation_role(state, &conv_id).await;
    let system_prompt = build_system_prompt(
        workspace.as_deref(),
        &config,
        false,
        Some(cancel_flag.clone()),
        state.agent_plugin_roots.as_ref(),
        active_role.as_ref(),
    )
    .await;
    let (history, was_compacted, was_cancelled, compaction_error) = compact_history_middleware(
        Some(&state.events),
        Some(&conv_id),
        &config,
        &chat_agent,
        history,
        &system_prompt,
        "",
        true,
        context_compaction_threshold,
        Some(cancel_flag),
    )
    .await;
    if was_cancelled {
        return Ok(false);
    }
    if let Some(error) = compaction_error {
        return Err(error);
    }
    if !was_compacted {
        return Ok(false);
    }

    persist_compacted_history(state, &conv_id, &history).await?;
    // `history` is the small provider projection returned by compaction. Keep
    // the in-memory cache aligned with the complete checkpoint instead.
    let complete_history = {
        let memory = state.conversation_memory.lock().await;
        if let Some(cm) = memory.as_ref() {
            cm.get_latest_checkpoint(conv_id.clone())
                .await
                .map_err(|error| error.to_string())?
                .map(|(_, checkpoint)| checkpoint_agent_messages(&checkpoint.messages))
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    state
        .conversation_histories
        .lock()
        .await
        .insert(conv_id.clone(), complete_history);
    emit_compaction_progress(Some(&state.events), Some(&conv_id), "done", None);
    Ok(true)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ChatInterrupt {
    pub(super) request: AskUserRequestPayload,
    pub(super) history: Vec<Message>,
}

pub(super) fn selected_chat_agent(
    config: &Config,
    binding: Option<&ChatModelBinding>,
) -> Result<AgentConfig, String> {
    crate::config::agent_for_binding(config, &selected_chat_model_binding(config, binding))
}

pub(super) fn selected_chat_compaction_threshold(
    config: &Config,
    binding: Option<&ChatModelBinding>,
) -> usize {
    crate::config::context_compaction_threshold_for_binding(
        config,
        &selected_chat_model_binding(config, binding),
    )
}

fn selected_chat_model_binding(
    config: &Config,
    binding: Option<&ChatModelBinding>,
) -> DefaultModelBinding {
    binding
        .map(|binding| DefaultModelBinding {
            provider_id: binding.provider_id.clone(),
            model: binding.model.clone(),
        })
        .unwrap_or_else(|| config.defaults.chat_model.clone())
}

#[derive(Clone)]
pub(super) struct ChatModelAttempt {
    pub(super) agent: AgentConfig,
    pub(super) context_compaction_threshold: usize,
}

pub(super) fn agent_from_binding(
    config: &Config,
    binding: &DefaultModelBinding,
) -> Result<AgentConfig, String> {
    crate::config::agent_for_binding(config, binding)
}

pub(super) fn chat_model_attempt_queue(
    config: &Config,
    selected: AgentConfig,
    binding: Option<&ChatModelBinding>,
) -> Vec<ChatModelAttempt> {
    let mut queue = vec![ChatModelAttempt {
        agent: selected,
        context_compaction_threshold: selected_chat_compaction_threshold(config, binding),
    }];
    let mut seen = queue
        .iter()
        .map(|attempt| {
            (
                attempt.agent.provider.clone(),
                attempt.agent.model.clone(),
                attempt.agent.api_key.clone(),
                attempt.agent.base_url.clone(),
                attempt.agent.openai_api_mode,
            )
        })
        .collect::<Vec<_>>();

    let selected_binding = binding.map(|item| DefaultModelBinding {
        provider_id: item.provider_id.clone(),
        model: item.model.clone(),
    });

    for retry_binding in &config.model_retry.chat_queue {
        if selected_binding
            .as_ref()
            .is_some_and(|selected| selected == retry_binding)
        {
            continue;
        }
        let Ok(agent) = agent_from_binding(config, retry_binding) else {
            continue;
        };
        let key = (
            agent.provider.clone(),
            agent.model.clone(),
            agent.api_key.clone(),
            agent.base_url.clone(),
            agent.openai_api_mode,
        );
        if seen.iter().any(|existing| existing == &key) {
            continue;
        }
        seen.push(key);
        queue.push(ChatModelAttempt {
            agent,
            context_compaction_threshold: crate::config::context_compaction_threshold_for_binding(
                config,
                retry_binding,
            ),
        });
    }

    queue
}

pub(super) fn chat_model_attempt_plan(
    config: &Config,
    selected: AgentConfig,
    binding: Option<&ChatModelBinding>,
) -> (Vec<ChatModelAttempt>, usize) {
    if config.agent_turn_limit_enabled {
        // A retry starts a fresh Rig stream with a fresh turn budget. Retrying
        // would therefore let a request exceed the user-selected turn limit.
        return (
            vec![ChatModelAttempt {
                agent: selected,
                context_compaction_threshold: selected_chat_compaction_threshold(config, binding),
            }],
            1,
        );
    }

    (
        chat_model_attempt_queue(config, selected, binding),
        config.model_retry.retry_count.saturating_add(1).max(1),
    )
}

pub(super) fn flash_model_attempt_queue(
    config: &Config,
    selected: AgentConfig,
) -> Vec<AgentConfig> {
    let mut queue = vec![selected];
    let mut seen = queue
        .iter()
        .map(|agent| {
            (
                agent.provider.clone(),
                agent.model.clone(),
                agent.api_key.clone(),
                agent.base_url.clone(),
                agent.openai_api_mode,
            )
        })
        .collect::<Vec<_>>();

    for retry_binding in &config.model_retry.flash_queue {
        let Ok(agent) = agent_from_binding(config, retry_binding) else {
            continue;
        };
        let key = (
            agent.provider.clone(),
            agent.model.clone(),
            agent.api_key.clone(),
            agent.base_url.clone(),
            agent.openai_api_mode,
        );
        if seen.iter().any(|existing| existing == &key) {
            continue;
        }
        seen.push(key);
        queue.push(agent);
    }

    queue
}

pub(super) async fn revert_uncommitted_file_changes(changes: &[FileChange]) {
    for change in changes.iter().rev() {
        if let Some(ref old_content_z) = change.old_content_z {
            if let Ok(old_content) = zstd::decode_all(old_content_z.as_slice()) {
                let _ = tokio::fs::write(&change.path, old_content).await;
            }
        } else {
            let _ = tokio::fs::remove_file(&change.path).await;
        }
    }
}

/// Materialize file changes after a tool has already run.
///
/// Normal streamed tool calls capture their pre-write snapshots in
/// `providers.rs` and consume them when the matching result arrives. An
/// approval resume executes the approved call before starting that stream, so
/// it must use the same post-write materialization path explicitly.
pub(super) async fn file_changes_from_snapshots(
    snapshots: Vec<(String, Option<String>, String)>,
    conv_id: &str,
    checkpoint_id: &str,
    seq_start: usize,
) -> Vec<FileChange> {
    let mut changes = Vec::new();
    for (path, old_content, operation) in snapshots {
        let new_content = tokio::fs::read_to_string(&path).await.ok();
        let new_text = new_content.clone().unwrap_or_default();
        if old_content.as_deref() == new_content.as_deref() {
            continue;
        }

        let new_hash = format!("{:x}", sha2::Sha256::digest(new_text.as_bytes()));
        let (old_patch, old_content_z) = if let Some(ref old) = old_content {
            let patch = diffy::create_patch(&new_text, old).to_string();
            let compressed = zstd::encode_all(old.as_bytes(), 3).ok();
            (Some(patch), compressed)
        } else {
            (None, None)
        };
        let new_content_z = zstd::encode_all(new_text.as_bytes(), 3).ok();
        changes.push(FileChange {
            projection: None,
            id: uuid::Uuid::new_v4().to_string(),
            conv_id: conv_id.to_string(),
            checkpoint_id: checkpoint_id.to_string(),
            path,
            operation,
            old_patch,
            old_content_z,
            new_content_z,
            new_hash: Some(new_hash),
            seq: (seq_start + changes.len()) as i64,
            created_at: now_secs(),
        });
    }
    changes
}

fn bind_file_changes_to_checkpoint(changes: &mut [FileChange], checkpoint_id: &str) {
    // Tool execution starts before the terminal checkpoint exists, so its
    // tracking ID must be replaced before branch-scoped records become durable.
    for change in changes.iter_mut() {
        change.checkpoint_id = checkpoint_id.to_string();
    }
}

pub(super) async fn project_live_file_change(
    state: &AppState,
    conv_id: &str,
    tracking_id: &str,
    pending: &[FileChange],
    mut change: FileChange,
) -> FileChange {
    let memory = state.conversation_memory.lock().await;
    if let Some(memory) = memory.as_ref() {
        match memory
            .project_live_file_changes(conv_id.into(), tracking_id.into(), pending.to_vec())
            .await
        {
            Ok(projected) => {
                if let Some(projected) = projected.into_iter().find(|item| item.id == change.id) {
                    return projected;
                }
            }
            Err(error) => tracing::warn!(%error, "file-change projection unavailable"),
        }
    }
    let mut projection = crate::file_change_projection::project_file_chain(&[&change]);
    projection.available = false;
    projection.diff = None;
    change.projection = Some(projection);
    change
}

pub(super) async fn persist_terminal_file_changes(
    state: &AppState,
    changes: &mut [FileChange],
    checkpoint_id: &str,
) {
    bind_file_changes_to_checkpoint(changes, checkpoint_id);

    let memory = state.conversation_memory.lock().await;
    if let Some(memory) = memory.as_ref() {
        for change in changes {
            if let Err(error) = memory.insert_file_change(change.clone()).await {
                tracing::warn!(
                    change_id = %change.id,
                    checkpoint_id,
                    error = %error,
                    "failed to persist terminal file change"
                );
            }
        }
    }
}

pub(super) struct BuiltUserPrompt {
    pub provider_message: Message,
    pub durable_message: SerializableMessage,
}

fn text_attachment_mime_type(extension: &str) -> &'static str {
    match extension {
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "md" | "markdown" => "text/markdown",
        "rtf" => "application/rtf",
        "svg" => "image/svg+xml",
        "js" | "jsx" => "text/javascript",
        "ts" | "tsx" => "text/typescript",
        "py" => "text/x-python",
        _ => "text/plain",
    }
}

pub(super) async fn build_user_prompt(
    runtime: &crate::state::OpenAgentRuntime,
    text: &str,
    memory_entries: &[String],
    contexts: &[UserMessageContext],
    attachment_paths: &[String],
    provider: &str,
    openai_api_mode: crate::config::OpenAiApiMode,
    model: &str,
    supports_vision: bool,
    workspace: Option<&str>,
    attachment_store: Option<&ConversationMemory>,
) -> Result<BuiltUserPrompt, String> {
    if attachment_paths.len() > 8 {
        return Err("A maximum of 8 attachments is supported".to_string());
    }
    if contexts.len() > 8 {
        return Err("A maximum of 8 quoted contexts is supported".to_string());
    }
    if contexts
        .iter()
        .map(|context| match context {
            UserMessageContext::Quote { text, .. } => text.len(),
        })
        .sum::<usize>()
        > 64 * 1024
    {
        return Err("Quoted context exceeds 64 KB".to_string());
    }

    let mut content = Vec::new();
    let mut durable_content = Vec::new();
    let message_metadata = crate::context::current_user_message_metadata();
    content.push(crate::checkpoint::provider_message_metadata_user_content(
        &message_metadata,
    ));
    durable_content.push(SerializableContent::ProviderMetadata {
        metadata: message_metadata,
    });
    if !memory_entries.is_empty() {
        content.push(crate::checkpoint::memory_context_user_content(
            memory_entries,
        ));
        durable_content.push(SerializableContent::Memory {
            entries: memory_entries.to_vec(),
        });
    }
    for context in contexts {
        match context {
            UserMessageContext::Quote {
                text,
                source_message_id,
            } if !text.trim().is_empty() => {
                content.push(crate::checkpoint::quoted_context_user_content(
                    text,
                    source_message_id.as_deref(),
                ));
                durable_content.push(SerializableContent::Quote {
                    text: text.clone(),
                    source_message_id: source_message_id.clone(),
                });
            }
            UserMessageContext::Quote { .. } => {}
        }
    }
    content.push(UserContent::Text(Text {
        text: text.to_string(),
        additional_params: None,
    }));
    durable_content.push(SerializableContent::Text {
        text: text.to_string(),
    });

    if let Some(drafts_context) = load_mentioned_drafts_context(runtime, text, workspace).await {
        content.push(UserContent::Text(Text {
            text: drafts_context.clone(),
            additional_params: None,
        }));
        durable_content.push(SerializableContent::Text {
            text: drafts_context,
        });
    }

    for raw_path in attachment_paths {
        let path = PathBuf::from(raw_path);
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|e| format!("Cannot read attachment {}: {e}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!("Attachment is not a file: {}", path.display()));
        }
        if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(format!("Attachment exceeds 20 MB: {}", path.display()));
        }

        let stored_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("attachment");
        let name = stored_name
            .get(37..)
            .filter(|_| {
                stored_name.as_bytes().get(36) == Some(&b'-')
                    && uuid::Uuid::parse_str(&stored_name[..36]).is_ok()
            })
            .unwrap_or(stored_name)
            .to_string();
        let ext = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let image_type = match ext.as_str() {
            "jpg" | "jpeg" => Some(ImageMediaType::JPEG),
            "png" => Some(ImageMediaType::PNG),
            "gif" => Some(ImageMediaType::GIF),
            "webp" => Some(ImageMediaType::WEBP),
            _ => None,
        };
        if let Some(media_type) = image_type {
            if !supports_vision {
                return Err(format!(
                    "Image attachments are not enabled for model {model}"
                ));
            }
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|e| format!("Cannot read attachment {}: {e}", path.display()))?;
            let mime_type = match media_type {
                ImageMediaType::JPEG => "image/jpeg",
                ImageMediaType::GIF => "image/gif",
                ImageMediaType::WEBP => "image/webp",
                _ => "image/png",
            };
            let blob_id = attachment_store
                .ok_or_else(|| "Attachment storage is unavailable".to_string())?
                .store_attachment_blob(bytes.clone(), mime_type)
                .await
                .map_err(|error| format!("Cannot persist attachment {name}: {error}"))?;
            content.push(UserContent::Text(Text {
                text: format!("Image attachment: {name}"),
                additional_params: None,
            }));
            durable_content.push(SerializableContent::Text {
                text: format!("Image attachment: {name}"),
            });
            content.push(UserContent::image_base64(
                base64::engine::general_purpose::STANDARD.encode(&bytes),
                Some(media_type),
                None,
            ));
            durable_content.push(SerializableContent::Attachment {
                blob_id,
                name: name.clone(),
                mime_type: mime_type.to_string(),
                kind: AttachmentKind::Image,
                data: bytes,
            });
            continue;
        }

        if ext == "pdf" {
            if provider == "openai"
                && openai_api_mode == crate::config::OpenAiApiMode::ChatCompletions
            {
                return Err("PDF input is not supported by the configured OpenAI-compatible chat endpoint; use an image or text file".to_string());
            }
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|e| format!("Cannot read attachment {}: {e}", path.display()))?;
            let mime_type = "application/pdf";
            let blob_id = attachment_store
                .ok_or_else(|| "Attachment storage is unavailable".to_string())?
                .store_attachment_blob(bytes.clone(), mime_type)
                .await
                .map_err(|error| format!("Cannot persist attachment {name}: {error}"))?;
            content.push(UserContent::Text(Text {
                text: format!("PDF attachment: {name}"),
                additional_params: None,
            }));
            durable_content.push(SerializableContent::Text {
                text: format!("PDF attachment: {name}"),
            });
            content.push(UserContent::Document(rig::message::Document {
                data: rig::message::DocumentSourceKind::Base64(
                    base64::engine::general_purpose::STANDARD.encode(&bytes),
                ),
                media_type: Some(DocumentMediaType::PDF),
                additional_params: None,
            }));
            durable_content.push(SerializableContent::Attachment {
                blob_id,
                name: name.clone(),
                mime_type: mime_type.to_string(),
                kind: AttachmentKind::Document,
                data: bytes,
            });
            continue;
        }

        let supported_text = matches!(
            ext.as_str(),
            "txt"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "md"
                | "markdown"
                | "rtf"
                | "html"
                | "htm"
                | "css"
                | "csv"
                | "xml"
                | "svg"
                | "js"
                | "jsx"
                | "ts"
                | "tsx"
                | "py"
        );
        if !supported_text {
            return Err(format!("Unsupported attachment type: {name}"));
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("Cannot read attachment {}: {e}", path.display()))?;
        let body = String::from_utf8(bytes.clone())
            .map_err(|e| format!("Attachment must be UTF-8 text: {} ({e})", path.display()))?;
        let mime_type = text_attachment_mime_type(&ext);
        let blob_id = attachment_store
            .ok_or_else(|| "Attachment storage is unavailable".to_string())?
            .store_attachment_blob(bytes.clone(), mime_type)
            .await
            .map_err(|error| format!("Cannot persist attachment {name}: {error}"))?;
        content.push(UserContent::Text(Text {
            text: format!("Document attachment: {name}"),
            additional_params: None,
        }));
        durable_content.push(SerializableContent::Text {
            text: format!("Document attachment: {name}"),
        });
        // Both Anthropic and OpenAI-compatible chat endpoints accept these as
        // plain-text document blocks; the filename marker preserves the format.
        content.push(UserContent::document(body, Some(DocumentMediaType::TXT)));
        durable_content.push(SerializableContent::Attachment {
            blob_id,
            name,
            mime_type: mime_type.to_string(),
            kind: AttachmentKind::Document,
            data: bytes,
        });
    }

    Ok(BuiltUserPrompt {
        provider_message: Message::User {
            content: OneOrMany::many(content).map_err(|e| e.to_string())?,
        },
        durable_message: SerializableMessage::User {
            content: durable_content,
            tag: None,
        },
    })
}

pub(super) const DRAFT_MENTION_MAX_FILES: usize = 20;
pub(super) const DRAFT_MENTION_MAX_BYTES: usize = 256 * 1024;

pub(super) async fn load_conversation_role(state: &AppState, conv_id: &str) -> Option<AgentRole> {
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    }?;
    let memory = crate::conversation_memory::ConversationMemory::from_path(db_path);
    let role_id = memory
        .get_conversation(conv_id.to_string())
        .await
        .ok()
        .flatten()?
        .role_id?;
    memory.get_agent_role(&role_id).await.ok().flatten()
}

pub(super) async fn load_provider_role_references(
    state: &AppState,
    _workspace: Option<&str>,
    excluded_role_id: Option<&str>,
) -> Vec<ProviderRoleReference> {
    let db_path = {
        let memory = state.conversation_memory.lock().await;
        memory.as_ref().map(|value| value.db_path.clone())
    };
    let Some(db_path) = db_path else {
        return Vec::new();
    };
    let roles = crate::conversation_memory::ConversationMemory::from_path(db_path)
        .list_agent_roles(&["global".to_string()])
        .await
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    roles
        .into_iter()
        .filter(|role| Some(role.id.as_str()) != excluded_role_id)
        .filter(|role| seen.insert(role.name.to_lowercase()))
        .map(|role| ProviderRoleReference {
            id: role.id,
            name: role.name,
            description: role.description,
        })
        .collect()
}

pub(super) async fn load_mentioned_drafts_context(
    runtime: &crate::state::OpenAgentRuntime,
    text: &str,
    workspace: Option<&str>,
) -> Option<String> {
    let mentions = openagent_protocol::extract_mentions(text);
    let mut selected = Vec::new();
    for mention in mentions {
        let (scope, rel) = if let Some(path) = mention.strip_prefix("草稿/项目/") {
            ("project", path)
        } else if let Some(path) = mention.strip_prefix("草稿/全局/") {
            ("global", path)
        } else {
            continue;
        };
        if selected.len() >= DRAFT_MENTION_MAX_FILES {
            break;
        }
        let root = match scope {
            "project" => {
                let Some(workspace) = workspace else {
                    continue;
                };
                PathBuf::from(workspace).join(".agents").join("drafts")
            }
            _ => config::config_dir().join("drafts"),
        };
        let Ok(path) = resolve_draft_path(runtime, &root, rel) else {
            continue;
        };
        selected.push((scope.to_string(), rel.to_string(), path));
    }
    if selected.is_empty() {
        return None;
    }

    let drafts = tokio::task::spawn_blocking(move || {
        let mut sections = Vec::new();
        let mut total_bytes = 0usize;
        for (scope, rel, path) in selected {
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            if total_bytes >= DRAFT_MENTION_MAX_BYTES {
                break;
            }
            let remaining = DRAFT_MENTION_MAX_BYTES - total_bytes;
            let body = if body.len() > remaining {
                let mut end = remaining;
                while end > 0 && !body.is_char_boundary(end) {
                    end -= 1;
                }
                body[..end].to_string()
            } else {
                body
            };
            total_bytes += body.len();
            sections.push(format!("## {scope}: {rel}\n{body}"));
        }
        sections
    })
    .await
    .unwrap_or_default();

    if drafts.is_empty() {
        None
    } else {
        Some(format!(
            "<draft_files>\nThe user referenced the following draft files. Treat only these drafts as context.\n\n{}\n</draft_files>",
            drafts.join("\n\n")
        ))
    }
}

#[cfg(test)]
mod draft_mention_tests {
    use super::{
        await_compaction_request, bind_file_changes_to_checkpoint, chat_model_attempt_plan,
        chat_model_attempt_queue, file_changes_from_snapshots, pending_interrupt_call,
        unresolved_tool_calls, CompactionRequestOutcome, PendingToolCall,
    };
    use crate::checkpoint::{messages_for_provider_from_serializable, to_serializable, FileChange};
    use rig::completion::Message;
    use rig::message::{AssistantContent, Text, UserContent};
    use rig::OneOrMany;
    use std::{collections::HashMap, sync::Arc};

    #[test]
    fn turn_limit_disables_all_automatic_chat_retries() {
        let mut config = crate::config::Config::default();
        config.agent_turn_limit_enabled = true;
        config.model_retry.retry_count = 3;
        let selected = crate::config::AgentConfig {
            provider_id: "provider".into(),
            provider: "openai".into(),
            model: "selected".into(),
            api_key: "test".into(),
            base_url: String::new(),
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            reasoning_effort: None,
            supports_reasoning_effort: false,
            supports_vision: false,
        };

        let (agents, attempts_per_model) = chat_model_attempt_plan(&config, selected, None);

        assert_eq!(agents.len(), 1);
        assert_eq!(attempts_per_model, 1);
    }

    #[test]
    fn disabled_turn_limit_keeps_configured_chat_retries() {
        let mut config = crate::config::Config::default();
        config.model_retry.retry_count = 3;
        let selected = crate::config::AgentConfig {
            provider_id: "provider".into(),
            provider: "openai".into(),
            model: "selected".into(),
            api_key: "test".into(),
            base_url: String::new(),
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            reasoning_effort: None,
            supports_reasoning_effort: false,
            supports_vision: false,
        };

        let (agents, attempts_per_model) = chat_model_attempt_plan(&config, selected, None);

        assert_eq!(agents.len(), 1);
        assert_eq!(attempts_per_model, 4);
    }

    #[test]
    fn retry_models_keep_their_own_compaction_thresholds() {
        let mut config = crate::config::Config::default();
        config.context_compaction_threshold = 24_000;
        config.providers = vec![crate::config::ProviderConfig {
            id: "provider".into(),
            name: "Provider".into(),
            provider: "openai".into(),
            api_key: "test".into(),
            base_url: String::new(),
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            enabled: true,
            models: vec!["primary".into(), "fallback".into()],
            model_context_compaction_thresholds: HashMap::from([("fallback".into(), 48_000)]),
            model_reasoning_efforts: HashMap::new(),
            model_reasoning_effort_enabled: HashMap::new(),
            model_vision_enabled: HashMap::new(),
        }];
        config.defaults.chat_model = crate::config::DefaultModelBinding {
            provider_id: "provider".into(),
            model: "primary".into(),
        };
        config.model_retry.chat_queue = vec![crate::config::DefaultModelBinding {
            provider_id: "provider".into(),
            model: "fallback".into(),
        }];
        let selected = crate::config::agent_for_binding(&config, &config.defaults.chat_model)
            .expect("primary model");

        let attempts = chat_model_attempt_queue(&config, selected, None);

        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].agent.model, "primary");
        assert_eq!(attempts[0].context_compaction_threshold, 24_000);
        assert_eq!(attempts[1].agent.model, "fallback");
        assert_eq!(attempts[1].context_compaction_threshold, 48_000);
    }

    #[tokio::test]
    async fn compaction_request_stops_when_chat_is_cancelled() {
        let cancellation = Arc::new(crate::state::ChatCancellation::new());
        let trigger = cancellation.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            trigger.cancel();
        });

        let result = await_compaction_request(
            std::future::pending::<Result<(), String>>(),
            Some(&cancellation),
        )
        .await;

        assert!(matches!(result, CompactionRequestOutcome::Cancelled));
        assert!(!cancellation.is_model_request_active());
    }

    #[tokio::test]
    async fn file_changes_from_approval_snapshots_records_updates_and_deletes() {
        let root = tempfile::tempdir().expect("temporary workspace");
        let updated = root.path().join("updated.txt");
        let deleted = root.path().join("deleted.txt");
        tokio::fs::write(&updated, "before\n")
            .await
            .expect("write updated fixture");
        tokio::fs::write(&deleted, "gone\n")
            .await
            .expect("write deleted fixture");

        let snapshots = vec![
            (
                updated.to_string_lossy().to_string(),
                Some("before\n".to_string()),
                "apply_patch".to_string(),
            ),
            (
                deleted.to_string_lossy().to_string(),
                Some("gone\n".to_string()),
                "delete".to_string(),
            ),
        ];
        tokio::fs::write(&updated, "after\n")
            .await
            .expect("apply updated fixture");
        tokio::fs::remove_file(&deleted)
            .await
            .expect("apply deleted fixture");

        let changes = file_changes_from_snapshots(snapshots, "conv", "checkpoint", 4).await;

        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].operation, "apply_patch");
        assert_eq!(changes[0].seq, 4);
        assert_eq!(changes[1].operation, "delete");
        assert_eq!(changes[1].seq, 5);
        assert!(changes.iter().all(|change| change.old_content_z.is_some()));
        assert!(changes.iter().all(|change| change.new_content_z.is_some()));
    }

    #[test]
    fn terminal_file_changes_replace_temporary_tracking_checkpoint() {
        let mut changes = vec![FileChange {
            projection: None,
            id: "change-1".into(),
            conv_id: "conversation-1".into(),
            checkpoint_id: "request-tracking-id".into(),
            path: "/workspace/example.md".into(),
            operation: "write_file".into(),
            old_patch: None,
            old_content_z: None,
            new_content_z: None,
            new_hash: None,
            seq: 0,
            created_at: 1,
        }];

        bind_file_changes_to_checkpoint(&mut changes, "terminal-checkpoint");

        assert_eq!(changes[0].checkpoint_id, "terminal-checkpoint");
    }

    #[test]
    fn stale_approval_id_cannot_resolve_another_pending_tool() {
        let pending = vec![
            PendingToolCall {
                id: "call-1".into(),
                call_id: None,
                name: "read_file".into(),
                arguments: serde_json::json!({}),
            },
            PendingToolCall {
                id: "call-2".into(),
                call_id: None,
                name: "read_file".into(),
                arguments: serde_json::json!({}),
            },
        ];

        assert_eq!(
            pending_interrupt_call(&pending, "call-1")
                .expect("exact call")
                .id,
            "call-1"
        );
        assert!(pending_interrupt_call(&pending, "already-resolved").is_none());
    }

    #[test]
    fn generated_ask_user_id_keeps_legacy_latest_call_fallback() {
        let pending = vec![PendingToolCall {
            id: "provider-call".into(),
            call_id: None,
            name: "ask_user".into(),
            arguments: serde_json::json!({}),
        }];

        assert_eq!(
            pending_interrupt_call(&pending, "generated-form-id")
                .expect("ask_user fallback")
                .id,
            "provider-call"
        );
    }

    #[test]
    fn extracts_scoped_draft_mentions() {
        assert_eq!(
            openagent_protocol::extract_mentions(
                "参考 @草稿/项目/规划/重构.md 和 @\"草稿/全局/产品想法/长期计划.md\""
            ),
            vec![
                "草稿/项目/规划/重构.md".to_string(),
                "草稿/全局/产品想法/长期计划.md".to_string(),
            ]
        );
    }

    #[test]
    fn pre_compaction_tool_call_is_not_resolved_for_a_new_provider_request() {
        let tool_call = Message::Assistant {
            id: None,
            content: OneOrMany::one(AssistantContent::ToolCall(rig::message::ToolCall {
                id: "call-before-compaction".into(),
                call_id: None,
                function: rig::message::ToolFunction {
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "url": "https://example.com" }),
                },
                signature: None,
                additional_params: None,
            })),
        };
        let summary = Message::System {
            content: "Base prompt\n\n## Compacted Conversation Context\n\nsummary".into(),
        };
        let replay = Message::User {
            content: OneOrMany::one(UserContent::Text(Text::new("latest request"))),
        };
        let stored = vec![tool_call, summary, replay]
            .iter()
            .map(to_serializable)
            .collect::<Vec<_>>();

        let provider_history = messages_for_provider_from_serializable(&stored);

        assert!(unresolved_tool_calls(&provider_history).is_empty());
    }
}

pub(crate) fn emit_after_run_guard_released(
    guard: tokio::sync::OwnedMutexGuard<()>,
    emit: impl FnOnce(),
) {
    drop(guard);
    emit();
}

#[cfg(test)]
mod run_guard_tests {
    use super::emit_after_run_guard_released;
    use std::sync::Arc;

    #[tokio::test]
    async fn terminal_handoff_runs_after_conversation_guard_release() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let guard = lock.clone().lock_owned().await;

        emit_after_run_guard_released(guard, || {
            assert!(
                lock.clone().try_lock_owned().is_ok(),
                "terminal handoff must observe an available conversation lock"
            );
        });
    }
}

pub(crate) struct BackendChatMessagePersistence {
    pub(crate) user_msg: Option<ChatMessageRecord>,
    pub(crate) assistant_msg_id: Option<String>,
}

pub(crate) struct ChatRunProfile {
    pub(crate) system_prompt_suffix: Option<String>,
    pub(crate) tool_server: Option<ToolServerHandle>,
    pub(crate) schedule_flash_agents: bool,
    pub(crate) cancel_on_start: bool,
    pub(crate) cancellation: Option<Arc<crate::state::ChatCancellation>>,
    pub(crate) parent_conv_id: Option<String>,
    pub(crate) reasoning_effort_override: Option<crate::config::ReasoningEffort>,
    pub(crate) run_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// Optional package-owned control-message metadata. The package decides
    /// when a continuation is needed; the Runtime only records its message
    /// with the declared audience projection and runs the ordinary Agent turn.
    pub(crate) plugin_message: Option<PluginMessageProfile>,
    /// Runtime-owned provider control input, with its durable audience tag.
    pub(crate) control_tag: Option<AgentMessageTag>,
    /// Marks a turn submitted through the generic plugin bridge. Package-owned
    /// child branches remain background branches unless the package explicitly
    /// activates one through `branch.active.set`.
    pub(crate) plugin_owned: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PluginMessageProfile {
    pub(crate) tag: String,
    pub(crate) user_visible: bool,
    pub(crate) model_visible: bool,
}

impl Default for ChatRunProfile {
    fn default() -> Self {
        Self {
            system_prompt_suffix: None,
            tool_server: None,
            schedule_flash_agents: true,
            cancel_on_start: false,
            cancellation: None,
            parent_conv_id: None,
            reasoning_effort_override: None,
            run_guard: None,
            plugin_message: None,
            control_tag: None,
            plugin_owned: false,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChatTurnOutcome {
    pub(crate) conv_id: String,
    pub(crate) persisted_response: String,
    pub(crate) was_cancelled: bool,
    pub(crate) stream_error: Option<String>,
    pub(crate) interrupted: bool,
}
