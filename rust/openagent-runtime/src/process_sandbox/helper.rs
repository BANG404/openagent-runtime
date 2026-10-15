/// Dispatch the hidden first-party sandbox wrapper mode before a product host
/// initializes an async runtime or any user-facing application state.
pub fn run_native_process_sandbox_helper_if_requested() {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .next()
        .as_deref()
        .and_then(|arg0| std::path::Path::new(arg0).file_name())
        == Some(std::ffi::OsStr::new(
            codex_sandboxing::landlock::CODEX_LINUX_SANDBOX_ARG0,
        ))
    {
        codex_linux_sandbox::run_main();
    }

    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            codex_windows_sandbox::CODEX_WINDOWS_SANDBOX_ARG1,
        ))
    {
        qualify_windows_sandbox_setup_user();
        codex_windows_sandbox::run_windows_sandbox_wrapper_main();
    }
}

#[cfg(windows)]
fn qualify_windows_sandbox_setup_user() {
    let Some(account) = qualified_windows_account_name(
        std::env::var("USERNAME").ok().as_deref(),
        std::env::var("USERDOMAIN").ok().as_deref(),
    ) else {
        return;
    };

    // This is the dedicated wrapper process, before Tokio or Tauri starts.
    // The target command environment was already serialized into argv by the
    // parent, so qualifying Codex's setup lookup cannot leak into the child.
    std::env::set_var("USERNAME", account);
}

#[cfg(windows)]
fn qualified_windows_account_name(username: Option<&str>, domain: Option<&str>) -> Option<String> {
    let username = username?.trim();
    if username.is_empty() {
        return None;
    }
    if username.contains('\\') || username.contains('@') {
        return Some(username.to_string());
    }
    let domain = domain?.trim();
    if domain.is_empty() {
        return None;
    }
    Some(format!("{domain}\\{username}"))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn qualifies_bare_windows_username_for_sandbox_setup_acl() {
        use super::qualified_windows_account_name;

        assert_eq!(
            qualified_windows_account_name(Some("agent"), Some("WORKSTATION")),
            Some(r"WORKSTATION\agent".to_string())
        );
        assert_eq!(
            qualified_windows_account_name(Some(r"DOMAIN\agent"), Some("WORKSTATION")),
            Some(r"DOMAIN\agent".to_string())
        );
        assert_eq!(
            qualified_windows_account_name(Some("agent@example.com"), Some("WORKSTATION")),
            Some("agent@example.com".to_string())
        );
    }
}
