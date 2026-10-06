//! service responsibilities for the authenticated gateway.

use super::*;

pub fn start_remote_gateway(runtime: Arc<OpenAgentRuntime>) -> Result<(), String> {
    let state = gateway_state(
        runtime,
        None,
        WorkspaceAuthorization::RemoteConfig,
        true,
        true,
        None,
    );
    GATEWAY
        .set(state.clone())
        .map_err(|_| "Remote gateway is already initialized".to_string())?;
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("0.0.0.0", GATEWAY_PORT)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "failed to bind remote gateway");
                return;
            }
        };
        let router = gateway_router(state);
        tracing::info!(address = %format!("0.0.0.0:{GATEWAY_PORT}"), "OpenAgent remote gateway ready");
        if let Err(error) = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            tracing::warn!(%error, "OpenAgent remote gateway stopped");
        }
    });
    Ok(())
}

/// Start the authenticated loopback gateway used by the supervised desktop
/// Runtime. This does not enable LAN access or mutate the persisted Remote
/// Gateway configuration.
pub async fn start_desktop_gateway(
    runtime: Arc<OpenAgentRuntime>,
    options: DesktopGatewayOptions,
) -> Result<RemoteGatewayHandle, String> {
    if options.bearer_token.len() < 32 {
        return Err("Runtime bearer token must contain at least 32 bytes".to_string());
    }
    if !options.listen.ip().is_loopback() {
        return Err("Desktop gateway must listen on a loopback address".to_string());
    }
    let listener = tokio::net::TcpListener::bind(options.listen)
        .await
        .map_err(|error| error.to_string())?;
    let local_addr = listener.local_addr().map_err(|error| error.to_string())?;
    let state = gateway_state(
        runtime,
        Some(hash_secret(&options.bearer_token)),
        WorkspaceAuthorization::RuntimeSelected,
        false,
        false,
        Some(false),
    );
    let router = gateway_router(state);
    let (shutdown, wait_for_shutdown) = oneshot::channel();
    let task = tokio::spawn(async move {
        let result = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = wait_for_shutdown.await;
        })
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "OpenAgent desktop gateway stopped");
        }
    });
    Ok(RemoteGatewayHandle {
        local_addr,
        shutdown: Some(shutdown),
        task,
    })
}

pub(super) fn gateway_state(
    runtime: Arc<OpenAgentRuntime>,
    bearer_token_hash: Option<String>,
    workspace_authorization: WorkspaceAuthorization,
    allow_browser_api: bool,
    require_remote_enabled: bool,
    allow_lan_access: Option<bool>,
) -> GatewayState {
    GatewayState {
        runtime,
        bearer_token_hash,
        workspace_authorization,
        allow_browser_api,
        require_remote_enabled,
        allow_lan_access,
        pairing_lock: Arc::new(Mutex::new(())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        failed_pairings: Arc::new(Mutex::new(VecDeque::new())),
        asset_grants: Arc::new(Mutex::new(HashMap::new())),
        draining: Arc::new(AtomicBool::new(false)),
    }
}

pub(super) fn gateway_router(state: GatewayState) -> Router {
    Router::new()
        .route("/api/pair", post(pair))
        .route("/api/session", get(session))
        .route("/api/workspaces", get(workspaces))
        .route("/api/workspaces/{workspace_id}/roles", get(roles))
        .route("/api/workspaces/{workspace_id}/files", get(workspace_files))
        .route(
            "/api/workspaces/{workspace_id}/conversations",
            get(conversations),
        )
        .route("/api/models", get(models))
        .route("/api/commands", get(agent_commands))
        .route("/api/preferences", get(remote_preferences))
        .route("/api/desktop/health", get(desktop_health))
        .route("/api/desktop/bootstrap", get(desktop_bootstrap))
        .route("/api/desktop/operations", post(desktop_product_operation))
        .route(
            "/api/conversations/{conv_id}/ui/asset",
            post(conversation_ui_asset),
        )
        .route(
            "/api/conversations/{conv_id}/ui/frame",
            get(conversation_ui_frame),
        )
        .route(
            "/api/conversations/{conv_id}/ui/state",
            post(conversation_ui_state),
        )
        .route(
            "/api/desktop/plugin-daemon-launch",
            post(desktop_plugin_daemon_launch),
        )
        .route("/api/desktop/drain", post(desktop_drain))
        .route("/api/desktop/resume", post(desktop_resume))
        .route("/api/events", get(runtime_events))
        .route("/api/attachments", post(upload_attachment))
        .route(
            "/api/attachments/{blob_id}",
            get(remote_attachment_preview).post(repair_remote_attachment),
        )
        .route("/api/media-assets/{token}", get(remote_media_asset))
        .route("/api/conversations", post(create_conversation))
        .route(
            "/api/conversations/{conv_id}",
            get(conversation_state)
                .patch(update_conversation_remote)
                .delete(delete_conversation_remote),
        )
        .route(
            "/api/conversations/{conv_id}/events",
            get(conversation_events),
        )
        .route(
            "/api/conversations/{conv_id}/history",
            get(conversation_history),
        )
        .route(
            "/api/conversations/{conv_id}/active-tip",
            post(switch_conversation_branch),
        )
        .route("/api/conversations/{conv_id}/runs", post(run))
        .route("/api/conversations/{conv_id}/fork-runs", post(fork_run))
        .route("/api/conversations/{conv_id}/cancel", post(cancel_run))
        .route(
            "/api/conversations/{conv_id}/stream/pause",
            post(set_run_stream_paused),
        )
        .route(
            "/api/conversations/{conv_id}/memory-retrieval/skip",
            post(skip_run_memory_retrieval),
        )
        .route(
            "/api/conversations/{conv_id}/workspace/open",
            post(open_remote_workspace_path),
        )
        .route(
            "/api/conversations/{conv_id}/workspace/text-snippet",
            post(read_remote_workspace_text_snippet),
        )
        .route(
            "/api/conversations/{conv_id}/workspace/media",
            post(resolve_remote_workspace_media),
        )
        .route(
            "/api/conversations/{conv_id}/file-changes/{change_id}/revert",
            post(revert_remote_file_change),
        )
        .route(
            "/api/conversations/{conv_id}/interrupts/{interrupt_id}",
            post(resume_interrupt),
        )
        .route(
            "/api/conversations/{conv_id}/interrupts/{interrupt_id}/response",
            post(submit_remote_interrupt_response),
        )
        .fallback(get(frontend_asset))
        .layer(DefaultBodyLimit::max(28 * 1024 * 1024))
        .layer(middleware::map_response(apply_security_headers))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_writes_while_draining,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_network_scope,
        ))
        .with_state(state)
}

pub async fn get_remote_gateway_status() -> Result<RemoteGatewayStatus, String> {
    let config = load_remote_gateway_config().await?;
    Ok(RemoteGatewayStatus {
        enabled: config.enabled,
        url: format!("http://127.0.0.1:{GATEWAY_PORT}/remote"),
        lan_url: discover_lan_url().await,
        pairing_code: load_or_create_pairing_code().await?,
    })
}
