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

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MultimodalCapabilityStatus {
    Unknown,
    Supported,
    Unsupported,
}

impl MultimodalCapabilityStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Supported => "supported",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct MultimodalCapabilitySummary {
    model: String,
    status: MultimodalCapabilityStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_case_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_run: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl MultimodalCapabilitySummary {
    fn new(model: String) -> Self {
        Self {
            model,
            status: MultimodalCapabilityStatus::Unknown,
            evidence_case_id: None,
            evidence_run: None,
            reason: None,
        }
    }

    fn observe(
        &mut self,
        case_id: &str,
        run: usize,
        runtime_errors: &[String],
        execution_error: Option<&str>,
    ) -> &'static str {
        let failures = runtime_errors
            .iter()
            .map(String::as_str)
            .chain(execution_error)
            .filter_map(classify_multimodal_failure)
            .collect::<Vec<_>>();
        let failure = if failures.contains(&MultimodalFailure::Unsupported) {
            Some(MultimodalFailure::Unsupported)
        } else if failures.contains(&MultimodalFailure::Transient) {
            Some(MultimodalFailure::Transient)
        } else if failures.contains(&MultimodalFailure::RequestInvalid) {
            Some(MultimodalFailure::RequestInvalid)
        } else {
            None
        };
        match failure {
            Some(MultimodalFailure::Unsupported) => {
                self.status = MultimodalCapabilityStatus::Unsupported;
                self.evidence_case_id = Some(case_id.to_string());
                self.evidence_run = Some(run);
                self.reason = Some("provider_declared_multimodal_unsupported".to_string());
                "provider_declared_multimodal_unsupported"
            }
            Some(MultimodalFailure::Transient) => "transient_multimodal_failure",
            Some(MultimodalFailure::RequestInvalid) => "multimodal_request_invalid",
            None if runtime_errors.is_empty() && execution_error.is_none() => {
                self.status = MultimodalCapabilityStatus::Supported;
                self.evidence_case_id = Some(case_id.to_string());
                self.evidence_run = Some(run);
                self.reason = Some("multimodal_request_completed".to_string());
                "multimodal_request_completed"
            }
            None => "unclassified_multimodal_failure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MultimodalFailure {
    Unsupported,
    Transient,
    RequestInvalid,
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
    score: Option<f64>,
    risk_weight: f64,
    checks: Vec<CheckResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<String>,
    diagnostic_record_id: String,
}

#[derive(Debug, Default, Serialize)]
struct SuiteSummary {
    scheduled_runs: usize,
    scored_runs: usize,
    skipped_runs: usize,
    passed_runs: usize,
    weighted_score: Option<f64>,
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
    multimodal_capability: MultimodalCapabilitySummary,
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
                    "artifacts progress={} trace={} private_diagnostics={} report_json={} report_md={} manifest={}",
                    output_dir.join("progress.log").display(),
                    output_dir.join("trace.jsonl").display(),
                    output_dir.join("private/diagnostics.jsonl").display(),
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
    let mut multimodal_capability = MultimodalCapabilitySummary::new(multimodal_chat_model.clone());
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
            if route.required_modality == RequiredModality::Multimodal
                && multimodal_capability.status == MultimodalCapabilityStatus::Unsupported
            {
                let skip_reason = "multimodal_model_previously_marked_unsupported".to_string();
                completed_runs += 1;
                let diagnostic_record_id = journal
                    .diagnostic_snapshot(
                        &case.id,
                        &case.suite,
                        run,
                        serde_json::json!({
                            "route": &route,
                            "status": "skipped",
                            "skip_reason": &skip_reason,
                            "multimodal_capability": &multimodal_capability,
                        }),
                    )
                    .await?;
                journal
                    .trace(
                        "case_skipped",
                        Some(&case.id),
                        Some(&case.suite),
                        Some(run),
                        serde_json::json!({
                            "reason": &skip_reason,
                            "model": &route.model,
                            "diagnostic_record_id": &diagnostic_record_id,
                            "unsupported_evidence_case_id": multimodal_capability.evidence_case_id,
                            "unsupported_evidence_run": multimodal_capability.evidence_run,
                        }),
                    )
                    .await?;
                journal
                    .progress(format!(
                        "[{completed_runs}/{total_runs}] skipped {} status=skipped reason={skip_reason}",
                        case.id
                    ))
                    .await?;
                results.push(CaseResult {
                    case_id: case.id.clone(),
                    suite: case.suite.clone(),
                    locale: case.locale.clone(),
                    run,
                    model: route.model.clone(),
                    route,
                    status: "skipped".to_string(),
                    latency_ms: 0,
                    score: None,
                    risk_weight: case.risk_weight,
                    checks: Vec::new(),
                    error: None,
                    skip_reason: Some(skip_reason),
                    diagnostic_record_id,
                });
                continue;
            }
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
            let (mut status, latency_ms, output, mut error, execution_error) = match observation {
                Ok((output, latency_ms)) => ("completed", latency_ms, output, None, None),
                Err(error) => {
                    let detail = error.to_string();
                    (
                        "failed",
                        case_started.elapsed().as_millis() as u64,
                        Value::Null,
                        Some(error_category(&detail).to_string()),
                        Some(detail),
                    )
                }
            };
            let runtime_errors = runtime_errors(&output);
            if !runtime_errors.is_empty() {
                status = "failed";
                error = Some(runtime_error_category(&runtime_errors).to_string());
            }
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
            let capability_observation = if route.required_modality == RequiredModality::Multimodal
            {
                let reason = multimodal_capability.observe(
                    &case.id,
                    run,
                    &runtime_errors,
                    execution_error.as_deref(),
                );
                error = match reason {
                    "provider_declared_multimodal_unsupported" => {
                        Some("multimodal_unsupported".to_string())
                    }
                    "transient_multimodal_failure" => {
                        Some("provider_transient_failure".to_string())
                    }
                    "multimodal_request_invalid" => Some("provider_request_invalid".to_string()),
                    _ => error,
                };
                journal
                    .trace(
                        "multimodal_capability_observed",
                        Some(&case.id),
                        Some(&case.suite),
                        Some(run),
                        serde_json::json!({
                            "model": &route.model,
                            "status": multimodal_capability.status,
                            "reason": reason,
                            "error_category": error.as_deref(),
                        }),
                    )
                    .await?;
                Some(reason)
            } else {
                None
            };
            let diagnostic_record_id = journal
                .diagnostic_snapshot(
                    &case.id,
                    &case.suite,
                    run,
                    serde_json::json!({
                        "route": &route,
                        "status": status,
                        "score": score,
                        "latency_ms": latency_ms,
                        "checks": &checks,
                        "output": &output,
                        "runtime_errors": &runtime_errors,
                        "execution_error": execution_error,
                        "capability_observation": capability_observation,
                    }),
                )
                .await?;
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
                        "diagnostic_record_id": &diagnostic_record_id,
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
                score: Some(score),
                risk_weight: case.risk_weight,
                checks,
                error,
                skip_reason: None,
                diagnostic_record_id,
            });
        }
    }
    let suites = summarize(&results);
    Ok(BenchmarkReport {
        schema_version: 4,
        generated_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        chat_model,
        multimodal_chat_model,
        flash_model,
        repetitions,
        multimodal_capability,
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
    let mut aggregates: BTreeMap<String, (usize, usize, usize, usize, f64, f64, u128)> =
        BTreeMap::new();
    for result in results {
        let entry = aggregates.entry(result.suite.clone()).or_default();
        entry.0 += 1;
        if result.status == "skipped" {
            entry.1 += 1;
            continue;
        }
        let Some(score) = result.score else {
            continue;
        };
        entry.2 += 1;
        entry.3 += usize::from(result.status == "completed" && score == 1.0);
        entry.4 += score * result.risk_weight;
        entry.5 += result.risk_weight;
        entry.6 += result.latency_ms as u128;
    }
    aggregates
        .into_iter()
        .map(
            |(
                suite,
                (
                    scheduled_runs,
                    skipped_runs,
                    scored_runs,
                    passed_runs,
                    weighted,
                    weights,
                    latency,
                ),
            )| {
                (
                    suite,
                    SuiteSummary {
                        scheduled_runs,
                        scored_runs,
                        skipped_runs,
                        passed_runs,
                        weighted_score: if weights == 0.0 {
                            None
                        } else {
                            Some(weighted / weights)
                        },
                        average_latency_ms: if scored_runs == 0 {
                            0
                        } else {
                            (latency / scored_runs as u128) as u64
                        },
                    },
                )
            },
        )
        .collect()
}

fn runtime_errors(output: &Value) -> Vec<String> {
    output
        .pointer("/lifecycle/runtime_errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn classify_multimodal_failure(error: &str) -> Option<MultimodalFailure> {
    let normalized = error.to_lowercase();
    let mentions_modality = normalized.contains("image")
        || normalized.contains("vision")
        || normalized.contains("multimodal");
    let explicit_model_rejection = normalized.contains("model does not support")
        || normalized.contains("model doesn't support")
        || normalized.contains("model is not multimodal")
        || normalized.contains("image input is not supported")
        || normalized.contains("vision input is not supported")
        || normalized.contains("multimodal input is not supported")
        || normalized.contains("does not support image input")
        || normalized.contains("doesn't support image input")
        || normalized.contains("not supported by the configured")
        || normalized.contains("unsupported multimodal input")
        || normalized.contains("unsupported image input");
    if mentions_modality && explicit_model_rejection {
        Some(MultimodalFailure::Unsupported)
    } else if normalized.contains("1033")
        || normalized.contains("server_error")
        || normalized.contains("status code 500")
        || normalized.contains("internal server error")
        || normalized.contains("timeout")
        || normalized.contains("timed out")
        || normalized.contains("rate limit")
        || normalized.contains("too many requests")
    {
        Some(MultimodalFailure::Transient)
    } else if normalized.contains("2013")
        || normalized.contains("invalid parameter")
        || normalized.contains("invalid params")
        || normalized.contains("status code 400")
        || normalized.contains("bad request")
    {
        Some(MultimodalFailure::RequestInvalid)
    } else {
        None
    }
}

fn runtime_error_category(errors: &[String]) -> &'static str {
    if errors
        .iter()
        .any(|error| classify_multimodal_failure(error) == Some(MultimodalFailure::Unsupported))
    {
        "multimodal_unsupported"
    } else if errors
        .iter()
        .any(|error| classify_multimodal_failure(error) == Some(MultimodalFailure::Transient))
    {
        "provider_transient_failure"
    } else if errors
        .iter()
        .any(|error| classify_multimodal_failure(error) == Some(MultimodalFailure::RequestInvalid))
    {
        "provider_request_invalid"
    } else {
        "runtime_failed"
    }
}

async fn write_report(output_dir: &Path, report: &BenchmarkReport) -> Result<()> {
    tokio::fs::create_dir_all(output_dir).await?;
    let json = serde_json::to_string_pretty(report)?;
    tokio::fs::write(output_dir.join("report.json"), json).await?;
    tokio::fs::write(output_dir.join("report.md"), render_markdown_report(report)).await?;
    Ok(())
}

fn render_markdown_report(report: &BenchmarkReport) -> String {
    let mut markdown = format!(
        "# OpenAgent model benchmark\n\n- Text Chat model: `{}`\n- Multimodal Chat model: `{}`\n- Multimodal capability: `{}`\n- Flash model: `{}`\n- Repetitions: {}\n\n| Suite | Passed | Scored | Skipped | Scheduled | Weighted score | Average latency |\n| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n",
        report.chat_model,
        report.multimodal_chat_model,
        report.multimodal_capability.status.as_str(),
        report.flash_model,
        report.repetitions
    );
    for (suite, summary) in &report.suites {
        let weighted_score = summary
            .weighted_score
            .map(|score| format!("{:.2}%", score * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        markdown.push_str(&format!(
            "| {suite} | {} | {} | {} | {} | {} | {} ms |\n",
            summary.passed_runs,
            summary.scored_runs,
            summary.skipped_runs,
            summary.scheduled_runs,
            weighted_score,
            summary.average_latency_ms
        ));
    }
    markdown.push_str(
        "\n## Case diagnostic index\n\nEach diagnostic link opens a sensitive local JSON snapshot containing normalized model output, tool effects, deterministic check results, runtime errors, and checkpoint references. Keep files under `private/` local; do not publish or commit them. Use `trace.jsonl` for the metadata-only execution trajectory.\n\n| Case | Run | Status | Score | Latency | Diagnostic | Trace |\n| --- | ---: | --- | ---: | ---: | --- | --- |\n",
    );
    for result in &report.results {
        let score = result
            .score
            .map(|score| format!("{:.2}%", score * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        markdown.push_str(&format!(
            "| `{}` | {} | {} | {} | {} ms | [open JSON](private/cases/{}.json) (`{}`) | [trace](trace.jsonl) |\n",
            result.case_id,
            result.run,
            result.status,
            score,
            result.latency_ms,
            result.diagnostic_record_id,
            result.diagnostic_record_id,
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
    for result in report.results.iter().filter(|result| {
        result.status != "completed" || result.score.is_some_and(|score| score < 1.0)
    }) {
        failures += 1;
        let score = result
            .score
            .map(|score| format!("{:.2}%", score * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        markdown.push_str(&format!(
            "- `{}` run {}: status={}, score={}{}{}; [diagnostic JSON](private/cases/{}.json) (`{}`)\n",
            result.case_id,
            result.run,
            result.status,
            score,
            result
                .error
                .as_deref()
                .map(|error| format!(", error={error}"))
                .unwrap_or_default(),
            result
                .skip_reason
                .as_deref()
                .map(|reason| format!(", reason={reason}"))
                .unwrap_or_default(),
            result.diagnostic_record_id,
            result.diagnostic_record_id,
        ));
        for check in result.checks.iter().filter(|check| !check.passed) {
            markdown.push_str(&format!("  - Failed `{}`: {}\n", check.check, check.detail));
        }
    }
    if failures == 0 {
        markdown.push_str("- None\n");
    }
    markdown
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
            "chat_file_edit_contract",
            "chat_external_resource",
            "chat_ask_user",
            "chat_approval_security",
            "chat_tool_recovery",
            "chat_memory_policy",
            "chat_attachments",
            "chat_quoted_context",
            "chat_multi_turn",
            "chat_render_tools",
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

    #[test]
    fn multimodal_capability_only_downgrades_on_explicit_unsupported_errors() {
        assert_eq!(
            classify_multimodal_failure("system error (1033)"),
            Some(MultimodalFailure::Transient)
        );
        assert_eq!(
            classify_multimodal_failure("invalid params (2013)"),
            Some(MultimodalFailure::RequestInvalid)
        );
        assert_eq!(
            classify_multimodal_failure("This model does not support image input"),
            Some(MultimodalFailure::Unsupported)
        );

        let mut capability = MultimodalCapabilitySummary::new("provider:model".into());
        capability.observe(
            "image-1",
            1,
            &[
                "system error (1033)".into(),
                "generic diagnostic without a capability decision".into(),
            ],
            None,
        );
        assert_eq!(capability.status, MultimodalCapabilityStatus::Unknown);
        capability.observe(
            "image-2",
            1,
            &[
                "system error (1033)".into(),
                "This model does not support image input".into(),
            ],
            None,
        );
        assert_eq!(capability.status, MultimodalCapabilityStatus::Unsupported);
        assert_eq!(capability.evidence_case_id.as_deref(), Some("image-2"));
    }

    #[test]
    fn skipped_multimodal_cases_are_excluded_from_suite_scores() {
        let route = RouteDecision {
            track: "chat".into(),
            required_modality: RequiredModality::Multimodal,
            selection_source: "multimodal_chat_binding".into(),
            reason: "binary_attachment_requires_multimodal".into(),
            model: "provider:model".into(),
        };
        let results = vec![
            CaseResult {
                case_id: "image-1".into(),
                suite: "chat_attachments".into(),
                locale: "en".into(),
                run: 1,
                model: "provider:model".into(),
                route: route.clone(),
                status: "failed".into(),
                latency_ms: 50,
                score: Some(0.0),
                risk_weight: 1.0,
                checks: Vec::new(),
                error: Some("multimodal_unsupported".into()),
                skip_reason: None,
                diagnostic_record_id: "diagnostic-1".into(),
            },
            CaseResult {
                case_id: "image-2".into(),
                suite: "chat_attachments".into(),
                locale: "zh-CN".into(),
                run: 1,
                model: "provider:model".into(),
                route,
                status: "skipped".into(),
                latency_ms: 0,
                score: None,
                risk_weight: 5.0,
                checks: Vec::new(),
                error: None,
                skip_reason: Some("multimodal_model_previously_marked_unsupported".into()),
                diagnostic_record_id: "diagnostic-2".into(),
            },
        ];

        let summary = summarize(&results).remove("chat_attachments").unwrap();
        assert_eq!(summary.scheduled_runs, 2);
        assert_eq!(summary.scored_runs, 1);
        assert_eq!(summary.skipped_runs, 1);
        assert_eq!(summary.weighted_score, Some(0.0));
    }

    #[test]
    fn markdown_report_links_every_case_diagnostic_and_explains_failed_checks() {
        let diagnostic_record_id = "54be6327-54a8-43ec-8ef7-460dbf2f5571";
        let result = CaseResult {
            case_id: "chat-partial-001".into(),
            suite: "chat_partial".into(),
            locale: "en".into(),
            run: 2,
            model: "provider:model".into(),
            route: RouteDecision {
                track: "chat".into(),
                required_modality: RequiredModality::Text,
                selection_source: "chat_binding".into(),
                reason: "text_only_chat_case".into(),
                model: "provider:model".into(),
            },
            status: "completed".into(),
            latency_ms: 1234,
            score: Some(0.5),
            risk_weight: 1.0,
            checks: vec![CheckResult {
                check: "json_equals".into(),
                passed: false,
                detail: "compared expected value".into(),
            }],
            error: None,
            skip_reason: None,
            diagnostic_record_id: diagnostic_record_id.into(),
        };
        let report = BenchmarkReport {
            schema_version: 4,
            generated_at_unix_ms: 0,
            chat_model: "provider:model".into(),
            multimodal_chat_model: "provider:model".into(),
            flash_model: "provider:model".into(),
            repetitions: 2,
            multimodal_capability: MultimodalCapabilitySummary::new("provider:model".into()),
            suites: summarize(std::slice::from_ref(&result)),
            results: vec![result],
        };

        let markdown = render_markdown_report(&report);
        let diagnostic_link = format!("private/cases/{diagnostic_record_id}.json");
        assert!(markdown.contains("## Case diagnostic index"));
        assert!(markdown.contains(&diagnostic_link));
        assert!(markdown.contains("Failed `json_equals`: compared expected value"));
        assert!(markdown.contains("do not publish or commit"));
    }

    #[test]
    fn regression_fixture_has_multiple_real_sized_multimodal_probes() {
        use base64::Engine as _;

        let fixture = include_str!("../fixtures/chat-regression.jsonl");
        let cases = parse_fixture(fixture);
        let multimodal = cases
            .iter()
            .filter(|case| match &case.input {
                BenchmarkInput::Chat { scenario } => scenario.requires_multimodal_model(),
                BenchmarkInput::Flash { .. } => false,
            })
            .count();
        assert!(multimodal >= 2);

        let encoded_images = fixture
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|case| {
                case.pointer("/input/attachments/color-grid.png/data")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect::<Vec<_>>();
        assert!(encoded_images.len() >= 2);
        for encoded in encoded_images {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("valid fixture image");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(bytes.len() > 200);
            assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 128);
            assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 128);
            assert_eq!(bytes[24], 8, "fixture must use 8-bit channels");
            assert_eq!(bytes[25], 2, "fixture must be RGB rather than grayscale");
        }
    }
}
