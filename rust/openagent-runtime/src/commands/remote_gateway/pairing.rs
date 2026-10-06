//! pairing responsibilities for the authenticated gateway.

use super::*;

pub async fn rotate_remote_gateway_pairing_code() -> Result<String, String> {
    let code = new_secret(8);
    save_pairing_code(&code).await?;
    Ok(code)
}

pub(super) async fn pair(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<PairRequest>,
) -> Result<Response, GatewayError> {
    ensure_enabled(&state).await?;
    validate_same_origin(&headers)?;
    let _pairing_guard = state.pairing_lock.lock().await;
    let now = Instant::now();
    {
        let mut failures = state.failed_pairings.lock().await;
        while failures
            .front()
            .is_some_and(|at| now.duration_since(*at) > Duration::from_secs(60))
        {
            failures.pop_front();
        }
        if failures.len() >= 5 {
            return Err(GatewayError {
                status: StatusCode::TOO_MANY_REQUESTS,
                message: "Too many pairing attempts".to_string(),
            });
        }
    }
    let expected = load_or_create_pairing_code()
        .await
        .map_err(GatewayError::unavailable)?;
    if !constant_time_eq(request.code.trim().as_bytes(), expected.as_bytes()) {
        state.failed_pairings.lock().await.push_back(now);
        return Err(GatewayError::unauthorized());
    }

    let token = new_secret(64);
    let csrf = new_secret(32);
    state.sessions.lock().await.insert(
        hash_secret(&token),
        GatewaySession {
            csrf: csrf.clone(),
            expires_at: now + SESSION_LIFETIME,
        },
    );
    save_pairing_code(&new_secret(8))
        .await
        .map_err(GatewayError::unavailable)?;
    state
        .runtime
        .state()
        .events
        .emit("remote-gateway-pairing-code-rotated", ())
        .ok();
    let secure = forwarded_https(&headers);
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_LIFETIME.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    let mut response = Json(SessionResponse {
        csrf,
        protocol_version: openagent_protocol::SDK_PROTOCOL_VERSION,
    })
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|_| GatewayError::bad_request("Invalid session cookie"))?,
    );
    Ok(response)
}

pub(super) async fn session(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<SessionResponse>, GatewayError> {
    ensure_enabled(&state).await?;
    let session = authenticate(&state, &headers).await?;
    Ok(Json(SessionResponse {
        csrf: session.csrf,
        protocol_version: openagent_protocol::SDK_PROTOCOL_VERSION,
    }))
}

pub(super) fn new_secret(length: usize) -> String {
    let mut value = String::new();
    while value.len() < length {
        value.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    value.truncate(length);
    value.to_uppercase()
}

pub(super) async fn load_remote_gateway_config(
) -> Result<crate::config::RemoteGatewayConfig, String> {
    let path = crate::config::config_dir().join("config.toml");
    let mut config = match tokio::fs::read_to_string(path).await {
        Ok(content) => toml::from_str::<Config>(&content).map_err(|error| error.to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(error) => return Err(error.to_string()),
    };
    normalize_config(&mut config);
    Ok(config.remote_gateway)
}

pub(super) fn pairing_code_path() -> PathBuf {
    crate::config::config_dir().join("remote-gateway-pairing-code")
}

pub(super) async fn load_or_create_pairing_code() -> Result<String, String> {
    let path = pairing_code_path();
    if let Ok(code) = tokio::fs::read_to_string(&path).await {
        let code = code.trim();
        if code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(code.to_uppercase());
        }
    }
    let code = new_secret(8);
    save_pairing_code(&code).await?;
    Ok(code)
}

pub(super) async fn save_pairing_code(code: &str) -> Result<(), String> {
    let path = pairing_code_path();
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| error.to_string())?;
    }
    tokio::fs::write(&path, code)
        .await
        .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn hash_secret(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

pub(super) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (left, right)| {
                difference | (left ^ right)
            })
            == 0
}
