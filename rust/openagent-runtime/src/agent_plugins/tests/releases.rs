use super::*;

#[test]
fn release_metadata_and_automation_tags_preserve_compatibility_and_semver() {
    let mut release = GitHubLatestRelease {
        body: None,
        tag_name: "plugin-v2.0.0".into(),
        html_url: String::new(),
        assets: Vec::new(),
    };
    assert!(release_supports_plugin_protocol(&release));
    for (body, supported) in [
        (
            "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":1,\"max\":2}} -->",
            true,
        ),
        (
            "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":2,\"max\":3}} -->",
            false,
        ),
        (
            "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":1,\"max\":1},\"features\":[\"configuration-v1\"]} -->",
            true,
        ),
        (
            "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":1,\"max\":1},\"features\":[\"configuration-v2\"]} -->",
            false,
        ),
        (
            "<!-- openagent-plugin {\"plugin_protocol\":{\"min\":1,\"max\":1},\"features\":null} -->",
            false,
        ),
        ("<!-- openagent-plugin {} -->", false),
        ("<!-- openagent-plugin broken", false),
    ] {
        release.body = Some(body.into());
        assert_eq!(release_supports_plugin_protocol(&release), supported);
    }
    assert!(version_is_newer("1.0.0", "plugin-v1.0.1"));
    assert!(!version_is_newer("1.0.1", "plugin-v1.0.1"));
    assert!(!version_is_newer("1.0.1", "plugin-v1.0.1-beta.1"));
}

#[tokio::test]
async fn incompatible_latest_selects_newest_compatible_stable_release() {
    let release = |version: &str, protocol: u32, prerelease: bool| {
        serde_json::json!({
            "tag_name":version, "html_url":"https://github.com/example/plugin/releases",
            "assets":[], "draft":false, "prerelease":prerelease,
            "body":format!("<!-- openagent-plugin {{\"schema_version\":1,\"plugin_protocol\":{{\"min\":{protocol},\"max\":{protocol}}}}} -->")
        })
    };
    let latest = release("plugin-v3.0.0", 2, false);
    let releases = serde_json::json!([
        latest.clone(),
        release("plugin-v2.9.0", 1, true),
        release("plugin-v2.0.0", 1, false),
        release("v1.0.0", 1, false)
    ]);
    let router = axum::Router::new()
        .route(
            "/repos/example/plugin/releases/latest",
            axum::routing::get(move || {
                let value = latest.clone();
                async move { axum::Json(value) }
            }),
        )
        .route(
            "/repos/example/plugin/releases",
            axum::routing::get(move || {
                let value = releases.clone();
                async move { axum::Json(value) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = fetch_latest_release(&reqwest::Client::new(), &base, "example/plugin", None).await;
    server.abort();
    match result.unwrap() {
        ReleaseFetch::Modified { release, etag } => {
            assert_eq!(release.tag_name, "plugin-v2.0.0");
            assert!(etag.is_none());
        }
        ReleaseFetch::NotModified => panic!("first check must fetch a candidate"),
    }
}

#[test]
fn parses_github_repositories_and_compares_release_versions() {
    assert_eq!(
        github_repository_path("https://github.com/example/plugin.git"),
        Some("example/plugin".to_string())
    );
    assert_eq!(
        github_repository_path("http://github.com/example/plugin"),
        None
    );
    assert_eq!(
        github_repository_path("https://gitlab.com/example/plugin"),
        None
    );
    assert!(version_is_newer("0.28.2", "0.30.1"));
    assert!(!version_is_newer("1.0.0", "v1.0.0"));
    assert!(!version_is_newer("1.2.0", "1.1.9"));
}

#[test]
fn release_precedence_follows_semver() {
    // A release outranks its own prerelease, in both directions.
    assert!(!version_is_newer("1.0.0", "1.0.0-beta.1"));
    assert!(!version_is_newer("1.0.0", "1.0.0-beta.1+build.5"));
    assert!(version_is_newer("1.0.0-beta.1", "1.0.0"));
    assert!(version_is_newer("1.0.0-beta.1", "v1.0.0"));

    // Build metadata changes no precedence.
    assert!(!version_is_newer("1.0.0", "1.0.0+build.5"));
    assert!(!version_is_newer("1.0.0+build.5", "1.0.0+build.6"));
    assert!(version_is_newer("1.0.0+build.5", "1.0.1"));

    // Numeric identifiers compare as numbers, not as text.
    assert!(version_is_newer("1.0.0-beta.2", "1.0.0-beta.11"));
    assert!(version_is_newer("1.0.0-2", "1.0.0-11"));

    // A numeric identifier ranks below an alphanumeric one, and a shorter
    // prerelease ranks below a longer one that shares its prefix.
    assert!(version_is_newer("1.0.0-1", "1.0.0-alpha"));
    assert!(!version_is_newer("1.0.0-alpha", "1.0.0-1"));
    assert!(version_is_newer("1.0.0-alpha", "1.0.0-alpha.1"));
    assert!(version_is_newer("1.0.0-alpha", "1.0.0-beta"));

    // A value the format allows but SemVer does not keeps the numeric
    // comparison instead of panicking or being treated as older.
    for (current, latest) in [
        ("", ""),
        ("nightly", "nightly"),
        ("1.0", "1.0.0"),
        ("v1.0.0.0", "1.0.0"),
        ("1.0.0-01", "1.0.0-01"),
        ("release-2024", "release-2025"),
    ] {
        let _ = version_is_newer(current, latest);
        let _ = version_is_newer(latest, current);
    }
    assert!(!version_is_newer("1.0", "1.0.0"));
    assert!(version_is_newer("1.0", "1.0.1"));
    assert!(version_is_newer("release-2024", "release-2025"));
}
