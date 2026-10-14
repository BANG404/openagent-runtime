//! Paired gateway listener lifecycle, independent of desktop transport.

use super::*;
use crate::config::RemoteGatewayConfig;

static LISTENER: OnceLock<Mutex<PairedGatewayListener>> = OnceLock::new();

#[derive(Default)]
struct PairedGatewayListener {
    address: Option<SocketAddr>,
    handle: Option<RemoteGatewayHandle>,
}

impl PairedGatewayListener {
    async fn reconcile(
        &mut self,
        state: GatewayState,
        config: &RemoteGatewayConfig,
        port: u16,
    ) -> Result<(), String> {
        let address = config.enabled.then(|| {
            SocketAddr::from((
                if config.allow_lan_access {
                    [0, 0, 0, 0]
                } else {
                    [127, 0, 0, 1]
                },
                port,
            ))
        });
        if self.address == address {
            return Ok(());
        }
        if let Some(mut handle) = self.handle.take() {
            if let Some(shutdown) = handle.shutdown.take() {
                let _ = shutdown.send(());
            }
            // SSE clients cannot hold a listener transition indefinitely.
            if tokio::time::timeout(Duration::from_secs(1), &mut handle.task)
                .await
                .is_err()
            {
                handle.task.abort();
                let _ = handle.task.await;
            }
        }
        self.address = None;
        state.sessions.lock().await.clear();
        state.asset_grants.lock().await.clear();
        let Some(address) = address else {
            return Ok(());
        };
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|error| format!("Failed to bind remote gateway at {address}: {error}"))?;
        let local_addr = listener.local_addr().map_err(|error| error.to_string())?;
        let (shutdown, wait_for_shutdown) = oneshot::channel();
        let router = service::gateway_router(state);
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = wait_for_shutdown.await;
            })
            .await
            {
                tracing::warn!(%error, "OpenAgent remote gateway stopped");
            }
        });
        self.handle = Some(RemoteGatewayHandle {
            local_addr,
            shutdown: Some(shutdown),
            task,
        });
        self.address = Some(address);
        tracing::info!(%local_addr, "OpenAgent remote gateway ready");
        Ok(())
    }
}

pub(super) fn initialize() -> Result<(), String> {
    LISTENER
        .set(Mutex::new(PairedGatewayListener::default()))
        .map_err(|_| "Remote gateway listener is already initialized".to_string())?;
    tokio::spawn(async {
        if let Err(error) = refresh_remote_gateway_listener().await {
            tracing::warn!(%error, "failed to configure remote gateway listener");
        }
    });
    Ok(())
}

pub(crate) async fn refresh_remote_gateway_listener() -> Result<(), String> {
    let (Some(state), Some(listener)) = (GATEWAY.get(), LISTENER.get()) else {
        // Workspace-only and library runtimes do not own the paired listener.
        return Ok(());
    };
    let mut listener = listener.lock().await;
    let config = state
        .runtime
        .state()
        .config
        .lock()
        .await
        .remote_gateway
        .clone();
    listener
        .reconcile(state.clone(), &config, GATEWAY_PORT)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn state() -> GatewayState {
        let runtime = OpenAgentRuntime::builder(Config::default())
            .build()
            .unwrap()
            .runtime;
        service::gateway_state(
            runtime,
            None,
            WorkspaceAuthorization::RemoteConfig,
            true,
            true,
            None,
        )
    }

    #[tokio::test]
    async fn paired_listener_tracks_enablement_and_lan_scope() {
        let state = state();
        let mut service = PairedGatewayListener::default();
        let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = reservation.local_addr().unwrap().port();
        let mut config = RemoteGatewayConfig::default();
        service
            .reconcile(state.clone(), &config, port)
            .await
            .unwrap();
        assert!(service.handle.is_none());
        drop(reservation);
        config.enabled = true;
        service
            .reconcile(state.clone(), &config, port)
            .await
            .unwrap();
        assert_eq!(
            service.handle.as_ref().unwrap().local_addr(),
            SocketAddr::from(([127, 0, 0, 1], port))
        );
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok());
        service
            .reconcile(state.clone(), &config, port)
            .await
            .unwrap();
        state.sessions.lock().await.insert(
            "stale".into(),
            GatewaySession {
                csrf: "test".into(),
                expires_at: Instant::now() + SESSION_LIFETIME,
            },
        );
        config.allow_lan_access = true;
        service
            .reconcile(state.clone(), &config, port)
            .await
            .unwrap();
        assert_eq!(
            service.handle.as_ref().unwrap().local_addr(),
            SocketAddr::from(([0, 0, 0, 0], port))
        );
        assert!(state.sessions.lock().await.is_empty());
        config.allow_lan_access = false;
        service
            .reconcile(state.clone(), &config, port)
            .await
            .unwrap();
        assert!(service
            .handle
            .as_ref()
            .unwrap()
            .local_addr()
            .ip()
            .is_loopback());
        config.enabled = false;
        service.reconcile(state, &config, port).await.unwrap();
        assert!(service.handle.is_none());
        assert!(tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn paired_listener_retries_after_bind_failure() {
        let state = state();
        let mut service = PairedGatewayListener::default();
        let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = reservation.local_addr().unwrap().port();
        let mut config = RemoteGatewayConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(service
            .reconcile(state.clone(), &config, port)
            .await
            .is_err());
        assert!(service.handle.is_none());
        drop(reservation);
        service
            .reconcile(state.clone(), &config, port)
            .await
            .unwrap();
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok());
        config.enabled = false;
        service.reconcile(state, &config, port).await.unwrap();
    }
}
