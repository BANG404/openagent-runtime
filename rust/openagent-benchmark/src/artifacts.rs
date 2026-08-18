use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

const TRACE_SCHEMA_VERSION: u32 = 1;
const MANIFEST_SCHEMA_VERSION: u32 = 1;

pub(crate) struct RunJournal {
    run_id: String,
    started: Instant,
    sequence: u64,
    progress: File,
    trace: File,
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
        let progress_path = output_dir.join("progress.log");
        let trace_path = output_dir.join("trace.jsonl");
        let progress = File::create(&progress_path)
            .await
            .with_context(|| format!("failed to create {}", progress_path.display()))?;
        let trace = File::create(&trace_path)
            .await
            .with_context(|| format!("failed to create {}", trace_path.display()))?;
        Ok(Self {
            run_id: format!("benchmark-{}", unix_ms()),
            started: Instant::now(),
            sequence: 0,
            progress,
            trace,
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

    pub(crate) async fn flush(&mut self) -> Result<()> {
        self.progress.flush().await?;
        self.trace.flush().await?;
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
        ),
        (
            "report_markdown",
            "report.md",
            "Human-readable model, routing, suite, and failure summary.",
        ),
        (
            "progress_log",
            "progress.log",
            "Incrementally flushed operator progress without prompts or completions.",
        ),
        (
            "execution_trace",
            "trace.jsonl",
            "Incrementally flushed structured route and lifecycle trajectory.",
        ),
    ];
    let mut entries = Vec::new();
    for (kind, name, description) in artifacts {
        let path = output_dir.join(name);
        let metadata = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        entries.push(ArtifactEntry {
            kind,
            path: name.to_string(),
            bytes: metadata.len(),
            description,
        });
    }
    let manifest = ArtifactManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        run_id,
        generated_at_unix_ms: unix_ms(),
        privacy: "Fixture inputs, prompts, completions, provider payloads, tool arguments, checkpoints, and credentials are excluded.",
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
        let manifest_json: Value =
            serde_json::from_slice(&tokio::fs::read(manifest).await.unwrap()).unwrap();

        assert!(trace.contains("route_selected"));
        assert!(trace.contains("provider:model"));
        assert!(progress.contains("case 1 started"));
        assert_eq!(manifest_json["run_id"], run_id);
        assert_eq!(manifest_json["artifacts"].as_array().unwrap().len(), 4);
    }
}
