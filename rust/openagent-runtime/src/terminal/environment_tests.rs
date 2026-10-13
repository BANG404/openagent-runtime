use super::*;
use rig::tool::ToolContext;
use serde_json::json;

#[test]
fn defaults_and_approval_identity_cover_all_environment_options() {
    for (tool, arguments) in [
        ("exec_command", json!({"cmd": "echo ready"})),
        ("terminal_exec", json!({"command": "echo ready"})),
        ("terminal_start", json!({"command": "echo ready"})),
    ] {
        let key = approval_key_for_conversation("one", tool, &arguments).unwrap();
        let mut explicit = arguments.clone();
        explicit["login"] = json!(true);
        explicit["refresh_environment"] = json!(true);
        assert_eq!(
            key,
            approval_key_for_conversation("one", tool, &explicit).unwrap()
        );
        for (name, value) in [
            ("login", json!(false)),
            ("refresh_environment", json!(false)),
            ("env", json!({"PATH": "override"})),
        ] {
            let mut changed = arguments.clone();
            changed[name] = value;
            assert_ne!(
                key,
                approval_key_for_conversation("one", tool, &changed).unwrap()
            );
        }
        assert_ne!(
            key,
            approval_key_for_conversation("two", tool, &arguments).unwrap()
        );
    }
}

#[test]
fn login_selection_applies_to_local_and_wsl_shells() {
    let workspace = tempfile::tempdir().unwrap();
    let shell = ShellKind::default_for_platform();
    for login in [false, true] {
        let command = build_shell_command_with_options(
            shell,
            "echo ready",
            workspace.path(),
            None,
            ShellOptions {
                login,
                refresh_environment: true,
            },
        )
        .unwrap();
        let arguments = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        if cfg!(windows) {
            assert_eq!(arguments.contains(&"-NoProfile".into()), !login);
        } else {
            assert_eq!(arguments[0], if login { "-lc" } else { "-c" });
        }
        #[cfg(windows)]
        for shell in [ShellKind::Bash, ShellKind::Sh] {
            let command = build_shell_command_with_options(
                shell,
                "pwd",
                Path::new(r"\\wsl.localhost\Ubuntu\home\fixture"),
                None,
                ShellOptions {
                    login,
                    refresh_environment: true,
                },
            )
            .unwrap();
            let arguments = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                arguments[arguments.len() - 2],
                if login { "-lc" } else { "-c" }
            );
            assert_eq!(
                command.as_std().get_envs().count(),
                0,
                "Windows environment must not leak into WSL"
            );
        }
    }
}

#[tokio::test]
async fn explicit_environment_overrides_reach_real_shell_without_leaking_to_host() {
    let workspace = tempfile::tempdir().unwrap();
    let variable = "OPENAGENT_TERMINAL_ENV_FIXTURE";
    let original = std::env::var_os(variable);
    let env = HashMap::from([(variable.to_string(), "override".into())]);
    let script = if cfg!(windows) {
        "[Console]::Out.Write($env:OPENAGENT_TERMINAL_ENV_FIXTURE)"
    } else {
        "printf '%s' \"$OPENAGENT_TERMINAL_ENV_FIXTURE\""
    };
    let mut command = build_shell_command_with_options(
        ShellKind::default_for_platform(),
        script,
        workspace.path(),
        Some(&env),
        ShellOptions {
            login: false,
            refresh_environment: true,
        },
    )
    .unwrap();
    configure_terminal_child_for_spawn(&mut command, Stdio::null());
    let output = command.output().await.unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "override");
    assert_eq!(std::env::var_os(variable), original);
}

#[cfg(windows)]
#[tokio::test]
async fn new_conversations_discover_installed_tools_while_running_process_keeps_old_environment() {
    use crate::process_sandbox::{
        ProcessSandbox, ProcessSandboxCapabilities, ProcessSandboxError, ProcessSandboxRequest,
    };
    struct RecordingSandbox(Arc<std::sync::Mutex<Vec<environment::Environment>>>);
    #[async_trait::async_trait]
    impl ProcessSandbox for RecordingSandbox {
        fn name(&self) -> &'static str {
            "terminal-environment-fixture"
        }
        fn capabilities(&self) -> ProcessSandboxCapabilities {
            ProcessSandboxCapabilities {
                managed_file_system: true,
                restricted_network: true,
            }
        }
        async fn prepare(
            &self,
            request: ProcessSandboxRequest,
        ) -> Result<Command, ProcessSandboxError> {
            self.0.lock().unwrap().push(
                request
                    .command
                    .as_std()
                    .get_envs()
                    .filter_map(|(name, value)| {
                        value.map(|value| (name.to_os_string(), value.to_os_string()))
                    })
                    .collect(),
            );
            Ok(request.command)
        }
    }
    let workspace = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    std::fs::write(
        tools.path().join("openagent-env-fixture.cmd"),
        "@echo installed-%OPENAGENT_TERMINAL_ENV_FIXTURE%\r\n",
    )
    .unwrap();
    let host_path = std::env::var_os("PATH");
    let mut launch: environment::Environment = std::env::vars_os().collect();
    launch.insert("OPENAGENT_TERMINAL_ENV_FIXTURE".into(), "old".into());
    let source = Arc::new(std::sync::Mutex::new(launch));
    let config = Arc::new(Mutex::new(Config {
        approval_mode: ApprovalMode::Off,
        ..Config::default()
    }));
    let sandbox_environment = Arc::new(std::sync::Mutex::new(Vec::new()));
    let tool = ExecCommandTool {
        config,
        workspace: Arc::new(Mutex::new(Some(
            workspace.path().to_string_lossy().to_string(),
        ))),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        runtime_handle: SharedRuntimeHandle::default(),
        approval_grants: Arc::new(Mutex::new(std::collections::HashSet::new())),
        process_sandbox: Some(Arc::new(RecordingSandbox(sandbox_environment.clone()))),
    };
    async fn completed(tool: &ExecCommandTool, mut output: ExecCommandOutput) -> ExecCommandOutput {
        let mut collected = output.output.clone();
        for _ in 0..10 {
            if output.status != "running" {
                output.output = collected;
                return output;
            }
            let session_id = output.metadata.session_id.clone();
            output = serde_json::from_str(
                &WriteStdinTool {
                    sessions: tool.sessions.clone(),
                }
                .call(
                    &mut ToolContext::new(),
                    serde_json::from_value(
                        json!({"session_id": session_id, "yield_time_ms": 1000}),
                    )
                    .unwrap(),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            collected.push_str(&output.output);
        }
        panic!("terminal fixture did not exit: {}", output.status);
    }
    let invoke = |conv: &str, arguments: serde_json::Value| {
        ACTIVE_CONV_ID.scope(conv.to_string(), async {
            let wait = arguments.get("yield_time_ms") != Some(&json!(0));
            let args = serde_json::from_value(arguments).unwrap();
            let output = tool.call(&mut ToolContext::new(), args).await.unwrap();
            let output = serde_json::from_str::<ExecCommandOutput>(&output).unwrap();
            if wait {
                completed(&tool, output).await
            } else {
                output
            }
        })
    };
    environment::TEST_ENVIRONMENT.scope(source.clone(), async {
        let missing = invoke("first", json!({"cmd": "& openagent-env-fixture; if (!$?) { exit 9 }", "login": false})).await;
        assert_eq!(missing.exit_code, Some(9));
        let old = invoke("first", json!({"cmd": "[Console]::ReadLine() | Out-Null; [Console]::Out.Write($env:OPENAGENT_TERMINAL_ENV_FIXTURE)", "login": false, "yield_time_ms": 0})).await;
        let session_id = old.session_id.unwrap();
        {
            let mut current = source.lock().unwrap();
            let existing = current.iter().find(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case("PATH")).map(|(_, value)| value.to_string_lossy().into_owned()).unwrap();
            current.retain(|name, _| !name.to_string_lossy().eq_ignore_ascii_case("PATH"));
            current.insert("PATH".into(), format!("{};{existing}", tools.path().display()).into());
            current.insert("OPENAGENT_TERMINAL_ENV_FIXTURE".into(), "new".into());
        }
        for conv in ["first", "second"] {
            let installed = invoke(conv, json!({"cmd": "& openagent-env-fixture", "login": false, "refresh_environment": true})).await;
            assert_eq!(installed.exit_code, Some(0));
            assert!(installed.output.contains("installed-new"), "{}", installed.output);
        }
        let unchanged = WriteStdinTool { sessions: tool.sessions.clone() }.call(&mut ToolContext::new(), serde_json::from_value(json!({"session_id": session_id, "chars": "continue\n"})).unwrap()).await.unwrap();
        let unchanged = completed(&tool, serde_json::from_str(&unchanged).unwrap()).await;
        assert_eq!(unchanged.status, "exited:0");
        assert_eq!(unchanged.output, "old");
        let ambient = invoke("second", json!({"cmd": "& openagent-env-fixture; if (!$?) { exit 9 }", "login": false, "refresh_environment": false})).await;
        assert_eq!(ambient.exit_code, Some(9));
        assert_eq!(std::env::var_os("PATH"), host_path);
        let received = sandbox_environment.lock().unwrap();
        for expected in ["old", "new"] {
            assert!(received.iter().any(|env| env.get(&std::ffi::OsString::from("OPENAGENT_TERMINAL_ENV_FIXTURE")).is_some_and(|value| value == expected)), "sandbox must receive the effective environment before spawn");
        }
    }).await;
}

#[cfg(windows)]
#[tokio::test]
async fn shell_resolution_uses_refreshed_path_and_explicit_override() {
    let refreshed_shell = tempfile::tempdir().unwrap();
    let explicit_shell = tempfile::tempdir().unwrap();
    for directory in [refreshed_shell.path(), explicit_shell.path()] {
        std::fs::write(directory.join("pwsh.exe"), "fixture").unwrap();
    }
    let mut current: environment::Environment = std::env::vars_os().collect();
    current.retain(|name, _| !name.to_string_lossy().eq_ignore_ascii_case("PATH"));
    current.insert(
        "PATH".into(),
        refreshed_shell.path().as_os_str().to_os_string(),
    );
    environment::TEST_ENVIRONMENT
        .scope(Arc::new(std::sync::Mutex::new(current)), async {
            let options = ShellOptions {
                login: false,
                refresh_environment: true,
            };
            let fresh = build_shell_command_with_options(
                ShellKind::Powershell,
                "echo ready",
                refreshed_shell.path(),
                None,
                options,
            )
            .unwrap();
            assert_eq!(
                fresh.as_std().get_program(),
                refreshed_shell.path().join("pwsh.exe")
            );
            let env = HashMap::from([(
                "Path".to_string(),
                explicit_shell.path().to_string_lossy().to_string(),
            )]);
            let explicit = build_shell_command_with_options(
                ShellKind::Powershell,
                "echo ready",
                explicit_shell.path(),
                Some(&env),
                options,
            )
            .unwrap();
            assert_eq!(
                explicit.as_std().get_program(),
                explicit_shell.path().join("pwsh.exe")
            );
            assert_eq!(
                explicit
                    .as_std()
                    .get_envs()
                    .filter(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case("PATH"))
                    .count(),
                1
            );
        })
        .await;
}
