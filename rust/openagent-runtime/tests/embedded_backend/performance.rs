//! Opt-in software load test. Synthetic model usage is not a provider cache benchmark.
use super::*;
use openagent_runtime::checkpoint::{checkpoint_user_authored_texts, AgentMessageTag};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    History,
    Automatic,
    Manual,
    SummaryRetry,
    SummaryFailure,
    MissingUsage,
    ContextLimit,
}

#[derive(Default)]
struct Measurements {
    requests: usize,
    summaries: usize,
    summary_ms: Vec<f64>,
    request_bytes: Vec<usize>,
    input_tokens: u64,
    cached_input_tokens: u64,
    first_preamble: Option<String>,
    common_prefix_bytes: Option<usize>,
    tool_definitions: Option<Value>,
}

#[derive(Clone)]
struct LoadModel {
    scenario: Scenario,
    turn: Arc<AtomicUsize>,
    round: Arc<AtomicUsize>,
    summary_attempt: Arc<AtomicUsize>,
    interval: usize,
    payload_bytes: usize,
    measurements: Arc<Mutex<Measurements>>,
}

fixture_model_backend!(LoadModel);
#[fixture_backend]
impl FixtureBackend for LoadModel {
    async fn completion(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ModelError> {
        let started = Instant::now();
        assert_eq!(model, "load-flash");
        assert_eq!(request.tools[0].name, "submit");
        let attempt = self.summary_attempt.fetch_add(1, Ordering::SeqCst);
        self.measurements.lock().unwrap().summaries += 1;
        // Yield once so summary scheduling is exercised without simulated network latency.
        tokio::task::yield_now().await;
        self.measurements
            .lock()
            .unwrap()
            .summary_ms
            .push(ms(started));
        if self.scenario == Scenario::SummaryFailure
            || (self.scenario == Scenario::SummaryRetry && attempt == 0)
        {
            return Err(ModelError::Provider("synthetic summary failure".into()));
        }
        Ok(FixtureCompletionResponse {
            choice: FixtureContent::one(ModelAssistantContent::ToolCall(ToolCall::from_wire(
                format!("summary-{}-{attempt}", self.turn.load(Ordering::SeqCst)),
                ToolFunction::new(
                    rig::message::ToolName::new("submit").unwrap(),
                    json!({"summary": "Preserve the load-test task and continue with the next numbered turn."}),
                ),
            ))),
            usage: openagent_runtime::model::ModelUsage::new(),
            raw_response: FixtureResponse::without_usage(json!({})),
            message_id: None,
        })
    }

    async fn stream(
        &self,
        model: &str,
        request: ModelRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ModelError> {
        assert_eq!(model, "load-chat");
        let turn = self.turn.load(Ordering::SeqCst);
        let round = self.round.fetch_add(1, Ordering::SeqCst);
        {
            let mut measurements = self.measurements.lock().unwrap();
            measurements.requests += 1;
            measurements
                .request_bytes
                .push(serde_json::to_vec(&request.chat_history).unwrap().len());
            let preamble = request
                .chat_history
                .iter()
                .find_map(|message| match message.as_ref() {
                    rig::completion::Message::System { content } => Some(content.as_str()),
                    _ => None,
                })
                .expect("production system prompt");
            if let Some(first) = &measurements.first_preamble {
                assert_eq!(preamble, first, "the entire system prompt must remain byte-stable across turns, tools, compaction, restore and restart");
                let common = first
                    .bytes()
                    .zip(preamble.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                measurements.common_prefix_bytes = Some(
                    measurements
                        .common_prefix_bytes
                        .unwrap_or(common)
                        .min(common),
                );
            } else {
                measurements.first_preamble = Some(preamble.to_owned());
            }
            let tools = serde_json::to_value(&request.tools).unwrap();
            if let Some(first) = &measurements.tool_definitions {
                assert_eq!(
                    &tools, first,
                    "tool schemas, descriptions and order must remain stable"
                );
            } else {
                measurements.tool_definitions = Some(tools);
            }
        }
        if self.scenario == Scenario::ContextLimit && turn % self.interval == 0 && round == 0 {
            return Err(ModelError::Provider(
                "Context size has been exceeded.".into(),
            ));
        }
        let tool_round = round == 0
            || (self.scenario == Scenario::ContextLimit && round == 1 && turn % self.interval == 0);
        let mut choices = Vec::new();
        if tool_round {
            choices.push(Ok(FixtureStreamChoice::ToolCall(FixtureToolCall {
                id: format!("call-{turn}"),
                internal_call_id: format!("internal-{turn}"),
                call_id: None,
                name: "host_echo".into(),
                arguments: json!({"value": format!("tool-{turn}:{}", payload(turn * 3 + 1, self.payload_bytes))}),
                signature: None,
                additional_params: None,
            })));
        } else {
            // Multiple chunks exercise streaming reduction, not one prebuilt final snapshot.
            for chunk in 0..8 {
                choices.push(Ok(FixtureStreamChoice::Message(format!(
                    "answer-{turn}-{chunk}:{}\n",
                    payload(turn * 3 + 2 + chunk, self.payload_bytes / 8)
                ))));
            }
        }
        let mut usage = openagent_runtime::model::ModelUsage::new();
        if self.scenario != Scenario::MissingUsage {
            let trigger = !tool_round
                && turn % self.interval == 0
                && matches!(
                    self.scenario,
                    Scenario::Automatic | Scenario::SummaryRetry | Scenario::SummaryFailure
                );
            let input = if trigger { 100_000 } else { 2_000 };
            let cached = if turn > 1 { input / 2 } else { 0 };
            usage.input_tokens = Some(input);
            usage.output_tokens = Some(64);
            usage.total_tokens = Some(input + 64);
            // Deliberately synthetic. Verifies normalization/aggregation only.
            usage.cached_input_tokens = Some(cached);
            let mut measurements = self.measurements.lock().unwrap();
            measurements.input_tokens += input;
            measurements.cached_input_tokens += cached;
        }
        choices.push(Ok(FixtureStreamChoice::FinalResponse(
            FixtureResponse::new(json!({}), usage),
        )));
        Ok(FixtureStreamResponse::stream(Box::pin(
            futures::stream::iter(choices),
        )))
    }
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

fn payload(seed: usize, bytes: usize) -> String {
    // Reproducible, varied content avoids benchmarking only highly compressible runs.
    let mut state = (seed as u64).wrapping_add(0x9e3779b97f4a7c15);
    (0..bytes)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'!' + (state % 90) as u8)
        })
        .collect()
}

fn distribution(samples: &[f64]) -> Value {
    assert!(!samples.is_empty());
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let percentile = |p: f64| sorted[((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1)];
    json!({"count": sorted.len(), "min": sorted[0], "p50": percentile(0.5), "p95": percentile(0.95), "p99": percentile(0.99), "max": sorted[sorted.len()-1]})
}

fn directory_bytes(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                directory_bytes(&entry.path())
            } else {
                metadata.len()
            }
        })
        .sum()
}

fn process_resources() -> Value {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Inspect only this test process; never enumerate or stop another app.
        let script = format!("$p=Get-Process -Id {}; @{{rss_bytes=$p.WorkingSet64; process_lifetime_peak_rss_bytes=$p.PeakWorkingSet64; cpu_seconds=$p.TotalProcessorTime.TotalSeconds}} | ConvertTo-Json -Compress", std::process::id());
        return std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(0x08000000)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
            .unwrap_or(Value::Null);
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let kib = |key: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .and_then(|value| value.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
                .map(|value| value * 1024)
        };
        json!({"rss_bytes": kib("VmRSS:"), "process_lifetime_peak_rss_bytes": kib("VmHWM:"), "cpu_seconds": null})
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Value::Null
    }
}

fn load_runtime(
    config: Config,
    backend: LoadModel,
    storage: &Path,
    workspace: &Path,
    calls: Arc<AtomicUsize>,
) -> Arc<OpenAgentRuntime> {
    OpenAgentRuntime::builder(config)
        .model_backend("host-provider", backend)
        .tool_servers(
            RuntimeToolRegistry::new()
                .tool(HostEchoTool {
                    calls: calls.clone(),
                })
                .run(),
            RuntimeToolRegistry::new()
                .tool(HostEchoTool { calls })
                .run(),
        )
        .workspace(workspace.to_string_lossy())
        .sqlite_store(storage)
        .unwrap()
        .build()
        .unwrap()
        .runtime
}

async fn submit(runtime: &Arc<OpenAgentRuntime>, text: String, tip: Option<String>) {
    let expected = if text == "/compact" {
        SubmissionOutcome::ImmediateCommand {
            command: openagent_protocol::AgentCommand::Compact,
            changed: true,
        }
    } else {
        SubmissionOutcome::RunCompleted
    };
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(120),
            runtime.facade().submit_agent_input(AgentInputRequest {
                conv_id: "performance".into(),
                text,
                parent_checkpoint_id: tip,
                branch_id: None,
                attachments: vec![],
                contexts: vec![],
                model_binding: None,
                user_message_id: None,
                assistant_message_id: None,
            })
        )
        .await
        .expect("turn timeout")
        .expect("turn execution"),
        expected
    );
}

async fn check_projection(runtime: &OpenAgentRuntime) {
    let snapshot = runtime
        .state()
        .conversation_snapshots
        .lock()
        .await
        .get("performance")
        .unwrap()
        .clone();
    let histories = runtime.state().conversation_histories.lock().await;
    let expected = checkpoint_agent_messages(&snapshot.messages);
    assert_eq!(
        serde_json::to_value(&histories["performance"]).unwrap(),
        serde_json::to_value(expected).unwrap(),
        "derived history must match the canonical snapshot"
    );
}

async fn scenario(
    scenario: Scenario,
    turns: usize,
    payload_bytes: usize,
    interval: usize,
    fixture_root: &Path,
) -> Value {
    let name = format!("{scenario:?}");
    let process_before = process_resources();
    let storage = fixture_root.join(&name);
    std::fs::create_dir(&storage).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let backend = LoadModel {
        scenario,
        turn: Arc::new(AtomicUsize::new(1)),
        round: Arc::new(AtomicUsize::new(0)),
        summary_attempt: Arc::new(AtomicUsize::new(0)),
        interval,
        payload_bytes,
        measurements: Arc::new(Mutex::new(Measurements::default())),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let mut config = embedded_config();
    config.providers[0].models = vec!["load-chat".into(), "load-flash".into()];
    config.defaults.chat_model.model = "load-chat".into();
    config.defaults.flash_model.model = "load-flash".into();
    config.context_compaction_enabled = scenario != Scenario::History;
    config.context_compaction_threshold = 100_000;
    config.model_retry.retry_count = if scenario == Scenario::SummaryRetry {
        1
    } else {
        0
    };
    config.model_retry.retry_delay_ms = 0;
    let mut runtime = load_runtime(
        config.clone(),
        backend.clone(),
        &storage,
        workspace.path(),
        calls.clone(),
    );
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: "performance".into(),
            title: "Synthetic performance fixture".into(),
            workspace: workspace.path().to_string_lossy().into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .unwrap();
    let mut turn_ms = Vec::new();
    let mut compaction_turn_ms = Vec::new();
    let mut view_ms = Vec::new();
    let mut restore_ms = Vec::new();
    let mut warm_view_ms = Vec::new();
    let mut disk_samples = Vec::new();
    let mut cache_probes = 0;
    let mut restart_ms = Vec::new();
    let mut manual_ms = Vec::new();
    let mut tip = None;
    let mut previous_tip = None;
    let mut expected_users = Vec::new();
    for turn in 1..=turns {
        backend.turn.store(turn, Ordering::SeqCst);
        backend.round.store(0, Ordering::SeqCst);
        backend.summary_attempt.store(0, Ordering::SeqCst);
        let before = backend.measurements.lock().unwrap().summaries;
        let text = format!("load-turn-{turn}:{}", payload(turn * 3, payload_bytes));
        expected_users.push(text.clone());
        let started = Instant::now();
        submit(&runtime, text, tip.clone()).await;
        let elapsed = ms(started);
        turn_ms.push(elapsed);
        if backend.measurements.lock().unwrap().summaries > before {
            compaction_turn_ms.push(elapsed);
        }
        if scenario == Scenario::Manual && turn % interval == 0 {
            let started = Instant::now();
            submit(&runtime, "/compact".into(), None).await;
            manual_ms.push(ms(started));
        }
        let memory = runtime
            .state()
            .conversation_memory
            .lock()
            .await
            .clone()
            .unwrap();
        tip = memory
            .get_active_branch_tip("performance".into())
            .await
            .unwrap();
        assert!(tip.is_some());
        if turn % interval == 0 || turn == turns {
            let started = Instant::now();
            let view = memory
                .get_checkpoint_view("performance".into(), None)
                .await
                .unwrap();
            view_ms.push(ms(started));
            let selected: Vec<_> = view
                .iter()
                .filter(|c| c.data_loaded != Some(false))
                .collect();
            assert_eq!(
                selected.len(),
                1,
                "product view must load exactly one complete snapshot"
            );
            let snapshot = &selected[0].data;
            assert_eq!(
                checkpoint_user_authored_texts(&snapshot.messages),
                expected_users
            );
            let ids: HashSet<_> = snapshot.messages.iter().map(|m| &m.id).collect();
            assert_eq!(
                ids.len(),
                snapshot.messages.len(),
                "message identities remain unique"
            );
            let durable = serde_json::to_string(snapshot).unwrap();
            assert!(durable.contains("answer-1-0:"));
            assert!(durable.contains(&format!("answer-{turn}-7:")));
            assert_eq!(
                calls.load(Ordering::SeqCst),
                turn,
                "tools must never replay during compaction"
            );
            let started = Instant::now();
            let warm = memory
                .get_checkpoint_view("performance".into(), None)
                .await
                .unwrap();
            warm_view_ms.push(ms(started));
            assert_eq!(
                serde_json::to_value(warm).unwrap(),
                serde_json::to_value(&view).unwrap()
            );
            // Switch backwards, then clear both caches and restore the selected tip.
            // This catches stale projections left behind by branch navigation or compaction.
            if let Some(old) = previous_tip.clone() {
                openagent_runtime::commands::restore_agent_history(
                    runtime.state(),
                    "performance".into(),
                    Some(old),
                )
                .await
                .unwrap();
                check_projection(&runtime).await;
            }
            openagent_runtime::commands::restore_agent_history(
                runtime.state(),
                "performance".into(),
                None,
            )
            .await
            .unwrap();
            assert!(!runtime
                .state()
                .conversation_snapshots
                .lock()
                .await
                .contains_key("performance"));
            let started = Instant::now();
            openagent_runtime::commands::restore_agent_history(
                runtime.state(),
                "performance".into(),
                tip.clone(),
            )
            .await
            .unwrap();
            restore_ms.push(ms(started));
            check_projection(&runtime).await;
            cache_probes += 1;
            disk_samples.push(json!({"turn": turn, "bytes": directory_bytes(&storage), "messages": snapshot.messages.len(), "checkpoints": view.len()}));
            previous_tip = tip.clone();
        }
        if turn == turns / 2 {
            drop(memory);
            drop(runtime);
            let started = Instant::now();
            runtime = load_runtime(
                config.clone(),
                backend.clone(),
                &storage,
                workspace.path(),
                calls.clone(),
            );
            openagent_runtime::commands::restore_agent_history(
                runtime.state(),
                "performance".into(),
                tip.clone(),
            )
            .await
            .unwrap();
            restart_ms.push(ms(started));
            check_projection(&runtime).await;
        }
        if turn % interval == 0 {
            println!("load {name}: {turn}/{turns} turns");
        }
    }
    let memory = runtime
        .state()
        .conversation_memory
        .lock()
        .await
        .clone()
        .unwrap();
    let (_, snapshot) = memory.get_checkpoint(tip.unwrap()).await.unwrap().unwrap();
    let boundaries = snapshot
        .messages
        .iter()
        .filter(|m| m.tags.contains(&AgentMessageTag::ContextCompaction))
        .count();
    let expected_boundaries = if matches!(
        scenario,
        Scenario::History | Scenario::SummaryFailure | Scenario::MissingUsage
    ) {
        0
    } else {
        turns / interval
    };
    assert_eq!(
        boundaries, expected_boundaries,
        "the workload must actually exercise its compaction path"
    );
    let process_after = process_resources();
    let persisted_usage = memory
        .get_chat_task_usages("performance".into())
        .await
        .unwrap();
    let persisted_input: u64 = persisted_usage
        .iter()
        .map(|row| row.usage.input_tokens)
        .sum();
    let persisted_cache: u64 = persisted_usage
        .iter()
        .map(|row| row.usage.cached_input_tokens)
        .sum();
    let measurements = backend.measurements.lock().unwrap();
    assert_eq!(
        persisted_input, measurements.input_tokens,
        "cache accounting must not double-count normalized input"
    );
    assert_eq!(
        persisted_cache, measurements.cached_input_tokens,
        "cache reads must survive persistence and Runtime restart"
    );
    let expected_summaries = match scenario {
        Scenario::SummaryRetry => 2 * (turns / interval),
        Scenario::SummaryFailure => turns / interval,
        _ => expected_boundaries,
    };
    assert_eq!(measurements.summaries, expected_summaries);
    assert!(
        measurements.common_prefix_bytes.unwrap()
            == measurements.first_preamble.as_ref().unwrap().len(),
        "stable system prefix must survive turns/compaction/restart"
    );
    json!({"scenario": name, "turns": turns, "messages": snapshot.messages.len(), "tool_calls": calls.load(Ordering::SeqCst), "compaction_boundaries": boundaries,
        "turn_ms": distribution(&turn_ms), "turn_samples_ms": turn_ms,
        "compaction_turn_ms": (!compaction_turn_ms.is_empty()).then(|| distribution(&compaction_turn_ms)),
        "manual_compaction_ms": (!manual_ms.is_empty()).then(|| distribution(&manual_ms)),
        "selected_view_ms": distribution(&view_ms), "warm_selected_view_ms": distribution(&warm_view_ms), "cache_clear_restore_ms": distribution(&restore_ms), "restart_restore_ms": distribution(&restart_ms),
        "cache_consistency_probes": cache_probes, "storage_samples": disk_samples,
        "model": {"kind": "synthetic", "requests": measurements.requests, "summary_attempts": measurements.summaries, "summary_backend_ms": measurements.summary_ms, "request_history_bytes": measurements.request_bytes,
            "stable_preamble_prefix_bytes": measurements.common_prefix_bytes, "synthetic_input_tokens": measurements.input_tokens, "synthetic_cached_input_tokens": measurements.cached_input_tokens,
            "persisted_input_tokens": persisted_input, "persisted_cached_input_tokens": persisted_cache},
        "process_before": process_before, "process_after": process_after,
        "database_path": memory.db_path})
}

#[tokio::test]
async fn cache_boundaries_survive_all_conversation_lifecycles() {
    // A small correctness matrix runs normally; the ignored load test retains its
    // configurable duration and artifact reporting. No provider hit rate is inferred.
    let root = tempfile::tempdir().unwrap();
    for workload in [
        Scenario::History,
        Scenario::Automatic,
        Scenario::Manual,
        Scenario::SummaryRetry,
        Scenario::SummaryFailure,
        Scenario::MissingUsage,
        Scenario::ContextLimit,
    ] {
        scenario(workload, 4, 128, 2, root.path()).await;
    }
}

#[tokio::test]
#[ignore = "opt-in long conversation performance matrix; no live provider calls"]
async fn conversation_performance_matrix() {
    let turns = std::env::var("OPENAGENT_PERF_TURNS")
        .unwrap_or_else(|_| "200".into())
        .parse::<usize>()
        .unwrap();
    let payload = std::env::var("OPENAGENT_PERF_PAYLOAD_BYTES")
        .unwrap_or_else(|_| "1024".into())
        .parse::<usize>()
        .unwrap();
    let interval = std::env::var("OPENAGENT_PERF_COMPACT_EVERY")
        .unwrap_or_else(|_| "10".into())
        .parse::<usize>()
        .unwrap();
    assert!((4..=10_000).contains(&turns));
    assert!((128..=65_536).contains(&payload));
    assert!((2..=turns).contains(&interval));
    let root = std::env::var_os("OPENAGENT_PERF_OUTPUT")
        .map(std::path::PathBuf::from)
        .expect("explicit isolated performance output directory");
    std::fs::create_dir_all(&root).unwrap();
    let mut report = json!({"schema_version": 1, "status": "running", "turns_per_scenario": turns, "payload_bytes": payload, "compact_every": interval, "model": "synthetic; no provider latency or actual prompt cache hits", "scenarios": []});
    let started = Instant::now();
    for workload in [
        Scenario::History,
        Scenario::Automatic,
        Scenario::Manual,
        Scenario::SummaryRetry,
        Scenario::SummaryFailure,
        Scenario::MissingUsage,
        Scenario::ContextLimit,
    ] {
        report["scenarios"]
            .as_array_mut()
            .unwrap()
            .push(scenario(workload, turns, payload, interval, &root).await);
        std::fs::write(
            root.join("runtime.json"),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
    }
    report["status"] = json!("passed");
    report["elapsed_ms"] = json!(ms(started));
    std::fs::write(
        root.join("runtime.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!(
        "Performance report: {}",
        root.join("runtime.json").display()
    );
}
