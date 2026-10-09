//! Private offline replay CLI. Console output contains report codes only.
use openagent_runtime::replay::{run_case, validate_case, ReplayCase, ReplayError};
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_default();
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
