use super::*;

mod release_index;
mod release_install;

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// One scripted answer from the loopback release source.
#[derive(Clone)]
enum ScriptedResponse {
    Release {
        tag: String,
        etag: Option<String>,
    },
    NotModified,
    Status {
        code: u16,
        headers: Vec<(&'static str, String)>,
    },
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    repository: String,
    authorization: Option<String>,
    if_none_match: Option<String>,
}

fn release_body(repository: &str, tag: &str) -> String {
    format!(
        r#"{{"tag_name":"{tag}","html_url":"https://github.com/{repository}/releases/tag/{tag}","assets":[{{"name":"package.zip","browser_download_url":"https://github.com/{repository}/releases/download/{tag}/package.zip","digest":"sha256:{}"}}]}}"#,
        "a".repeat(64)
    )
}

/// The `owner/repo` an update request addresses.
fn requested_repository(path: &str) -> String {
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let _repos = segments.next();
    match (segments.next(), segments.next()) {
        (Some(owner), Some(repository)) => format!("{owner}/{repository}"),
        _ => String::new(),
    }
}

/// Serve scripted GitHub release responses over loopback and record what
/// each request carried, so the freshness window, the validator, and the
/// token header are all observable without reaching the network.
///
/// Answers are keyed by repository because one check also covers the
/// built-in catalog, whose entries belong to real repositories: a fixture
/// must be able to script its own repository without the others exhausting
/// the script. Any unscripted repository answers with a fresh release, which
/// is what keeps the built-in entries out of a fixture's assertions.
async fn serve_release_sources(
    scripts: Vec<(&'static str, Vec<ScriptedResponse>)>,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_base = format!("http://{}", listener.local_addr().unwrap());
    let scripted = std::sync::Arc::new(std::sync::Mutex::new(
        scripts
            .into_iter()
            .map(|(repository, responses)| {
                (
                    repository.to_string(),
                    std::collections::VecDeque::from(responses),
                )
            })
            .collect::<HashMap<_, _>>(),
    ));
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let router = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let scripted = scripted.clone();
        let recorded = recorded.clone();
        async move {
            let header = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            };
            let repository = requested_repository(request.uri().path());
            recorded.lock().unwrap().push(RecordedRequest {
                repository: repository.clone(),
                authorization: header("authorization"),
                if_none_match: header("if-none-match"),
            });
            let answer = scripted
                .lock()
                .unwrap()
                .get_mut(&repository)
                .and_then(std::collections::VecDeque::pop_front)
                .unwrap_or(ScriptedResponse::Release {
                    tag: "v9.9.9".to_string(),
                    etag: None,
                });
            let (status, headers, body) = match answer {
                ScriptedResponse::Release { tag, etag } => (
                    200,
                    etag.map(|etag| vec![("etag", etag)]).unwrap_or_default(),
                    release_body(&repository, &tag),
                ),
                ScriptedResponse::NotModified => (304, Vec::new(), String::new()),
                ScriptedResponse::Status { code, headers } => (code, headers, String::new()),
            };
            let mut response = axum::response::Response::new(axum::body::Body::from(body));
            *response.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
            for (name, value) in headers {
                response.headers_mut().insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    axum::http::HeaderValue::from_str(&value).unwrap(),
                );
            }
            response
        }
    });
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (api_base, requests)
}

const DEMO_REPOSITORY: &str = "example/demo-plugin";

/// What a plugin without a repository or with a foreign one contributes to
/// `checked` is measured against the catalog, so a fixture assertion stays
/// independent of how many built-in entries declare a repository.
fn builtin_repository_count() -> usize {
    builtin_agent_plugin_catalog()
        .iter()
        .filter(|plugin| {
            plugin
                .repository
                .as_deref()
                .and_then(github_repository_path)
                .is_some()
        })
        .count()
}

fn requests_for(
    requests: &std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
) -> Vec<RecordedRequest> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.repository == DEMO_REPOSITORY)
        .cloned()
        .collect()
}

/// A temporary application-data root with the plugin paths the update path
/// reads and writes.
struct PluginRoots {
    temp: tempfile::TempDir,
}

impl PluginRoots {
    fn new() -> Self {
        Self {
            temp: tempfile::tempdir().unwrap(),
        }
    }

    fn packages(&self) -> PathBuf {
        self.temp.path().join("plugins")
    }

    fn data(&self) -> PathBuf {
        self.temp.path().join("plugin-data")
    }

    fn cache(&self) -> PathBuf {
        self.temp.path().join("plugin-update-cache.json")
    }

    async fn check(
        &self,
        api_base: &str,
        fresh_ttl: Duration,
        _token: Option<&str>,
    ) -> AgentPluginUpdateReport {
        check_plugin_updates_at(
            self.packages(),
            self.data(),
            self.cache(),
            api_base,
            fresh_ttl,
        )
        .await
    }
}

/// Install a package that declares a repository, which is what makes the
/// update path resolve release metadata at all.
fn write_installed_plugin(packages: &Path, version: &str, repository: Option<&str>) {
    let repository = repository
        .map(|value| format!(r#","repository":"{value}""#))
        .unwrap_or_default();
    write(
        &packages.join("demo-plugin").join("plugin.json"),
        &format!(
            r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"demo-plugin","version":"{version}"{repository}}}"#
        ),
    );
}

fn update_cache_bytes(cache: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(cache).unwrap()).unwrap()
}

fn demo_summary(report: &AgentPluginUpdateReport) -> &AgentPluginUpdateSummary {
    report
        .updates
        .iter()
        .find(|update| update.id == "demo-plugin")
        .expect("the fixture plugin is reported")
}

/// The member `git archive` writes before the first real entry of every
/// tarball, which is how the published plugin packages are built.
const PAX_GLOBAL_HEADER: &[u8] = b"52 comment=0000000000000000000000000000000000000000\n";

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, bytes).unwrap();
    encoder.finish().unwrap()
}

fn append_tar_entry(
    builder: &mut tar::Builder<Vec<u8>>,
    entry_type: tar::EntryType,
    name: &str,
    data: &[u8],
) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_size(data.len() as u64);
    builder.append_data(&mut header, name, data).unwrap();
}

mod archives;
mod builtins;
mod commands;
mod installation;
mod loader;
mod marketplaces;
mod process;
mod releases;
mod updates;
