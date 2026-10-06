//! frontend responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn frontend_asset(
    AxumState(state): AxumState<GatewayState>,
    request: Request,
) -> Result<Response, GatewayError> {
    ensure_enabled(&state).await?;
    let uri = request.uri().clone();
    #[cfg(debug_assertions)]
    if is_websocket_upgrade(request.headers()) {
        return proxy_vite_websocket(request).await;
    }
    let requested = uri.path().trim_start_matches('/').trim_end_matches('/');
    if requested.is_empty() {
        return Ok(Redirect::temporary("/remote").into_response());
    }
    if requested.starts_with("api/") {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    #[cfg(debug_assertions)]
    return proxy_vite_http(request).await;

    #[cfg(not(debug_assertions))]
    {
        if requested
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
        {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        let asset_path = if requested == "remote" || !requested.contains('.') {
            "index.html"
        } else {
            requested
        };
        if asset_path != "index.html"
            && asset_path != "favicon.png"
            && !asset_path.starts_with("_app/")
        {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        let asset = state
            .runtime
            .frontend_asset(asset_path)
            .ok_or_else(|| GatewayError {
                status: StatusCode::NOT_FOUND,
                message: "Frontend asset not found".to_string(),
            })?;
        let script_hash = (asset_path == "index.html")
            .then(|| index_script_hash(&asset.bytes))
            .transpose()?;
        let mime_type = asset.mime_type.clone();
        let mut response = Response::new(Body::from(asset.bytes));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&mime_type)
                .map_err(|_| GatewayError::bad_request("Invalid frontend asset type"))?,
        );
        if let Some(script_hash) = script_hash {
            response.headers_mut().insert(
            "content-security-policy",
            HeaderValue::from_str(&format!("default-src 'self'; script-src 'self' 'sha256-{script_hash}'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-src 'self' data:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"))
                .map_err(|_| GatewayError::bad_request("Invalid frontend security policy"))?,
        );
        }
        Ok(response)
    }
}

#[cfg(debug_assertions)]
pub(super) fn vite_dev_origin() -> String {
    std::env::var("OPENAGENT_VITE_DEV_URL")
        .unwrap_or_else(|_| DEFAULT_VITE_DEV_ORIGIN.to_string())
        .trim_end_matches('/')
        .to_string()
}

#[cfg(debug_assertions)]
pub(super) fn vite_dev_url(uri: &Uri, websocket: bool) -> Result<String, GatewayError> {
    let origin = vite_dev_origin();
    let origin = if websocket {
        origin
            .strip_prefix("https://")
            .map(|value| format!("wss://{value}"))
            .or_else(|| {
                origin
                    .strip_prefix("http://")
                    .map(|value| format!("ws://{value}"))
            })
            .ok_or_else(|| GatewayError::unavailable("Invalid Vite development URL"))?
    } else {
        origin
    };
    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    Ok(format!("{origin}{path_and_query}"))
}

#[cfg(debug_assertions)]
pub(super) async fn proxy_vite_http(request: Request) -> Result<Response, GatewayError> {
    let url = vite_dev_url(request.uri(), false)?;
    let mut headers = request.headers().clone();
    headers.remove(header::HOST);
    headers.remove(header::CONNECTION);
    headers.remove(header::UPGRADE);
    let upstream = reqwest::Client::new()
        .request(request.method().clone(), url)
        .headers(headers)
        .send()
        .await
        .map_err(|error| {
            GatewayError::unavailable(format!("Vite development server is unavailable: {error}"))
        })?;
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    headers.remove(header::CONNECTION);
    headers.remove(header::TRANSFER_ENCODING);
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss:; img-src 'self' data: blob:; frame-src 'self' data: blob:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"),
    );
    let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

#[cfg(debug_assertions)]
pub(super) fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

#[cfg(debug_assertions)]
pub(super) async fn proxy_vite_websocket(request: Request) -> Result<Response, GatewayError> {
    let url = vite_dev_url(request.uri(), true)?;
    let offered_protocol = request
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .cloned();
    let (mut parts, _) = request.into_parts();
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .map_err(|_| GatewayError::bad_request("Invalid WebSocket upgrade request"))?;
    Ok(upgrade
        .protocols(["vite-hmr"])
        .on_upgrade(move |browser_socket| async move {
            let mut upstream_request = match url.into_client_request() {
                Ok(request) => request,
                Err(error) => {
                    tracing::warn!(%error, "failed to prepare Vite HMR WebSocket request");
                    return;
                }
            };
            if let Some(protocol) = offered_protocol {
                upstream_request
                    .headers_mut()
                    .insert(header::SEC_WEBSOCKET_PROTOCOL, protocol);
            }
            match tokio_tungstenite::connect_async(upstream_request).await {
                Ok((vite_socket, _)) => bridge_vite_websocket(browser_socket, vite_socket).await,
                Err(error) => tracing::warn!(%error, "failed to connect to Vite HMR WebSocket"),
            }
        })
        .into_response())
}

#[cfg(debug_assertions)]
pub(super) async fn bridge_vite_websocket<S>(
    browser_socket: WebSocket,
    vite_socket: tokio_tungstenite::WebSocketStream<S>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut browser_sender, mut browser_receiver) = browser_socket.split();
    let (mut vite_sender, mut vite_receiver) = vite_socket.split();
    loop {
        tokio::select! {
            browser_message = browser_receiver.next() => {
                let Some(Ok(message)) = browser_message else { break };
                let message = match message {
                    WebSocketMessage::Text(value) => TungsteniteMessage::Text(value.to_string().into()),
                    WebSocketMessage::Binary(value) => TungsteniteMessage::Binary(value.to_vec().into()),
                    WebSocketMessage::Ping(value) => TungsteniteMessage::Ping(value.to_vec().into()),
                    WebSocketMessage::Pong(value) => TungsteniteMessage::Pong(value.to_vec().into()),
                    WebSocketMessage::Close(_) => TungsteniteMessage::Close(None),
                };
                if vite_sender.send(message).await.is_err() { break; }
            }
            vite_message = vite_receiver.next() => {
                let Some(Ok(message)) = vite_message else { break };
                let message = match message {
                    TungsteniteMessage::Text(value) => WebSocketMessage::Text(value.to_string().into()),
                    TungsteniteMessage::Binary(value) => WebSocketMessage::Binary(value.to_vec().into()),
                    TungsteniteMessage::Ping(value) => WebSocketMessage::Ping(value.to_vec().into()),
                    TungsteniteMessage::Pong(value) => WebSocketMessage::Pong(value.to_vec().into()),
                    TungsteniteMessage::Close(_) => WebSocketMessage::Close(None),
                    TungsteniteMessage::Frame(_) => continue,
                };
                if browser_sender.send(message).await.is_err() { break; }
            }
        }
    }
}

#[cfg(any(not(debug_assertions), test))]
pub(super) fn index_script_hash(html: &[u8]) -> Result<String, GatewayError> {
    const OPEN: &[u8] = b"<script>";
    const CLOSE: &[u8] = b"</script>";
    let start = html
        .windows(OPEN.len())
        .position(|window| window == OPEN)
        .map(|index| index + OPEN.len())
        .ok_or_else(|| GatewayError::unavailable("Frontend entry script is missing"))?;
    let end = html[start..]
        .windows(CLOSE.len())
        .position(|window| window == CLOSE)
        .map(|index| start + index)
        .ok_or_else(|| GatewayError::unavailable("Frontend entry script is malformed"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&html[start..end])))
}

pub(super) fn with_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if !headers.contains_key("content-security-policy") {
        headers.insert("content-security-policy", HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-src 'self' data:; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"));
    }
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    if !headers.contains_key("x-frame-options") {
        headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    }
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response
}

pub(super) async fn apply_security_headers(response: Response) -> Response {
    with_security_headers(response)
}
