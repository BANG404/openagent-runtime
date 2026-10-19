//! Durable user inbox. Dispatch holds a process lease and the ordinary run guard.

use super::*;
use openagent_protocol::{
    AgentInputRequest, InputDelivery, InputQueueAction, InputQueueSnapshot, QueuedInputStatus,
};

async fn store(state: &AppState) -> Result<ConversationMemory, String> {
    state
        .conversation_memory
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Conversation storage is unavailable".into())
}

pub(crate) async fn snapshot(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: String,
) -> Result<InputQueueSnapshot, String> {
    start_service(runtime);
    let state = runtime.state();
    let mut result = store(state)
        .await?
        .input_queue(conv_id.clone())
        .await
        .map_err(|e| e.to_string())?;
    if state.conversation_run_locks.is_active(&conv_id).await {
        result.active_run_id = result
            .items
            .iter()
            .find(|item| {
                matches!(
                    item.status,
                    QueuedInputStatus::Starting | QueuedInputStatus::Running
                )
            })
            .and_then(|item| item.run_id.clone());
        if result.active_run_id.is_none() {
            result.active_run_id = state
                .cancel_flags
                .lock()
                .await
                .get(&conv_id)
                .and_then(|flag| flag.run_id());
        }
    }
    Ok(result)
}

pub(crate) async fn mutate(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: String,
    mut action: InputQueueAction,
) -> Result<InputQueueSnapshot, String> {
    let state = runtime.state();
    let memory = store(state).await?;
    let conversation = memory
        .get_conversation(conv_id.clone())
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Conversation not found")?;
    let current_workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .ok_or("Workspace is unavailable")?;
    let current = tokio::fs::canonicalize(current_workspace)
        .await
        .map_err(|error| error.to_string())?;
    if tokio::fs::canonicalize(&conversation.workspace)
        .await
        .map_err(|error| error.to_string())?
        != current
    {
        return Err("Conversation belongs to another workspace".into());
    }
    let previous = if let InputQueueAction::Add { input, .. } = &action {
        memory
            .input_receipt(
                conv_id.clone(),
                input.user_message_id.clone().unwrap_or_default(),
            )
            .await
            .map_err(|error| error.to_string())?
    } else {
        None
    };
    let removes_input = matches!(
        &action,
        InputQueueAction::Delete { .. } | InputQueueAction::Clear
    );
    let mut source_digest = None;
    let steer_flag = if removes_input {
        state.cancel_flags.lock().await.get(&conv_id).cloned()
    } else if previous.is_none()
        && matches!(
            &action,
            InputQueueAction::Add {
                delivery: InputDelivery::Steer,
                ..
            }
        )
    {
        Some(
            state
                .cancel_flags
                .lock()
                .await
                .get(&conv_id)
                .cloned()
                .ok_or("active_run_conflict")?,
        )
    } else {
        None
    };
    let steer_gate = if let Some(flag) = &steer_flag {
        Some(flag.input_gate.lock().await)
    } else {
        None
    };
    if let InputQueueAction::Add {
        input,
        delivery,
        expected_run_id,
    } = &mut action
    {
        if input.conv_id != conv_id {
            return Err("Conversation identity mismatch".into());
        }
        let route = openagent_protocol::resolve_input(&input.text).map_err(|e| e.to_string())?;
        if matches!(
            route,
            openagent_protocol::ResolvedInput::ClientAction { .. }
        ) {
            return Err("Client actions cannot enter the input queue".into());
        }
        if *delivery == InputDelivery::Steer && previous.is_none() {
            if !matches!(route, openagent_protocol::ResolvedInput::Chat { .. })
                || input.text.trim_start().starts_with('/')
            {
                return Err("active_run_not_steerable".into());
            }
            let active = snapshot(runtime, conv_id.clone()).await?.active_run_id;
            if expected_run_id.is_none()
                || expected_run_id != &active
                || !steer_gate.as_ref().is_some_and(|gate| **gate)
                || steer_flag.as_ref().is_some_and(|flag| flag.is_cancelled())
            {
                return Err("active_run_conflict".into());
            }
            let active_branch = state
                .active_run_branches
                .lock()
                .await
                .get(&conv_id)
                .cloned()
                .flatten();
            if input.branch_id.is_some() && input.branch_id != active_branch {
                return Err("active_run_conflict".into());
            }
            input.branch_id = active_branch;
            if input.model_binding.is_some() {
                return Err("Steering cannot override the active model".into());
            }
        } else if *delivery == InputDelivery::NextTurn {
            input.parent_checkpoint_id = None;
            if input.model_binding.is_none() {
                input.model_binding = previous
                    .as_ref()
                    .and_then(|item| item.input.model_binding.clone());
                if input.model_binding.is_none() {
                    let config = state.config.lock().await;
                    input.model_binding = Some(ChatModelBinding {
                        provider_id: config.defaults.chat_model.provider_id.clone(),
                        model: config.defaults.chat_model.model.clone(),
                    });
                }
            }
            if input.branch_id.is_none() {
                input.branch_id = if let Some(previous) = previous.as_ref() {
                    previous.input.branch_id.clone()
                } else {
                    let active = state
                        .active_run_branches
                        .lock()
                        .await
                        .get(&conv_id)
                        .cloned()
                        .flatten();
                    if active.is_some() {
                        active
                    } else {
                        let tip = memory
                            .get_active_branch_tip(conv_id.clone())
                            .await
                            .map_err(|error| error.to_string())?;
                        memory
                            .get_branches(conv_id.clone())
                            .await
                            .map_err(|error| error.to_string())?
                            .into_iter()
                            .find(|branch| branch.head_checkpoint_id == tip)
                            .map(|branch| branch.id)
                    }
                };
            }
        }
        if *delivery == InputDelivery::Steer {
            input.parent_checkpoint_id = None;
            if input.branch_id.is_none() {
                input.branch_id = previous
                    .as_ref()
                    .and_then(|previous| previous.input.branch_id.clone());
            }
        }
        let digest = format!(
            "{:x}",
            sha2::Sha256::digest(
                serde_json::to_vec(&(&input, &delivery, &expected_run_id))
                    .map_err(|error| error.to_string())?
            )
        );
        if previous.is_some()
            && memory
                .input_receipt_digest(
                    conv_id.clone(),
                    input.user_message_id.clone().unwrap_or_default(),
                )
                .await
                .map_err(|error| error.to_string())?
                .as_ref()
                == Some(&digest)
        {
            return snapshot(runtime, conv_id).await;
        }
        source_digest = Some(digest);
        if *delivery == InputDelivery::NextTurn && previous.is_none() {
            super::chat_common::selected_chat_agent(
                &*state.config.lock().await,
                input.model_binding.as_ref(),
            )?;
        }
        snapshot_attachments(state, input, previous.as_ref()).await?;
    }
    if let InputQueueAction::Update { id, input, .. } = &mut action {
        let previous = memory
            .input_receipt(conv_id.clone(), id.clone())
            .await
            .map_err(|error| error.to_string())?
            .ok_or("queued_input_not_editable")?;
        if previous.input.assistant_message_id != input.assistant_message_id
            || previous.input.branch_id != input.branch_id
        {
            return Err("Queue identity cannot change".into());
        }
        if input.model_binding.is_none() {
            input.model_binding = previous.input.model_binding.clone();
        }
        if matches!(
            openagent_protocol::resolve_input(&input.text).map_err(|error| error.to_string())?,
            openagent_protocol::ResolvedInput::ClientAction { .. }
        ) {
            return Err("Client actions cannot enter the input queue".into());
        }
        snapshot_attachments(state, input, Some(&previous)).await?;
    }
    memory
        .mutate_input_queue_with_digest(conv_id.clone(), action, source_digest)
        .await
        .map_err(|e| e.to_string())?;
    changed(state, &conv_id);
    snapshot(runtime, conv_id).await
}

/// Called only between model requests, after every dispatched tool has returned.
/// The gate also seals an empty final boundary against late steering requests.
pub(crate) async fn consume_steering(
    runtime: &OpenAgentRuntime,
    conv_id: &str,
    cancellation: &Arc<crate::state::ChatCancellation>,
    writer: &crate::chat_lifecycle::PromptCheckpointWriter,
    agent: &crate::config::AgentConfig,
    finishing: bool,
) -> Result<bool, String> {
    let mut gate = cancellation.input_gate.lock().await;
    if runtime.state().conversation_memory.lock().await.is_none() {
        if finishing {
            *gate = false;
        }
        return Ok(false);
    }
    let memory = store(runtime.state()).await?;
    let run_id = cancellation.run_id();
    let items = memory
        .input_queue(conv_id.into())
        .await
        .map_err(|error| error.to_string())?
        .items
        .into_iter()
        .filter(|item| {
            item.delivery == InputDelivery::Steer
                && item.status == QueuedInputStatus::Queued
                && item.run_id == run_id
        })
        .collect::<Vec<_>>();
    if items.is_empty() {
        if finishing {
            *gate = false;
        }
        return Ok(false);
    }
    for item in items {
        let mut input = item.input;
        hydrate_attachments(runtime.state(), &mut input).await?;
        let workspace = runtime.state().current_workspace.lock().await.clone();
        let prompt = Box::pin(super::chat_common::build_user_prompt(
            runtime,
            &input.text,
            &[],
            &input.contexts,
            &input.attachments,
            &agent.provider,
            agent.openai_api_mode,
            &agent.model,
            agent.supports_vision,
            workspace.as_deref(),
            Some(&memory),
        ))
        .await?;
        let message = writer
            .append_authored_input(item.id.clone(), prompt.durable_message)
            .await;
        writer.persist_current_snapshot_and_select().await?;
        memory
            .finish_queued_input(conv_id.into(), item.id, QueuedInputStatus::Completed, None)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(message) = message {
            runtime
                .state()
                .events
                .emit(
                    "chat-input-consumed",
                    serde_json::json!({ "conv_id": conv_id, "run_id": run_id, "message": message }),
                )
                .ok();
        }
    }
    changed(runtime.state(), conv_id);
    Ok(true)
}

pub(crate) async fn has_steering(
    runtime: &Arc<OpenAgentRuntime>,
    conv_id: &str,
    run_id: Option<String>,
) -> Result<bool, String> {
    if run_id.is_none() || runtime.state().conversation_memory.lock().await.is_none() {
        return Ok(false);
    }
    Ok(store(runtime.state())
        .await?
        .input_queue(conv_id.into())
        .await
        .map_err(|error| error.to_string())?
        .items
        .iter()
        .any(|item| {
            item.delivery == InputDelivery::Steer
                && item.status == QueuedInputStatus::Queued
                && item.run_id == run_id
        }))
}

pub(crate) async fn seal_steering(
    state: &AppState,
    conv_id: &str,
    cancellation: &Arc<crate::state::ChatCancellation>,
) -> Result<(), String> {
    let mut gate = cancellation.input_gate.lock().await;
    *gate = false;
    if state.conversation_memory.lock().await.is_none() {
        return Ok(());
    }
    let memory = store(state).await?;
    for item in memory
        .input_queue(conv_id.into())
        .await
        .map_err(|error| error.to_string())?
        .items
    {
        if item.delivery == InputDelivery::Steer
            && item.status == QueuedInputStatus::Queued
            && item.run_id == cancellation.run_id()
        {
            memory
                .finish_queued_input(
                    conv_id.into(),
                    item.id,
                    QueuedInputStatus::Failed,
                    Some("active_run_ended_before_delivery".into()),
                )
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    changed(state, conv_id);
    Ok(())
}

async fn snapshot_attachments(
    state: &AppState,
    input: &mut AgentInputRequest,
    previous: Option<&openagent_protocol::QueuedInput>,
) -> Result<(), String> {
    if input.attachments.len() > 8 {
        return Err("Queued input exceeds attachment limits".into());
    }
    for locator in &mut input.attachments {
        let reference = locator.starts_with(crate::checkpoint::TEXT_REFERENCE_PREFIX);
        let source = locator
            .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
            .unwrap_or(locator);
        if source.starts_with("queue-blob:") {
            if !previous.is_some_and(|item| item.input.attachments.contains(locator)) {
                return Err("Attachment does not belong to this queued input".into());
            }
            continue;
        }
        let path = Path::new(source);
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or("Invalid attachment name")?
            .to_string();
        let metadata = tokio::fs::metadata(path).await.map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > 20 * 1024 * 1024 {
            return Err("Invalid attachment size".into());
        }
        let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
        let blob = store(state)
            .await?
            .store_attachment_blob(
                bytes,
                mime_guess::from_path(&name)
                    .first_or_octet_stream()
                    .essence_str(),
            )
            .await
            .map_err(|e| e.to_string())?;
        *locator = format!(
            "{}queue-blob:{}:{}",
            if reference {
                crate::checkpoint::TEXT_REFERENCE_PREFIX
            } else {
                ""
            },
            blob.trim_start_matches("sha256:"),
            name
        );
    }
    Ok(())
}

pub(crate) async fn hydrate_attachments(
    state: &AppState,
    input: &mut AgentInputRequest,
) -> Result<(), String> {
    for locator in &mut input.attachments {
        let reference = locator.starts_with(crate::checkpoint::TEXT_REFERENCE_PREFIX);
        let source = locator
            .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
            .unwrap_or(locator);
        if let Some((digest, name)) = source
            .strip_prefix("queue-blob:")
            .and_then(|value| value.split_once(':'))
        {
            let path =
                materialize_attachment_blob(state, format!("sha256:{digest}"), name.into()).await?;
            *locator = format!(
                "{}{path}",
                if reference {
                    crate::checkpoint::TEXT_REFERENCE_PREFIX
                } else {
                    ""
                }
            );
        }
    }
    Ok(())
}

pub(crate) fn changed(state: &AppState, conv_id: &str) {
    state
        .events
        .emit(
            "chat-input-queue-changed",
            serde_json::json!({"conv_id": conv_id}),
        )
        .ok();
}

pub(crate) fn start_service(runtime: &Arc<OpenAgentRuntime>) {
    if !runtime
        .state()
        .conversation_memory
        .try_lock()
        .is_ok_and(|memory| memory.is_some())
    {
        return;
    }
    if runtime.input_queue_started.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = Arc::downgrade(runtime);
    let mut events = runtime.subscribe();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let event = tokio::select! {
                event = events.recv() => match event {
                    Ok(event) => Some(event),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                _ = tick.tick() => None,
            };
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            if let Some(event) = event {
                if !matches!(
                    event.name.as_str(),
                    "chat-input-queue-changed"
                        | "chat-done"
                        | "chat-cancelled"
                        | "chat-interrupted"
                ) {
                    continue;
                }
                if event.name == "chat-cancelled"
                    || (event.name == "chat-done"
                        && event
                            .payload
                            .get("error")
                            .is_some_and(|error| !error.is_null()))
                {
                    if let Some(conv_id) = event.payload.get("conv_id").and_then(|id| id.as_str()) {
                        if let Ok(memory) = store(runtime.state()).await {
                            if let Err(error) = memory
                                .mutate_input_queue(
                                    conv_id.into(),
                                    InputQueueAction::SetPaused { paused: true },
                                )
                                .await
                            {
                                tracing::warn!(%conv_id, %error, "queue pause failed");
                            }
                            changed(runtime.state(), conv_id);
                        }
                    }
                }
            }
            if let Err(error) = scan(&runtime).await {
                tracing::warn!(%error, "input queue scan failed");
            }
            drop(runtime);
        }
    });
}

async fn scan(runtime: &Arc<OpenAgentRuntime>) -> Result<(), String> {
    let state = runtime.state();
    let memory = store(state).await?;
    let Some(workspace) = state.current_workspace.lock().await.clone() else {
        return Ok(());
    };
    for conv_id in memory
        .queued_conversation_ids(workspace)
        .await
        .map_err(|e| e.to_string())?
    {
        if state.conversation_run_locks.is_active(&conv_id).await {
            continue;
        }
        let queue = memory
            .input_queue(conv_id.clone())
            .await
            .map_err(|e| e.to_string())?;
        if queue.items.is_empty() {
            continue;
        }
        let lease_path = memory
            .db_path
            .with_file_name(".input-queue-locks")
            .join(format!("{:x}", sha2::Sha256::digest(conv_id.as_bytes())));
        let lease =
            tokio::task::spawn_blocking(move || -> Result<Option<std::fs::File>, String> {
                std::fs::create_dir_all(lease_path.parent().ok_or("Invalid queue lease path")?)
                    .map_err(|error| error.to_string())?;
                let lease = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(lease_path)
                    .map_err(|error| error.to_string())?;
                if fs2::FileExt::try_lock_exclusive(&lease).is_err() {
                    return Ok(None);
                }
                Ok(Some(lease))
            })
            .await
            .map_err(|error| error.to_string())??;
        let Some(lease) = lease else {
            continue;
        };
        let Ok(guard) = state.conversation_run_locks.try_acquire(&conv_id).await else {
            continue;
        };
        memory
            .recover_queued_inputs(conv_id.clone())
            .await
            .map_err(|e| e.to_string())?;
        if queue.items.iter().any(|item| {
            matches!(
                item.status,
                QueuedInputStatus::Starting | QueuedInputStatus::Running
            ) || item.delivery == InputDelivery::Steer && item.status == QueuedInputStatus::Queued
        }) {
            changed(state, &conv_id);
        }
        if memory
            .get_interrupt_resume_checkpoint(conv_id.clone(), None)
            .await
            .map_err(|error| error.to_string())?
            .is_some_and(|(_, checkpoint)| checkpoint.phase == Some(CheckpointPhase::Interrupted))
        {
            continue;
        }
        if queue.paused {
            continue;
        }
        let Some(item) = memory
            .claim_queued_input(conv_id.clone())
            .await
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        let runtime = runtime.clone();
        let memory = memory.clone();
        tokio::spawn(async move {
            let _lease = lease;
            let id = item.id;
            if let Err(error) = memory
                .finish_queued_input(
                    conv_id.clone(),
                    id.clone(),
                    QueuedInputStatus::Running,
                    None,
                )
                .await
            {
                tracing::error!(%conv_id, %error, "Cannot start claimed input");
                return;
            }
            changed(runtime.state(), &conv_id);
            let result = execute(&runtime, &memory, item.input, guard).await;
            let (status, error) = match result {
                Err(error) => {
                    runtime
                        .state()
                        .events
                        .emit(
                            "chat-done",
                            serde_json::json!({"conv_id": conv_id, "error": error}),
                        )
                        .ok();
                    (QueuedInputStatus::Failed, Some(error))
                }
                Ok((_, Some(outcome))) if outcome.stream_error.is_some() => {
                    (QueuedInputStatus::Failed, outcome.stream_error)
                }
                Ok((_, Some(outcome))) if outcome.was_cancelled => {
                    (QueuedInputStatus::Cancelled, None)
                }
                Ok(_) => (QueuedInputStatus::Completed, None),
            };
            if let Err(error) = memory
                .finish_queued_input(conv_id.clone(), id, status, error)
                .await
            {
                tracing::error!(%conv_id, %error, "input queue acknowledgement failed");
            }
            changed(runtime.state(), &conv_id);
        });
    }
    Ok(())
}

async fn execute(
    runtime: &Arc<OpenAgentRuntime>,
    memory: &ConversationMemory,
    mut input: AgentInputRequest,
    guard: crate::state::ConversationRunGuard,
) -> Result<
    (
        openagent_protocol::SubmissionOutcome,
        Option<ChatTurnOutcome>,
    ),
    String,
> {
    hydrate_attachments(runtime.state(), &mut input).await?;
    if let Some(branch_id) = &input.branch_id {
        input.parent_checkpoint_id = memory
            .get_branches(input.conv_id.clone())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|branch| &branch.id == branch_id)
            .ok_or("Queued branch no longer exists")?
            .head_checkpoint_id;
    } else {
        input.parent_checkpoint_id = memory
            .get_active_branch_tip(input.conv_id.clone())
            .await
            .map_err(|error| error.to_string())?;
    }
    if !matches!(
        openagent_protocol::resolve_input(&input.text).map_err(|error| error.to_string())?,
        openagent_protocol::ResolvedInput::AgentCommand { .. }
    ) {
        emit_chat_run_started(
            runtime.state(),
            &input.conv_id,
            &input.text,
            input.user_message_id.as_deref().unwrap_or_default(),
            input.assistant_message_id.as_deref().unwrap_or_default(),
            "queue",
            false,
        )
        .await?;
    }
    crate::model::scope_model_backends(
        runtime.state().model_backends.clone(),
        Box::pin(super::chat_entry::submit_agent_input_with_guard(
            runtime.clone(),
            runtime.state(),
            input,
            Some(guard),
        )),
    )
    .await
}

#[cfg(test)]
mod text_reference_tests {
    use super::*;

    #[tokio::test]
    async fn text_reference_queue_snapshots_bytes_and_retains_delivery_mode() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("paste.txt");
        let body = uuid::Uuid::new_v4().to_string();
        tokio::fs::write(&source, &body).await.unwrap();
        let memory = ConversationMemory::try_new(root.path().join("store")).unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .conversation_memory(memory)
            .build()
            .unwrap()
            .runtime;
        let mut input = AgentInputRequest {
            conv_id: "conversation".into(),
            text: "[File #1]".into(),
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: vec![format!("text-ref:{}", source.display())],
            contexts: vec![],
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        };
        snapshot_attachments(runtime.state(), &mut input, None)
            .await
            .unwrap();
        assert!(input.attachments[0].starts_with("text-ref:queue-blob:"));
        let mut forged = input.clone();
        assert!(snapshot_attachments(runtime.state(), &mut forged, None)
            .await
            .is_err());
        tokio::fs::remove_file(source).await.unwrap();
        hydrate_attachments(runtime.state(), &mut input)
            .await
            .unwrap();
        let path = input.attachments[0].strip_prefix("text-ref:").unwrap();
        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), body);
        tokio::fs::remove_file(path).await.unwrap();
    }
}
