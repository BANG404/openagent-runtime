use super::*;

#[test]
fn discovery_fingerprint_is_order_independent() {
    assert_eq!(
        discovery_fingerprint(
            &["z".to_string(), "a".to_string()],
            &["resource://z".to_string(), "resource://a".to_string()]
        ),
        discovery_fingerprint(
            &["a".to_string(), "z".to_string()],
            &["resource://a".to_string(), "resource://z".to_string()]
        )
    );
}

#[test]
fn a_probe_outcome_omits_absent_fields_and_carries_the_capability() {
    let connected = serde_json::to_value(McpProbeOutcome {
        probe: Some(McpProbeResult {
            tools: vec!["search".to_string()],
            resources: Vec::new(),
            fingerprint: "abc".to_string(),
        }),
        error: None,
        oauth: McpOAuthCapability::NotRequired,
        oauth_detail: None,
    })
    .expect("serialize a successful probe");
    assert_eq!(connected["oauth"], "not_required");
    assert_eq!(connected["probe"]["tools"][0], "search");
    assert!(connected.get("error").is_none());
    assert!(connected.get("oauth_detail").is_none());

    let failed = serde_json::to_value(McpProbeOutcome {
        probe: None,
        error: Some("Connection failed".to_string()),
        oauth: McpOAuthCapability::Unsupported,
        oauth_detail: Some("no metadata".to_string()),
    })
    .expect("serialize a failed probe");
    assert_eq!(failed["oauth"], "unsupported");
    assert_eq!(failed["error"], "Connection failed");
    assert_eq!(failed["oauth_detail"], "no metadata");
    assert!(failed.get("probe").is_none());
}
