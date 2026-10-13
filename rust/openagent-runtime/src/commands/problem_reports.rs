//! Explicit support submissions. Payloads never enter diagnostic telemetry.
use super::*;

const MAX_REPORT_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_ENDPOINT: &str = "https://openagentlogs.ibat.ac.cn/v1/support/reports";
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const LOG_FILES_PER_FAMILY: usize = 2;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SupportLog {
    file_name: String,
    content: String,
    truncated: bool,
}

fn log_family(name: &str) -> Option<usize> {
    let (family, date) = if let Some(date) = name
        .strip_prefix("openagent.")
        .and_then(|date| date.strip_suffix(".jsonl"))
    {
        (0, date)
    } else if let Some(date) = name.strip_prefix("openagent-host.jsonl.") {
        (1, date)
    } else {
        return None;
    };
    let parsed = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    (parsed.format("%Y-%m-%d").to_string() == date).then_some(family)
}

async fn collect_support_logs(directory: &std::path::Path) -> Result<Vec<SupportLog>, String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("report_logs_unavailable".into()),
    };
    let mut families = [Vec::new(), Vec::new()];
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|_| "report_logs_unavailable")?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(family) = log_family(&name) else {
            continue;
        };
        // Never follow a log-shaped symlink or read another application file.
        if entry
            .file_type()
            .await
            .map_err(|_| "report_logs_unavailable")?
            .is_file()
        {
            families[family].push((name, entry.path()));
        }
    }
    let mut logs = Vec::new();
    for mut files in families {
        files.sort_by(|left, right| right.0.cmp(&left.0));
        for (file_name, path) in files.into_iter().take(LOG_FILES_PER_FAMILY) {
            let mut file = match tokio::fs::File::open(path).await {
                Ok(file) => file,
                // Rotation can remove a file between discovery and opening.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("report_logs_unavailable".into()),
            };
            let size = file
                .metadata()
                .await
                .map_err(|_| "report_logs_unavailable")?
                .len();
            let start = size.saturating_sub(MAX_LOG_BYTES);
            file.seek(std::io::SeekFrom::Start(start))
                .await
                .map_err(|_| "report_logs_unavailable")?;
            let mut bytes = Vec::new();
            file.take(size - start)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| "report_logs_unavailable")?;
            // A bounded tail may start mid-record or mid-UTF-8 character.
            let offset = if start > 0 {
                bytes
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(bytes.len(), |i| i + 1)
            } else {
                0
            };
            // The active writer can still be appending its last JSONL record.
            let end = bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |i| i + 1);
            let content = std::str::from_utf8(&bytes[offset.min(end)..end])
                .map_err(|_| "report_logs_unavailable")?
                .to_owned();
            logs.push(SupportLog {
                file_name,
                content,
                truncated: start > 0 || end < bytes.len(),
            });
        }
    }
    Ok(logs)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemReportReceipt {
    pub report_id: String,
}

pub async fn submit_problem_report(
    state: &AppState,
    description: String,
    conv_id: Option<String>,
) -> Result<ProblemReportReceipt, String> {
    let description = description.trim();
    if description.is_empty() || description.chars().count() > 20_000 {
        return Err("report_description_invalid".into());
    }
    let trace = match conv_id {
        Some(id) => Some(
            serde_json::from_str::<serde_json::Value>(
                &super::export_conversation_trace(state, id)
                    .await
                    .map_err(|_| "report_trace_unavailable")?,
            )
            .map_err(|_| "report_trace_unavailable")?,
        ),
        None => None,
    };
    let logs = collect_support_logs(&crate::config::config_dir().join("logs")).await?;
    let body = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "description": description,
        "runtimeVersion": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "conversationTrace": trace,
        "logs": logs,
    }))
    .map_err(|_| "report_payload_invalid")?;
    if body.len() > MAX_REPORT_BYTES {
        return Err("report_too_large".into());
    }
    let token = crate::tracing_setup::log_ingest_token().ok_or("report_service_unavailable")?;
    let endpoint = std::env::var("OPENAGENT_SUPPORT_ENDPOINT")
        .unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string());
    upload_report(endpoint, token, body).await
}

async fn upload_report(
    endpoint: String,
    token: String,
    body: Vec<u8>,
) -> Result<ProblemReportReceipt, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "report_upload_failed")?;
    let response = client
        .post(endpoint)
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| "report_upload_failed")?;
    if response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return Err("report_too_large".into());
    }
    if response.status() != reqwest::StatusCode::CREATED {
        return Err("report_upload_failed".into());
    }
    let receipt: ProblemReportReceipt =
        response.json().await.map_err(|_| "report_upload_failed")?;
    if uuid::Uuid::parse_str(&receipt.report_id).is_err() {
        return Err("report_upload_failed".into());
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn support_logs_are_bounded_recent_and_application_scoped() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        for name in [
            "openagent.2026-10-11.jsonl",
            "openagent.2026-10-12.jsonl",
            "openagent.2026-10-13.jsonl",
            "openagent-host.jsonl.2026-10-11",
            "openagent-host.jsonl.2026-10-12",
            "openagent-host.jsonl.2026-10-13",
            "config.toml",
            "openagent.2026-99-99.jsonl",
        ] {
            std::fs::write(directory.join(name), format!("{name}\n")).unwrap();
        }
        std::fs::create_dir(directory.join("openagent.2026-10-14.jsonl")).unwrap();
        let large = format!(
            "{}\nretained recent record\npartial",
            "x".repeat(MAX_LOG_BYTES as usize)
        );
        std::fs::write(directory.join("openagent.2026-10-13.jsonl"), large).unwrap();
        let logs = collect_support_logs(directory).await.unwrap();
        assert_eq!(logs.len(), 4);
        assert_eq!(logs[0].file_name, "openagent.2026-10-13.jsonl");
        assert_eq!(logs[0].content, "retained recent record\n");
        assert!(logs[0].truncated);
        assert!(logs
            .iter()
            .all(|log| log.content.len() <= MAX_LOG_BYTES as usize));
        assert!(logs.iter().all(|log| !log.file_name.contains("10-11")));
        assert!(collect_support_logs(&directory.join("missing"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            collect_support_logs(&directory.join("config.toml"))
                .await
                .err()
                .as_deref(),
            Some("report_logs_unavailable")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn support_logs_ignore_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("config.toml");
        std::fs::write(&secret, "private fixture").unwrap();
        std::os::unix::fs::symlink(secret, temp.path().join("openagent.2026-10-13.jsonl")).unwrap();
        assert!(collect_support_logs(temp.path()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn report_upload_requires_durable_receipt_and_preserves_payload() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/support/reports",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; 8192];
            let count = stream.read(&mut bytes).await.unwrap();
            let request = String::from_utf8(bytes[..count].to_vec()).unwrap();
            assert!(request.contains("Bearer fixture-token"));
            assert!(request.contains("complete-fixture-trace"));
            let body = r#"{"reportId":"c7a69c13-4a18-4b38-936a-f8a26eeb3c8d"}"#;
            stream.write_all(format!("HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let receipt = upload_report(
            endpoint,
            "fixture-token".into(),
            br#"{"conversationTrace":"complete-fixture-trace"}"#.to_vec(),
        )
        .await
        .unwrap();
        assert_eq!(receipt.report_id, "c7a69c13-4a18-4b38-936a-f8a26eeb3c8d");
        server.await.unwrap();
    }
}
