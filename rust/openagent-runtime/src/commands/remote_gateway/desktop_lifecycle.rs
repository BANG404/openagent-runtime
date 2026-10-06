//! desktop lifecycle responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn desktop_bootstrap(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<StartupBootstrap>, GatewayError> {
    authorize_bearer(&state, &headers)?;
    get_startup_bootstrap(state.runtime.clone())
        .await
        .map(Json)
        .map_err(GatewayError::unavailable)
}

pub(super) async fn desktop_health(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<DesktopHealthResponse>, GatewayError> {
    authorize_bearer(&state, &headers)?;
    Ok(Json(DesktopHealthResponse {
        status: "ok",
        pid: std::process::id(),
    }))
}

pub(super) async fn desktop_plugin_daemon_launch(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<DesktopPluginDaemonRequest>,
) -> Result<Json<serde_json::Value>, GatewayError> {
    authorize_bearer(&state, &headers)?;
    crate::commands::agent_plugins::resolve_host_plugin_daemon(state.runtime.state(), request.id)
        .await
        .map(Json)
        .map_err(GatewayError::unavailable)
}

pub(super) async fn desktop_drain(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<DesktopDrainRequest>,
) -> Result<Json<DesktopDrainResponse>, GatewayError> {
    authorize_bearer(&state, &headers)?;
    if state.draining.swap(true, Ordering::AcqRel) {
        tracing::warn!(
            target: "openagent_runtime::component_update",
            "Runtime component-update drain was rejected because a drain is already active"
        );
        return Err(GatewayError::unavailable("Runtime is already draining"));
    }

    let started_at = Instant::now();
    let app_state = state.runtime.state();
    let active = app_state
        .conversation_run_locks
        .active_conversations()
        .await;
    tracing::info!(
        target: "openagent_runtime::component_update",
        cancel_requested = request.cancel,
        active_count = active.len(),
        "Runtime component-update drain started"
    );
    if request.cancel {
        for conv_id in active {
            if let Err(error) = cancel_chat_message(app_state, conv_id).await {
                state.draining.store(false, Ordering::Release);
                return Err(GatewayError::unavailable(error));
            }
        }
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let active_conversations = loop {
        let active = app_state
            .conversation_run_locks
            .active_conversations()
            .await;
        if active.is_empty() || Instant::now() >= deadline {
            break active;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let drained = active_conversations.is_empty();
    if !drained {
        state.draining.store(false, Ordering::Release);
    }
    tracing::info!(
        target: "openagent_runtime::component_update",
        drained,
        active_count = active_conversations.len(),
        elapsed_ms = started_at.elapsed().as_millis() as u64,
        "Runtime component-update drain finished"
    );
    Ok(Json(DesktopDrainResponse {
        drained,
        active_conversations,
    }))
}

pub(super) async fn desktop_resume(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<StatusCode, GatewayError> {
    authorize_bearer(&state, &headers)?;
    let was_draining = state.draining.swap(false, Ordering::AcqRel);
    tracing::info!(
        target: "openagent_runtime::component_update",
        was_draining,
        "Runtime resumed after component update"
    );
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn runtime_events(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    authorize_read(&state, &headers).await?;
    let receiver = state.runtime.subscribe();
    let events = futures::stream::unfold(receiver, |mut receiver| async move {
        match receiver.recv().await {
            Ok(event) => {
                let data = serde_json::to_string(&event).unwrap_or_else(|_| {
                    "{\"name\":\"runtime-event-error\",\"payload\":null}".to_string()
                });
                Some((Ok(Event::default().event("runtime").data(data)), receiver))
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                Some((Ok(Event::default().event("resync").data("{}")), receiver))
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
        }
    });
    Ok(Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))))
}
