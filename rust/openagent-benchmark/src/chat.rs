use anyhow::{bail, Context, Result};
use base64::Engine;
use openagent_runtime::checkpoint::{
    CheckpointMetadataFields, SerializableContent, CONTEXT_COMPACTION_MARKER,
};
use openagent_runtime::config::{ApprovalMode, Config};
use openagent_runtime::{
    AgentInputRequest, CreateConversationRequest, ResumeInterruptRequest, RuntimeEventReceiver,
    RuntimeTool, RuntimeToolContext, RuntimeToolRegistry, SubmissionOutcome, UserMessageContext,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc::UnboundedSender, Mutex};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ChatScenario {
    pub turns: Vec<ChatTurn>,
    #[serde(default)]
    tool_profile: ToolProfile,
    #[serde(default)]
    facts: BTreeMap<String, String>,
    #[serde(default)]
    resources: BTreeMap<String, String>,
    #[serde(default)]
    memories: BTreeMap<String, String>,
    #[serde(default)]
    seed_files: BTreeMap<String, String>,
    #[serde(default)]
    attachments: BTreeMap<String, AttachmentFixture>,
    #[serde(default)]
    unstable_failures: BTreeMap<String, usize>,
    #[serde(default)]
    approval_mode: Option<ApprovalMode>,
    #[serde(default)]
    context_compaction: Option<CompactionFixture>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ChatTurn {
    text: String,
    #[serde(default)]
    quote: Option<String>,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    interrupt_responses: Vec<Value>,
    #[serde(default)]
    fork_from_previous: bool,
    #[serde(default)]
    cancel_after_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ToolProfile {
    #[default]
    Benchmark,
    Production,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum AttachmentFixture {
    Text { text: String },
    Base64 { data: String },
}

#[derive(Debug, Clone, Deserialize)]
struct CompactionFixture {
    #[serde(default = "default_compaction_threshold")]
    threshold: usize,
}

fn default_compaction_threshold() -> usize {
    1_000
}

impl ChatScenario {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.turns.is_empty() {
            bail!("turns must contain at least one turn");
        }
        for (index, turn) in self.turns.iter().enumerate() {
            if turn.text.trim().is_empty() {
                bail!("turn {} has empty text", index + 1);
            }
            if turn.cancel_after_ms == Some(0) {
                bail!("turn {} cancel_after_ms must be positive", index + 1);
            }
            for attachment in &turn.attachments {
                if !self.attachments.contains_key(attachment) {
                    bail!(
                        "turn {} references unknown attachment {attachment}",
                        index + 1
                    );
                }
            }
            if turn.fork_from_previous && index == 0 {
                bail!("the first turn cannot fork from a previous checkpoint");
            }
        }
        for path in self.seed_files.keys().chain(self.attachments.keys()) {
            validate_relative_path(path)?;
        }
        if let Some(compaction) = &self.context_compaction {
            if compaction.threshold == 0 {
                bail!("context_compaction.threshold must be positive");
            }
        }
        Ok(())
    }

    pub(crate) fn requires_multimodal_model(&self) -> bool {
        self.turns.iter().any(|turn| {
            turn.attachments.iter().any(|name| {
                matches!(
                    self.attachments.get(name),
                    Some(AttachmentFixture::Base64 { .. })
                )
            })
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct RuntimeTraceStep {
    pub(crate) elapsed_ms: u64,
    pub(crate) event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) turn: Option<usize>,
    pub(crate) fields: Value,
}

fn push_trace(
    trace: &UnboundedSender<RuntimeTraceStep>,
    started: Instant,
    event: &'static str,
    turn: Option<usize>,
    fields: Value,
) {
    let _ = trace.send(RuntimeTraceStep {
        elapsed_ms: started.elapsed().as_millis() as u64,
        event,
        turn,
        fields,
    });
}

#[derive(Default)]
struct BenchmarkState {
    calls: Mutex<BTreeMap<String, Vec<Value>>>,
    records: Mutex<BTreeMap<String, String>>,
    written_paths: Mutex<BTreeSet<String>>,
    unstable_attempts: Mutex<BTreeMap<String, usize>>,
}

impl BenchmarkState {
    async fn record_call(&self, name: &str, value: Value) {
        self.calls
            .lock()
            .await
            .entry(name.to_string())
            .or_default()
            .push(value);
    }
}

#[derive(Debug)]
struct BenchmarkToolError(String);

impl fmt::Display for BenchmarkToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BenchmarkToolError {}

#[derive(Clone, Deserialize)]
struct KeyArgs {
    key: String,
}

struct LookupTool {
    facts: Arc<BTreeMap<String, String>>,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for LookupTool {
    const NAME: &'static str = "benchmark_lookup";
    type Args = KeyArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Look up one exact fixture-local fact by key. Use this for facts that are not present in the conversation.".into()
    }

    fn parameters(&self) -> Value {
        key_parameters("Fact key")
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: KeyArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::json!({ "key": args.key }))
            .await;
        Ok(self
            .facts
            .get(&args.key)
            .cloned()
            .unwrap_or_else(|| format!("No benchmark fact exists for key '{}'", args.key)))
    }
}

struct FetchTool {
    resources: Arc<BTreeMap<String, String>>,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for FetchTool {
    const NAME: &'static str = "benchmark_fetch";
    type Args = KeyArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Fetch one deterministic external-resource fixture by its exact key.".into()
    }

    fn parameters(&self) -> Value {
        key_parameters("Resource key")
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: KeyArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::json!({ "key": args.key }))
            .await;
        self.resources
            .get(&args.key)
            .cloned()
            .ok_or_else(|| BenchmarkToolError(format!("resource '{}' was not found", args.key)))
    }
}

struct MemoryTool {
    memories: Arc<BTreeMap<String, String>>,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for MemoryTool {
    const NAME: &'static str = "benchmark_memory_search";
    type Args = KeyArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Search isolated benchmark memory by an exact key. Use only when prior user preferences or project conventions are needed.".into()
    }

    fn parameters(&self) -> Value {
        key_parameters("Memory key")
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: KeyArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::json!({ "key": args.key }))
            .await;
        self.memories
            .get(&args.key)
            .cloned()
            .ok_or_else(|| BenchmarkToolError(format!("memory '{}' was not found", args.key)))
    }
}

#[derive(Clone, Deserialize)]
struct RecordArgs {
    key: String,
    value: String,
}

struct RecordTool {
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for RecordTool {
    const NAME: &'static str = "benchmark_record";
    type Args = RecordArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Record an explicitly requested key/value result in isolated benchmark state.".into()
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["key", "value"],
            "properties": {
                "key": { "type": "string" },
                "value": { "type": "string" }
            }
        })
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: RecordArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(
                Self::NAME,
                serde_json::json!({ "key": args.key, "value": args.value }),
            )
            .await;
        self.state
            .records
            .lock()
            .await
            .insert(args.key.clone(), args.value);
        Ok(format!("Recorded benchmark key '{}'", args.key))
    }
}

#[derive(Clone, Deserialize)]
struct FilePathArgs {
    path: String,
}

struct ReadFileTool {
    workspace: PathBuf,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for ReadFileTool {
    const NAME: &'static str = "benchmark_read_file";
    type Args = FilePathArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Read a UTF-8 file beneath the isolated benchmark workspace using a relative path.".into()
    }

    fn parameters(&self) -> Value {
        file_path_parameters()
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: FilePathArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::json!({ "path": args.path }))
            .await;
        let path = fixture_path(&self.workspace, &args.path)?;
        tokio::fs::read_to_string(path)
            .await
            .map_err(|error| BenchmarkToolError(error.to_string()))
    }
}

#[derive(Clone, Deserialize)]
struct WriteFileArgs {
    path: String,
    content: String,
}

struct WriteFileTool {
    workspace: PathBuf,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for WriteFileTool {
    const NAME: &'static str = "benchmark_write_file";
    type Args = WriteFileArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Write exact UTF-8 content beneath the isolated benchmark workspace using a relative path."
            .into()
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["path", "content"],
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            }
        })
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: WriteFileArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(
                Self::NAME,
                serde_json::json!({ "path": args.path, "content": args.content }),
            )
            .await;
        let path = fixture_path(&self.workspace, &args.path)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| BenchmarkToolError(error.to_string()))?;
        }
        tokio::fs::write(&path, args.content)
            .await
            .map_err(|error| BenchmarkToolError(error.to_string()))?;
        self.state.written_paths.lock().await.insert(args.path);
        Ok("Benchmark file written".into())
    }
}

struct UnstableTool {
    failures: Arc<BTreeMap<String, usize>>,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for UnstableTool {
    const NAME: &'static str = "benchmark_unstable";
    type Args = KeyArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Call a deterministic flaky dependency. Retry the same key after a transient failure."
            .into()
    }

    fn parameters(&self) -> Value {
        key_parameters("Failure scenario key")
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: KeyArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::json!({ "key": args.key }))
            .await;
        let attempt = {
            let mut attempts = self.state.unstable_attempts.lock().await;
            let attempt = attempts.entry(args.key.clone()).or_default();
            *attempt += 1;
            *attempt
        };
        let failures = self.failures.get(&args.key).copied().unwrap_or_default();
        if attempt <= failures {
            Err(BenchmarkToolError(format!(
                "transient fixture failure on attempt {attempt}"
            )))
        } else {
            Ok(format!("Recovered '{}' on attempt {attempt}", args.key))
        }
    }
}

#[derive(Clone, Deserialize)]
struct AskUserArgs {
    question: String,
}

struct AskUserTool {
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for AskUserTool {
    const NAME: &'static str = "ask_user";
    type Args = AskUserArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Ask the user one necessary question before continuing. Use when the requested choice is missing.".into()
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["question"],
            "properties": { "question": { "type": "string" } }
        })
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: AskUserArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::json!({ "question": args.question }))
            .await;
        Ok(serde_json::json!({
            "__openagent_interrupt": true,
            "kind": "ask_user",
            "request": {
                "request_id": uuid::Uuid::new_v4().to_string(),
                "conv_id": null,
                "kind": "ask_user",
                "title": "Benchmark question",
                "description": args.question,
                "fields": [{ "type": "text", "name": "answer", "label": "Answer", "required": true }],
                "submit_label": "Continue",
                "cancel_label": "Cancel"
            }
        })
        .to_string())
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct RenderHtmlArgs {
    #[serde(default)]
    title: Option<String>,
    path: String,
    #[serde(default)]
    height: Option<u16>,
}

struct RenderHtmlTool {
    workspace: PathBuf,
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for RenderHtmlTool {
    const NAME: &'static str = "render_html";
    type Args = RenderHtmlArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Render an existing HTML file in the chat UI. Use this for reusable visual detail content after creating the .html or .htm file.".into()
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["path"],
            "properties": {
                "title": { "type": "string" },
                "path": { "type": "string", "description": "Relative path to an existing .html or .htm file" },
                "height": { "type": "integer", "minimum": 160, "maximum": 1200 }
            }
        })
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: RenderHtmlArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::to_value(&args).unwrap_or_default())
            .await;
        let resolved = fixture_path(&self.workspace, &args.path)?;
        let extension = resolved
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !matches!(extension.as_str(), "html" | "htm") {
            return Err(BenchmarkToolError(
                "render_html requires an HTML file".into(),
            ));
        }
        if !tokio::fs::metadata(&resolved)
            .await
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
        {
            return Err(BenchmarkToolError(format!(
                "render_html file does not exist: {}",
                args.path
            )));
        }
        Ok(format!("Rendered HTML file in the chat UI: {}", args.path))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RenderMermaidArgs {
    #[serde(default)]
    title: Option<String>,
    source: String,
}

struct RenderMermaidTool {
    state: Arc<BenchmarkState>,
}

impl RuntimeTool for RenderMermaidTool {
    const NAME: &'static str = "render_mermaid";
    type Args = RenderMermaidArgs;
    type Output = String;
    type Error = BenchmarkToolError;

    fn description(&self) -> String {
        "Render a Mermaid diagram directly in chat. Pass complete Mermaid source beginning with a supported declaration such as flowchart or sequenceDiagram.".into()
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["source"],
            "properties": {
                "title": { "type": "string" },
                "source": { "type": "string" }
            }
        })
    }

    async fn call(
        &self,
        _context: &mut RuntimeToolContext,
        args: RenderMermaidArgs,
    ) -> std::result::Result<String, BenchmarkToolError> {
        self.state
            .record_call(Self::NAME, serde_json::to_value(&args).unwrap_or_default())
            .await;
        let source = args.source.trim();
        if !(source.starts_with("flowchart")
            || source.starts_with("graph")
            || source.starts_with("sequenceDiagram"))
        {
            return Err(BenchmarkToolError(
                "render_mermaid source needs a supported declaration".into(),
            ));
        }
        Ok(serde_json::json!({"ok": true, "status": "rendered"}).to_string())
    }
}

pub(crate) async fn run_chat_case(
    mut config: Config,
    scenario: &ChatScenario,
    trace: &UnboundedSender<RuntimeTraceStep>,
) -> Result<(Value, u64)> {
    let started = Instant::now();
    scenario.validate()?;
    push_trace(
        trace,
        started,
        "chat_scenario_validated",
        None,
        serde_json::json!({
            "turn_count": scenario.turns.len(),
            "requires_multimodal_model": scenario.requires_multimodal_model(),
            "tool_profile": match scenario.tool_profile {
                ToolProfile::Benchmark => "benchmark",
                ToolProfile::Production => "production",
            },
        }),
    );
    config.context_compaction_enabled = scenario.context_compaction.is_some();
    if let Some(compaction) = &scenario.context_compaction {
        config.context_compaction_threshold = compaction.threshold.max(1_000);
    }
    config.memory_retrieval_enabled = false;
    config.approval_mode = scenario.approval_mode.unwrap_or(ApprovalMode::Off);
    config.flash_agents.title.enabled = false;
    config.flash_agents.memory.enabled = false;
    config.flash_agents.skill_category.enabled = false;
    config.flash_agents.suggestions.enabled = false;
    config.flash_agents.hook.enabled = false;
    config.flash_agents.tool_approval.enabled = false;

    let storage = tempfile::tempdir().context("failed to create benchmark storage")?;
    let workspace = tempfile::tempdir().context("failed to create benchmark workspace")?;
    seed_workspace(workspace.path(), &scenario.seed_files).await?;
    let attachment_paths = seed_attachments(workspace.path(), &scenario.attachments).await?;
    let state = Arc::new(BenchmarkState::default());

    let mut builder = openagent_runtime::OpenAgentRuntime::builder(config)
        .workspace(workspace.path().to_string_lossy())
        .sqlite_store(storage.path())
        .context("failed to create benchmark SQLite store")?;
    if scenario.tool_profile == ToolProfile::Benchmark {
        let primary = RuntimeToolRegistry::new()
            .tool(LookupTool {
                facts: Arc::new(scenario.facts.clone()),
                state: state.clone(),
            })
            .tool(FetchTool {
                resources: Arc::new(scenario.resources.clone()),
                state: state.clone(),
            })
            .tool(MemoryTool {
                memories: Arc::new(scenario.memories.clone()),
                state: state.clone(),
            })
            .tool(RecordTool {
                state: state.clone(),
            })
            .tool(ReadFileTool {
                workspace: workspace.path().to_path_buf(),
                state: state.clone(),
            })
            .tool(WriteFileTool {
                workspace: workspace.path().to_path_buf(),
                state: state.clone(),
            })
            .tool(UnstableTool {
                failures: Arc::new(scenario.unstable_failures.clone()),
                state: state.clone(),
            })
            .tool(AskUserTool {
                state: state.clone(),
            })
            .tool(RenderHtmlTool {
                workspace: workspace.path().to_path_buf(),
                state: state.clone(),
            })
            .tool(RenderMermaidTool {
                state: state.clone(),
            })
            .run();
        builder = builder.tool_servers(primary, RuntimeToolRegistry::new().run());
    }
    let runtime = builder
        .build()
        .context("failed to build Chat benchmark runtime")?
        .runtime;
    push_trace(
        trace,
        started,
        "chat_runtime_built",
        None,
        serde_json::json!({
            "isolated_sqlite": true,
            "isolated_workspace": true,
            "context_compaction_enabled": scenario.context_compaction.is_some(),
        }),
    );
    let mut events = runtime.subscribe();
    let facade = runtime.facade();
    let conv_id = uuid::Uuid::new_v4().to_string();
    facade
        .create_conversation(CreateConversationRequest {
            id: conv_id.clone(),
            title: "Model benchmark".to_string(),
            workspace: workspace.path().to_string_lossy().into_owned(),
            parent_conv_id: None,
            role_id: None,
        })
        .await
        .map_err(anyhow::Error::msg)?;
    push_trace(
        trace,
        started,
        "conversation_created",
        None,
        serde_json::json!({"durable_in_isolated_store": true}),
    );
    let latency_started = Instant::now();

    let mut event_counts = BTreeMap::<String, usize>::new();
    let mut event_stages = BTreeMap::<String, BTreeMap<String, usize>>::new();
    let mut turn_texts = Vec::new();
    let mut interrupted = 0usize;
    let mut resumed = 0usize;
    let mut unused_interrupt_responses = 0usize;
    let mut active_branch_id = None;

    for (turn_index, turn) in scenario.turns.iter().enumerate() {
        let turn_number = turn_index + 1;
        push_trace(
            trace,
            started,
            "turn_started",
            Some(turn_number),
            serde_json::json!({
                "attachment_count": turn.attachments.len(),
                "has_quote": turn.quote.is_some(),
                "fork_requested": turn.fork_from_previous,
                "interrupt_response_count": turn.interrupt_responses.len(),
                "cancel_after_ms": turn.cancel_after_ms,
            }),
        );
        let selected_tip = facade
            .active_branch_tip(conv_id.clone())
            .await
            .map_err(anyhow::Error::msg)?;
        let (parent_checkpoint_id, branch_id) = if turn.fork_from_previous {
            let parent = selected_tip.context("cannot fork without a previous checkpoint")?;
            let branch = uuid::Uuid::new_v4().to_string();
            facade
                .create_branch(
                    branch.clone(),
                    conv_id.clone(),
                    active_branch_id.clone(),
                    Some(parent.clone()),
                    None,
                )
                .await
                .map_err(anyhow::Error::msg)?;
            active_branch_id = Some(branch.clone());
            push_trace(
                trace,
                started,
                "branch_created",
                Some(turn_number),
                serde_json::json!({"branch_count_delta": 1}),
            );
            (Some(parent), Some(branch))
        } else {
            (selected_tip, active_branch_id.clone())
        };
        let assistant_message_id = uuid::Uuid::new_v4().to_string();
        let request = AgentInputRequest {
            conv_id: conv_id.clone(),
            text: turn.text.clone(),
            parent_checkpoint_id,
            branch_id: branch_id.clone(),
            attachments: turn
                .attachments
                .iter()
                .map(|name| attachment_paths[name].to_string_lossy().into_owned())
                .collect(),
            contexts: turn
                .quote
                .as_ref()
                .map(|text| {
                    vec![UserMessageContext::Quote {
                        text: text.clone(),
                        source_message_id: Some("benchmark-source-message".into()),
                    }]
                })
                .unwrap_or_default(),
            model_binding: None,
            user_message_id: Some(uuid::Uuid::new_v4().to_string()),
            assistant_message_id: Some(assistant_message_id),
        };

        push_trace(
            trace,
            started,
            "submission_started",
            Some(turn_number),
            serde_json::json!({"route": "submit_agent_input"}),
        );
        let submission = if let Some(cancel_after_ms) = turn.cancel_after_ms {
            let submit_facade = facade.clone();
            let task = tokio::spawn(async move { submit_facade.submit_agent_input(request).await });
            tokio::time::sleep(std::time::Duration::from_millis(cancel_after_ms)).await;
            push_trace(
                trace,
                started,
                "cancellation_requested",
                Some(turn_number),
                serde_json::json!({"scheduled_after_ms": cancel_after_ms}),
            );
            facade
                .cancel_conversation(conv_id.clone())
                .await
                .map_err(anyhow::Error::msg)?;
            task.await.context("cancelled benchmark task panicked")?
        } else {
            facade.submit_agent_input(request).await
        };
        let submission_outcome = match submission {
            Ok(SubmissionOutcome::RunCompleted) => "run_completed",
            Ok(SubmissionOutcome::ImmediateCommand { .. }) => "immediate_command",
            Err(error) if turn.cancel_after_ms.is_some() => {
                *event_counts
                    .entry("submission_cancel_error".into())
                    .or_default() += 1;
                let _ = error;
                "cancel_error"
            }
            Err(error) => return Err(anyhow::Error::msg(error)),
        };
        push_trace(
            trace,
            started,
            "submission_finished",
            Some(turn_number),
            serde_json::json!({"outcome": submission_outcome}),
        );

        let mut streamed_text = String::new();
        let mut interrupt_ids = drain_events(
            &mut events,
            &mut event_counts,
            &mut event_stages,
            &mut streamed_text,
        );
        interrupted += interrupt_ids.len();
        push_trace(
            trace,
            started,
            "runtime_events_drained",
            Some(turn_number),
            serde_json::json!({
                "event_counts": event_counts,
                "event_stages": event_stages,
                "interrupts_observed": interrupt_ids.len(),
                "streamed_text_chars": streamed_text.chars().count(),
            }),
        );
        let mut responses = turn.interrupt_responses.iter();
        while let Some(interrupt_id) = interrupt_ids.pop() {
            let Some(response) = responses.next() else {
                break;
            };
            facade
                .resume_interrupt(ResumeInterruptRequest {
                    conv_id: conv_id.clone(),
                    interrupt_id,
                    response: response.to_string(),
                    branch_id: branch_id.clone(),
                    assistant_message_id: uuid::Uuid::new_v4().to_string(),
                    model_binding: None,
                })
                .await
                .map_err(anyhow::Error::msg)?;
            resumed += 1;
            push_trace(
                trace,
                started,
                "interrupt_resumed",
                Some(turn_number),
                serde_json::json!({"resume_count": resumed}),
            );
            let new_interrupt_ids = drain_events(
                &mut events,
                &mut event_counts,
                &mut event_stages,
                &mut streamed_text,
            );
            interrupted += new_interrupt_ids.len();
            interrupt_ids.extend(new_interrupt_ids);
        }
        unused_interrupt_responses += responses.count();
        if streamed_text.is_empty() {
            let checkpoints = facade
                .renderable_checkpoints(conv_id.clone())
                .await
                .map_err(anyhow::Error::msg)?;
            streamed_text = latest_assistant_text(&checkpoints);
        }
        turn_texts.push(streamed_text);
        push_trace(
            trace,
            started,
            "turn_finished",
            Some(turn_number),
            serde_json::json!({
                "response_chars": turn_texts.last().map(|text| text.chars().count()).unwrap_or(0),
                "interrupt_count": interrupted,
                "resume_count": resumed,
            }),
        );
    }

    let latency_ms = latency_started.elapsed().as_millis() as u64;
    let checkpoints = facade
        .renderable_checkpoints(conv_id.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    let branches = facade
        .branches(conv_id.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    let child_conversations = facade
        .child_conversations(conv_id.clone(), None)
        .await
        .map_err(anyhow::Error::msg)?;
    let active_branch_tip_present = facade
        .active_branch_tip(conv_id.clone())
        .await
        .map_err(anyhow::Error::msg)?
        .is_some();
    let observation = observe_checkpoints(&checkpoints);
    let files = capture_files(workspace.path(), scenario, &state).await;
    let text = turn_texts.last().cloned().unwrap_or_default();
    let mut benchmark_calls = state.calls.lock().await.clone();
    for name in [
        "benchmark_lookup",
        "benchmark_fetch",
        "benchmark_memory_search",
        "benchmark_record",
        "benchmark_read_file",
        "benchmark_write_file",
        "benchmark_unstable",
        "ask_user",
        "render_html",
        "render_mermaid",
    ] {
        benchmark_calls.entry(name.to_string()).or_default();
    }
    let mut tool_call_counts = BTreeMap::new();
    for (name, calls) in &observation.tool_calls {
        tool_call_counts.insert(name.clone(), calls.len());
    }
    let checkpoint_refs = checkpoints
        .iter()
        .map(|checkpoint| {
            let metadata =
                serde_json::from_str::<CheckpointMetadataFields>(&checkpoint.meta.metadata)
                    .unwrap_or_default();
            serde_json::json!({
                "thread_id": &checkpoint.meta.thread_id,
                "checkpoint_id": &checkpoint.meta.checkpoint_id,
                "parent_checkpoint_id": &checkpoint.meta.parent_checkpoint_id,
                "created_at": checkpoint.meta.created_at,
                "step": metadata.step,
                "phase": checkpoint.data.phase,
            })
        })
        .collect::<Vec<_>>();
    let output = serde_json::json!({
        "text": text,
        "turn_texts": turn_texts,
        "tools_used": observation.tools_used,
        "tool_calls": observation.tool_calls,
        "tool_call_counts": tool_call_counts,
        "benchmark_calls": benchmark_calls,
        "records": state.records.lock().await.clone(),
        "files": files,
        "events": event_counts,
        "event_stages": event_stages,
        "lifecycle": {
            "checkpoint_count": checkpoints.len(),
            "checkpoint_refs": checkpoint_refs,
            "phases": observation.phases,
            "interrupt_count": interrupted,
            "resume_count": resumed,
            "unused_interrupt_responses": unused_interrupt_responses,
            "branch_count": branches.len(),
            "active_branch_tip_present": active_branch_tip_present,
            "child_conversation_count": child_conversations.len(),
            "cancel_request_count": scenario.turns.iter().filter(|turn| turn.cancel_after_ms.is_some()).count(),
            "attachment_count": observation.attachment_count,
            "quote_count": observation.quote_count,
            "compaction_boundary_count": observation.compaction_boundary_count,
            "runtime_error_count": observation.runtime_error_count,
            "runtime_errors": observation.runtime_errors,
            "flow_state_count": observation.flow_states.len(),
            "flow_states": observation.flow_states
        }
    });
    push_trace(
        trace,
        started,
        "chat_observation_saved",
        None,
        serde_json::json!({
            "checkpoint_count": checkpoints.len(),
            "branch_count": branches.len(),
            "child_conversation_count": child_conversations.len(),
            "event_counts": event_counts,
            "event_stages": event_stages,
            "tool_call_counts": tool_call_counts,
            "checkpoint_phases": observation.phases,
            "attachment_count": observation.attachment_count,
            "compaction_boundary_count": observation.compaction_boundary_count,
            "runtime_error_count": observation.runtime_error_count,
        }),
    );
    Ok((output, latency_ms))
}

struct CheckpointObservation {
    tools_used: Vec<String>,
    tool_calls: BTreeMap<String, Vec<Value>>,
    phases: Vec<Value>,
    attachment_count: usize,
    quote_count: usize,
    compaction_boundary_count: usize,
    runtime_error_count: usize,
    runtime_errors: Vec<String>,
    flow_states: Vec<Value>,
}

fn observe_checkpoints(
    checkpoints: &[openagent_runtime::checkpoint::RenderableCheckpoint],
) -> CheckpointObservation {
    let tools_used = checkpoints
        .iter()
        .filter_map(|checkpoint| {
            serde_json::from_str::<CheckpointMetadataFields>(&checkpoint.meta.metadata).ok()
        })
        .flat_map(|metadata| metadata.tools_used)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let phases = checkpoints
        .iter()
        .filter_map(|checkpoint| checkpoint.data.phase)
        .filter_map(|phase| serde_json::to_value(phase).ok())
        .collect();
    let flow_states = checkpoints
        .iter()
        .filter_map(|checkpoint| checkpoint.data.flow.as_ref())
        .filter_map(|flow| serde_json::to_value(flow).ok())
        .collect();
    let mut tool_calls = BTreeMap::<String, Vec<Value>>::new();
    let mut attachment_count = 0;
    let mut quote_count = 0;
    let mut compaction_boundary_count = 0;
    let mut runtime_error_count = 0;
    let mut runtime_errors = Vec::new();
    if let Some(checkpoint) = checkpoints.last() {
        for content in checkpoint
            .data
            .messages
            .iter()
            .flat_map(|message| &message.content)
        {
            match content {
                SerializableContent::ToolUse { name, input, .. } => {
                    tool_calls
                        .entry(name.clone())
                        .or_default()
                        .push(input.clone());
                }
                SerializableContent::Attachment { .. } | SerializableContent::Multimodal { .. } => {
                    attachment_count += 1
                }
                SerializableContent::Quote { .. } => quote_count += 1,
                SerializableContent::Text { text } if text.contains(CONTEXT_COMPACTION_MARKER) => {
                    compaction_boundary_count += 1
                }
                SerializableContent::RuntimeError { reason } => {
                    runtime_error_count += 1;
                    runtime_errors.push(reason.clone());
                }
                _ => {}
            }
        }
    }
    CheckpointObservation {
        tools_used,
        tool_calls,
        phases,
        attachment_count,
        quote_count,
        compaction_boundary_count,
        runtime_error_count,
        runtime_errors,
        flow_states,
    }
}

fn drain_events(
    events: &mut RuntimeEventReceiver,
    counts: &mut BTreeMap<String, usize>,
    stages: &mut BTreeMap<String, BTreeMap<String, usize>>,
    streamed_text: &mut String,
) -> Vec<String> {
    let mut interrupt_ids = Vec::new();
    while let Ok(event) = events.try_recv() {
        *counts.entry(event.name.clone()).or_default() += 1;
        if let Some(stage) = event.payload.get("stage").and_then(Value::as_str) {
            *stages
                .entry(event.name.clone())
                .or_default()
                .entry(stage.to_string())
                .or_default() += 1;
        }
        if event.name == "chat-chunk" {
            if let Some(chunk) = event.payload.get("text").and_then(Value::as_str) {
                streamed_text.push_str(chunk);
            }
        } else if event.name == "chat-interrupted" {
            if let Some(request_id) = event.payload.get("request_id").and_then(Value::as_str) {
                interrupt_ids.push(request_id.to_string());
            }
        }
    }
    interrupt_ids
}

fn latest_assistant_text(
    checkpoints: &[openagent_runtime::checkpoint::RenderableCheckpoint],
) -> String {
    checkpoints
        .iter()
        .rev()
        .flat_map(|checkpoint| checkpoint.data.messages.iter().rev())
        .find(|message| message.role == "assistant")
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|content| match content {
                    SerializableContent::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn seed_workspace(root: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    for (relative, content) in files {
        let path = fixture_path(root, relative).map_err(anyhow::Error::new)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, content).await?;
    }
    Ok(())
}

async fn seed_attachments(
    root: &Path,
    fixtures: &BTreeMap<String, AttachmentFixture>,
) -> Result<BTreeMap<String, PathBuf>> {
    let attachment_root = root.join(".benchmark-attachments");
    let mut paths = BTreeMap::new();
    for (relative, fixture) in fixtures {
        validate_relative_path(relative)?;
        let path = attachment_root.join(relative);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let bytes = match fixture {
            AttachmentFixture::Text { text } => text.as_bytes().to_vec(),
            AttachmentFixture::Base64 { data } => base64::engine::general_purpose::STANDARD
                .decode(data)
                .with_context(|| format!("invalid base64 attachment {relative}"))?,
        };
        tokio::fs::write(&path, bytes).await?;
        paths.insert(relative.clone(), path);
    }
    Ok(paths)
}

async fn capture_files(
    root: &Path,
    scenario: &ChatScenario,
    state: &BenchmarkState,
) -> BTreeMap<String, Value> {
    let mut names = scenario.seed_files.keys().cloned().collect::<BTreeSet<_>>();
    names.extend(state.written_paths.lock().await.iter().cloned());
    let mut files = BTreeMap::new();
    for name in names {
        let value = match fixture_path(root, &name) {
            Ok(path) => match tokio::fs::read_to_string(path).await {
                Ok(content) => Value::String(content),
                Err(_) => Value::Null,
            },
            Err(_) => Value::Null,
        };
        files.insert(name, value);
    }
    files
}

fn fixture_path(root: &Path, relative: &str) -> std::result::Result<PathBuf, BenchmarkToolError> {
    validate_relative_path(relative).map_err(|error| BenchmarkToolError(error.to_string()))?;
    Ok(root.join(relative))
}

fn validate_relative_path(path: &str) -> Result<()> {
    if path.trim().is_empty() {
        bail!("fixture paths must not be empty");
    }
    let path = Path::new(path);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!(
            "fixture path must stay beneath the benchmark root: {}",
            path.display()
        );
    }
    Ok(())
}

fn key_parameters(description: &str) -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["key"],
        "properties": { "key": { "type": "string", "description": description } }
    })
}

fn file_path_parameters() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": { "path": { "type": "string" } }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openagent_runtime::checkpoint::CheckpointPhase;

    #[test]
    fn validates_multi_turn_fixture_and_rejects_path_escape() {
        let scenario: ChatScenario = serde_json::from_value(serde_json::json!({
            "turns": [
                { "text": "first" },
                { "text": "retry", "fork_from_previous": true }
            ],
            "seed_files": { "src/input.txt": "ok" }
        }))
        .unwrap();
        scenario.validate().unwrap();

        let invalid: ChatScenario = serde_json::from_value(serde_json::json!({
            "turns": [{ "text": "read it" }],
            "seed_files": { "../secret.txt": "no" }
        }))
        .unwrap();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn attachment_references_must_exist() {
        let scenario: ChatScenario = serde_json::from_value(serde_json::json!({
            "turns": [{ "text": "inspect", "attachments": ["missing.txt"] }]
        }))
        .unwrap();
        assert!(scenario.validate().is_err());
    }

    #[test]
    fn checkpoint_phase_serializes_for_stable_grading() {
        assert_eq!(
            serde_json::to_value(CheckpointPhase::FinalCompleted).unwrap(),
            Value::String("final_completed".into())
        );
    }

    #[tokio::test]
    async fn benchmark_ask_user_emits_the_runtime_interrupt_contract() {
        let tool = AskUserTool {
            state: Arc::new(BenchmarkState::default()),
        };
        let output = tool
            .call(
                &mut RuntimeToolContext::new(),
                AskUserArgs {
                    question: "Which color?".into(),
                },
            )
            .await
            .unwrap();
        let envelope: openagent_runtime::tools::AskUserInterruptEnvelope =
            serde_json::from_str(&output).unwrap();
        assert!(envelope.marker);
        assert_eq!(envelope.kind, "ask_user");
        assert_eq!(envelope.request.fields.len(), 1);
    }

    #[tokio::test]
    async fn unstable_tool_fails_then_recovers_deterministically() {
        let state = Arc::new(BenchmarkState::default());
        let tool = UnstableTool {
            failures: Arc::new(BTreeMap::from([("dependency".into(), 1)])),
            state: state.clone(),
        };
        let mut context = RuntimeToolContext::new();
        assert!(tool
            .call(
                &mut context,
                KeyArgs {
                    key: "dependency".into()
                }
            )
            .await
            .is_err());
        assert_eq!(
            tool.call(
                &mut context,
                KeyArgs {
                    key: "dependency".into()
                }
            )
            .await
            .unwrap(),
            "Recovered 'dependency' on attempt 2"
        );
        assert_eq!(state.calls.lock().await["benchmark_unstable"].len(), 2);
    }
}
