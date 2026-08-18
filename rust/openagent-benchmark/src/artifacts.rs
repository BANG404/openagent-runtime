use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

const TRACE_SCHEMA_VERSION: u32 = 1;
const DIAGNOSTIC_SCHEMA_VERSION: u32 = 1;
const MANIFEST_SCHEMA_VERSION: u32 = 3;
const SENSITIVE_DIAGNOSTICS_PATH: &str = "private/diagnostics.jsonl";
const SENSITIVE_CASES_PATH: &str = "private/cases";

pub(crate) struct RunJournal {
    run_id: String,
    started: Instant,
    sequence: u64,
    progress: File,
    trace: File,
    diagnostics: File,
    diagnostic_cases_dir: PathBuf,
}

#[derive(Serialize)]
struct TraceRecord<'a> {
    schema_version: u32,
    run_id: &'a str,
    sequence: u64,
    timestamp_unix_ms: u128,
    elapsed_ms: u64,
    event: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    case_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suite: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repetition: Option<usize>,
    fields: Value,
}

#[derive(Serialize)]
struct DiagnosticRecord<'a> {
    schema_version: u32,
    run_id: &'a str,
    record_id: &'a str,
    timestamp_unix_ms: u128,
    case_id: &'a str,
    suite: &'a str,
    repetition: usize,
    snapshot: Value,
}

#[derive(Serialize)]
struct ArtifactManifest<'a> {
    schema_version: u32,
    run_id: &'a str,
    generated_at_unix_ms: u128,
    privacy: &'static str,
    artifacts: Vec<ArtifactEntry>,
}

#[derive(Serialize)]
struct ArtifactEntry {
    kind: &'static str,
    path: String,
    bytes: u64,
    description: &'static str,
    sensitive: bool,
}

impl RunJournal {
    pub(crate) async fn create(output_dir: &Path) -> Result<Self> {
        tokio::fs::create_dir_all(output_dir)
            .await
            .with_context(|| format!("failed to create {}", output_dir.display()))?;
        for name in ["report.json", "report.md", "manifest.json"] {
            let path = output_dir.join(name);
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to remove stale {}", path.display()))
                }
            }
        }
        let private_dir = output_dir.join("private");
        tokio::fs::create_dir_all(&private_dir)
            .await
            .with_context(|| format!("failed to create {}", private_dir.display()))?;
        let diagnostic_cases_dir = output_dir.join(SENSITIVE_CASES_PATH);
        match tokio::fs::remove_dir_all(&diagnostic_cases_dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to remove stale {}", diagnostic_cases_dir.display())
                })
            }
        }
        tokio::fs::create_dir_all(&diagnostic_cases_dir)
            .await
            .with_context(|| format!("failed to create {}", diagnostic_cases_dir.display()))?;
        let progress_path = output_dir.join("progress.log");
        let trace_path = output_dir.join("trace.jsonl");
        let diagnostics_path = output_dir.join(SENSITIVE_DIAGNOSTICS_PATH);
        let progress = File::create(&progress_path)
            .await
            .with_context(|| format!("failed to create {}", progress_path.display()))?;
        let trace = File::create(&trace_path)
            .await
            .with_context(|| format!("failed to create {}", trace_path.display()))?;
        let diagnostics = File::create(&diagnostics_path)
            .await
            .with_context(|| format!("failed to create {}", diagnostics_path.display()))?;
        Ok(Self {
            run_id: format!("benchmark-{}", unix_ms()),
            started: Instant::now(),
            sequence: 0,
            progress,
            trace,
            diagnostics,
            diagnostic_cases_dir,
        })
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }

    pub(crate) async fn progress(&mut self, message: impl AsRef<str>) -> Result<()> {
        let line = format!("[+{:08}ms] {}", self.elapsed_ms(), message.as_ref());
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
        self.progress.write_all(line.as_bytes()).await?;
        self.progress.write_all(b"\n").await?;
        self.progress.flush().await?;
        Ok(())
    }

    pub(crate) async fn trace(
        &mut self,
        event: &str,
        case_id: Option<&str>,
        suite: Option<&str>,
        repetition: Option<usize>,
        fields: Value,
    ) -> Result<()> {
        self.sequence += 1;
        let record = TraceRecord {
            schema_version: TRACE_SCHEMA_VERSION,
            run_id: &self.run_id,
            sequence: self.sequence,
            timestamp_unix_ms: unix_ms(),
            elapsed_ms: self.elapsed_ms(),
            event,
            case_id,
            suite,
            repetition,
            fields,
        };
        let mut encoded = serde_json::to_vec(&record)?;
        encoded.push(b'\n');
        self.trace.write_all(&encoded).await?;
        self.trace.flush().await?;
        Ok(())
    }

    pub(crate) async fn diagnostic_snapshot(
        &mut self,
        case_id: &str,
        suite: &str,
        repetition: usize,
        snapshot: Value,
    ) -> Result<String> {
        let record_id = uuid::Uuid::new_v4().to_string();
        let record = DiagnosticRecord {
            schema_version: DIAGNOSTIC_SCHEMA_VERSION,
            run_id: &self.run_id,
            record_id: &record_id,
            timestamp_unix_ms: unix_ms(),
            case_id,
            suite,
            repetition,
            snapshot,
        };
        let encoded = serde_json::to_vec(&record)?;
        self.diagnostics.write_all(&encoded).await?;
        self.diagnostics.write_all(b"\n").await?;
        self.diagnostics.flush().await?;
        let case_path = self.diagnostic_cases_dir.join(format!("{record_id}.json"));
        tokio::fs::write(&case_path, serde_json::to_vec_pretty(&record)?)
            .await
            .with_context(|| format!("failed to write {}", case_path.display()))?;
        Ok(record_id)
    }

    pub(crate) async fn flush(&mut self) -> Result<()> {
        self.progress.flush().await?;
        self.trace.flush().await?;
        self.diagnostics.flush().await?;
        Ok(())
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

pub(crate) async fn write_manifest(output_dir: &Path, run_id: &str) -> Result<PathBuf> {
    let artifacts = [
        (
            "report_json",
            "report.json",
            "Machine-readable aggregate results and deterministic check outcomes.",
            false,
        ),
        (
            "report_markdown",
            "report.md",
            "Human-readable model, routing, suite, and failure summary.",
            false,
        ),
        (
            "progress_log",
            "progress.log",
            "Incrementally flushed operator progress without prompts or completions.",
            false,
        ),
        (
            "execution_trace",
            "trace.jsonl",
            "Incrementally flushed structured route and lifecycle trajectory.",
            false,
        ),
        (
            "private_case_diagnostics",
            SENSITIVE_DIAGNOSTICS_PATH,
            "Sensitive per-case snapshots with model output, tool effects, and complete runtime errors; keep local.",
            true,
        ),
        (
            "private_case_files",
            SENSITIVE_CASES_PATH,
            "Sensitive individually addressable per-case diagnostic JSON files linked from report.md; keep local.",
            true,
        ),
    ];
    let mut entries = Vec::new();
    for (kind, name, description, sensitive) in artifacts {
        let path = output_dir.join(name);
        let metadata = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        let bytes = if metadata.is_dir() {
            let mut total = 0;
            let mut entries = tokio::fs::read_dir(&path).await?;
            while let Some(entry) = entries.next_entry().await? {
                total += entry.metadata().await?.len();
            }
            total
        } else {
            metadata.len()
        };
        entries.push(ArtifactEntry {
            kind,
            path: name.to_string(),
            bytes,
            description,
            sensitive,
        });
    }
    let manifest = ArtifactManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        run_id,
        generated_at_unix_ms: unix_ms(),
        privacy: "Shareable reports, progress, and trace exclude fixture inputs, prompts, completions, provider payloads, tool arguments, checkpoints, and credentials. Sensitive per-case snapshots are isolated under private/ and never contain credentials or provider payloads.",
        artifacts: entries,
    };
    let path = output_dir.join("manifest.json");
    tokio::fs::write(&path, serde_json::to_vec_pretty(&manifest)?)
        .await
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn journal_and_manifest_persist_analysis_artifacts() {
        let output = tempfile::tempdir().unwrap();
        tokio::fs::write(output.path().join("report.json"), b"stale")
            .await
            .unwrap();
        tokio::fs::write(output.path().join("manifest.json"), b"stale")
            .await
            .unwrap();
        let mut journal = RunJournal::create(output.path()).await.unwrap();
        assert!(!output.path().join("report.json").exists());
        assert!(!output.path().join("manifest.json").exists());
        journal.progress("case 1 started").await.unwrap();
        journal
            .trace(
                "route_selected",
                Some("case-1"),
                Some("suite"),
                Some(1),
                serde_json::json!({"model": "provider:model", "reason": "text_only_chat_case"}),
            )
            .await
            .unwrap();
        let diagnostic_id = journal
            .diagnostic_snapshot(
                "case-1",
                "suite",
                1,
                serde_json::json!({"output": "raw model response"}),
            )
            .await
            .unwrap();
        let run_id = journal.run_id().to_string();
        journal.flush().await.unwrap();
        tokio::fs::write(output.path().join("report.json"), b"{}")
            .await
            .unwrap();
        tokio::fs::write(output.path().join("report.md"), b"# report")
            .await
            .unwrap();

        let manifest = write_manifest(output.path(), &run_id).await.unwrap();
        let trace = tokio::fs::read_to_string(output.path().join("trace.jsonl"))
            .await
            .unwrap();
        let progress = tokio::fs::read_to_string(output.path().join("progress.log"))
            .await
            .unwrap();
        let diagnostics = tokio::fs::read_to_string(output.path().join(SENSITIVE_DIAGNOSTICS_PATH))
            .await
            .unwrap();
        let manifest_json: Value =
            serde_json::from_slice(&tokio::fs::read(manifest).await.unwrap()).unwrap();

        assert!(trace.contains("route_selected"));
        assert!(trace.contains("provider:model"));
        assert!(progress.contains("case 1 started"));
        assert!(diagnostics.contains(&diagnostic_id));
        assert!(diagnostics.contains("raw model response"));
        let case_diagnostic = tokio::fs::read_to_string(
            output
                .path()
                .join(SENSITIVE_CASES_PATH)
                .join(format!("{diagnostic_id}.json")),
        )
        .await
        .unwrap();
        assert!(case_diagnostic.contains(&diagnostic_id));
        assert!(case_diagnostic.contains("raw model response"));
        assert_eq!(manifest_json["run_id"], run_id);
        assert_eq!(manifest_json["schema_version"], MANIFEST_SCHEMA_VERSION);
        assert_eq!(manifest_json["artifacts"].as_array().unwrap().len(), 6);
        assert_eq!(manifest_json["artifacts"][4]["sensitive"], true);
        assert_eq!(manifest_json["artifacts"][5]["path"], SENSITIVE_CASES_PATH);
        assert_eq!(manifest_json["artifacts"][5]["sensitive"], true);
    }
}
