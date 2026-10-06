//! authorization responsibilities for the authenticated gateway.

use super::*;

pub(super) fn authorize_bearer(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<(), GatewayError> {
    if authenticate_bearer(state, headers) {
        Ok(())
    } else {
        Err(GatewayError::unauthorized())
    }
}

pub(super) async fn ensure_enabled(state: &GatewayState) -> Result<(), GatewayError> {
    if !state.allow_browser_api {
        return Err(GatewayError {
            status: StatusCode::NOT_FOUND,
            message: "Browser gateway is unavailable".to_string(),
        });
    }
    if !state.require_remote_enabled {
        return Ok(());
    }
    if load_remote_gateway_config()
        .await
        .map_err(GatewayError::unavailable)?
        .enabled
    {
        Ok(())
    } else {
        Err(GatewayError::unavailable("Remote gateway is disabled"))
    }
}

pub(super) async fn authorize_read(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<GatewaySession, GatewayError> {
    if authenticate_bearer(state, headers) {
        return Ok(GatewaySession {
            csrf: String::new(),
            expires_at: Instant::now() + SESSION_LIFETIME,
        });
    }
    ensure_enabled(state).await?;
    authenticate(state, headers).await
}

pub(super) async fn authorize_write(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<(), GatewayError> {
    if authenticate_bearer(state, headers) {
        return Ok(());
    }
    let session = authorize_read(state, headers).await?;
    validate_same_origin(headers)?;
    let csrf = headers
        .get("x-openagent-csrf")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(csrf.as_bytes(), session.csrf.as_bytes()) {
        return Err(GatewayError::forbidden("Invalid CSRF token"));
    }
    Ok(())
}

pub(super) fn authenticate_bearer(state: &GatewayState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.bearer_token_hash.as_deref() else {
        return false;
    };
    bearer_token_matches(expected, headers)
}

pub(super) fn bearer_token_matches(expected: &str, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    constant_time_eq(hash_secret(token).as_bytes(), expected.as_bytes())
}

pub(super) async fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<GatewaySession, GatewayError> {
    let token = cookie_value(headers, SESSION_COOKIE).ok_or_else(GatewayError::unauthorized)?;
    let key = hash_secret(&token);
    let now = Instant::now();
    let mut sessions = state.sessions.lock().await;
    sessions.retain(|_, session| session.expires_at > now);
    sessions
        .get(&key)
        .cloned()
        .ok_or_else(GatewayError::unauthorized)
}

pub(super) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then(|| value.to_string())
        })
}

pub(super) fn validate_same_origin(headers: &HeaderMap) -> Result<(), GatewayError> {
    if headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == "cross-site")
    {
        return Err(GatewayError::forbidden(
            "Cross-site requests are not allowed",
        ));
    }
    Ok(())
}

pub(super) fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("https"))
}
