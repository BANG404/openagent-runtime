use super::super::release_install::{
    installable_release, is_release_repository, validate_release_package,
};
use super::*;

#[test]
fn release_install_validates_subscription_identity_before_touching_installed_data() {
    let roots = PluginRoots::new();
    let package = roots.temp.path().join("candidate");
    let manifest = package.join("plugin.json");
    let data_file = roots.data().join("demo/retained.json");
    write(&data_file, "retained user state");
    let valid = serde_json::json!({
        "name": "demo", "version": "2.0.0", "repository": "https://github.com/Example/Demo.git",
        "extensions": { "openagent": { "compatibility": { "plugin_protocol": { "min": 1, "max": 1 } } } }
    });
    write(&manifest, &valid.to_string());
    assert!(validate_release_package(
        &package,
        &roots.data(),
        "demo",
        "example/demo",
        "plugin-v2.0.0"
    )
    .is_ok());
    for (field, value, expected) in [
        ("name", "other", "name"),
        ("version", "1.0.0", "version"),
        (
            "repository",
            "https://github.com/foreign/demo",
            "repository",
        ),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = Value::from(value);
        write(&manifest, &invalid.to_string());
        assert!(validate_release_package(
            &package,
            &roots.data(),
            "demo",
            "example/demo",
            "v2.0.0"
        )
        .unwrap_err()
        .contains(expected));
        assert_eq!(
            std::fs::read_to_string(&data_file).unwrap(),
            "retained user state"
        );
        assert!(!roots.packages().exists());
    }
    let mut incompatible = valid;
    incompatible["extensions"]["openagent"]["compatibility"]["plugin_protocol"] =
        serde_json::json!({"min":999,"max":999});
    write(&manifest, &incompatible.to_string());
    assert!(
        validate_release_package(&package, &roots.data(), "demo", "example/demo", "v2.0.0")
            .is_err()
    );
}

#[test]
fn only_repository_urls_subscribe_to_releases_and_stale_candidates_cannot_install() {
    assert!(is_release_repository("https://github.com/example/demo.git"));
    assert!(!is_release_repository(
        "https://github.com/example/demo/releases/download/v1/plugin.zip"
    ));
    let release: GitHubLatestRelease =
        serde_json::from_str(&release_body(DEMO_REPOSITORY, "v2.0.0")).unwrap();
    let resolved = ResolvedRelease {
        release: Some(release),
        refreshed: None,
        from_cache: true,
        stale: true,
        failure: None,
    };
    assert!(installable_release(resolved).unwrap_err().contains("stale"));
}
