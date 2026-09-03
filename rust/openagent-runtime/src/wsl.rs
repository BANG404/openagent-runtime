use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WslPath {
    pub distribution: String,
    pub linux_path: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WslDistribution {
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WslWorkspaceTarget {
    pub path: String,
    pub distribution: String,
    pub linux_path: String,
}

/// Parse both Windows WSL share spellings, including canonical extended UNC
/// paths returned by the Windows filesystem APIs.
pub fn parse_windows_path(path: &Path) -> Option<WslPath> {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let without_extended_prefix =
        strip_prefix_ascii_case(&normalized, "//?/UNC/").unwrap_or(normalized.as_str());
    let mut parts = without_extended_prefix
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty());
    let host = parts.next()?;
    if !host.eq_ignore_ascii_case("wsl.localhost") && !host.eq_ignore_ascii_case("wsl$") {
        return None;
    }
    let distribution = parts.next()?.to_string();
    let remainder = parts.collect::<Vec<_>>();
    let linux_path = if remainder.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", remainder.join("/"))
    };
    Some(WslPath {
        distribution,
        linux_path,
    })
}

fn strip_prefix_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|candidate| candidate.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

pub fn linux_path_to_windows(distribution: &str, linux_path: &str) -> Option<PathBuf> {
    if distribution.trim().is_empty() || !linux_path.starts_with('/') {
        return None;
    }
    let mut path = format!(r"\\wsl.localhost\{}", distribution.trim());
    for part in linux_path.split('/').filter(|part| !part.is_empty()) {
        path.push('\\');
        path.push_str(part);
    }
    Some(PathBuf::from(path))
}

/// Interpret Linux-absolute paths in the active WSL distribution. Relative
/// paths and native Windows absolute paths keep their existing behavior.
pub fn resolve_input_path(workspace: &Path, raw: &str) -> PathBuf {
    if let Some(wsl) = parse_windows_path(workspace) {
        if raw.starts_with('/') && !raw.starts_with("//") {
            if let Some(path) = linux_path_to_windows(&wsl.distribution, raw) {
                return path;
            }
        }
    }
    let raw_path = Path::new(raw);
    if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        workspace.join(raw_path)
    }
}

pub fn display_path(path: &str) -> String {
    parse_windows_path(Path::new(path))
        .map(|wsl| wsl.linux_path)
        .unwrap_or_else(|| path.to_string())
}

pub fn std_command_in_workspace(workspace: &str, program: &str, args: &[&str]) -> StdCommand {
    #[cfg(windows)]
    if let Some(wsl) = parse_windows_path(Path::new(workspace)) {
        use std::os::windows::process::CommandExt;
        let mut command = StdCommand::new("wsl.exe");
        command
            .args(["--distribution", &wsl.distribution, "--cd", &wsl.linux_path])
            .arg("--exec")
            .arg(program)
            .args(args)
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        return command;
    }

    let mut command = StdCommand::new(program);
    command.args(args).current_dir(workspace);
    command
}

#[cfg(any(windows, test))]
fn decode_windows_command_output(bytes: &[u8]) -> String {
    let looks_utf16 =
        bytes.len() >= 2 && bytes.len() % 2 == 0 && bytes.chunks_exact(2).any(|pair| pair[1] == 0);
    if looks_utf16 {
        let words = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        String::from_utf16_lossy(&words)
            .trim_start_matches('\u{feff}')
            .to_string()
    } else {
        String::from_utf8_lossy(bytes).replace('\0', "")
    }
}

#[cfg(windows)]
fn hidden_command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("wsl.exe");
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

#[cfg(windows)]
async fn installed_distribution_names() -> Result<Vec<String>, String> {
    let output = hidden_command()
        .args(["--list", "--quiet"])
        .output()
        .await
        .map_err(|error| format!("Failed to start wsl.exe: {error}"))?;
    if !output.status.success() {
        let stderr = decode_windows_command_output(&output.stderr);
        return Err(if stderr.trim().is_empty() {
            "WSL is unavailable or has no installed distributions".to_string()
        } else {
            stderr.trim().to_string()
        });
    }
    let mut names = Vec::new();
    for line in decode_windows_command_output(&output.stdout).lines() {
        let name = line.trim().trim_matches('\0');
        if !name.is_empty() && !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

#[cfg(not(windows))]
async fn installed_distribution_names() -> Result<Vec<String>, String> {
    Err("WSL workspaces are available only on Windows".to_string())
}

pub async fn list_distributions() -> Result<Vec<WslDistribution>, String> {
    Ok(installed_distribution_names()
        .await?
        .into_iter()
        .map(|name| WslDistribution { name })
        .collect())
}

#[cfg(windows)]
async fn ensure_distribution_exists(distribution: &str) -> Result<(), String> {
    let distributions = installed_distribution_names().await?;
    if distributions.iter().any(|name| name == distribution) {
        Ok(())
    } else {
        Err(format!(
            "WSL distribution '{distribution}' is not installed"
        ))
    }
}

#[cfg(windows)]
async fn canonical_linux_directory(distribution: &str, linux_path: &str) -> Result<String, String> {
    ensure_distribution_exists(distribution).await?;
    if !linux_path.starts_with('/') {
        return Err("WSL workspace path must be an absolute Linux path".to_string());
    }
    let output = hidden_command()
        .args([
            "--distribution",
            distribution,
            "--exec",
            "readlink",
            "-f",
            "--",
            linux_path,
        ])
        .output()
        .await
        .map_err(|error| format!("Failed to start WSL distribution '{distribution}': {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot resolve '{linux_path}' in WSL distribution '{distribution}'"
        ));
    }
    let canonical = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !canonical.starts_with('/') {
        return Err(format!(
            "WSL returned an invalid path for '{linux_path}' in '{distribution}'"
        ));
    }
    let directory_status = hidden_command()
        .args([
            "--distribution",
            distribution,
            "--exec",
            "test",
            "-d",
            &canonical,
        ])
        .status()
        .await
        .map_err(|error| format!("Failed to inspect WSL directory: {error}"))?;
    if !directory_status.success() {
        return Err(format!(
            "WSL path '{canonical}' is not a directory in '{distribution}'"
        ));
    }
    Ok(canonical)
}

#[cfg(not(windows))]
async fn canonical_linux_directory(
    _distribution: &str,
    _linux_path: &str,
) -> Result<String, String> {
    Err("WSL workspaces are available only on Windows".to_string())
}

pub async fn resolve_workspace(
    distribution: &str,
    linux_path: &str,
) -> Result<WslWorkspaceTarget, String> {
    let canonical = canonical_linux_directory(distribution, linux_path).await?;
    let windows_path = linux_path_to_windows(distribution, &canonical)
        .ok_or_else(|| "Failed to map the WSL path to Windows".to_string())?;
    tokio::fs::metadata(&windows_path).await.map_err(|error| {
        format!(
            "Windows cannot access WSL path '{}': {error}",
            windows_path.display()
        )
    })?;
    Ok(WslWorkspaceTarget {
        path: windows_path.to_string_lossy().into_owned(),
        distribution: distribution.to_string(),
        linux_path: canonical,
    })
}

#[cfg(windows)]
pub async fn resolve_home(distribution: &str) -> Result<WslWorkspaceTarget, String> {
    ensure_distribution_exists(distribution).await?;
    let output = hidden_command()
        .args([
            "--distribution",
            distribution,
            "--exec",
            "sh",
            "-lc",
            "printf '%s' \"$HOME\"",
        ])
        .output()
        .await
        .map_err(|error| format!("Failed to start WSL distribution '{distribution}': {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot determine the home directory for WSL distribution '{distribution}'"
        ));
    }
    let home = String::from_utf8_lossy(&output.stdout).trim().to_string();
    resolve_workspace(distribution, &home).await
}

#[cfg(not(windows))]
pub async fn resolve_home(_distribution: &str) -> Result<WslWorkspaceTarget, String> {
    Err("WSL workspaces are available only on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_wsl_share_paths() {
        let expected = WslPath {
            distribution: "Ubuntu".to_string(),
            linux_path: "/home/alice/project".to_string(),
        };
        for path in [
            r"\\wsl.localhost\Ubuntu\home\alice\project",
            r"\\wsl$\Ubuntu\home\alice\project",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\alice\project",
        ] {
            assert_eq!(parse_windows_path(Path::new(path)), Some(expected.clone()));
        }
    }

    #[test]
    fn maps_linux_absolute_paths_into_the_same_distribution() {
        let workspace = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\project");
        assert_eq!(
            resolve_input_path(workspace, "/tmp/output.txt"),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\tmp\output.txt")
        );
        assert_eq!(
            resolve_input_path(workspace, "src/main.rs"),
            workspace.join("src/main.rs")
        );
    }

    #[test]
    fn builds_windows_wsl_paths_independently_of_the_host_separator() {
        assert_eq!(
            linux_path_to_windows(" Ubuntu ", "/tmp/output.txt"),
            Some(PathBuf::from(r"\\wsl.localhost\Ubuntu\tmp\output.txt"))
        );
        assert_eq!(
            linux_path_to_windows("Ubuntu", "/"),
            Some(PathBuf::from(r"\\wsl.localhost\Ubuntu"))
        );
    }

    #[test]
    fn decodes_wsl_utf16_listing_output() {
        let bytes = "Ubuntu\r\ndocker-desktop\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            decode_windows_command_output(&bytes),
            "Ubuntu\r\ndocker-desktop\r\n"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires an installed local WSL distribution"]
    async fn discovers_and_resolves_a_real_wsl_home() {
        let distributions = list_distributions().await.unwrap();
        let distribution = distributions
            .first()
            .expect("at least one WSL distribution is required");
        let home = resolve_home(&distribution.name).await.unwrap();
        assert_eq!(home.distribution, distribution.name);
        assert!(home.linux_path.starts_with('/'));
        assert!(Path::new(&home.path).is_dir());
        let output = std_command_in_workspace(&home.path, "pwd", &[])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            home.linux_path
        );
    }
}
