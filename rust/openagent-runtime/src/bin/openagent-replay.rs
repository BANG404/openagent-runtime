//! Private offline replay CLI. Console output contains report codes only.
use openagent_runtime::replay::{run_case, validate_case, ReplayCase, ReplayError};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;

async fn extract(arguments: Vec<String>) -> Result<(), ReplayError> {
    if arguments.len() != 9
        || arguments[0] != "--capture"
        || arguments[2] != "--assertions"
        || arguments[4] != "--out"
        || arguments[6] != "--id"
        || arguments[8] != "--private-reviewed"
    {
        return Err(ReplayError::new("invalid_case", "extraction-arguments"));
    }
    let assertions_path = PathBuf::from(&arguments[3]);
    let metadata = tokio::fs::symlink_metadata(&assertions_path)
        .await
        .map_err(|_| ReplayError::new("invalid_case", "assertions-read"))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 16 * 1024 * 1024
    {
        return Err(ReplayError::new("invalid_case", "assertions-file-boundary"));
    }
    let bytes = tokio::fs::read(assertions_path)
        .await
        .map_err(|_| ReplayError::new("invalid_case", "assertions-read"))?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(ReplayError::new("invalid_case", "assertions-byte-budget"));
    }
    let assertions = serde_json::from_slice(&bytes)
        .map_err(|_| ReplayError::new("invalid_case", "assertions-json"))?;
    let case = openagent_runtime::replay::read_runtime_capture(
        &PathBuf::from(&arguments[1]),
        &arguments[7],
        assertions,
    )
    .await?;
    let report = run_case(&case).await;
    if report.status != "passed" {
        println!(
            "{}",
            serde_json::to_string(&report)
                .map_err(|_| ReplayError::new("runner_failed", "report-json"))?
        );
        std::process::exit(1);
    }
    let bytes = serde_json::to_vec_pretty(&case)
        .map_err(|_| ReplayError::new("invalid_case", "case-serialization"))?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(ReplayError::new("unsupported", "inline-case-byte-limit"));
    }
    let output = PathBuf::from(&arguments[5]);
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let parent = tokio::fs::canonicalize(parent)
        .await
        .map_err(|_| ReplayError::new("invalid_case", "output-parent"))?;
    let output = parent.join(
        output
            .file_name()
            .ok_or_else(|| ReplayError::new("invalid_case", "output-name"))?,
    );
    let capture = tokio::fs::canonicalize(&arguments[1])
        .await
        .map_err(|_| ReplayError::new("invalid_case", "capture-directory"))?;
    let source = tokio::fs::canonicalize(env!("CARGO_MANIFEST_DIR"))
        .await
        .map_err(|_| ReplayError::new("runner_failed", "source-directory"))?;
    let repository = source
        .parent()
        .and_then(|path| path.parent())
        .ok_or_else(|| ReplayError::new("runner_failed", "source-directory"))?;
    let host = repository.parent().filter(|parent| {
        repository.file_name().is_some_and(|name| name == "sdk")
            && parent.join(".gitmodules").is_file()
    });
    if parent.starts_with(capture) || parent.starts_with(repository) {
        return Err(ReplayError::new("invalid_case", "private-output-boundary"));
    }
    if host.is_some_and(|host| parent.starts_with(host)) {
        return Err(ReplayError::new("invalid_case", "private-output-boundary"));
    }
    // Other checkouts, including the default host directory beside this
    // isolated task, are also source trees. Review never permits committing
    // private incident payloads into any of them.
    for ancestor in parent.ancestors() {
        match tokio::fs::symlink_metadata(ancestor.join(".git")).await {
            Ok(_) => return Err(ReplayError::new("invalid_case", "private-output-boundary")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ReplayError::new("invalid_case", "output-parent-inspection")),
        }
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options
        .open(output)
        .await
        .map_err(|_| ReplayError::new("invalid_case", "output-create"))?;
    file.write_all(&bytes)
        .await
        .map_err(|_| ReplayError::new("runner_failed", "output-write"))?;
    file.sync_all()
        .await
        .map_err(|_| ReplayError::new("runner_failed", "output-sync"))?;
    println!(
        "{}",
        serde_json::json!({"status":"extracted","target":"runtime","target_version":case.target_version,"case_id":case.id,"records":case.records.len(),"coverage":report.coverage})
    );
    Ok(())
}

#[tokio::main]
async fn main() {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_default();
    if command == "extract" {
        if let Err(error) = extract(arguments.collect()).await {
            println!(
                "{}",
                serde_json::json!({"status":error.status,"code":error.code})
            );
            std::process::exit(1);
        }
        return;
    }
    if !["validate", "replay"].contains(&command.as_str())
        || arguments.next().as_deref() != Some("--case")
    {
        eprintln!("usage: openagent-replay validate|replay --case <private-case.json>");
        std::process::exit(2);
    }
    let Some(path) = arguments.next().map(PathBuf::from) else {
        eprintln!("case-path-required");
        std::process::exit(2);
    };
    if arguments.next().is_some() {
        eprintln!("unexpected-argument");
        std::process::exit(2);
    }
    let result = async {
        let metadata = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|_| ReplayError::new("invalid_case", "case-read"))?;
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > 128 * 1024 * 1024
        {
            return Err(ReplayError::new("invalid_case", "case-file-boundary"));
        }
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|_| ReplayError::new("invalid_case", "case-read"))?;
        if bytes.len() > 128 * 1024 * 1024 {
            return Err(ReplayError::new("invalid_case", "case-byte-budget"));
        }
        let case: ReplayCase = serde_json::from_slice(&bytes)
            .map_err(|_| ReplayError::new("invalid_case", "case-json"))?;
        if command == "validate" {
            validate_case(&case)?;
            println!(
                "{}",
                serde_json::json!({"status":"passed","target":"runtime","code":"case-valid"})
            );
        } else {
            let report = run_case(&case).await;
            println!(
                "{}",
                serde_json::to_string(&report)
                    .map_err(|_| ReplayError::new("runner_failed", "report-json"))?
            );
            if report.status != "passed" {
                std::process::exit(1);
            }
        }
        Ok::<_, ReplayError>(())
    }
    .await;
    if let Err(error) = result {
        println!(
            "{}",
            serde_json::json!({"status":error.status,"code":error.code})
        );
        std::process::exit(1);
    }
}
