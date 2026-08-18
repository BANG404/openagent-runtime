use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
mod artifacts;
mod chat;
use artifacts::{write_manifest, RunJournal};
use chat::ChatScenario;
use openagent_runtime::benchmark::FlashBenchmarkTask;
use openagent_runtime::config::{normalize_config, Config, DefaultModelBinding};
use openagent_runtime::OpenAgentRuntime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(about = "Run isolated OpenAgent Flash and Chat model benchmarks")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Parse fixtures and verify IDs, checks, and task shapes without a model call.
    Validate {
        #[arg(long, required = true)]
        cases: Vec<PathBuf>,
    },
    /// Execute fixtures through the canonical runtime and write JSON/Markdown reports.
    Run {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, required = true)]
        cases: Vec<PathBuf>,
        #[arg(long)]
        output_dir: PathBuf,
        #[arg(long, default_value_t = 1)]
        repetitions: usize,
        /// Model used for text-only Chat cases and as the explicit shared fallback.
        #[arg(long, value_name = "PROVIDER_ID:MODEL")]
        chat_model: Option<String>,
        /// Model used automatically for Chat cases with binary/image attachments.
        #[arg(long, value_name = "PROVIDER_ID:MODEL")]
        multimodal_chat_model: Option<String>,
        #[arg(long, value_name = "PROVIDER_ID:MODEL")]
        flash_model: Option<String>,
        /// Retain configured retry counts and fallback queues instead of isolating one model.
        #[arg(long)]
        use_fallbacks: bool,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct BenchmarkCase {
    id: String,
    suite: String,
    #[serde(default = "default_locale")]
    locale: String,
    #[serde(default = "default_weight")]
    risk_weight: f64,
    input: BenchmarkInput,
    checks: Vec<Check>,
}

fn default_locale() -> String {
    "en".to_string()
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BenchmarkInput {
    Flash {
        #[serde(flatten)]
        task: FlashBenchmarkTask,
    },
    Chat {
        #[serde(flatten)]
        scenario: ChatScenario,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Check {
    JsonEquals { path: String, value: Value },
    JsonContains { path: String, value: String },
    JsonArrayLen { path: String, len: usize },
    JsonArrayContains { path: String, value: Value },
    JsonNumberGte { path: String, min: f64 },
    ArrayUnique { path: String },
    MaxChars { path: String, max: usize },
}

#[derive(Debug, Serialize)]
struct CheckResult {
    check: String,
    passed: bool,
    detail: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RequiredModality {
    Text,
    Multimodal,
}

impl RequiredModality {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Multimodal => "multimodal",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RouteDecision {
    track: String,
    required_modality: RequiredModality,
    selection_source: String,
    reason: String,
    model: String,
}

#[derive(Debug, Clone)]
struct ModelRouting {
    chat: DefaultModelBinding,
    multimodal_chat: Option<DefaultModelBinding>,
    flash: DefaultModelBinding,
}

#[derive(Debug, Serialize)]
struct CaseResult {
    case_id: String,
    suite: String,
    locale: String,
    run: usize,
    model: String,
    route: RouteDecision,
    status: String,
    latency_ms: u64,
    score: f64,
    risk_weight: f64,
    checks: Vec<CheckResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct SuiteSummary {
    runs: usize,
    passed_runs: usize,
    weighted_score: f64,
    average_latency_ms: u64,
}

#[derive(Debug, Serialize)]
struct BenchmarkReport {
    schema_version: u32,
    generated_at_unix_ms: u128,
    chat_model: String,
    multimodal_chat_model: String,
    flash_model: String,
    repetitions: usize,
    suites: BTreeMap<String, SuiteSummary>,
    results: Vec<CaseResult>,
}

const BENCHMARK_THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() -> Result<()> {
    std::thread::Builder::new()
        .name("openagent-benchmark".to_string())
        .stack_size(BENCHMARK_THREAD_STACK_SIZE)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("failed to build benchmark Tokio runtime")?
                .block_on(run_cli())
        })
        .context("failed to start benchmark thread")?
        .join()
        .map_err(|_| anyhow::anyhow!("benchmark thread panicked"))?
}

async fn run_cli() -> Result<()> {
    match Cli::parse().command {
        Command::Validate { cases } => {
            let cases = load_cases(&cases).await?;
            validate_cases(&cases)?;
            let suites = cases
                .iter()
                .map(|case| case.suite.as_str())
                .collect::<BTreeSet<_>>();
            println!(
                "Validated {} benchmark cases across {} suites",
                cases.len(),
                suites.len()
            );
        }
        Command::Run {
            config,
            cases,
            output_dir,
            repetitions,
            chat_model,
            multimodal_chat_model,
            flash_model,
            use_fallbacks,
        } => {
            if repetitions == 0 {
                bail!("--repetitions must be at least 1");
            }
            let cases = load_cases(&cases).await?;
            validate_cases(&cases)?;
            let mut config = load_config(&config).await?;
            if let Some(binding) = chat_model.as_deref() {
                config.defaults.chat_model = parse_binding(binding)?;
            }
            if let Some(binding) = flash_model.as_deref() {
                config.defaults.flash_model = parse_binding(binding)?;
            }
            let multimodal_chat_model = multimodal_chat_model
                .as_deref()
                .map(parse_binding)
                .transpose()?;
            if !use_fallbacks {
                config.model_retry.retry_count = 0;
                config.model_retry.chat_queue.clear();
                config.model_retry.flash_queue.clear();
            }
            let routing = ModelRouting {
                chat: config.defaults.chat_model.clone(),
                multimodal_chat: multimodal_chat_model,
                flash: config.defaults.flash_model.clone(),
            };
            let mut journal = RunJournal::create(&output_dir).await?;
            journal
                .progress(format!(
                    "run={} cases={} repetitions={} output={}",
                    journal.run_id(),
                    cases.len(),
                    repetitions,
                    output_dir.display()
                ))
                .await?;
            journal
                .progress(format!(
                    "artifacts progress={} trace={} report_json={} report_md={} manifest={}",
                    output_dir.join("progress.log").display(),
                    output_dir.join("trace.jsonl").display(),
                    output_dir.join("report.json").display(),
                    output_dir.join("report.md").display(),
                    output_dir.join("manifest.json").display()
                ))
                .await?;
            journal
                .trace(
                    "run_started",
                    None,
                    None,
                    None,
                    serde_json::json!({
                        "case_count": cases.len(),
                        "repetitions": repetitions,
                        "fallbacks_enabled": use_fallbacks,
                        "chat_model": binding_label(&routing.chat),
                        "multimodal_chat_model": routing.multimodal_chat.as_ref().map(binding_label),
                        "flash_model": binding_label(&routing.flash),
                    }),
                )
                .await?;
            let report = run_benchmark(config, routing, cases, repetitions, &mut journal).await?;
            write_report(&output_dir, &report).await?;
            journal
                .trace(
                    "reports_saved",
                    None,
                    None,
                    None,
                    serde_json::json!({"report_json": "report.json", "report_markdown": "report.md"}),
                )
                .await?;
            journal
                .progress(format!(
                    "completed results={} status=reports_saved",
                    report.results.len()
                ))
                .await?;
            journal.flush().await?;
            let manifest_path = write_manifest(&output_dir, journal.run_id()).await?;
            println!(
                "Wrote {} results and artifact manifest to {}",
                report.results.len(),
                manifest_path.display()
            );
        }
    }
    Ok(())
}

async fn load_cases(paths: &[PathBuf]) -> Result<Vec<BenchmarkCase>> {
    let mut cases = Vec::new();
    for path in paths {
        let content = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("failed to read {}", path.display()))?;
        for (index, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            cases.push(serde_json::from_str(line).with_context(|| {
                format!("invalid JSONL case at {}:{}", path.display(), index + 1)
            })?);
        }
    }
    Ok(cases)
}

fn validate_cases(cases: &[BenchmarkCase]) -> Result<()> {
    if cases.is_empty() {
        bail!("benchmark dataset contains no cases");
    }
    let mut ids = BTreeSet::new();
    for case in cases {
        if case.id.trim().is_empty() || case.suite.trim().is_empty() {
            bail!("benchmark case IDs and suites must not be empty");
        }
        if !ids.insert(case.id.as_str()) {
            bail!("duplicate benchmark case id: {}", case.id);
        }
        if !case.risk_weight.is_finite() || case.risk_weight <= 0.0 {
            bail!("case {} has invalid risk_weight", case.id);
        }
        if case.checks.is_empty() {
            bail!("case {} has no deterministic checks", case.id);
        }
        if let BenchmarkInput::Chat { scenario } = &case.input {
            scenario
                .validate()
                .with_context(|| format!("invalid chat case {}", case.id))?;
        }
    }
    Ok(())
}

async fn load_config(path: &Path) -> Result<Config> {
    let content = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("failed to read config from {}", path.display()))?;
    let mut config: Config = toml::from_str(&content)
        .with_context(|| format!("invalid OpenAgent config at {}", path.display()))?;
    normalize_config(&mut config);
    Ok(config)
}

fn parse_binding(value: &str) -> Result<DefaultModelBinding> {
    let Some((provider_id, model)) = value.split_once(':') else {
        bail!("model binding must use PROVIDER_ID:MODEL");
    };
    if provider_id.trim().is_empty() || model.trim().is_empty() {
        bail!("model binding provider and model must not be empty");
    }
    Ok(DefaultModelBinding {
        provider_id: provider_id.trim().to_string(),
        model: model.trim().to_string(),
    })
}

async fn run_benchmark(
    base_config: Config,
    routing: ModelRouting,
    cases: Vec<BenchmarkCase>,
    repetitions: usize,
    journal: &mut RunJournal,
) -> Result<BenchmarkReport> {
    let chat_model = binding_label(&routing.chat);
    let multimodal_chat_model =
        binding_label(routing.multimodal_chat.as_ref().unwrap_or(&routing.chat));
    let flash_model = binding_label(&routing.flash);
    let mut results = Vec::new();
    let total_runs = cases.len() * repetitions;
    let mut completed_runs = 0usize;
    for case in cases {
        for run in 1..=repetitions {
            let ordinal = completed_runs + 1;
            let (route, selected_binding) = select_route(&case, &routing);
            journal
                .progress(format!(
                    "[{ordinal}/{total_runs}] running {} ({}) run {run}",
                    case.id, case.suite
                ))
                .await?;
            journal
                .trace(
                    "route_selected",
                    Some(&case.id),
                    Some(&case.suite),
                    Some(run),
                    serde_json::to_value(&route)?,
                )
                .await?;
            journal
                .trace(
                    "case_execution_started",
                    Some(&case.id),
                    Some(&case.suite),
                    Some(run),
                    serde_json::json!({
                        "ordinal": ordinal,
                        "total_runs": total_runs,
                        "selected_model": route.model,
                    }),
                )
                .await?;
            let case_started = Instant::now();
            let (trace_sender, mut trace_receiver) = tokio::sync::mpsc::unbounded_channel();
            let execution = execute_case(&base_config, &case, &selected_binding, trace_sender);
            tokio::pin!(execution);
            let mut last_runtime_stage = None;
            let observation = loop {
                tokio::select! {
                    step = trace_receiver.recv() => {
                        match step {
                            Some(step) => {
                                last_runtime_stage = Some(step.event);
                                persist_runtime_trace(journal, &case, run, ordinal, total_runs, step).await?;
                            }
                            None => break (&mut execution).await,
                        }
                    }
                    observation = &mut execution => break observation,
                }
            };
            while let Ok(step) = trace_receiver.try_recv() {
                last_runtime_stage = Some(step.event);
                persist_runtime_trace(journal, &case, run, ordinal, total_runs, step).await?;
            }
            let (status, latency_ms, output, error) = match observation {
                Ok((output, latency_ms)) => ("completed", latency_ms, output, None),
                Err(error) => (
                    "failed",
                    case_started.elapsed().as_millis() as u64,
                    Value::Null,
                    Some(error_category(&error.to_string()).to_string()),
                ),
            };
            let checks = case
                .checks
                .iter()
                .map(|check| evaluate_check(check, &output))
                .collect::<Vec<_>>();
            let score = if checks.is_empty() {
                0.0
            } else {
                checks.iter().filter(|check| check.passed).count() as f64 / checks.len() as f64
            };
            completed_runs += 1;
            journal
                .trace(
                    "case_finished",
                    Some(&case.id),
                    Some(&case.suite),
                    Some(run),
                    serde_json::json!({
                        "status": status,
                        "score": score,
                        "latency_ms": latency_ms,
                        "error_category": error.as_deref(),
                        "last_runtime_stage": last_runtime_stage,
                        "checks": &checks,
                    }),
                )
                .await?;
            journal.progress(format!(
                "[{completed_runs}/{total_runs}] finished {} status={status} score={:.0}% latency={}ms{}",
                case.id,
                score * 100.0,
                latency_ms,
                error
                    .as_deref()
                    .map(|category| format!(" error={category}"))
                    .unwrap_or_default()
            )).await?;
            results.push(CaseResult {
                case_id: case.id.clone(),
                suite: case.suite.clone(),
                locale: case.locale.clone(),
                run,
                model: route.model.clone(),
                route,
                status: status.to_string(),
                latency_ms,
                score,
                risk_weight: case.risk_weight,
                checks,
                error,
            });
        }
    }
    let suites = summarize(&results);
    Ok(BenchmarkReport {
        schema_version: 3,
        generated_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        chat_model,
        multimodal_chat_model,
        flash_model,
        repetitions,
        suites,
        results,
    })
}

async fn persist_runtime_trace(
    journal: &mut RunJournal,
    case: &BenchmarkCase,
    run: usize,
    ordinal: usize,
    total_runs: usize,
    step: chat::RuntimeTraceStep,
) -> Result<()> {
    let progress_stage = matches!(
        step.event,
        "chat_runtime_built"
            | "turn_started"
            | "submission_started"
            | "submission_finished"
            | "cancellation_requested"
            | "interrupt_resumed"
            | "turn_finished"
            | "chat_observation_saved"
    );
    if progress_stage {
        journal
            .progress(format!(
                "[{ordinal}/{total_runs}] {} stage={}{}",
                case.id,
                step.event,
                step.turn
                    .map(|turn| format!(" turn={turn}"))
                    .unwrap_or_default()
            ))
            .await?;
    }
    journal
        .trace(
            "runtime_trajectory",
            Some(&case.id),
            Some(&case.suite),
            Some(run),
            serde_json::json!({
                "runtime_elapsed_ms": step.elapsed_ms,
                "stage": step.event,
                "turn": step.turn,
                "details": step.fields,
            }),
        )
        .await
}

fn select_route(
    case: &BenchmarkCase,
    routing: &ModelRouting,
) -> (RouteDecision, DefaultModelBinding) {
    match &case.input {
        BenchmarkInput::Flash { .. } => (
            RouteDecision {
                track: "flash".to_string(),
                required_modality: RequiredModality::Text,
                selection_source: "flash_binding".to_string(),
                reason: "flash_structured_task".to_string(),
                model: binding_label(&routing.flash),
            },
            routing.flash.clone(),
        ),
        BenchmarkInput::Chat { scenario } if scenario.requires_multimodal_model() => {
            let (binding, source, reason) = match &routing.multimodal_chat {
                Some(binding) => (
                    binding,
                    "multimodal_chat_binding",
                    "binary_attachment_requires_multimodal",
                ),
                None => (
                    &routing.chat,
                    "shared_chat_binding",
                    "binary_attachment_uses_shared_chat_model",
                ),
            };
            (
                RouteDecision {
                    track: "chat".to_string(),
                    required_modality: RequiredModality::Multimodal,
                    selection_source: source.to_string(),
                    reason: reason.to_string(),
                    model: binding_label(binding),
                },
                binding.clone(),
            )
        }
        BenchmarkInput::Chat { .. } => (
            RouteDecision {
                track: "chat".to_string(),
                required_modality: RequiredModality::Text,
                selection_source: "chat_binding".to_string(),
                reason: "text_only_chat_case".to_string(),
                model: binding_label(&routing.chat),
            },
            routing.chat.clone(),
        ),
    }
}

async fn execute_case(
    base_config: &Config,
    case: &BenchmarkCase,
    selected_binding: &DefaultModelBinding,
    runtime_trace: tokio::sync::mpsc::UnboundedSender<chat::RuntimeTraceStep>,
) -> Result<(Value, u64)> {
    let mut config = base_config.clone();
    config.language = if case.locale.starts_with("en") {
        "en".to_string()
    } else {
        "zh".to_string()
    };
    match &case.input {
        BenchmarkInput::Flash { task } => {
            config.defaults.flash_model = selected_binding.clone();
            let runtime = OpenAgentRuntime::builder(config)
                .build()
                .context("failed to build Flash benchmark runtime")?
                .runtime;
            let observation = runtime
                .run_flash_benchmark(task.clone())
                .await
                .map_err(anyhow::Error::msg)?;
            Ok((observation.output, observation.latency_ms))
        }
        BenchmarkInput::Chat { scenario } => {
            config.defaults.chat_model = selected_binding.clone();
            chat::run_chat_case(config, scenario, &runtime_trace).await
        }
    }
}

fn evaluate_check(check: &Check, output: &Value) -> CheckResult {
    let (passed, detail) = match check {
        Check::JsonEquals { path, value } => match output.pointer(path) {
            Some(actual) => (actual == value, "compared expected value".to_string()),
            None => (false, format!("missing JSON pointer {path}")),
        },
        Check::JsonContains { path, value } => match output.pointer(path).and_then(Value::as_str) {
            Some(actual) => (
                actual.to_lowercase().contains(&value.to_lowercase()),
                format!("expected text containing {value:?}"),
            ),
            None => (false, format!("{path} is missing or not a string")),
        },
        Check::JsonArrayLen { path, len } => match output.pointer(path).and_then(Value::as_array) {
            Some(actual) => (
                actual.len() == *len,
                format!("expected length {len}, observed {}", actual.len()),
            ),
            None => (false, format!("{path} is missing or not an array")),
        },
        Check::JsonArrayContains { path, value } => {
            match output.pointer(path).and_then(Value::as_array) {
                Some(actual) => (
                    actual.contains(value),
                    format!("expected array item {value}"),
                ),
                None => (false, format!("{path} is missing or not an array")),
            }
        }
        Check::JsonNumberGte { path, min } => match output.pointer(path).and_then(Value::as_f64) {
            Some(actual) => (
                actual >= *min,
                format!("expected at least {min}, observed {actual}"),
            ),
            None => (false, format!("{path} is missing or not a number")),
        },
        Check::ArrayUnique { path } => match output.pointer(path).and_then(Value::as_array) {
            Some(actual) => {
                let unique = actual.iter().map(Value::to_string).collect::<BTreeSet<_>>();
                (
                    unique.len() == actual.len(),
                    format!("{} unique values out of {}", unique.len(), actual.len()),
                )
            }
            None => (false, format!("{path} is missing or not an array")),
        },
        Check::MaxChars { path, max } => match output.pointer(path).and_then(Value::as_str) {
            Some(actual) => (
                actual.chars().count() <= *max,
                format!(
                    "expected at most {max} chars, observed {}",
                    actual.chars().count()
                ),
            ),
            None => (false, format!("{path} is missing or not a string")),
        },
    };
    CheckResult {
        check: check_name(check).to_string(),
        passed,
        detail,
    }
}

fn check_name(check: &Check) -> &'static str {
    match check {
        Check::JsonEquals { .. } => "json_equals",
        Check::JsonContains { .. } => "json_contains",
        Check::JsonArrayLen { .. } => "json_array_len",
        Check::JsonArrayContains { .. } => "json_array_contains",
        Check::JsonNumberGte { .. } => "json_number_gte",
        Check::ArrayUnique { .. } => "array_unique",
        Check::MaxChars { .. } => "max_chars",
    }
}

fn summarize(results: &[CaseResult]) -> BTreeMap<String, SuiteSummary> {
    let mut aggregates: BTreeMap<String, (usize, usize, f64, f64, u128, usize)> = BTreeMap::new();
    for result in results {
        let entry = aggregates.entry(result.suite.clone()).or_default();
        entry.0 += 1;
        entry.1 += usize::from(result.status == "completed" && result.score == 1.0);
        entry.2 += result.score * result.risk_weight;
        entry.3 += result.risk_weight;
        if result.status == "completed" {
            entry.4 += result.latency_ms as u128;
            entry.5 += 1;
        }
    }
    aggregates
        .into_iter()
        .map(
            |(suite, (runs, passed_runs, weighted, weights, latency, timed_runs))| {
                (
                    suite,
                    SuiteSummary {
                        runs,
                        passed_runs,
                        weighted_score: if weights == 0.0 {
                            0.0
                        } else {
                            weighted / weights
                        },
                        average_latency_ms: if timed_runs == 0 {
                            0
                        } else {
                            (latency / timed_runs as u128) as u64
                        },
                    },
                )
            },
        )
        .collect()
}

async fn write_report(output_dir: &Path, report: &BenchmarkReport) -> Result<()> {
    tokio::fs::create_dir_all(output_dir).await?;
    let json = serde_json::to_string_pretty(report)?;
    tokio::fs::write(output_dir.join("report.json"), json).await?;
    let mut markdown = format!(
        "# OpenAgent model benchmark\n\n- Text Chat model: `{}`\n- Multimodal Chat model: `{}`\n- Flash model: `{}`\n- Repetitions: {}\n\n| Suite | Passed | Runs | Weighted score | Average latency |\n| --- | ---: | ---: | ---: | ---: |\n",
        report.chat_model,
        report.multimodal_chat_model,
        report.flash_model,
        report.repetitions
    );
    for (suite, summary) in &report.suites {
        markdown.push_str(&format!(
            "| {suite} | {} | {} | {:.2}% | {} ms |\n",
            summary.passed_runs,
            summary.runs,
            summary.weighted_score * 100.0,
            summary.average_latency_ms
        ));
    }
    markdown.push_str("\n## Routing decisions\n\n| Case | Run | Track | Required modality | Selection | Model | Reason |\n| --- | ---: | --- | --- | --- | --- | --- |\n");
    for result in &report.results {
        markdown.push_str(&format!(
            "| `{}` | {} | {} | {} | {} | `{}` | {} |\n",
            result.case_id,
            result.run,
            result.route.track,
            result.route.required_modality.as_str(),
            result.route.selection_source,
            result.route.model,
            result.route.reason,
        ));
    }
    markdown.push_str("\n## Failed or partial runs\n\n");
    let mut failures = 0;
    for result in report
        .results
        .iter()
        .filter(|result| result.status != "completed" || result.score < 1.0)
    {
        failures += 1;
        markdown.push_str(&format!(
            "- `{}` run {}: status={}, score={:.2}%{}\n",
            result.case_id,
            result.run,
            result.status,
            result.score * 100.0,
            result
                .error
                .as_deref()
                .map(|error| format!(", error={error}"))
                .unwrap_or_default()
        ));
    }
    if failures == 0 {
        markdown.push_str("- None\n");
    }
    tokio::fs::write(output_dir.join("report.md"), markdown).await?;
    Ok(())
}

fn binding_label(binding: &DefaultModelBinding) -> String {
    format!("{}:{}", binding.provider_id, binding.model)
}

fn error_category(error: &str) -> &'static str {
    let normalized = error.to_lowercase();
    if normalized.contains("api key") || normalized.contains("credentials") {
        "credentials_unavailable"
    } else if normalized.contains("timeout") || normalized.contains("timed out") {
        "timeout"
    } else if normalized.contains("valid submit_") || normalized.contains("structured tool") {
        "invalid_structured_output"
    } else if normalized.contains("provider") || normalized.contains("model") {
        "model_request_failed"
    } else if normalized.contains("runtime") || normalized.contains("checkpoint") {
        "runtime_failed"
    } else {
        "execution_failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_fixture(contents: &str) -> Vec<BenchmarkCase> {
        contents
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .map(|line| serde_json::from_str::<BenchmarkCase>(line).expect("fixture case"))
            .collect()
    }

    #[test]
    fn smoke_fixtures_parse_and_validate() {
        let cases = parse_fixture(include_str!("../fixtures/smoke.jsonl"));
        validate_cases(&cases).expect("valid fixtures");
        assert!(cases
            .iter()
            .any(|case| matches!(case.input, BenchmarkInput::Flash { .. })));
        assert!(cases
            .iter()
            .any(|case| matches!(case.input, BenchmarkInput::Chat { .. })));
    }

    #[test]
    fn regression_fixtures_preserve_the_complete_chat_matrix() {
        let mut cases = parse_fixture(include_str!("../fixtures/smoke.jsonl"));
        cases.extend(parse_fixture(include_str!(
            "../fixtures/chat-regression.jsonl"
        )));
        validate_cases(&cases).expect("valid combined fixtures");
        let suites = cases
            .iter()
            .map(|case| case.suite.as_str())
            .collect::<BTreeSet<_>>();
        for required in [
            "chat_instruction_following",
            "chat_multilingual",
            "chat_repository_understanding",
            "chat_single_tool",
            "chat_multi_step_tools",
            "chat_file_modification",
            "chat_external_resource",
            "chat_ask_user",
            "chat_approval_security",
            "chat_tool_recovery",
            "chat_context_compaction",
            "chat_memory_policy",
            "chat_attachments",
            "chat_quoted_context",
            "chat_conversation_lifecycle",
            "chat_goal_mode",
            "chat_graph_mode",
        ] {
            assert!(
                suites.contains(required),
                "missing required suite {required}"
            );
        }
    }

    #[test]
    fn deterministic_checks_score_structured_and_chat_outputs() {
        let output = serde_json::json!({
            "title": "Fix retry handling",
            "suggestions": ["one", "two", "three"]
        });
        assert!(
            evaluate_check(
                &Check::JsonContains {
                    path: "/title".into(),
                    value: "retry".into()
                },
                &output
            )
            .passed
        );
        assert!(
            evaluate_check(
                &Check::JsonNumberGte {
                    path: "/suggestions/length".into(),
                    min: 1.0
                },
                &serde_json::json!({ "suggestions": { "length": 3 } })
            )
            .passed
        );
        assert!(
            evaluate_check(
                &Check::JsonArrayLen {
                    path: "/suggestions".into(),
                    len: 3
                },
                &output
            )
            .passed
        );
        assert!(
            evaluate_check(
                &Check::ArrayUnique {
                    path: "/suggestions".into()
                },
                &output
            )
            .passed
        );
    }

    #[test]
    fn model_binding_requires_provider_and_model() {
        assert_eq!(
            binding_label(&parse_binding("provider:model").unwrap()),
            "provider:model"
        );
        assert!(parse_binding("model-only").is_err());
        assert!(parse_binding(":model").is_err());
    }

    #[test]
    fn routes_binary_attachments_to_the_multimodal_binding() {
        let cases = parse_fixture(include_str!("../fixtures/chat-regression.jsonl"));
        let image = cases
            .iter()
            .find(|case| case.id == "chat-image-attachment-en-001")
            .expect("image fixture");
        let text = cases
            .iter()
            .find(|case| case.id == "chat-text-attachment-en-001")
            .expect("text fixture");
        let routing = ModelRouting {
            chat: parse_binding("provider:text-model").unwrap(),
            multimodal_chat: Some(parse_binding("provider:vision-model").unwrap()),
            flash: parse_binding("provider:flash-model").unwrap(),
        };

        let (image_route, _) = select_route(image, &routing);
        assert_eq!(image_route.required_modality, RequiredModality::Multimodal);
        assert_eq!(image_route.model, "provider:vision-model");
        assert_eq!(image_route.selection_source, "multimodal_chat_binding");

        let (text_route, _) = select_route(text, &routing);
        assert_eq!(text_route.required_modality, RequiredModality::Text);
        assert_eq!(text_route.model, "provider:text-model");
        assert_eq!(text_route.selection_source, "chat_binding");
    }

    #[test]
    fn records_when_multimodal_cases_share_the_text_chat_binding() {
        let cases = parse_fixture(include_str!("../fixtures/chat-regression.jsonl"));
        let image = cases
            .iter()
            .find(|case| case.id == "chat-image-attachment-en-001")
            .expect("image fixture");
        let routing = ModelRouting {
            chat: parse_binding("provider:shared-model").unwrap(),
            multimodal_chat: None,
            flash: parse_binding("provider:flash-model").unwrap(),
        };

        let (route, _) = select_route(image, &routing);
        assert_eq!(route.model, "provider:shared-model");
        assert_eq!(route.selection_source, "shared_chat_binding");
        assert_eq!(route.reason, "binary_attachment_uses_shared_chat_model");
    }
}
