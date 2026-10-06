//! network responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn enforce_network_scope(
    AxumState(state): AxumState<GatewayState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Result<Response, GatewayError> {
    let allow_lan_access = match state.allow_lan_access {
        Some(value) => value,
        None => {
            load_remote_gateway_config()
                .await
                .map_err(GatewayError::unavailable)?
                .allow_lan_access
        }
    };
    if remote_peer_allowed(peer, allow_lan_access) {
        Ok(next.run(request).await)
    } else {
        Err(GatewayError::forbidden("LAN access is disabled"))
    }
}

pub(super) async fn reject_writes_while_draining(
    AxumState(state): AxumState<GatewayState>,
    request: Request,
    next: Next,
) -> Result<Response, GatewayError> {
    if write_blocked_while_draining(
        request.method(),
        request.uri().path(),
        state.draining.load(Ordering::Acquire),
    ) {
        return Err(GatewayError::unavailable(
            "Runtime is draining for a supervised restart",
        ));
    }
    Ok(next.run(request).await)
}

pub(super) fn write_blocked_while_draining(method: &Method, path: &str, draining: bool) -> bool {
    draining
        && path != "/api/desktop/drain"
        && path != "/api/desktop/resume"
        && matches!(
            *method,
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
        )
}

pub(super) fn remote_peer_allowed(peer: SocketAddr, allow_lan_access: bool) -> bool {
    peer.ip().is_loopback() || allow_lan_access
}

pub(super) async fn discover_lan_url() -> Option<String> {
    let socket = tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await.ok()?;
    socket.connect(("192.0.2.1", 80)).await.ok()?;
    let address = socket.local_addr().ok()?;
    (!address.ip().is_loopback() && !address.ip().is_unspecified())
        .then(|| format!("http://{}:{GATEWAY_PORT}/remote", address.ip()))
}
