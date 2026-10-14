//! Explicit support submissions. Payloads never enter diagnostic telemetry.
use super::*;

const MAX_REPORT_BYTES: usize = 64 * 1024 * 1024;
const MAX_EXPANDED_BYTES: usize = 256 * 1024 * 1024;
const MAX_STRING_BYTES: usize = 16 * 1024 * 1024;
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

/// Applies budgets before writing, including before the compressor allocates.
struct ReportWriter<W> {
    inner: W,
    remaining: usize,
    exceeded: std::sync::Arc<std::sync::atomic::AtomicBool>,
    check_strings: bool,
    quoted: bool,
    escaped: bool,
    string_bytes: usize,
}

impl<W> ReportWriter<W> {
    fn new(
        inner: W,
        limit: usize,
        exceeded: std::sync::Arc<std::sync::atomic::AtomicBool>,
        check_strings: bool,
    ) -> Self {
        Self {
            inner,
            remaining: limit,
            exceeded,
            check_strings,
            quoted: false,
            escaped: false,
            string_bytes: 0,
        }
    }
}

impl<W: std::io::Write> std::io::Write for ReportWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            self.exceeded
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(std::io::Error::other("Report size budget exceeded"));
        }
        if self.check_strings {
            for byte in bytes {
                if self.quoted {
                    self.string_bytes += 1;
                    if self.string_bytes > MAX_STRING_BYTES {
                        self.exceeded
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        return Err(std::io::Error::other("Report string budget exceeded"));
                    }
                    if self.escaped {
                        self.escaped = false;
                    } else if *byte == b'\\' {
                        self.escaped = true;
                    } else if *byte == b'"' {
                        self.quoted = false;
                    }
                } else if *byte == b'"' {
                    self.quoted = true;
                    self.string_bytes = 0;
                }
            }
        }
        // write_all prevents partial writes from advancing the token scanner twice.
        self.inner.write_all(bytes)?;
        self.remaining -= bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn prepare_report(
    description: String,
    trace: Option<(crate::conversation_memory::ConversationMemory, String)>,
    logs: Vec<SupportLog>,
) -> Result<(std::fs::File, u64), String> {
    use std::io::{Seek, Write};
    let exceeded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let build = || -> anyhow::Result<(std::fs::File, u64)> {
        // Anonymous, private temporary file. Dropping any stage removes it.
        let file = tempfile::tempfile()?;
        let limited = ReportWriter::new(file, MAX_REPORT_BYTES, exceeded.clone(), false);
        let compressor = flate2::write::GzEncoder::new(limited, flate2::Compression::fast());
        let mut writer = ReportWriter::new(compressor, MAX_EXPANDED_BYTES, exceeded.clone(), true);
        // Write the small envelope first, then append a trace directly from SQLite.
        let metadata = serde_json::json!({
            "schemaVersion": 2, "description": description,
            "runtimeVersion": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "logs": logs,
        });
        writer.write_all(b"{")?;
        for (index, (key, value)) in metadata.as_object().unwrap().iter().enumerate() {
            if index > 0 {
                writer.write_all(b",")?;
            }
            serde_json::to_writer(&mut writer, key)?;
            writer.write_all(b":")?;
            serde_json::to_writer(&mut writer, value)?;
        }
        writer.write_all(b",\"conversationTrace\":")?;
        if let Some((memory, id)) = trace {
            memory
                .write_conversation_trace(&id, &mut writer, Some(MAX_STRING_BYTES))
                .map_err(|error| {
                    if error.is::<crate::conversation_memory::ReportTraceTooLarge>() {
                        exceeded.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    if exceeded.load(std::sync::atomic::Ordering::Relaxed) {
                        error
                    } else {
                        anyhow::anyhow!("report_trace_unavailable")
                    }
                })?;
        } else {
            writer.write_all(b"null")?;
        }
        writer.write_all(b"}")?;
        let mut file = writer.inner.finish()?.inner;
        let length = file.stream_position()?;
        file.rewind()?;
        Ok((file, length))
    };
    build().map_err(|error| {
        if exceeded.load(std::sync::atomic::Ordering::Relaxed) {
            "report_too_large".into()
        } else if error.to_string() == "report_trace_unavailable" {
            "report_trace_unavailable".into()
        } else {
            "report_payload_invalid".into()
        }
    })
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
    // Reject concurrent work instead of queuing unbounded large preparations.
    static SLOTS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let _permit = SLOTS
        .get_or_init(|| tokio::sync::Semaphore::new(2))
        .try_acquire()
        .map_err(|_| "report_upload_failed")?;
    let trace = match conv_id {
        Some(id) => Some((
            state
                .conversation_memory
                .lock()
                .await
                .clone()
                .ok_or("report_trace_unavailable")?,
            id,
        )),
        None => None,
    };
    let logs = collect_support_logs(&crate::config::config_dir().join("logs")).await?;
    let token = crate::tracing_setup::log_ingest_token().ok_or("report_service_unavailable")?;
    let endpoint = std::env::var("OPENAGENT_SUPPORT_ENDPOINT")
        .unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string());
    let description = description.to_owned();
    // The blocking preparation keeps its slot even if its caller disconnects.
    let ((file, length), _permit) = tokio::task::spawn_blocking(move || {
        prepare_report(description, trace, logs).map(|report| (report, _permit))
    })
    .await
    .map_err(|_| "report_payload_invalid")??;
    upload_report(endpoint, token, file, length).await
}

async fn upload_report(
    endpoint: String,
    token: String,
    file: std::fs::File,
    length: u64,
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
        .header(reqwest::header::CONTENT_ENCODING, "gzip")
        .header(reqwest::header::CONTENT_LENGTH, length)
        .header(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"openagent-report.json.gz\"",
        )
        .body(reqwest::Body::wrap_stream(
            tokio_util::io::ReaderStream::with_capacity(tokio::fs::File::from_std(file), 64 * 1024),
        ))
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
            let mut bytes = Vec::new();
            let mut chunk = [0; 8192];
            let (headers, offset, length) = loop {
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    break (headers, end + 4, length);
                }
            };
            while bytes.len() < offset + length {
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let request = headers;
            assert!(request.contains("Bearer fixture-token"));
            assert!(request.contains("content-encoding: gzip"));
            assert!(request.contains("openagent-report.json.gz"));
            let payload: serde_json::Value = serde_json::from_reader(flate2::read::GzDecoder::new(
                &bytes[offset..offset + length],
            ))
            .unwrap();
            assert_eq!(payload["description"], "complete-fixture-trace");
            assert_eq!(payload["logs"], serde_json::json!([]));
            let body = r#"{"reportId":"c7a69c13-4a18-4b38-936a-f8a26eeb3c8d"}"#;
            stream.write_all(format!("HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let (file, length) = prepare_report("complete-fixture-trace".into(), None, vec![]).unwrap();
        let receipt = upload_report(endpoint, "fixture-token".into(), file, length)
            .await
            .unwrap();
        assert_eq!(receipt.report_id, "c7a69c13-4a18-4b38-936a-f8a26eeb3c8d");
        server.await.unwrap();
    }

    #[test]
    fn report_budgets_fail_before_writing_and_cover_compressor_finish() {
        use std::io::Write;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let exceeded = Arc::new(AtomicBool::new(false));
        let mut writer = ReportWriter::new(Vec::new(), 4, exceeded.clone(), false);
        writer.write_all(b"1234").unwrap();
        assert!(writer.write_all(b"5").is_err());
        assert_eq!(writer.inner, b"1234");
        assert!(exceeded.load(Ordering::Relaxed));

        exceeded.store(false, Ordering::Relaxed);
        let inner = ReportWriter::new(Vec::new(), 4, exceeded.clone(), false);
        let mut gzip = flate2::write::GzEncoder::new(inner, flate2::Compression::fast());
        // Even the header/trailer must respect the compressed budget.
        let failed = gzip.write_all(b"small report").is_err() || gzip.finish().is_err();
        assert!(failed && exceeded.load(Ordering::Relaxed));

        exceeded.store(false, Ordering::Relaxed);
        let mut writer =
            ReportWriter::new(std::io::sink(), MAX_EXPANDED_BYTES, exceeded.clone(), true);
        writer.write_all(b"\"escaped\\").unwrap();
        writer.write_all(b"\"quote").unwrap();
        assert!(writer.quoted && !writer.escaped);
        writer.string_bytes = MAX_STRING_BYTES;
        assert!(writer.write_all(b"x").is_err());
        assert!(exceeded.load(Ordering::Relaxed));
    }

    #[test]
    fn large_complete_trace_streams_beyond_the_old_uncompressed_limit() {
        use std::io::Read;
        let temp = tempfile::tempdir().unwrap();
        let memory =
            crate::conversation_memory::ConversationMemory::try_new(temp.path().to_path_buf())
                .unwrap();
        let conn = rusqlite::Connection::open(temp.path().join("messages.db")).unwrap();
        conn.execute("INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('stream', 'fixture', 1, 1)", []).unwrap();
        let prompt = "x".repeat(1024 * 1024);
        for index in 0..66 {
            conn.execute("INSERT INTO task_traces (id, conv_id, task_kind, model, system_prompt, prompt, status, created_at) VALUES (?1, 'stream', 'chat_request', 'fixture', '', ?2, 'completed', ?3)",
                rusqlite::params![format!("stream-trace-{index}"), prompt, index]).unwrap();
        }
        let (file, compressed) = prepare_report(
            "synthetic large trace".into(),
            Some((memory.clone(), "stream".into())),
            vec![],
        )
        .unwrap();
        assert!(compressed < 1024 * 1024);
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut buffer = [0; 64 * 1024];
        let mut expanded = 0;
        let marker = b"\"id\":\"stream-trace-";
        let mut tail = Vec::new();
        let mut records = 0;
        loop {
            let count = decoder.read(&mut buffer).unwrap();
            if count == 0 {
                break;
            }
            expanded += count;
            tail.extend_from_slice(&buffer[..count]);
            records += tail
                .windows(marker.len())
                .filter(|window| *window == marker)
                .count();
            tail = tail[tail.len().saturating_sub(marker.len() - 1)..].to_vec();
        }
        assert!(expanded > MAX_REPORT_BYTES);
        assert_eq!(records, 66);
        assert_eq!(
            prepare_report("fixture".into(), Some((memory, "missing".into())), vec![])
                .err()
                .as_deref(),
            Some("report_trace_unavailable")
        );
    }

    #[test]
    fn oversized_cold_trace_is_rejected_before_decompression() {
        let temp = tempfile::tempdir().unwrap();
        let memory =
            crate::conversation_memory::ConversationMemory::try_new(temp.path().to_path_buf())
                .unwrap();
        let conn = rusqlite::Connection::open(temp.path().join("messages.db")).unwrap();
        conn.execute("INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('oversized', 'fixture', 1, 1)", []).unwrap();
        conn.execute("INSERT INTO task_traces (id, conv_id, task_kind, model, system_prompt, prompt, status, created_at) VALUES ('oversized-trace', 'oversized', 'chat_request', 'fixture', '', '', 'completed', 1)", []).unwrap();
        // Invalid compressed bytes prove the budget check precedes decompression.
        conn.execute("INSERT INTO checkpoint_content(content_id, encoding, byte_length, payload) VALUES ('oversized-content', 'zstd', ?1, X'00')", [MAX_STRING_BYTES as i64 + 1]).unwrap();
        conn.execute("INSERT INTO task_trace_payloads(trace_id, content_id) VALUES ('oversized-trace', 'oversized-content')", []).unwrap();
        assert_eq!(
            prepare_report("fixture".into(), Some((memory, "oversized".into())), vec![])
                .err()
                .as_deref(),
            Some("report_too_large")
        );
    }
}
