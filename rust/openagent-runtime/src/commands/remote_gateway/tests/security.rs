use super::*;

#[tokio::test]
async fn text_reference_remote_paths_keep_the_upload_containment_boundary() {
    let root = config::config_dir().join("pasted-attachments");
    tokio::fs::create_dir_all(&root).await.unwrap();
    let uploaded = root.join(format!("{}.txt", uuid::Uuid::new_v4()));
    tokio::fs::write(&uploaded, "fixture").await.unwrap();
    assert!(
        validate_remote_attachment_paths(&[format!("text-ref:{}", uploaded.display())])
            .await
            .is_ok()
    );
    let outside = tempfile::NamedTempFile::new().unwrap();
    assert!(
        validate_remote_attachment_paths(&[format!("text-ref:{}", outside.path().display())])
            .await
            .is_err()
    );
    assert!(validate_remote_attachment_inputs(&[RemoteAttachmentInput {
        locator: "text-ref:sha256:../../escape".into(),
        name: "paste.txt".into(),
    }])
    .await
    .is_err());
    tokio::fs::remove_file(uploaded).await.unwrap();
}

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
