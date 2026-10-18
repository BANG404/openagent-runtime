use super::*;

async fn index_server(
    payload: Value,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Value>>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/plugin-releases.json",
        listener.local_addr().unwrap()
    );
    let payload = std::sync::Arc::new(std::sync::Mutex::new(payload));
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = payload.clone();
    let recorded = requests.clone();
    let router = axum::Router::new().fallback(move |request: axum::extract::Request| {
        assert!(!request.headers().contains_key("authorization"));
        assert_eq!(request.uri().path(), "/plugin-releases.json");
        recorded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let payload = served.lock().unwrap().clone();
        async move { axum::Json(payload) }
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (endpoint, payload, requests)
}

fn index_payload() -> Value {
    let mut compatible: Value =
        serde_json::from_str(&release_body(DEMO_REPOSITORY, "v2.0.0")).unwrap();
    compatible["body"] = Value::String(format!(
        "<!-- openagent-plugin {{\"plugin_protocol\":{{\"min\":1,\"max\":{}}}}} -->",
        openagent_protocol::PLUGIN_PROTOCOL_VERSION
    ));
    let mut incompatible = compatible.clone();
    incompatible["tag_name"] = Value::String("v3.0.0".into());
    incompatible["body"] = Value::String(
        "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":999,\"max\":999}} -->".into(),
    );
    serde_json::json!({
        "schema_version": 1,
        "generated_at": unix_now(),
        "repositories": { DEMO_REPOSITORY: [compatible, incompatible] },
    })
}

async fn indexed_check(
    roots: &PluginRoots,
    api: &str,
    index: &str,
    ttl: Duration,
) -> AgentPluginUpdateReport {
    super::super::updates::check_plugin_updates_with_index_at(
        roots.packages(),
        roots.data(),
        roots.cache(),
        api,
        ttl,
        Some(index),
    )
    .await
}

#[tokio::test]
async fn static_index_checks_and_update_resolution_share_one_cached_snapshot_without_api_requests()
{
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api, api_requests) = serve_release_sources(Vec::new()).await;
    let (endpoint, _, requests) = index_server(index_payload()).await;
    let report = indexed_check(&roots, &api, &endpoint, Duration::from_secs(600)).await;
    assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Ok);
    assert_eq!(
        demo_summary(&report).latest_version.as_deref(),
        Some("v2.0.0")
    );
    assert!(demo_summary(&report).update_available);
    assert!(api_requests.lock().unwrap().is_empty());
    let client = reqwest::Client::new();
    let source =
        load_static_release_source(&client, &roots.cache(), &endpoint, Duration::from_secs(600))
            .await;
    let resolved = resolve_plugin_release(
        &client,
        &api,
        DEMO_REPOSITORY,
        None,
        Duration::from_secs(600),
        Some(&source),
    )
    .await;
    assert!(!resolved.stale);
    // A first install has no installed version or parent gitlink. It still
    // chooses exactly the same newest compatible published package as updates.
    assert_eq!(
        super::super::release_install::installable_release(resolved)
            .unwrap()
            .tag_name,
        "v2.0.0"
    );
    let report = indexed_check(&roots, &api, &endpoint, Duration::from_secs(600)).await;
    assert_eq!(report.check.cached, report.check.checked);
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(api_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn default_index_cache_reuses_recent_metadata_and_refreshes_after_two_minutes() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api, api_requests) = serve_release_sources(Vec::new()).await;
    let (endpoint, payload, requests) = index_server(index_payload()).await;
    indexed_check(&roots, &api, &endpoint, PLUGIN_UPDATE_FRESH_TTL).await;
    payload.lock().unwrap()["repositories"][DEMO_REPOSITORY][0]["tag_name"] = Value::from("v2.1.0");

    let cache_path = roots
        .cache()
        .with_file_name("plugin-release-index-cache.json");
    let mut cache: Value =
        serde_json::from_slice(&tokio::fs::read(&cache_path).await.unwrap()).unwrap();
    cache["fetched_at"] = Value::from(unix_now() - 60);
    tokio::fs::write(&cache_path, serde_json::to_vec(&cache).unwrap())
        .await
        .unwrap();
    let cached = indexed_check(&roots, &api, &endpoint, PLUGIN_UPDATE_FRESH_TTL).await;
    assert_eq!(
        demo_summary(&cached).latest_version.as_deref(),
        Some("v2.0.0")
    );
    assert_eq!(cached.check.cached, cached.check.checked);
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);

    cache["fetched_at"] = Value::from(unix_now() - 120);
    tokio::fs::write(&cache_path, serde_json::to_vec(&cache).unwrap())
        .await
        .unwrap();
    let refreshed = indexed_check(&roots, &api, &endpoint, PLUGIN_UPDATE_FRESH_TTL).await;
    assert_eq!(refreshed.check.status, AgentPluginUpdateCheckStatus::Ok);
    assert_eq!(
        demo_summary(&refreshed).latest_version.as_deref(),
        Some("v2.1.0")
    );
    assert_eq!(refreshed.check.cached, 0);
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(api_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn index_age_and_invalid_content_keep_stale_metadata_without_falling_back_to_github() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api, api_requests) = serve_release_sources(Vec::new()).await;
    let (endpoint, payload, _) = index_server(index_payload()).await;
    indexed_check(&roots, &api, &endpoint, Duration::ZERO).await;
    for bad in [
        {
            let mut value = index_payload();
            value["generated_at"] = Value::from(unix_now() - 49 * 3600);
            value
        },
        {
            let mut value = index_payload();
            value["schema_version"] = Value::from(99);
            value
        },
        {
            let mut value = index_payload();
            value["repositories"][DEMO_REPOSITORY][0]["assets"][0]["browser_download_url"] =
                Value::from("https://github.com/foreign/package/releases/download/v2/package.zip");
            value
        },
    ] {
        *payload.lock().unwrap() = bad;
        let report = indexed_check(&roots, &api, &endpoint, Duration::ZERO).await;
        assert_eq!(
            report.check.status,
            AgentPluginUpdateCheckStatus::NetworkFailed
        );
        assert!(demo_summary(&report).stale);
        assert!(demo_summary(&report).error.is_some());
        assert_eq!(
            demo_summary(&report).latest_version.as_deref(),
            Some("v2.0.0")
        );
        assert!(api_requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn covered_empty_releases_do_not_query_github_but_unlisted_repositories_do() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api, api_requests) = serve_release_sources(Vec::new()).await;
    let mut empty = index_payload();
    empty["repositories"][DEMO_REPOSITORY] = serde_json::json!([]);
    let (endpoint, payload, _) = index_server(empty).await;
    let report = indexed_check(&roots, &api, &endpoint, Duration::ZERO).await;
    assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Partial);
    assert_eq!(
        demo_summary(&report).error_kind,
        Some(AgentPluginUpdateErrorKind::ReleaseUnavailable)
    );
    assert!(api_requests.lock().unwrap().is_empty());
    *payload.lock().unwrap() =
        serde_json::json!({"schema_version": 1, "generated_at": unix_now(), "repositories": {}});
    indexed_check(&roots, &api, &endpoint, Duration::ZERO).await;
    assert_eq!(requests_for(&api_requests).len(), 1);
}
