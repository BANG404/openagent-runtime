use super::*;

fn downloaded_update(roots: &PluginRoots) -> super::super::updates::PreparedPluginUpdate {
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    archive
        .start_file("plugin.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    std::io::Write::write_all(&mut archive, br#"{"name":"demo-plugin","version":"2.0.0"}"#)
        .unwrap();
    let release: GitHubLatestRelease =
        serde_json::from_str(&release_body(DEMO_REPOSITORY, "v2.0.0")).unwrap();
    super::super::updates::PreparedPluginUpdate {
        id: "demo-plugin".into(),
        packages_root: roots.packages(),
        data_root: roots.data(),
        current_version: Some("1.0.0".into()),
        asset: select_plugin_asset(&release).unwrap(),
        release,
        bytes: archive.finish().unwrap().into_inner(),
    }
}

#[tokio::test]
async fn downloaded_update_activates_and_preserves_plugin_data() {
    let roots = PluginRoots::new();
    write_installed_plugin(&roots.packages(), "1.0.0", None);
    write(&roots.data().join("demo-plugin/state.txt"), "retained");
    let updated = activate_plugin_update(downloaded_update(&roots))
        .await
        .unwrap();
    assert_eq!(updated.version.as_deref(), Some("2.0.0"));
    assert_eq!(
        std::fs::read_to_string(roots.data().join("demo-plugin/state.txt")).unwrap(),
        "retained"
    );
}

#[tokio::test]
async fn downloaded_update_rejects_a_changed_or_removed_target() {
    let roots = PluginRoots::new();
    write_installed_plugin(&roots.packages(), "1.0.0", None);
    let prepared = downloaded_update(&roots);
    write_installed_plugin(&roots.packages(), "3.0.0", None);
    let error = activate_plugin_update(prepared).await.unwrap_err();
    assert!(error.contains("changed while downloading"), "{error}");
    assert_eq!(
        load_one(&roots.packages().join("demo-plugin"), &roots.data())
            .summary
            .version
            .as_deref(),
        Some("3.0.0")
    );
    let prepared = downloaded_update(&roots);
    std::fs::remove_dir_all(roots.packages().join("demo-plugin")).unwrap();
    let error = activate_plugin_update(prepared).await.unwrap_err();
    assert!(error.contains("no longer installed"), "{error}");
    assert!(!roots.packages().join("demo-plugin").exists());
}

#[tokio::test]
async fn a_fresh_cache_entry_answers_without_spending_quota() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api_base, requests) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![ScriptedResponse::Release {
            tag: "v1.1.0".to_string(),
            etag: Some("\"one\"".to_string()),
        }],
    )])
    .await;

    let first = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(first.check.status, AgentPluginUpdateCheckStatus::Ok);
    assert!(first.check.checked > 0);
    assert_eq!(
        first.check.cached, 0,
        "the first check has nothing to reuse"
    );
    let summary = demo_summary(&first);
    assert!(summary.update_available);
    assert!(summary.error.is_none());
    assert_eq!(requests_for(&requests).len(), 1);

    let second = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(
        requests_for(&requests).len(),
        1,
        "an entry inside the freshness window must not be refetched"
    );
    assert_eq!(
        second.check.cached, second.check.checked,
        "a second check inside the window is answered entirely from the cache"
    );
    assert_eq!(
        demo_summary(&second).latest_version.as_deref(),
        Some("v1.1.0")
    );
    assert_eq!(
        demo_summary(&second).asset_name.as_deref(),
        Some("package.zip")
    );
}

#[tokio::test]
async fn an_expired_entry_revalidates_with_its_validator() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api_base, requests) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![
            ScriptedResponse::Release {
                tag: "v1.1.0".to_string(),
                etag: Some("\"one\"".to_string()),
            },
            ScriptedResponse::NotModified,
        ],
    )])
    .await;

    roots.check(&api_base, Duration::ZERO, None).await;
    let second = roots.check(&api_base, Duration::ZERO, None).await;

    let recorded = requests_for(&requests);
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].if_none_match, None);
    assert_eq!(recorded[1].if_none_match.as_deref(), Some("\"one\""));
    assert_eq!(
        second.check.cached, 0,
        "a revalidated entry spent a request"
    );
    assert!(
        demo_summary(&second).update_available,
        "304 Not Modified keeps the stored release"
    );
    assert!(demo_summary(&second).error.is_none());
}

#[tokio::test]
async fn an_exhausted_quota_is_reported_as_a_machine_condition() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api_base, _) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![ScriptedResponse::Status {
            code: 403,
            headers: vec![
                ("x-ratelimit-remaining", "0".to_string()),
                ("x-ratelimit-reset", "1800000000".to_string()),
            ],
        }],
    )])
    .await;

    let report = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(
        report.check.status,
        AgentPluginUpdateCheckStatus::RateLimited
    );
    assert_eq!(report.check.rate_limit_reset, Some(1_800_000_000));
    let summary = demo_summary(&report);
    assert_eq!(
        summary.error_kind,
        Some(AgentPluginUpdateErrorKind::RateLimited)
    );
    assert!(!summary.update_available);
}

#[tokio::test]
async fn a_missing_release_stays_local_to_its_plugin() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api_base, _) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![ScriptedResponse::Status {
            code: 404,
            headers: Vec::new(),
        }],
    )])
    .await;

    let report = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Partial);
    let summary = demo_summary(&report);
    assert_eq!(
        summary.error_kind,
        Some(AgentPluginUpdateErrorKind::ReleaseUnavailable)
    );
    assert!(summary.error.is_some());
}

#[tokio::test]
async fn an_unauthorized_response_is_a_transport_failure_without_credentials() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api_base, requests) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![ScriptedResponse::Status {
            code: 401,
            headers: Vec::new(),
        }],
    )])
    .await;

    let report = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(
        report.check.status,
        AgentPluginUpdateCheckStatus::NetworkFailed
    );
    assert_eq!(requests_for(&requests)[0].authorization, None);
    assert_eq!(
        demo_summary(&report).error_kind,
        Some(AgentPluginUpdateErrorKind::NetworkFailed)
    );
}

#[tokio::test]
async fn an_anonymous_check_sends_no_credential_and_persists_none() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let scripted = || {
        vec![ScriptedResponse::Release {
            tag: "v1.1.0".to_string(),
            etag: Some("\"one\"".to_string()),
        }]
    };
    let (api_base, requests) =
        serve_release_sources(vec![(DEMO_REPOSITORY, [scripted(), scripted()].concat())]).await;

    let anonymous = roots.check(&api_base, Duration::ZERO, None).await;
    assert_eq!(requests_for(&requests)[0].authorization, None);
    let second = roots.check(&api_base, Duration::ZERO, None).await;
    assert_eq!(requests_for(&requests)[1].authorization, None);
    let cache = std::fs::read_to_string(roots.cache()).unwrap();
    let report = serde_json::to_string(&second).expect("the report is serializable");
    assert!(!cache.contains("Authorization"));
    assert!(!report.contains("token"));
}

#[tokio::test]
async fn a_failed_refresh_keeps_a_bounded_stale_entry() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    let (api_base, _) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![
            ScriptedResponse::Release {
                tag: "v1.1.0".to_string(),
                etag: None,
            },
            ScriptedResponse::Status {
                code: 500,
                headers: Vec::new(),
            },
            ScriptedResponse::Status {
                code: 500,
                headers: Vec::new(),
            },
        ],
    )])
    .await;

    roots.check(&api_base, Duration::ZERO, None).await;
    let failed = roots.check(&api_base, Duration::ZERO, None).await;
    let summary = demo_summary(&failed);
    assert!(summary.stale);
    assert_eq!(
        summary.latest_version.as_deref(),
        Some("v1.1.0"),
        "remembered metadata stands in"
    );
    assert!(summary.update_available);
    assert_eq!(
        summary.error_kind,
        Some(AgentPluginUpdateErrorKind::NetworkFailed),
        "a stand-in still carries why it could not be refreshed"
    );
    assert_eq!(
        failed.check.status,
        AgentPluginUpdateCheckStatus::NetworkFailed
    );

    // Past the retention window the remembered release is dropped, so a
    // withdrawn release cannot be offered indefinitely.
    let mut cache = update_cache_bytes(&roots.cache());
    cache["entries"][DEMO_REPOSITORY]["fetched_at"] = serde_json::json!(1);
    std::fs::write(roots.cache(), serde_json::to_vec(&cache).unwrap()).unwrap();
    let aged = roots.check(&api_base, Duration::ZERO, None).await;
    let summary = demo_summary(&aged);
    assert!(!summary.stale);
    assert_eq!(summary.latest_version, None);
    assert!(!summary.update_available);
    assert!(summary.error.is_some());
}

#[tokio::test]
async fn an_unreadable_cache_is_rebuilt_instead_of_reported() {
    let roots = PluginRoots::new();
    write_installed_plugin(
        &roots.packages(),
        "1.0.0",
        Some("https://github.com/example/demo-plugin"),
    );
    std::fs::write(roots.cache(), b"{ not json").unwrap();
    let (api_base, requests) = serve_release_sources(vec![(
        DEMO_REPOSITORY,
        vec![ScriptedResponse::Release {
            tag: "v1.1.0".to_string(),
            etag: None,
        }],
    )])
    .await;

    let report = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Ok);
    assert!(demo_summary(&report).error.is_none());
    assert_eq!(requests_for(&requests).len(), 1);
    assert_eq!(update_cache_bytes(&roots.cache())["version"], 1);
}

#[tokio::test]
async fn plugins_without_a_usable_repository_never_spend_a_request() {
    let roots = PluginRoots::new();
    write_installed_plugin(&roots.packages(), "1.0.0", None);
    write(
        &roots.packages().join("other-plugin").join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"other-plugin","version":"1.0.0","repository":"https://gitlab.com/example/other-plugin"}}"#
        ),
    );
    let (api_base, requests) = serve_release_sources(Vec::new()).await;

    let report = roots.check(&api_base, Duration::from_secs(600), None).await;
    assert_eq!(requests_for(&requests).len(), 0);
    assert_eq!(
        report.check.checked,
        builtin_repository_count(),
        "only plugins with a resolvable repository are checked"
    );
    assert_eq!(report.check.status, AgentPluginUpdateCheckStatus::Partial);
    assert!(
        demo_summary(&report).error.is_none(),
        "declaring no repository is not a failure"
    );
    let unsupported = report
        .updates
        .iter()
        .find(|update| update.id == "other-plugin")
        .unwrap();
    assert_eq!(
        unsupported.error_kind,
        Some(AgentPluginUpdateErrorKind::RepositoryUnsupported)
    );
}
