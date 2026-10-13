//! Refresh child environments without changing the long-lived host process.

use super::ToolCallError;
use std::collections::HashMap;
use std::ffi::OsString;

pub(super) type Environment = HashMap<OsString, OsString>;

#[cfg(all(windows, test))]
tokio::task_local! {
    pub(super) static TEST_ENVIRONMENT: std::sync::Arc<std::sync::Mutex<Environment>>;
}

/// Product composition captures the launch baseline before agents can install
/// tools. Embedders may call this themselves; terminal execution initializes it
/// lazily otherwise. No process-global environment variables are changed.
pub fn initialize() -> Result<(), ToolCallError> {
    #[cfg(windows)]
    baseline()?;
    Ok(())
}

pub(super) fn refreshed() -> Result<Environment, ToolCallError> {
    #[cfg(all(windows, test))]
    if let Ok(environment) = TEST_ENVIRONMENT.try_with(|source| source.lock().unwrap().clone()) {
        return Ok(environment);
    }
    #[cfg(windows)]
    {
        let baseline = baseline()?;
        let current = windows_environment()?;
        Ok(merge(&baseline.process, &baseline.system, &current))
    }
    #[cfg(not(windows))]
    {
        Ok(std::env::vars_os().collect())
    }
}

#[cfg(windows)]
struct Baseline {
    process: Environment,
    system: Environment,
}

#[cfg(windows)]
fn baseline() -> Result<&'static Baseline, ToolCallError> {
    static BASELINE: std::sync::OnceLock<Baseline> = std::sync::OnceLock::new();
    if let Some(baseline) = BASELINE.get() {
        return Ok(baseline);
    }
    // Do not cache failures: an explicit refresh can retry a transient OS error.
    let candidate = Baseline {
        process: std::env::vars_os().collect(),
        system: windows_environment()?,
    };
    Ok(BASELINE.get_or_init(|| candidate))
}

#[cfg(any(windows, test))]
fn key(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy().to_uppercase()
}

#[cfg(any(windows, test))]
fn normalized(env: &Environment) -> HashMap<String, (&OsString, &OsString)> {
    env.iter()
        .map(|(name, value)| (key(name), (name, value)))
        .collect()
}

#[cfg(any(windows, test))]
fn merge(process: &Environment, initial: &Environment, current: &Environment) -> Environment {
    let initial = normalized(initial);
    let mut result = normalized(current)
        .into_iter()
        .map(|(key, (name, value))| (key, (name.clone(), value.clone())))
        .collect::<HashMap<_, _>>();
    for (name, value) in process {
        let name_key = key(name);
        if name_key == "PATH" {
            let original = initial.get("PATH").map(|(_, value)| value.as_os_str());
            let fresh = result.get("PATH").map(|(_, value)| value.as_os_str());
            let path = merge_path(value, original, fresh);
            result.insert(name_key, (name.clone(), path));
        } else if initial
            .get(&name_key)
            .is_none_or(|(_, initial)| *initial != value)
        {
            // Keep explicit launch overrides and process-only variables. Values
            // inherited unchanged from Windows follow additions/updates/removals.
            result.insert(name_key, (name.clone(), value.clone()));
        } else if let Some((fresh_name, _)) = result.get_mut(&name_key) {
            // Match the spelling inherited by sandbox backends, which build a
            // string-keyed environment map from the host plus command deltas.
            *fresh_name = name.clone();
        }
    }
    result.into_values().collect()
}

#[cfg(any(windows, test))]
fn merge_path(
    process: &std::ffi::OsStr,
    initial: Option<&std::ffi::OsStr>,
    current: Option<&std::ffi::OsStr>,
) -> OsString {
    fn parts(path: &std::ffi::OsStr) -> Vec<String> {
        path.to_string_lossy()
            .split(';')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    }
    fn path_key(path: &str) -> String {
        path.trim_matches('"')
            .trim_end_matches(['/', '\\'])
            .replace('/', "\\")
            .to_uppercase()
    }
    let initial = initial
        .map(parts)
        .unwrap_or_default()
        .iter()
        .map(|part| path_key(part))
        .collect::<std::collections::HashSet<_>>();
    let extra = parts(process)
        .into_iter()
        .filter(|part| !initial.contains(&path_key(part)));
    let mut seen = std::collections::HashSet::new();
    OsString::from(
        extra
            .chain(current.map(parts).unwrap_or_default())
            .filter(|part| seen.insert(path_key(part)))
            .collect::<Vec<_>>()
            .join(";"),
    )
}

#[cfg(windows)]
fn windows_environment() -> Result<Environment, ToolCallError> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Environment::{
        CreateEnvironmentBlock, DestroyEnvironmentBlock,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    struct Block(*mut std::ffi::c_void);
    impl Drop for Block {
        fn drop(&mut self) {
            unsafe {
                DestroyEnvironmentBlock(self.0);
            }
        }
    }
    let failure = || {
        ToolCallError(format!(
            "Cannot refresh Windows terminal environment: {}",
            std::io::Error::last_os_error()
        ))
    };
    let mut token = std::ptr::null_mut();
    // SAFETY: both APIs initialize their output pointers; owned handles/buffers
    // are released by the guards even when parsing fails.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )
    } == 0
    {
        return Err(failure());
    }
    let token = Token(token);
    let mut block = std::ptr::null_mut();
    if unsafe { CreateEnvironmentBlock(&mut block, token.0, 0) } == 0 {
        return Err(failure());
    }
    let block = Block(block);
    let mut cursor = block.0.cast::<u16>();
    let mut environment = Environment::new();
    // SAFETY: CreateEnvironmentBlock returns NUL-terminated UTF-16 entries
    // followed by an empty entry; the Block guard outlives the scan.
    unsafe {
        while *cursor != 0 {
            let mut length = 0;
            while *cursor.add(length) != 0 {
                length += 1;
            }
            let entry = std::slice::from_raw_parts(cursor, length);
            if let Some(separator) = entry
                .iter()
                .position(|unit| *unit == b'=' as u16)
                .filter(|index| *index > 0)
            {
                environment.insert(
                    OsString::from_wide(&entry[..separator]),
                    OsString::from_wide(&entry[separator + 1..]),
                );
            }
            cursor = cursor.add(length + 1);
        }
    }
    Ok(environment)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(values: &[(&str, &str)]) -> Environment {
        values
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    #[test]
    fn refresh_tracks_installs_updates_and_removals_preserving_launch_overrides() {
        let initial = env(&[
            ("Path", r"C:\Windows;C:\Old"),
            ("JAVA_HOME", "old"),
            ("REMOVED", "old"),
            ("CUSTOM", "system"),
        ]);
        let process = env(&[
            ("PATH", r"C:\AppTools;C:\Windows;C:\Old"),
            ("JAVA_HOME", "old"),
            ("REMOVED", "old"),
            ("CUSTOM", "launch"),
            ("OPENAGENT_HOME", "fixture"),
        ]);
        let current = env(&[
            ("Path", r"C:\Windows;C:\New"),
            ("JAVA_HOME", "new"),
            ("ADDED", "new"),
            ("CUSTOM", "new"),
        ]);
        let result = merge(&process, &initial, &current);
        assert_eq!(
            result,
            env(&[
                ("PATH", r"C:\AppTools;C:\Windows;C:\New"),
                ("JAVA_HOME", "new"),
                ("ADDED", "new"),
                ("CUSTOM", "launch"),
                ("OPENAGENT_HOME", "fixture")
            ])
        );
        assert_eq!(process[&OsString::from("JAVA_HOME")], "old");
    }

    #[test]
    fn path_comparison_ignores_windows_case_slashes_and_trailing_separators() {
        assert_eq!(
            merge_path(
                std::ffi::OsStr::new(r"C:/Tools/;C:\Windows\;C:\Custom;C:\CUSTOM\"),
                Some(std::ffi::OsStr::new(r"c:\tools;c:\windows")),
                Some(std::ffi::OsStr::new(r"C:\Windows;C:\New;C:\custom")),
            ),
            OsString::from(r"C:\Custom;C:\Windows;C:\New")
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_environment_block_contains_expanded_user_and_machine_paths() {
        let env = windows_environment().unwrap();
        let env = normalized(&env);
        assert!(env.contains_key("USERPROFILE"));
        assert!(env.contains_key("SYSTEMROOT"));
        let path = env["PATH"].1.to_string_lossy();
        assert!(!path.is_empty());
        assert!(!path.to_uppercase().contains("%SYSTEMROOT%"));
    }

    #[cfg(windows)]
    #[test]
    fn native_refresh_reads_user_updates_without_restarting_the_host() {
        struct UserVariable {
            name: String,
            shell: std::path::PathBuf,
        }
        impl UserVariable {
            fn set(&self, value: Option<&str>) {
                let value = value
                    .map(|value| format!("'{value}'"))
                    .unwrap_or_else(|| "$null".into());
                let output = std::process::Command::new(&self.shell)
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &format!(
                            "[Environment]::SetEnvironmentVariable('{}', {value}, 'User')",
                            self.name
                        ),
                    ])
                    .creation_flags(0x0800_0000)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "failed to update isolated user environment fixture"
                );
            }
        }
        impl Drop for UserVariable {
            fn drop(&mut self) {
                self.set(None);
            }
        }
        use std::os::windows::process::CommandExt;
        initialize().unwrap();
        let variable = UserVariable {
            name: format!("OPENAGENT_ENV_TEST_{}", uuid::Uuid::new_v4().simple()).to_uppercase(),
            shell: which::which("powershell").unwrap(),
        };
        assert!(std::env::var_os(&variable.name).is_none());
        for value in ["first", "second"] {
            variable.set(Some(value));
            let env = refreshed().unwrap();
            assert_eq!(normalized(&env)[&variable.name].1, value);
            assert!(
                std::env::var_os(&variable.name).is_none(),
                "host environment must remain unchanged"
            );
        }
        variable.set(None);
        assert!(!normalized(&refreshed().unwrap()).contains_key(&variable.name));
    }
}
