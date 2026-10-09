//! Sealed private model tapes. Unfinalized directories remain diagnostic only.
use super::{contract::validate_records, Record, ReplayError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const JOURNAL_LIMIT: u64 = 128 * 1024 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCaptureManifest {
    pub capture_version: u32,
    pub target: String,
    pub target_version: u32,
    pub session_id: String,
    pub source_revision: String,
    /// This tape only qualifies its observed model boundary, not a durable
    /// Runtime anchor or desktop action/subscription cut.
    pub scope: String,
    pub finalized: bool,
    pub completeness: String,
    pub runtime_replayable: bool,
    pub reasons: Vec<String>,
    pub records: usize,
    pub committed_seq: u64,
    pub journal_bytes: u64,
    pub journal_sha256: String,
}
fn error(status: &'static str, code: &'static str) -> ReplayError {
    ReplayError::new(status, code)
}
pub(super) async fn fixed_read(
    directory: &Path,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, ReplayError> {
    let path = directory.join(name);
    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| error("capture_incomplete", "capture-file-missing"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > limit {
        return Err(error("invalid_case", "capture-file-boundary"));
    }
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| error("invalid_case", "capture-file-read"))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| error("invalid_case", "capture-file-read"))?;
    if bytes.len() as u64 > limit {
        return Err(error("invalid_case", "capture-byte-budget"));
    }
    Ok(bytes)
}
pub(super) async fn canonical_directory(path: &Path) -> Result<PathBuf, ReplayError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| error("invalid_case", "capture-directory"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(error("invalid_case", "capture-directory-boundary"));
    }
    // Reject an ancestor symlink too. Do not silently relocate a diagnostic root.
    for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        if tokio::fs::symlink_metadata(ancestor)
            .await
            .map_err(|_| error("invalid_case", "capture-directory"))?
            .file_type()
            .is_symlink()
        {
            return Err(error("invalid_case", "capture-directory-boundary"));
        }
    }
    tokio::fs::canonicalize(path)
        .await
        .map_err(|_| error("invalid_case", "capture-directory"))
}
pub(super) async fn private_create(path: &Path) -> Result<tokio::fs::File, ReplayError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(path)
        .await
        .map_err(|_| error("runner_failed", "capture-file-create"))
}

/// Explicit, bounded async sealing of a validated in-memory tape. No callback
/// invokes this IO path. Failure leaves manifest.json incomplete; existing
/// incident evidence is never overwritten or removed.
pub async fn seal_model_capture(
    root: &Path,
    records: &[Record],
    source_revision: &str,
) -> Result<PathBuf, ReplayError> {
    validate_records(records)?;
    if source_revision.len() != 40 || !source_revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error("invalid_case", "source-revision"));
    }
    let root = canonical_directory(root).await?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let directory = root.join(&session_id);
    tokio::fs::create_dir(&directory)
        .await
        .map_err(|_| error("runner_failed", "capture-directory-create"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|_| error("runner_failed", "capture-permissions"))?;
    }
    let mut manifest = ModelCaptureManifest {
        capture_version: 1,
        target: "runtime".into(),
        target_version: 1,
        session_id,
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
    let mut file = private_create(&directory.join("manifest.json")).await?;
    file.write_all(&serde_json::to_vec(&manifest).expect("manifest JSON"))
        .await
        .map_err(|_| error("runner_failed", "capture-manifest-write"))?;
    file.sync_all()
        .await
        .map_err(|_| error("runner_failed", "capture-manifest-sync"))?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut journal = private_create(&directory.join("records.jsonl")).await?;
        let mut hash = Sha256::new();
        let mut bytes = 0;
        for record in records {
            let mut encoded = serde_json::to_vec(record).expect("record JSON");
            encoded.push(b'\n');
            bytes += encoded.len() as u64;
            if bytes > JOURNAL_LIMIT {
                return Err(error("capture_incomplete", "journal-byte-budget"));
            }
            journal
                .write_all(&encoded)
                .await
                .map_err(|_| error("capture_incomplete", "journal-write"))?;
            hash.update(&encoded);
        }
        journal
            .sync_all()
            .await
            .map_err(|_| error("capture_incomplete", "journal-sync"))?;
        let verified = fixed_read(&directory, "records.jsonl", JOURNAL_LIMIT).await?;
        let digest = format!("{:x}", hash.finalize());
        if verified.len() as u64 != bytes || format!("{:x}", Sha256::digest(&verified)) != digest {
            return Err(error("capture_incomplete", "journal-integrity"));
        }
        manifest.finalized = true;
        manifest.completeness = "complete".into();
        manifest.reasons.clear();
        manifest.records = records.len();
        manifest.committed_seq = records.last().map_or(0, |r| r.seq);
        manifest.journal_bytes = bytes;
        manifest.journal_sha256 = digest;
        let mut final_file = private_create(&directory.join("finalized.tmp")).await?;
        final_file
            .write_all(&serde_json::to_vec(&manifest).expect("manifest JSON"))
            .await
            .map_err(|_| error("capture_incomplete", "finalization-write"))?;
        final_file
            .sync_all()
            .await
            .map_err(|_| error("capture_incomplete", "finalization-sync"))?;
        drop(final_file);
        tokio::fs::rename(
            directory.join("finalized.tmp"),
            directory.join("finalized.json"),
        )
        .await
        .map_err(|_| error("capture_incomplete", "finalization-rename"))?;
        Ok::<_, ReplayError>(())
    })
    .await
    .map_err(|_| error("capture_incomplete", "finalization-timeout"))?;
    result?;
    Ok(directory)
}
pub async fn read_model_capture(
    directory: &Path,
) -> Result<(ModelCaptureManifest, Vec<Record>), ReplayError> {
    let directory = canonical_directory(directory).await?;
    if tokio::fs::try_exists(directory.join("failure.json"))
        .await
        .map_err(|_| error("invalid_case", "capture-failure-marker"))?
    {
        return Err(error("capture_incomplete", "capture-failed"));
    }
    let manifest: ModelCaptureManifest =
        serde_json::from_slice(&fixed_read(&directory, "finalized.json", 16 * 1024 * 1024).await?)
            .map_err(|_| error("invalid_case", "capture-manifest"))?;
    if manifest.capture_version != 1
        || manifest.target_version != 1
        || manifest.target != "runtime"
        || manifest.scope != "sdk-model-consumer-observed"
        || manifest.runtime_replayable
    {
        return Err(error("unsupported", "capture-version-or-target"));
    }
    if !manifest.finalized || manifest.completeness != "complete" || !manifest.reasons.is_empty() {
        return Err(error("capture_incomplete", "capture-incomplete"));
    }
    if manifest.records > 10000
        || manifest.journal_bytes > JOURNAL_LIMIT
        || manifest.source_revision.len() != 40
        || !manifest
            .source_revision
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err(error("invalid_case", "capture-manifest"));
    }
    let bytes = fixed_read(&directory, "records.jsonl", JOURNAL_LIMIT).await?;
    if bytes.len() as u64 != manifest.journal_bytes
        || format!("{:x}", Sha256::digest(&bytes)) != manifest.journal_sha256
        || bytes.last().is_some_and(|b| *b != b'\n')
    {
        return Err(error("capture_incomplete", "journal-integrity"));
    }
    let mut records = Vec::new();
    let lines = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    for line in lines.split(|b| *b == b'\n').filter(|_| !bytes.is_empty()) {
        if line.is_empty() {
            return Err(error("invalid_case", "journal-empty-record"));
        }
        if records.len() >= 10000 {
            return Err(error("invalid_case", "record-budget"));
        }
        records.push(
            serde_json::from_slice(line).map_err(|_| error("invalid_case", "journal-record"))?,
        );
    }
    if records.len() != manifest.records
        || records.last().map_or(0, |r: &Record| r.seq) != manifest.committed_seq
    {
        return Err(error("capture_incomplete", "journal-watermark"));
    }
    validate_records(&records)?;
    Ok((manifest, records))
}
