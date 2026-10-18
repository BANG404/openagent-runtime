//! projection responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn conversation_state(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Json<RemoteConversationState>, GatewayError> {
    authorize_read(&state, &headers).await?;
    conversation_route(&state, &conv_id).await?;
    Ok(Json(
        load_conversation_state(state.runtime.state(), &conv_id).await,
    ))
}

pub(super) async fn conversation_events(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let stream = open_remote_workspace_state_stream(&workspace, &conv_id)
        .await
        .map_err(GatewayError::unavailable)?;
    let events = futures::stream::unfold(BufReader::new(stream).lines(), |mut lines| async move {
        match lines.next_line().await {
            Ok(Some(json)) => Some((Ok(Event::default().event("state").data(json)), lines)),
            Ok(None) | Err(_) => None,
        }
    });
    Ok(Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))))
}

pub(in crate::commands) async fn stream_local_conversation_states(
    runtime: Arc<OpenAgentRuntime>,
    conv_id: String,
    mut stream: tokio::net::TcpStream,
) {
    let state = runtime.state();
    if validate_local_conversation_workspace(state, &conv_id)
        .await
        .is_err()
    {
        return;
    }
    let mut previous = String::new();
    loop {
        let snapshot = load_conversation_state(state, &conv_id).await;
        let Ok(json) = serde_json::to_string(&snapshot) else {
            return;
        };
        if json != previous {
            if stream.write_all(json.as_bytes()).await.is_err()
                || stream.write_all(b"\n").await.is_err()
                || stream.flush().await.is_err()
            {
                return;
            }
            previous = json;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) async fn load_conversation_state(
    state: &AppState,
    conv_id: &str,
) -> RemoteConversationState {
    let (title, durable) = {
        let memory = state.conversation_memory.lock().await;
        match memory.as_ref() {
            Some(memory) => {
                let title = memory
                    .get_conversation(conv_id.to_string())
                    .await
                    .ok()
                    .flatten()
                    .map(|conversation| conversation.title);
                let active_tip = memory
                    .get_active_branch_tip(conv_id.to_string())
                    .await
                    .ok()
                    .flatten();
                let durable = match active_tip {
                    Some(checkpoint_id) => {
                        memory.get_checkpoint(checkpoint_id).await.ok().flatten()
                    }
                    None => memory
                        .get_latest_checkpoint(conv_id.to_string())
                        .await
                        .ok()
                        .flatten(),
                };
                (title, durable)
            }
            None => (None, None),
        }
    };
    let live_snapshot = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .cloned();
    let (checkpoint_id, snapshot) = match (durable, live_snapshot) {
        (Some((meta, _)), Some(snapshot)) => (Some(meta.checkpoint_id), Some(snapshot)),
        (Some((meta, snapshot)), None) => (Some(meta.checkpoint_id), Some(snapshot)),
        (None, snapshot) => (None, snapshot),
    };
    let messages = snapshot
        .as_ref()
        .map(|snapshot| {
            snapshot
                .messages
                .iter()
                .filter(|message| matches!(message.role.as_str(), "user" | "assistant" | "ui"))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let interrupts = snapshot.as_ref().map(remote_interrupts).unwrap_or_default();
    let input_queue = if let Some(runtime) = state.runtime_handle.get() {
        super::super::input_queue::snapshot(&runtime, conv_id.into())
            .await
            .ok()
    } else {
        None
    };
    RemoteConversationState {
        input_queue,
        conv_id: conv_id.to_string(),
        title,
        phase: snapshot.as_ref().and_then(|snapshot| snapshot.phase),
        checkpoint_id,
        messages,
        interrupts,
    }
}
