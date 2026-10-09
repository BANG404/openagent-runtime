//! Bounded async persistence of admitted model-boundary prefixes.
use super::{
    artifact::{canonical_directory, fixed_read, private_create},
    ModelCaptureManifest, ModelIoSession, Record, ReplayError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::mpsc, task::JoinHandle};

const QUEUED_BYTES: usize = 16 * 1024 * 1024;
const JOURNAL_BYTES: u64 = 128 * 1024 * 1024;
const DRAIN: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelJournalStatus {
    pub committed_seq: u64,
    pub records: usize,
    pub journal_bytes: u64,
    pub journal_sha256: String,
    pub queued_bytes: usize,
    pub loss_count: u64,
    pub failure: Option<String>,
}
enum Message {
    Record { seq: u64, bytes: Vec<u8> },
    Finalize { records: usize, committed_seq: u64 },
}
#[derive(Clone)]
pub(super) struct JournalSink {
    send: mpsc::Sender<Message>,
    status: Arc<Mutex<ModelJournalStatus>>,
}
impl JournalSink {
    pub(super) fn append(&self, record: &Record) -> Result<(), ReplayError> {
        let mut bytes = serde_json::to_vec(record).map_err(|_| failure("journal-serialization"))?;
        bytes.push(b'\n');
        let mut status = self.status.lock().unwrap();
        if status.failure.is_some() {
            return Err(failure("journal-writer-failed"));
        }
        if status.queued_bytes + bytes.len() > QUEUED_BYTES {
            status.loss_count += 1;
            status.failure = Some("journal-queue-overflow".into());
            return Err(failure("journal-queue-overflow"));
        }
        let length = bytes.len();
        if self
            .send
            .try_send(Message::Record {
                seq: record.seq,
                bytes,
            })
            .is_err()
        {
            status.loss_count += 1;
            status.failure = Some("journal-queue-unavailable".into());
            return Err(failure("journal-queue-unavailable"));
        }
        status.queued_bytes += length;
        Ok(())
    }
    pub(super) fn failed(&self) -> bool {
        self.status.lock().unwrap().failure.is_some()
    }
    pub(super) fn invalidate(&self, code: &str) {
        let code = if code.len() <= 96
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            code
        } else {
            "capture-invalidated"
        };
        let mut status = self.status.lock().unwrap();
        if status.failure.is_none() {
            status.loss_count += 1;
            status.failure = Some(code.into());
        }
    }
}
fn failure(code: &'static str) -> ReplayError {
    ReplayError::new("capture_incomplete", code)
}

/// Owns one explicitly armed writer. Dropping it aborts persistence without
/// publishing a complete manifest. The selected root must already exist.
pub struct LiveModelCapture {
    directory: PathBuf,
    session: ModelIoSession,
    sink: JournalSink,
    writer: Option<JoinHandle<Result<ModelCaptureManifest, ReplayError>>>,
    publication: Arc<AtomicU8>,
}
impl Drop for LiveModelCapture {
    fn drop(&mut self) {
        if self
            .publication
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.sink.invalidate("journal-owner-dropped");
            if let Some(writer) = &self.writer {
                writer.abort();
            }
        }
    }
}
impl LiveModelCapture {
    pub async fn start(
        root: &Path,
        source_revision: &str,
        include_private_content: bool,
    ) -> Result<Self, ReplayError> {
        let session = ModelIoSession::capture(include_private_content)?;
        if source_revision.len() != 40 || !source_revision.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ReplayError::new("invalid_case", "source-revision"));
        }
        let root = canonical_directory(root).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let directory = root.join(&id);
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|_| failure("journal-directory-create"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(|_| failure("journal-permissions"))?;
        }
        let manifest = ModelCaptureManifest {
            capture_version: 1,
            target: "runtime".into(),
            target_version: 1,
            session_id: id,
            source_revision: source_revision.into(),
            scope: "sdk-model-consumer-observed".into(),
            runtime_replayable: false,
            finalized: false,
            completeness: "incomplete".into(),
            reasons: vec!["unfinalized".into()],
            records: 0,
            committed_seq: 0,
            journal_bytes: 0,
            journal_sha256: String::new(),
        };
        let mut initial = private_create(&directory.join("manifest.json")).await?;
        initial
            .write_all(&serde_json::to_vec(&manifest).expect("manifest JSON"))
            .await
            .map_err(|_| failure("journal-manifest-write"))?;
        initial
            .sync_all()
            .await
            .map_err(|_| failure("journal-manifest-sync"))?;
        let journal = private_create(&directory.join("records.jsonl")).await?;
        // Response chunks are admitted together after privacy validation. The
        // record-count bound matches the whole session so an ordinary stream
        // does not overflow solely because it had more than 256 tiny frames.
        let (send, receive) = mpsc::channel(10000);
        let sink = JournalSink {
            send,
            status: Arc::new(Mutex::new(ModelJournalStatus::default())),
        };
        session.attach_journal(sink.clone())?;
        let worker_sink = sink.clone();
        let worker_directory = directory.clone();
        let writer = tokio::spawn(async move {
            let result = write_journal(
                worker_directory.clone(),
                manifest,
                journal,
                receive,
                &worker_sink,
            )
            .await;
            if let Err(error) = &result {
                worker_sink.invalidate(error.code);
                let status = worker_sink.status.lock().unwrap().clone();
                let _ = tokio::time::timeout(
                    DRAIN,
                    write_marker(&worker_directory, "failure", &status),
                )
                .await;
            }
            result
        });
        Ok(Self {
            directory,
            session,
            sink,
            writer: Some(writer),
            publication: Arc::new(AtomicU8::new(0)),
        })
    }
    pub fn session(&self) -> ModelIoSession {
        self.session.clone()
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn status(&self) -> ModelJournalStatus {
        self.sink.status.lock().unwrap().clone()
    }
    /// Freeze the observer, then wait for the writer's actual watermark/hash.
    /// The deadline diagnoses a writer stall; it never establishes IO ordering.
    pub async fn finish(mut self) -> Result<ModelCaptureManifest, ReplayError> {
        let result = self.finish_inner().await;
        if let Err(error) = &result {
            self.sink.invalidate(error.code);
            if let Some(writer) = &mut self.writer {
                writer.abort();
                let _ = tokio::time::timeout(DRAIN, writer).await;
            }
            let status = self.status();
            let _ = tokio::time::timeout(DRAIN, write_marker(&self.directory, "failure", &status))
                .await;
        }
        result
    }
    async fn finish_inner(&mut self) -> Result<ModelCaptureManifest, ReplayError> {
        let (records, committed_seq) = self.session.freeze_capture()?;
        let result = tokio::time::timeout(DRAIN, async {
            self.sink
                .send
                .send(Message::Finalize {
                    records,
                    committed_seq,
                })
                .await
                .map_err(|_| failure("journal-writer-closed"))?;
            let outcome = self.writer.as_mut().expect("owned writer").await;
            self.writer = None;
            let manifest = outcome.map_err(|_| failure("journal-writer-task"))??;
            if manifest.records != records || manifest.committed_seq != committed_seq {
                return Err(failure("journal-final-watermark"));
            }
            if self.sink.failed() {
                return Err(failure("journal-invalidated"));
            }
            Ok(manifest)
        })
        .await
        .map_err(|_| failure("journal-drain-timeout"))?;
        // A completed worker owns no pending IO. On every failure Drop aborts
        // any still-running worker; no completion marker is synthesized here.
        let manifest = result?;
        // No atomic publish is started until the bounded drain succeeded.
        let directory = self.directory.clone();
        let publication = self.publication.clone();
        tokio::task::spawn_blocking(move || {
            if publication
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(failure("journal-publication-aborted"));
            }
            std::fs::rename(
                directory.join("finalized.tmp"),
                directory.join("finalized.json"),
            )
            .map_err(|_| failure("journal-final-publish"))?;
            // Cancellation and atomic publication share one decision boundary.
            // A drop before it cannot launch a detached completion rename.
            publication.store(3, Ordering::Release);
            Ok(())
        })
        .await
        .map_err(|_| failure("journal-publication-task"))??;
        self.writer = None;
        Ok(manifest)
    }
}

/// Diagnostic salvage only. A committed prefix is never accepted as a full
/// model tape or as a Runtime case; every byte comes from the actual watermark.
pub async fn read_model_journal_prefix(
    directory: &Path,
) -> Result<(ModelJournalStatus, Vec<Record>), ReplayError> {
    let directory = canonical_directory(directory).await?;
    let manifest: ModelCaptureManifest =
        serde_json::from_slice(&fixed_read(&directory, "manifest.json", 64 * 1024).await?)
            .map_err(|_| ReplayError::new("invalid_case", "capture-manifest"))?;
    if manifest.capture_version != 1
        || manifest.target_version != 1
        || manifest.target != "runtime"
        || manifest.scope != "sdk-model-consumer-observed"
        || manifest.runtime_replayable
        || manifest.source_revision.len() != 40
        || !manifest
            .source_revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ReplayError::new("unsupported", "capture-version-or-target"));
    }
    let mut status: ModelJournalStatus =
        serde_json::from_slice(&fixed_read(&directory, "watermark.json", 64 * 1024).await?)
            .map_err(|_| ReplayError::new("invalid_case", "journal-watermark"))?;
    if status.records > 10000
        || status.journal_bytes > JOURNAL_BYTES
        || status.queued_bytes != 0
        || status.failure.is_some()
        || status.loss_count != 0
    {
        return Err(ReplayError::new("invalid_case", "journal-watermark"));
    }
    let bytes = fixed_read(&directory, "records.jsonl", JOURNAL_BYTES).await?;
    let prefix = bytes
        .get(..status.journal_bytes as usize)
        .ok_or_else(|| failure("journal-prefix-missing"))?;
    if format!("{:x}", Sha256::digest(prefix)) != status.journal_sha256
        || prefix.last().is_some_and(|byte| *byte != b'\n')
    {
        return Err(failure("journal-prefix-integrity"));
    }
    let mut records = Vec::new();
    for line in prefix
        .strip_suffix(b"\n")
        .unwrap_or(prefix)
        .split(|byte| *byte == b'\n')
        .filter(|_| !prefix.is_empty())
    {
        if records.len() >= 10000 {
            return Err(ReplayError::new("invalid_case", "journal-record-budget"));
        }
        records.push(
            serde_json::from_slice::<Record>(line)
                .map_err(|_| ReplayError::new("invalid_case", "journal-prefix-record"))?,
        );
    }
    if records.len() != status.records
        || records.last().map_or(0, |record| record.seq) != status.committed_seq
    {
        return Err(failure("journal-prefix-watermark"));
    }
    super::contract::validate_prefix(&records)?;
    if tokio::fs::try_exists(directory.join("failure.json"))
        .await
        .map_err(|_| failure("journal-failure-read"))?
    {
        let failed: ModelJournalStatus =
            serde_json::from_slice(&fixed_read(&directory, "failure.json", 64 * 1024).await?)
                .map_err(|_| ReplayError::new("invalid_case", "journal-failure-marker"))?;
        if failed.failure.as_ref().is_none_or(|code| {
            code.len() > 96
                || !code
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        }) {
            return Err(ReplayError::new("invalid_case", "journal-failure-code"));
        }
        status.failure = failed.failure;
        status.loss_count = failed.loss_count;
    }
    Ok((status, records))
}

async fn write_journal(
    directory: PathBuf,
    mut manifest: ModelCaptureManifest,
    mut file: tokio::fs::File,
    mut receive: mpsc::Receiver<Message>,
    sink: &JournalSink,
) -> Result<ModelCaptureManifest, ReplayError> {
    let mut hash = Sha256::new();
    while let Some(message) = receive.recv().await {
        if sink.failed() {
            return Err(failure("journal-invalidated"));
        }
        match message {
            Message::Record { seq, bytes } => {
                if seq != manifest.committed_seq + 1
                    || manifest.journal_bytes + bytes.len() as u64 > JOURNAL_BYTES
                {
                    return Err(failure("journal-sequence-or-budget"));
                }
                file.write_all(&bytes)
                    .await
                    .map_err(|_| failure("journal-write"))?;
                file.sync_all().await.map_err(|_| failure("journal-sync"))?;
                hash.update(&bytes);
                manifest.committed_seq = seq;
                manifest.records += 1;
                manifest.journal_bytes += bytes.len() as u64;
                manifest.journal_sha256 = format!("{:x}", hash.clone().finalize());
                write_marker(
                    &directory,
                    "watermark",
                    &ModelJournalStatus {
                        committed_seq: seq,
                        records: manifest.records,
                        journal_bytes: manifest.journal_bytes,
                        journal_sha256: manifest.journal_sha256.clone(),
                        queued_bytes: 0,
                        loss_count: 0,
                        failure: None,
                    },
                )
                .await?;
                let mut status = sink.status.lock().unwrap();
                status.queued_bytes -= bytes.len();
                status.committed_seq = seq;
                status.records = manifest.records;
                status.journal_bytes = manifest.journal_bytes;
                status.journal_sha256.clone_from(&manifest.journal_sha256);
            }
            Message::Finalize {
                records,
                committed_seq,
            } => {
                if manifest.records != records || manifest.committed_seq != committed_seq {
                    return Err(failure("journal-final-watermark"));
                }
                let verified = fixed_read(&directory, "records.jsonl", JOURNAL_BYTES).await?;
                if verified.len() as u64 != manifest.journal_bytes
                    || format!("{:x}", Sha256::digest(&verified))
                        != format!("{:x}", hash.finalize())
                    || sink.failed()
                {
                    return Err(failure("journal-integrity"));
                }
                manifest.finalized = true;
                manifest.completeness = "complete".into();
                manifest.reasons.clear();
                manifest.journal_sha256 = format!("{:x}", Sha256::digest(&verified));
                prepare_marker(&directory, "finalized", &manifest).await?;
                return Ok(manifest);
            }
        }
    }
    Err(failure("journal-owner-closed"))
}
async fn write_marker<T: Serialize>(
    directory: &Path,
    name: &str,
    value: &T,
) -> Result<(), ReplayError> {
    prepare_marker(directory, name, value).await?;
    tokio::fs::rename(
        directory.join(format!("{name}.tmp")),
        directory.join(format!("{name}.json")),
    )
    .await
    .map_err(|_| failure("journal-marker-rename"))?;
    Ok(())
}
async fn prepare_marker<T: Serialize>(
    directory: &Path,
    name: &str,
    value: &T,
) -> Result<(), ReplayError> {
    let temporary = directory.join(format!("{name}.tmp"));
    let mut file = private_create(&temporary)
        .await
        .map_err(|_| failure("journal-marker-create"))?;
    file.write_all(
        &serde_json::to_vec(value).map_err(|_| failure("journal-marker-serialization"))?,
    )
    .await
    .map_err(|_| failure("journal-marker-write"))?;
    file.sync_all()
        .await
        .map_err(|_| failure("journal-marker-sync"))?;
    drop(file);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;

    async fn start() -> (tempfile::TempDir, LiveModelCapture) {
        let root = tempfile::tempdir().unwrap();
        let capture = LiveModelCapture::start(root.path(), &"1".repeat(40), true)
            .await
            .unwrap();
        (root, capture)
    }
    fn request(session: &ModelIoSession) -> String {
        let id = session.capture_begin(&super::super::ModelHttpRequest {
            method: "POST".into(),
            path: "/responses".into(),
            streaming: true,
            body: "{}".into(),
        });
        session.record(
            "request.resolve",
            &id,
            json!({"output":{"status":200,"content_type":"text/event-stream"}}),
        );
        id
    }
    fn chunk(session: &ModelIoSession, id: &str, bytes: &[u8]) {
        session.record(
            "event.deliver",
            id,
            json!({"event":"model.http.chunk","data":{"base64":STANDARD.encode(bytes)}}),
        );
    }
    fn close(session: &ModelIoSession, id: &str) {
        session.record(
            "event.deliver",
            id,
            json!({"event":"model.http.end","data":{}}),
        );
        session.close_capture(id);
    }
    async fn committed(capture: &LiveModelCapture, seq: u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while capture.status().committed_seq < seq {
                assert!(capture.status().failure.is_none());
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn live_prefix_is_durable_before_finish_and_raw_wire_waits_for_admission() {
        let (_root, capture) = start().await;
        let session = capture.session();
        let directory = capture.directory().to_owned();
        let id = request(&session);
        committed(&capture, 2).await;
        let watermark: ModelJournalStatus = serde_json::from_slice(
            &tokio::fs::read(directory.join("watermark.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(watermark.committed_seq, 2);
        let (committed, partial) = read_model_journal_prefix(&directory).await.unwrap();
        assert_eq!(committed.committed_seq, 2);
        assert_eq!(partial.len(), 2);
        assert_eq!(
            super::super::ModelIoSession::replay(&partial)
                .unwrap_err()
                .code,
            "unclosed-model-request"
        );
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
        chunk(&session, &id, b"data: {broken provider frame}\n\n");
        assert_eq!(capture.status().committed_seq, 2);
        let prefix = tokio::fs::read(directory.join("records.jsonl"))
            .await
            .unwrap();
        assert!(!String::from_utf8(prefix).unwrap().contains("base64"));
        close(&session, &id);
        let expected = session.records().unwrap();
        let manifest = capture.finish().await.unwrap();
        assert_eq!(manifest.committed_seq, 4);
        let (read, actual) = super::super::read_model_capture(&directory).await.unwrap();
        assert_eq!(actual, expected);
        assert_eq!(read.journal_sha256, manifest.journal_sha256);
        assert!(!read.runtime_replayable);
    }
    #[tokio::test]
    async fn split_credentials_never_reach_the_journal_or_a_complete_marker() {
        let (_root, capture) = start().await;
        let session = capture.session();
        let directory = capture.directory().to_owned();
        let id = request(&session);
        committed(&capture, 2).await;
        chunk(&session, &id, br#"data: {"access_\u0074"#);
        chunk(&session, &id, br#"oken":"SECRET_VALUE"}"#);
        close(&session, &id);
        assert!(session
            .reasons()
            .iter()
            .any(|code| code == "credential-field"));
        assert_eq!(
            capture.finish().await.unwrap_err().status,
            "capture_incomplete"
        );
        let bytes = tokio::fs::read(directory.join("records.jsonl"))
            .await
            .unwrap();
        let tape = String::from_utf8(bytes).unwrap();
        assert!(!tape.contains("base64"));
        assert!(!tape.contains("SECRET_VALUE"));
        let failure: ModelJournalStatus = serde_json::from_slice(
            &tokio::fs::read(directory.join("failure.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(failure.failure.as_deref(), Some("credential-field"));
        assert!(failure.loss_count > 0);
        let (diagnostic, _) = read_model_journal_prefix(&directory).await.unwrap();
        assert_eq!(diagnostic.failure.as_deref(), Some("credential-field"));
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
    }
    #[tokio::test]
    async fn outstanding_consumer_and_owner_drop_preserve_only_incomplete_evidence() {
        let (_root, capture) = start().await;
        let directory = capture.directory().to_owned();
        request(&capture.session());
        committed(&capture, 2).await;
        assert_eq!(
            capture.finish().await.unwrap_err().code,
            "model-capture-incomplete"
        );
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
        let (_other_root, other) = start().await;
        let directory = other.directory().to_owned();
        drop(other);
        assert!(tokio::fs::try_exists(directory.join("manifest.json"))
            .await
            .unwrap());
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
    }
    #[tokio::test]
    async fn a_saturated_writer_never_blocks_the_observer_or_qualifies_a_capture() {
        let (_root, capture) = start().await;
        // This single-threaded task does not yield; the worker cannot drain.
        let session = capture.session();
        for _ in 0..130 {
            session.record(
                "event.deliver",
                "context",
                json!({"event":"runtime.prompt-context","data":["x".repeat(128 * 1024)]}),
            );
        }
        assert!(capture.status().failure.is_some());
        let directory = capture.directory().to_owned();
        assert!(capture.finish().await.is_err());
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
    }
    #[tokio::test]
    async fn a_writer_fault_cannot_publish_complete_even_after_all_inputs_close() {
        let (_root, capture) = start().await;
        // Occupying the atomic temporary path injects a real filesystem failure.
        tokio::fs::create_dir(capture.directory().join("watermark.tmp"))
            .await
            .unwrap();
        let session = capture.session();
        let id = request(&session);
        close(&session, &id);
        let directory = capture.directory().to_owned();
        assert!(capture.finish().await.is_err());
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
    }
    #[tokio::test]
    async fn prefix_salvage_excludes_uncommitted_tail_and_refuses_a_changed_committed_byte() {
        let (_root, capture) = start().await;
        let session = capture.session();
        let id = request(&session);
        committed(&capture, 2).await;
        let directory = capture.directory().to_owned();
        drop(capture);
        // Simulate a process loss after bytes were appended but before its
        // watermark was committed. Those bytes cannot enter the diagnostic cut.
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(directory.join("records.jsonl"))
            .await
            .unwrap();
        file.write_all(b"uncommitted tail").await.unwrap();
        file.sync_all().await.unwrap();
        drop(file);
        let (_, records) = read_model_journal_prefix(&directory).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].correlation, id);
        let mut bytes = tokio::fs::read(directory.join("records.jsonl"))
            .await
            .unwrap();
        bytes[0] = b' ';
        tokio::fs::write(directory.join("records.jsonl"), bytes)
            .await
            .unwrap();
        assert_eq!(
            read_model_journal_prefix(&directory)
                .await
                .unwrap_err()
                .code,
            "journal-prefix-integrity"
        );
    }
    #[tokio::test]
    async fn process_loss_keeps_verified_prefix_without_completion() {
        const CHILD: &str = "OPENAGENT_REPLAY_JOURNAL_CHILD_ROOT";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let capture = LiveModelCapture::start(&root, &"1".repeat(40), true)
                .await
                .unwrap();
            request(&capture.session());
            committed(&capture, 2).await;
            let mut ready = private_create(&root.join("ready.tmp")).await.unwrap();
            ready
                .write_all(&serde_json::to_vec(capture.directory()).unwrap())
                .await
                .unwrap();
            ready.sync_all().await.unwrap();
            drop(ready);
            tokio::fs::rename(root.join("ready.tmp"), root.join("ready.json"))
                .await
                .unwrap();
            // The parent terminates this actual process while its observed
            // response remains open. No Drop or finalizer can manufacture proof.
            std::future::pending::<()>().await;
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "replay::journal::tests::process_loss_keeps_verified_prefix_without_completion",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let directory: PathBuf = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if tokio::fs::try_exists(root.path().join("ready.json"))
                    .await
                    .unwrap()
                {
                    return serde_json::from_slice(
                        &tokio::fs::read(root.path().join("ready.json"))
                            .await
                            .unwrap(),
                    )
                    .unwrap();
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "journal child exited before readiness"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(directory.starts_with(tokio::fs::canonicalize(root.path()).await.unwrap()));
        child.kill().await.unwrap();
        assert!(!child.wait().await.unwrap().success());
        let (status, records) = read_model_journal_prefix(&directory).await.unwrap();
        assert_eq!(status.committed_seq, 2);
        assert_eq!(records.len(), 2);
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
        assert!(super::super::read_model_capture(&directory).await.is_err());
    }
    #[tokio::test]
    async fn private_opt_in_is_required_before_creating_any_incident_files() {
        let root = tempfile::tempdir().unwrap();
        let result = LiveModelCapture::start(root.path(), &"1".repeat(40), false).await;
        assert!(matches!(result, Err(error) if error.code == "private-content-opt-in-required"));
        assert!(tokio::fs::read_dir(root.path())
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none());
    }
    #[tokio::test]
    async fn a_stalled_writer_exceeds_the_real_drain_deadline_without_publishing() {
        let (_root, mut capture) = start().await;
        let original = capture.writer.take().unwrap();
        original.abort();
        let _ = original.await;
        let (send, mut receive) = mpsc::channel(1);
        capture.sink.send = send;
        capture.writer = Some(tokio::spawn(async move {
            let _message = receive.recv().await;
            std::future::pending::<Result<ModelCaptureManifest, ReplayError>>().await
        }));
        let directory = capture.directory().to_owned();
        assert_eq!(
            capture.finish().await.unwrap_err().code,
            "journal-drain-timeout"
        );
        assert!(!tokio::fs::try_exists(directory.join("finalized.json"))
            .await
            .unwrap());
        let failure: ModelJournalStatus = serde_json::from_slice(
            &tokio::fs::read(directory.join("failure.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(failure.failure.as_deref(), Some("journal-drain-timeout"));
    }
}
