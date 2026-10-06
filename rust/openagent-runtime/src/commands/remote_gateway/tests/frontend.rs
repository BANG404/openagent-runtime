use super::*;

#[test]
fn frontend_entry_hash_only_covers_the_inline_bootstrap() {
    let html = b"<html><script>window.start()</script></html>";
    let expected =
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(b"window.start()"));
    assert_eq!(index_script_hash(html).unwrap(), expected);
}

#[cfg(debug_assertions)]
#[test]
fn debug_frontend_proxy_preserves_vite_paths_and_queries() {
    let uri: Uri = "/@vite/client?token=hmr-token".parse().unwrap();
    assert_eq!(
        vite_dev_url(&uri, false).unwrap(),
        "http://127.0.0.1:14221/@vite/client?token=hmr-token"
    );
    assert_eq!(
        vite_dev_url(&uri, true).unwrap(),
        "ws://127.0.0.1:14221/@vite/client?token=hmr-token"
    );
}

#[cfg(debug_assertions)]
#[test]
fn debug_frontend_proxy_recognizes_websocket_upgrades() {
    let mut headers = HeaderMap::new();
    assert!(!is_websocket_upgrade(&headers));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    assert!(is_websocket_upgrade(&headers));
}

#[test]
fn mermaid_interrupt_is_visible_while_completion_waits_for_the_frontend() {
    let snapshot: CheckpointData = serde_json::from_value(serde_json::json!({
        "messages": [{
            "id": "assistant-1",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "mermaid-1",
                "name": "render_mermaid",
                "input": {"source": "flowchart TB\nA-->B"}
            }],
            "status": "completed",
            "timestamp": 1
        }],
        "file_change_ids": [],
        "phase": "before_completion"
    }))
    .unwrap();

    let interrupts = remote_interrupts(&snapshot);
    assert_eq!(interrupts.len(), 1);
    assert_eq!(interrupts[0].id, "mermaid-1");
    assert_eq!(interrupts[0].kind, "render_mermaid");
}
