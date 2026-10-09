use super::{
    contract::{admit_json, validate_records},
    *,
};
use crate::{
    checkpoint::SerializableContent,
    config::{ApprovalMode, Config, DefaultModelBinding, OpenAiApiMode, ProviderConfig},
    OpenAgentRuntime, RuntimeToolRegistry,
};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

pub fn validate_case(case: &ReplayCase) -> Result<(), ReplayError> {
    if case.format_version != 1
        || ![1, 2, 3, 4, 5].contains(&case.target_version)
        || (case.target_version >= 2) != case.initial.anchor.is_some()
        || (case.target_version >= 2) != case.initial.settings.is_some()
        || (case.target_version >= 2) != case.provenance.is_some()
        || (case.target_version < 5
            && (case.target_version == 4) != case.initial.approvals.is_some())
        || (case.target_version < 5
            && (!case.initial.retry_models.is_empty() || case.initial.retry_delay_ms != 0))
        || (case.target_version == 5
            && case.initial.retry_delay_ms == 0
            && case.initial.retry_models.is_empty())
    {
        return Err(ReplayError::new("unsupported", "case-version"));
    }
    if case.target != "runtime" {
        return Err(ReplayError::new("unsupported", "case-target"));
    }
    if case.completeness != "full" || !case.allowed_pending.is_empty() {
        return Err(ReplayError::new("unsupported", "runtime-prefix"));
    }
    if case.id.is_empty()
        || case.id.len() > 128
        || case.schedule.len() > 20000
        || case.assertions.is_empty()
        || case.assertions.len() > 256
    {
        return Err(ReplayError::new("invalid_case", "case-limits"));
    }
    if case.records.len() > 10000
        || serde_json::to_vec(case).expect("case JSON").len() > 128 * 1024 * 1024
    {
        return Err(ReplayError::new("invalid_case", "case-byte-budget"));
    }
    admit_json(&serde_json::to_value(case).expect("case JSON"), 0)?;
    let initial = &case.initial;
    if (case.target_version < 3
        && case
            .records
            .iter()
            .any(|r| r.payload["operation"] == "tool.effect"))
        || (case.target_version >= 3 && !initial.effects.is_empty())
        || (case.target_version < 5
            && case
                .records
                .iter()
                .any(|r| r.payload["operation"] == super::control::RETRY))
        || (case.target_version < 4
            && case.records.iter().any(|r| {
                [super::control::RESUME, super::control::HANDOFF]
                    .iter()
                    .any(|operation| r.payload["operation"] == *operation)
                    || [
                        super::control::ACQUIRED,
                        super::control::WAITING,
                        super::control::APPROVAL,
                    ]
                    .iter()
                    .any(|event| r.payload["event"] == *event)
            }))
    {
        return Err(ReplayError::new("unsupported", "effect-target-version"));
    }
    if let Some(provenance) = &case.provenance {
        if provenance.source_revision.len() != 40
            || !provenance
                .source_revision
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || uuid::Uuid::parse_str(&provenance.session_id).is_err()
            || [&provenance.initial_sha256, &provenance.journal_sha256]
                .iter()
                .any(|hash| hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(ReplayError::new("invalid_case", "capture-provenance"));
        }
    }
    if initial
        .settings
        .as_ref()
        .is_some_and(|settings| !(1..=1000).contains(&settings.agent_max_turns))
    {
        return Err(ReplayError::new("unsupported", "runtime-settings"));
    }
    if let Some(approvals) = &initial.approvals {
        if ![ApprovalMode::Manual, ApprovalMode::Auto].contains(&approvals.mode)
            || (approvals.mode == ApprovalMode::Auto) != approvals.classifier_model.is_some()
            || approvals
                .classifier_model
                .as_ref()
                .is_some_and(|model| model.is_empty())
            || (approvals.mode == ApprovalMode::Manual
                && (approvals.classifier_reasoning_effort.is_some()
                    || approvals.classifier_supports_reasoning_effort
                    || approvals.classifier_supports_vision))
        {
            return Err(ReplayError::new("unsupported", "approval-settings"));
        }
        if approvals.mode == ApprovalMode::Auto && initial.retry_delay_ms != 0 {
            return Err(ReplayError::new("unsupported", "classifier-retry-clock"));
        }
    }
    if let Some(anchor) = &initial.anchor {
        anchor.validate(&initial.conversation_id)?;
    }
    if !["openai", "ollama"].contains(&initial.provider.as_str())
        || initial.model.is_empty()
        || !["zh", "en"].contains(&initial.language.as_str())
        || initial.conversation_id.is_empty()
        || initial.retry_count > 10
        || initial.retry_models.len() > 10
        || initial
            .retry_models
            .iter()
            .any(|binding| binding.model.is_empty())
    {
        return Err(ReplayError::new("unsupported", "runtime-profile"));
    }
    if initial.tools.len() > 128 || initial.effects.len() > 1000 {
        return Err(ReplayError::new("invalid_case", "effect-budget"));
    }
    let mut tools = HashSet::new();
    for tool in &initial.tools {
        // Runtime recognizes some tool names before dispatch (file tracking,
        // interrupts, deferred mounts). Only the qualified effect adapter may
        // enter this profile; arbitrary names must not reach those boundaries.
        if tool.name != "echo" {
            return Err(ReplayError::new("unsupported", "effect-adapter"));
        }
        if tool.name.is_empty() || !tools.insert(&tool.name) || !tool.parameters.is_object() {
            return Err(ReplayError::new("invalid_case", "tool-definition"));
        }
    }
    for effect in &initial.effects {
        if !tools.contains(&effect.tool) {
            return Err(ReplayError::new("invalid_case", "effect-tool"));
        }
    }
    for record in case
        .records
        .iter()
        .filter(|r| r.payload["operation"] == "tool.effect")
    {
        if !initial
            .tools
            .iter()
            .any(|tool| record.payload["input"]["tool"] == tool.name)
        {
            return Err(ReplayError::new("invalid_case", "effect-tool"));
        }
    }
    let actions: Vec<_> = case.records.iter().filter(|r| r.kind == "action").collect();
    let io: Vec<_> = case
        .records
        .iter()
        .filter(|r| r.kind != "action")
        .cloned()
        .collect();
    // Action and IO records share a producer sequence; validate the whole tape
    // before validating the model-only projection with its contiguous sequence.
    let mut seen = HashSet::new();
    let mut offset = 0;
    for (i, record) in case.records.iter().enumerate() {
        if record.seq != i as u64 + 1
            || record.producer != "sdk"
            || record.epoch != 0
            || record.record_id.is_empty()
            || !record.caused_by.iter().all(|id| seen.contains(id))
            || !seen.insert(record.record_id.clone())
            || record.monotonic_offset_us < offset
        {
            return Err(ReplayError::new("invalid_case", "record-integrity"));
        }
        offset = record.monotonic_offset_us;
    }
    let mut io = io;
    for (i, r) in io.iter_mut().enumerate() {
        r.seq = i as u64 + 1;
        r.caused_by
            .retain(|id| !actions.iter().any(|a| a.record_id == *id));
    }
    validate_records(&io)?;
    let mut submissions = 0;
    let mut cancellations = 0;
    for record in &actions {
        let action: RuntimeAction = serde_json::from_value(record.payload.clone())
            .map_err(|_| ReplayError::new("invalid_case", "runtime-action"))?;
        match action {
            RuntimeAction::Submit { input } => {
                let object = record.payload["input"]
                    .as_object()
                    .ok_or_else(|| ReplayError::new("invalid_case", "runtime-input"))?;
                if object.keys().any(|key| {
                    ![
                        "convId",
                        "text",
                        "parentCheckpointId",
                        "branchId",
                        "attachments",
                        "contexts",
                        "modelBinding",
                        "userMessageId",
                        "assistantMessageId",
                    ]
                    .contains(&key.as_str())
                }) {
                    return Err(ReplayError::new("invalid_case", "runtime-input-fields"));
                }
                submissions += 1;
                if input.conv_id != initial.conversation_id
                    || !openagent_protocol::extract_mentions(&input.text).is_empty()
                    || input.text.starts_with('/')
                    || input.text.trim().is_empty()
                    || match &initial.anchor {
                        Some(anchor) => !anchor.permits_parent(
                            input.parent_checkpoint_id.as_deref(),
                            input.branch_id.as_deref(),
                        ),
                        None => input.parent_checkpoint_id.is_some() || input.branch_id.is_some(),
                    }
                    || !input.attachments.is_empty()
                    || !input.contexts.is_empty()
                    || input.model_binding.is_some()
                    || input.user_message_id.as_deref().is_none_or(str::is_empty)
                    || input
                        .assistant_message_id
                        .as_deref()
                        .is_none_or(str::is_empty)
                {
                    return Err(ReplayError::new("unsupported", "runtime-input"));
                }
            }
            RuntimeAction::Cancel {
                conversation_id,
                after_event,
            } => {
                cancellations += 1;
                if conversation_id != initial.conversation_id
                    || (![
                        "chat-chunk",
                        "chat-thinking-chunk",
                        "chat-tool-call",
                        "chat-model-error",
                    ]
                    .contains(&after_event.name.as_str())
                        && !(case.target_version == 5
                            && after_event.name == super::control::RETRY
                            && after_event.occurrence == 1
                            && after_event.fields.len() == 1
                            && after_event
                                .fields
                                .get("correlation")
                                .and_then(Value::as_str)
                                .is_some_and(|id| {
                                    case.records.iter().any(|r| {
                                        r.correlation == id
                                            && r.payload["operation"] == super::control::RETRY
                                    })
                                })))
                    || after_event.fields.is_empty()
                    || !(1..=10000).contains(&after_event.occurrence)
                    || (case.target_version == 1 && after_event.occurrence != 1)
                {
                    return Err(ReplayError::new("unsupported", "cancel-gate"));
                }
            }
            RuntimeAction::Resume { request } => {
                if case.target_version < 4
                    || initial.approvals.is_none()
                    || request.conv_id != initial.conversation_id
                {
                    return Err(ReplayError::new("unsupported", "resume-action"));
                }
                super::control::validate_input(super::control::RESUME, &record.payload["request"])?;
            }
        }
    }
    if submissions != 1 || cancellations > 1 {
        return Err(ReplayError::new("unsupported", "runtime-action-count"));
    }
    let records: HashMap<_, _> = case
        .records
        .iter()
        .map(|r| (r.record_id.as_str(), r))
        .collect();
    let requests: HashMap<_, _> = case
        .records
        .iter()
        .filter(|r| r.kind == "request.begin")
        .map(|r| (r.correlation.as_str(), r))
        .collect();
    let assertions: HashSet<_> = case.assertions.iter().map(|a| a.id.as_str()).collect();
    if assertions.len() != case.assertions.len() {
        return Err(ReplayError::new("invalid_case", "duplicate-assertion"));
    }
    let mut steps = HashSet::new();
    let mut scheduled = HashSet::new();
    let mut asserted = HashSet::new();
    let mut awaited = HashSet::new();
    for step in &case.schedule {
        if step.step.is_empty()
            || !step.after.iter().all(|s| steps.contains(s))
            || !steps.insert(step.step.clone())
        {
            return Err(ReplayError::new("invalid_case", "schedule-order"));
        }
        let record = step
            .record
            .as_deref()
            .and_then(|id| records.get(id).copied());
        match step.r#do.as_str() {
            "await-observed" => {
                let record =
                    record.ok_or_else(|| ReplayError::new("invalid_case", "schedule-record"))?;
                let resume = requests
                    .get(record.correlation.as_str())
                    .is_some_and(|begin| begin.payload["operation"] == super::control::RESUME);
                let cancelled_wait =
                    requests
                        .get(record.correlation.as_str())
                        .is_some_and(|begin| {
                            begin.payload["operation"] == super::control::RETRY
                                && record.kind == "request.resolve"
                                && record.payload["output"]["cancelled"] == true
                        });
                if case.target_version < 4
                    || !scheduled.insert(&record.record_id)
                    || step.request.is_some()
                    || step.assertion.is_some()
                    || !(cancelled_wait
                        || record.payload["event"] == super::control::APPROVAL
                        || (resume
                            && ["request.resolve", "request.reject", "event.deliver"]
                                .contains(&record.kind.as_str())))
                {
                    return Err(ReplayError::new("invalid_case", "schedule-observation"));
                }
            }
            "action" | "resolve" | "reject" | "deliver" => {
                let record =
                    record.ok_or_else(|| ReplayError::new("invalid_case", "schedule-record"))?;
                let kind = match step.r#do.as_str() {
                    "action" => "action",
                    "resolve" => "request.resolve",
                    "reject" => "request.reject",
                    _ => "event.deliver",
                };
                if record.kind != kind
                    || requests
                        .get(record.correlation.as_str())
                        .is_some_and(|begin| {
                            begin.payload["operation"] == super::control::RESUME
                                || (begin.payload["operation"] == super::control::RETRY
                                    && record.payload["output"]["cancelled"] == true)
                        })
                    || !scheduled.insert(&record.record_id)
                    || step.request.is_some()
                    || step.assertion.is_some()
                    || (kind != "action"
                        && kind != "event.deliver"
                        && !awaited.contains(&record.correlation))
                {
                    return Err(ReplayError::new("invalid_case", "schedule-operation"));
                }
                if record.payload["event"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("runtime."))
                {
                    return Err(ReplayError::new("invalid_case", "environment-is-observed"));
                }
            }
            "await-request" => {
                let request = step
                    .request
                    .as_ref()
                    .ok_or_else(|| ReplayError::new("invalid_case", "schedule-request"))?;
                if !requests.contains_key(request.as_str())
                    || !awaited.insert(request)
                    || step.record.is_some()
                    || step.assertion.is_some()
                {
                    return Err(ReplayError::new("invalid_case", "schedule-request"));
                }
            }
            "drain" => {
                if step.record.is_some() || step.request.is_some() || step.assertion.is_some() {
                    return Err(ReplayError::new("invalid_case", "schedule-drain"));
                }
            }
            "assert" => {
                let assertion = step
                    .assertion
                    .as_deref()
                    .ok_or_else(|| ReplayError::new("invalid_case", "schedule-assertion"))?;
                if !assertions.contains(assertion)
                    || !asserted.insert(assertion)
                    || step.record.is_some()
                    || step.request.is_some()
                {
                    return Err(ReplayError::new("invalid_case", "schedule-assertion"));
                }
            }
            _ => return Err(ReplayError::new("unsupported", "schedule-operation")),
        }
    }
    for record in &case.records {
        if record.kind == "request.begin" {
            if !awaited.contains(&record.correlation) {
                return Err(ReplayError::new("invalid_case", "unscheduled-request"));
            }
        } else if ([
            super::control::APPROVAL,
            super::control::WAITING,
            super::control::ACQUIRED,
        ]
        .iter()
        .any(|event| record.payload["event"] == *event)
            || !record.payload["event"]
                .as_str()
                .is_some_and(|e| e.starts_with("runtime.")))
            && !scheduled.contains(&record.record_id)
        {
            return Err(ReplayError::new("invalid_case", "unscheduled-record"));
        }
    }
    if asserted.len() != assertions.len() {
        return Err(ReplayError::new("invalid_case", "unscheduled-assertion"));
    }
    Ok(())
}

struct Execution {
    session: ModelIoSession,
    runtime: Arc<OpenAgentRuntime>,
    events: crate::RuntimeEventReceiver,
    runs: Vec<tokio::task::JoinHandle<()>>,
    effects: Arc<Mutex<VecDeque<ScriptedEffect>>>,
    failure: Arc<Mutex<bool>>,
    _root: tempfile::TempDir,
    _workspace: tempfile::TempDir,
}
impl Drop for Execution {
    fn drop(&mut self) {
        for run in &self.runs {
            run.abort();
        }
    }
}
fn failure(code: &'static str) -> ReplayError {
    ReplayError::new("runner_failed", code)
}
async fn bounded<F: std::future::Future>(future: F) -> Result<F::Output, ReplayError> {
    tokio::time::timeout(Duration::from_secs(15), future)
        .await
        .map_err(|_| failure("causal-gate-timeout"))
}
impl Execution {
    async fn new(case: &ReplayCase) -> Result<Self, ReplayError> {
        let io: Vec<_> = case
            .records
            .iter()
            .filter(|r| r.kind != "action")
            .cloned()
            .enumerate()
            .map(|(i, mut r)| {
                r.seq = i as u64 + 1;
                r.caused_by.retain(|id| {
                    !case
                        .records
                        .iter()
                        .any(|a| a.kind == "action" && a.record_id == *id)
                });
                r
            })
            .collect();
        let session = ModelIoSession::replay(&io)?;
        if case.target_version >= 3 {
            session.enable_effects();
        }
        if case.target_version >= 4 {
            session.controls().enable();
        }
        let initial = &case.initial;
        let mut config = Config::default();
        config.providers = vec![ProviderConfig {
            id: "fault-replay".into(),
            name: "Fault replay".into(),
            provider: initial.provider.clone(),
            api_key: "offline-placeholder".into(),
            base_url: "http://127.0.0.1:1".into(),
            openai_api_mode: OpenAiApiMode::Responses,
            enabled: true,
            models: vec![initial.model.clone()],
            model_context_compaction_thresholds: Default::default(),
            model_reasoning_efforts: Default::default(),
            model_reasoning_effort_enabled: Default::default(),
            model_vision_enabled: Default::default(),
        }];
        let binding = DefaultModelBinding {
            provider_id: "fault-replay".into(),
            model: initial.model.clone(),
        };
        config.defaults.chat_model = binding.clone();
        if let Some(settings) = &initial.settings {
            config.multi_agent_v2.enabled = false;
            config.agent_turn_limit_enabled = settings.agent_turn_limit_enabled;
            config.agent_max_turns = settings.agent_max_turns;
            let provider = &mut config.providers[0];
            provider
                .model_reasoning_effort_enabled
                .insert(initial.model.clone(), settings.supports_reasoning_effort);
            provider
                .model_vision_enabled
                .insert(initial.model.clone(), settings.supports_vision);
            if let Some(effort) = settings.reasoning_effort {
                provider
                    .model_reasoning_efforts
                    .insert(initial.model.clone(), effort);
            }
        }
        config.defaults.flash_model = binding;
        config.language = initial.language.clone();
        config.approval_mode = ApprovalMode::Off;
        config.context_compaction_enabled = false;
        config.memory_retrieval_enabled = false;
        config.flash_agents.title.enabled = false;
        config.flash_agents.memory.enabled = false;
        config.flash_agents.suggestions.enabled = false;
        config.flash_agents.hook.enabled = false;
        config.flash_agents.tool_approval.enabled = false;
        if let Some(approvals) = &initial.approvals {
            config.approval_mode = approvals.mode;
            config.flash_agents.tool_approval.enabled = approvals.mode == ApprovalMode::Auto;
            config.flash_agents.tool_approval.prompt = approvals.prompt.clone();
            if let Some(model) = &approvals.classifier_model {
                config.defaults.flash_model.model = model.clone();
                let provider = &mut config.providers[0];
                if !provider.models.contains(model) {
                    provider.models.push(model.clone());
                }
                provider.model_reasoning_effort_enabled.insert(
                    model.clone(),
                    approvals.classifier_supports_reasoning_effort,
                );
                provider
                    .model_vision_enabled
                    .insert(model.clone(), approvals.classifier_supports_vision);
                if let Some(effort) = approvals.classifier_reasoning_effort {
                    provider
                        .model_reasoning_efforts
                        .insert(model.clone(), effort);
                }
            }
        }
        config.model_retry.retry_count = initial.retry_count;
        config.model_retry.retry_delay_ms = initial.retry_delay_ms;
        config.model_retry.chat_queue.clear();
        for queued in &initial.retry_models {
            config.model_retry.chat_queue.push(DefaultModelBinding {
                provider_id: "fault-replay".into(),
                model: queued.model.clone(),
            });
            let provider = &mut config.providers[0];
            if !provider.models.contains(&queued.model) {
                provider.models.push(queued.model.clone());
            }
            provider
                .model_reasoning_effort_enabled
                .insert(queued.model.clone(), queued.supports_reasoning_effort);
            provider
                .model_vision_enabled
                .insert(queued.model.clone(), queued.supports_vision);
            if let Some(effort) = queued.reasoning_effort {
                provider
                    .model_reasoning_efforts
                    .insert(queued.model.clone(), effort);
            }
        }
        let effects = Arc::new(Mutex::new(VecDeque::from(initial.effects.clone())));
        let effect_failure = Arc::new(Mutex::new(false));
        let mut registry = RuntimeToolRegistry::new();
        for definition in &initial.tools {
            let effects = effects.clone();
            let failed = effect_failure.clone();
            let effect_session = session.clone();
            let name = definition.name.clone();
            let scheduled = case.target_version >= 3;
            registry = registry.dynamic_tool(DynamicTool::new(
                name.clone(),
                definition.description.clone(),
                definition.parameters.clone(),
                move |_, arguments| {
                    let effects = effects.clone();
                    let failed = failed.clone();
                    let name = name.clone();
                    let effect_session = effect_session.clone();
                    Box::pin(async move {
                        if scheduled {
                            effect_session.fail("unrecorded-replay-effect");
                            return Err(ToolExecutionError::refused("unrecorded-replay-effect"));
                        }
                        let mut queue = effects.lock().unwrap();
                        if !queue
                            .front()
                            .is_some_and(|e| e.tool == name && e.arguments == arguments)
                        {
                            *failed.lock().unwrap() = true;
                            effect_session.fail("unrecorded-replay-effect");
                            return Err(ToolExecutionError::refused("unrecorded-replay-effect"));
                        }
                        Ok(ToolOutput::content(queue.pop_front().unwrap().content))
                    })
                },
            ));
        }
        let root = tempfile::tempdir().map_err(|_| failure("temporary-state"))?;
        let workspace = tempfile::tempdir().map_err(|_| failure("temporary-workspace"))?;
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let runtime = OpenAgentRuntime::builder(config)
            .workspace(&workspace_path)
            .tool_servers(registry.run(), RuntimeToolRegistry::new().run())
            .sqlite_store(root.path())
            .map_err(|_| failure("temporary-store"))?
            .build()
            .map_err(|_| failure("runtime-bootstrap"))?
            .runtime;
        runtime
            .facade()
            .create_conversation(crate::CreateConversationRequest {
                id: initial.conversation_id.clone(),
                title: "Replay".into(),
                workspace: workspace_path,
                parent_conv_id: None,
                role_id: None,
            })
            .await
            .map_err(|_| failure("conversation-anchor"))?;
        let events = runtime.subscribe();
        if let Some(anchor) = &initial.anchor {
            let memory = runtime.state().conversation_memory.lock().await;
            anchor
                .restore(
                    memory.as_ref().ok_or_else(|| failure("anchor-store"))?,
                    &initial.conversation_id,
                )
                .await?;
        }
        Ok(Self {
            session,
            runtime,
            events,
            runs: Vec::new(),
            effects,
            failure: effect_failure,
            _root: root,
            _workspace: workspace,
        })
    }
    async fn drain(&mut self, conversation: &str) -> Result<(), ReplayError> {
        if self.runs.is_empty() {
            return Err(failure("no-active-input"));
        }
        for run in &mut self.runs {
            bounded(run).await?.map_err(|_| failure("runtime-task"))?;
        }
        // Canonical provider failures can return Err after persisting a failed
        // checkpoint. Assertions, rather than Rust return type, grade that state.
        self.runs.clear();
        self.session.check(true)?;
        if *self.failure.lock().unwrap() || !self.effects.lock().unwrap().is_empty() {
            return Err(failure("effect-consumption"));
        }
        if self
            .runtime
            .state()
            .conversation_run_locks
            .is_active(conversation)
            .await
        {
            return Err(failure("run-lock-not-released"));
        }
        Ok(())
    }
    async fn view(&self, conversation: &str) -> Result<Value, ReplayError> {
        if !self.runs.is_empty() {
            return Err(failure("assert-before-drain"));
        }
        let tip = self
            .runtime
            .facade()
            .active_branch_tip(conversation.into())
            .await
            .map_err(|_| failure("durable-tip"))?
            .ok_or_else(|| failure("missing-durable-tip"))?;
        let checkpoints = self
            .runtime
            .facade()
            .renderable_checkpoints(conversation.into())
            .await
            .map_err(|_| failure("durable-checkpoints"))?;
        let checkpoint = checkpoints
            .iter()
            .find(|c| c.meta.checkpoint_id == tip)
            .ok_or_else(|| failure("missing-selected-checkpoint"))?;
        let messages = &checkpoint.data.messages;
        let text: String = messages
            .iter()
            .filter(|m| m.role == "assistant")
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                SerializableContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let interruptions = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|c| matches!(c, SerializableContent::RuntimeInterrupted { .. }))
            .count();
        let errors = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|c| matches!(c, SerializableContent::RuntimeError { .. }))
            .count();
        let ids: HashSet<_> = messages.iter().map(|m| &m.id).collect();
        let tool_uses: Vec<_> = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                SerializableContent::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let tool_results: Vec<_> = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                SerializableContent::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => Some(json!({"tool_use_id":tool_use_id,"content":content})),
                _ => None,
            })
            .collect();
        let paired_tool_results = tool_results.iter().all(|result| {
            tool_uses
                .iter()
                .filter(|id| Some(**id) == result["tool_use_id"].as_str())
                .count()
                == 1
        }) && tool_uses.iter().all(|id| {
            tool_results
                .iter()
                .filter(|result| result["tool_use_id"] == *id)
                .count()
                == 1
        });
        let turn_response_message_id = serde_json::from_str::<Value>(&checkpoint.meta.metadata)
            .ok()
            .and_then(|metadata| {
                metadata["turn"]["response_message_id"]
                    .as_str()
                    .map(str::to_owned)
            });
        let retry_records = messages
            .iter()
            .filter_map(|m| m.items.as_ref())
            .filter_map(|items| serde_json::from_str::<Vec<Value>>(items).ok())
            .flatten()
            .filter(|item| item["type"] == "retry")
            .count();
        Ok(
            json!({"phase":checkpoint.data.phase,"assistant_text":text,"interruptions":interruptions,"errors":errors,"message_count":messages.len(),"unique_message_ids":ids.len() == messages.len() && messages.iter().all(|m| !m.id.is_empty()),"run_active":false,"messages":messages,"tool_call_count":tool_uses.len(),"tool_result_count":tool_results.len(),"paired_tool_results":paired_tool_results,"tool_results":tool_results,"retry_records":retry_records,"turn_response_message_id":turn_response_message_id}),
        )
    }
}

/// Every outcome enters the real Rig/Runtime path. Only model IO and declared
/// effect callbacks are scripted; the runner never assigns terminal state.
pub async fn run_case(case: &ReplayCase) -> ReplayReport {
    let mut report = ReplayReport {
        case_id: case.id.clone(),
        target: case.target.clone(),
        status: "passed".into(),
        step: None,
        assertion: None,
        code: None,
        assertions_passed: Vec::new(),
        steps_completed: 0,
        coverage: if case.target_version == 5 {
            "runtime-provider-effect-approval-retry-clock-and-persistence"
        } else if case.target_version == 4 {
            "runtime-provider-effect-approval-and-persistence"
        } else if case.target_version == 3 {
            "runtime-provider-effect-and-persistence"
        } else {
            "runtime-provider-and-persistence"
        }
        .into(),
    };
    let result = async {
        validate_case(case)?;
        let mut execution = Execution::new(case).await?;
        let records: HashMap<_, _> = case
            .records
            .iter()
            .map(|r| (r.record_id.as_str(), r))
            .collect();
        // IO sequence numbers are projected exactly as the validated session.
        let io: HashMap<_, _> = case
            .records
            .iter()
            .filter(|r| r.kind != "action")
            .cloned()
            .enumerate()
            .map(|(i, mut r)| {
                r.seq = i as u64 + 1;
                r.caused_by.retain(|id| {
                    !case
                        .records
                        .iter()
                        .any(|a| a.kind == "action" && a.record_id == *id)
                });
                (r.record_id.clone(), r)
            })
            .collect();
        for step in &case.schedule {
            report.step = Some(step.step.clone());
            match step.r#do.as_str() {
                "action" => {
                    let record = records[step.record.as_deref().unwrap()];
                    let action: RuntimeAction = serde_json::from_value(record.payload.clone())
                        .map_err(|_| failure("validated-action"))?;
                    match action {
                        RuntimeAction::Submit { input } => {
                            let facade = execution.runtime.facade();
                            let session = execution.session.clone();
                            execution.runs.push(tokio::spawn(async move {
                                let _ =
                                    scope_model_io(session, facade.submit_agent_input(input)).await;
                            }));
                        }
                        RuntimeAction::Cancel {
                            conversation_id,
                            after_event,
                        } => {
                            if after_event.name == super::control::RETRY {
                                let gate = execution.session.controls().retry_gate();
                                if gate
                                    .as_ref()
                                    .is_none_or(|gate| gate.fields != after_event.fields)
                                {
                                    return Err(failure("retry-cancel-gate"));
                                }
                            } else {
                                let mut observed = 0;
                                bounded(async {
                                    loop {
                                        let event = execution
                                            .events
                                            .recv()
                                            .await
                                            .map_err(|_| failure("event-observation-gap"))?;
                                        if event.name == after_event.name
                                            && after_event.fields.iter().all(|(key, value)| {
                                                event.payload.get(key) == Some(value)
                                            })
                                        {
                                            observed += 1;
                                            if observed == after_event.occurrence {
                                                return Ok::<_, ReplayError>(());
                                            }
                                        }
                                    }
                                })
                                .await??;
                            }
                            execution
                                .runtime
                                .facade()
                                .cancel_conversation(conversation_id)
                                .await
                                .map_err(|_| failure("canonical-cancel"))?;
                        }
                        RuntimeAction::Resume { request } => {
                            let facade = execution.runtime.facade();
                            let session = execution.session.clone();
                            execution.runs.push(tokio::spawn(async move {
                                let _ =
                                    scope_model_io(session, facade.resume_interrupt(request)).await;
                            }));
                        }
                    }
                }
                "await-request" => {
                    let request = step.request.as_deref().unwrap();
                    bounded(async {
                        while !execution.session.has_issued(request) {
                            execution.session.check(false)?;
                            tokio::task::yield_now().await;
                        }
                        Ok::<_, ReplayError>(())
                    })
                    .await??;
                }
                "await-observed" => {
                    let record = step.record.as_deref().unwrap();
                    bounded(async {
                        while !execution.session.controls().observed(record) {
                            execution.session.check(false)?;
                            tokio::task::yield_now().await;
                        }
                        Ok::<_, ReplayError>(())
                    })
                    .await??;
                }
                "resolve" | "reject" => {
                    let record = &io[step.record.as_deref().unwrap()];
                    execution.session.release(record)?;
                    if case.records.iter().any(|begin| {
                        begin.correlation == record.correlation
                            && [super::control::HANDOFF, super::control::RETRY]
                                .iter()
                                .any(|operation| begin.payload["operation"] == *operation)
                    }) {
                        bounded(async {
                            while !execution.session.controls().observed(&record.record_id) {
                                execution.session.check(false)?;
                                tokio::task::yield_now().await;
                            }
                            Ok::<_, ReplayError>(())
                        })
                        .await??;
                    }
                }
                "deliver" => {
                    let record = &io[step.record.as_deref().unwrap()];
                    if record.payload["event"] == "model.http.abandoned" {
                        bounded(async {
                            loop {
                                match execution.session.deliver(record) {
                                    Ok(()) => return Ok(()),
                                    Err(error) if error.code == "http-consumer-still-open" => {
                                        tokio::task::yield_now().await
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                        })
                        .await??;
                    } else {
                        execution.session.deliver(record)?;
                    }
                }
                "drain" => execution.drain(&case.initial.conversation_id).await?,
                "assert" => {
                    let assertion = case
                        .assertions
                        .iter()
                        .find(|a| Some(&a.id) == step.assertion.as_ref())
                        .unwrap();
                    let view = execution.view(&case.initial.conversation_id).await?;
                    let mut value = &view;
                    for key in &assertion.path {
                        value = match value {
                            Value::Array(array) => {
                                key.parse::<usize>().ok().and_then(|index| array.get(index))
                            }
                            _ => value.get(key),
                        }
                        .ok_or_else(|| ReplayError::new("assertion_failed", "assertion-path"))?;
                    }
                    if value != &assertion.equals {
                        report.assertion = Some(assertion.id.clone());
                        return Err(ReplayError::new("assertion_failed", "assertion-equality"));
                    }
                    report.assertions_passed.push(assertion.id.clone());
                }
                _ => unreachable!("validated schedule"),
            }
            execution.session.check(false)?;
            report.steps_completed += 1;
        }
        if !execution.runs.is_empty() {
            return Err(failure("undrained-runtime"));
        }
        execution.session.check(true)?;
        Ok::<_, ReplayError>(())
    }
    .await;
    if let Err(error) = result {
        report.status = error.status.into();
        report.code = Some(error.code.into());
    }
    report
}
