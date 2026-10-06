use super::*;

#[test]
fn lan_access_keeps_loopback_open_and_gates_remote_peers() {
    let loopback: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    let lan: SocketAddr = "192.168.1.20:4000".parse().unwrap();
    assert!(remote_peer_allowed(loopback, false));
    assert!(!remote_peer_allowed(lan, false));
    assert!(remote_peer_allowed(lan, true));
}

#[test]
fn secret_comparison_rejects_length_and_content_changes() {
    assert!(constant_time_eq(b"PAIR1234", b"PAIR1234"));
    assert!(!constant_time_eq(b"PAIR1234", b"PAIR1235"));
    assert!(!constant_time_eq(b"PAIR1234", b"PAIR123"));
}

#[test]
fn desktop_auth_requires_the_exact_bearer_token() {
    let token = "0123456789abcdef0123456789abcdef";
    let expected = hash_secret(token);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    assert!(bearer_token_matches(&expected, &headers));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer wrong-token"),
    );
    assert!(!bearer_token_matches(&expected, &headers));
}

#[test]
fn bearer_product_requests_do_not_require_browser_csrf_headers() {
    let token = "0123456789abcdef0123456789abcdef";
    let expected = hash_secret(token);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );

    assert!(bearer_token_matches(&expected, &headers));
    assert!(headers.get("x-openagent-csrf").is_none());
    assert!(headers.get(header::COOKIE).is_none());
}

#[test]
fn browser_cookie_cannot_authorize_desktop_control() {
    let expected = hash_secret("0123456789abcdef0123456789abcdef");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("openagent_remote_session=browser-session"),
    );
    headers.insert("x-openagent-csrf", HeaderValue::from_static("browser-csrf"));

    assert!(!bearer_token_matches(&expected, &headers));
}

#[test]
fn desktop_drain_request_defaults_to_graceful_wait() {
    let request: DesktopDrainRequest = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(!request.cancel);
}

#[test]
fn desktop_health_response_identifies_the_serving_process() {
    let response = DesktopHealthResponse {
        status: "ok",
        pid: std::process::id(),
    };
    assert_eq!(response.status, "ok");
    assert_eq!(response.pid, std::process::id());
}

#[test]
fn draining_blocks_new_writes_but_keeps_reads_and_control_available() {
    assert!(write_blocked_while_draining(
        &Method::POST,
        "/api/conversations/example/runs",
        true,
    ));
    assert!(!write_blocked_while_draining(
        &Method::GET,
        "/api/desktop/bootstrap",
        true,
    ));
    assert!(!write_blocked_while_draining(
        &Method::POST,
        "/api/desktop/drain",
        true,
    ));
    assert!(!write_blocked_while_draining(
        &Method::POST,
        "/api/desktop/resume",
        true,
    ));
    assert!(!write_blocked_while_draining(
        &Method::POST,
        "/api/conversations/example/runs",
        false,
    ));
}
