//! Explicit incident lifecycle around the ordinary facade and run guard.
use super::{
    artifact::{fixed_read, private_create},
    contract::admit_json,
    *,
};
use crate::{
    config::Config,
    events::{EventSink, EventSinkError},
    state::AppState,
    AgentInputRequest, OpenAgentRuntime, RuntimeEvent, RuntimeEventBus,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
};
use tokio::io::AsyncWriteExt;

fn error(code: &'static str) -> ReplayError {
    ReplayError::new("capture_incomplete", code)
}
#[derive(Clone, Default)]
pub(crate) struct CaptureRegistry(
    Arc<Mutex<HashMap<String, Arc<ActiveCapture>>>>,
    Arc<tokio::sync::Mutex<()>>,
);
impl CaptureRegistry {
    pub(crate) fn get(&self, conversation: &str) -> Option<Arc<ActiveCapture>> {
        self.0.lock().unwrap().get(conversation).cloned()
    }
    fn remove(&self, conversation: &str, owner: &Arc<ActiveCapture>) {
        let mut map = self.0.lock().unwrap();
        if map
            .get(conversation)
            .is_some_and(|active| Arc::ptr_eq(active, owner))
        {
            map.remove(conversation);
        }
    }
    pub(crate) fn invalidate(&self, conversation: &str, reason: &str) {
        if let Some(active) = self.get(conversation) {
            active.session.invalidate(reason);
        }
    }
    pub(crate) fn invalidate_all(&self, reason: &str) {
        for active in self.0.lock().unwrap().values() {
            active.session.invalidate(reason);
        }
    }
    pub(crate) fn invalidate_branch(&self, branch: &str) {
        for active in self.0.lock().unwrap().values() {
            if active
                .initial
                .anchor
                .as_ref()
                .unwrap()
                .branches
                .iter()
                .any(|candidate| candidate.id == branch)
            {
                active.session.invalidate("capture-branch-mutation");
            }
        }
    }
}
pub(crate) struct CaptureEventSink {
    pub bus: RuntimeEventBus,
    pub registry: CaptureRegistry,
}
impl EventSink for CaptureEventSink {
    fn emit(&self, event: RuntimeEvent) -> Result<(), EventSinkError> {
        super::control::observe_event(&event);
        if let Some(active) = event.payload["conv_id"]
            .as_str()
            .and_then(|id| self.registry.get(id))
        {
            active.observe(&event);
        }
        self.bus.emit(event)
    }
}
pub(crate) struct ActiveCapture {
    session: ModelIoSession,
    initial: RuntimeInitial,
    config: Config,
    workspace: Option<String>,
    gates: Mutex<(HashMap<String, usize>, Option<EventGate>)>,
    lifecycle: Mutex<CaptureLifecycle>,
    terminal: Mutex<Option<String>>,
}
#[derive(Default)]
struct CaptureLifecycle {
    closed: bool,
    running: usize,
    submissions: usize,
}
impl ActiveCapture {
    pub(crate) fn commit_terminal(&self, checkpoint: &str) {
        *self.terminal.lock().unwrap() = Some(checkpoint.into());
    }
    pub(crate) fn session(&self) -> ModelIoSession {
        self.session.clone()
    }
    pub(crate) fn resume(
        self: &Arc<Self>,
        request: &openagent_protocol::ResumeInterruptRequest,
    ) -> Option<CaptureSubmission> {
        let mut lifecycle = self.lifecycle.lock().unwrap();
        if lifecycle.closed {
            return None;
        }
        lifecycle.running += 1;
        if self.initial.approvals.is_none() || request.conv_id != self.initial.conversation_id {
            self.session.invalidate("capture-resume-profile");
        }
        // Admit the response's narrow schema before an action can enter the
        // live journal; unsupported reply text must not leak into its prefix.
        if let Err(error) = super::control::validate_input(
            super::control::RESUME,
            &serde_json::to_value(request).expect("resume input"),
        ) {
            self.session.invalidate(error.code);
        }
        self.session.record(
            "action",
            "user-resume",
            serde_json::to_value(RuntimeAction::Resume {
                request: request.clone(),
            })
            .expect("resume action"),
        );
        Some(CaptureSubmission {
            active: self.clone(),
            finished: false,
        })
    }
    pub(crate) fn submit(
        self: &Arc<Self>,
        request: &AgentInputRequest,
    ) -> Option<CaptureSubmission> {
        let mut lifecycle = self.lifecycle.lock().unwrap();
        if lifecycle.closed {
            return None;
        }
        lifecycle.running += 1;
        if lifecycle.submissions != 0 {
            self.session.invalidate("multiple-submissions");
        }
        lifecycle.submissions += 1;
        let anchor = self.initial.anchor.as_ref().expect("armed anchor");
        if request.conv_id != self.initial.conversation_id
            || !anchor.permits_parent(
                request.parent_checkpoint_id.as_deref(),
                request.branch_id.as_deref(),
            )
            || request.text.trim().is_empty()
            || request.text.starts_with('/')
            || !openagent_protocol::extract_mentions(&request.text).is_empty()
            || !request.attachments.is_empty()
            || !request.contexts.is_empty()
            || request.model_binding.is_some()
            || request.user_message_id.as_deref().is_none_or(str::is_empty)
            || request
                .assistant_message_id
                .as_deref()
                .is_none_or(str::is_empty)
        {
            self.session.invalidate("unsupported-captured-input");
        }
        self.session.record(
            "action",
            "user-input",
            serde_json::to_value(RuntimeAction::Submit {
                input: request.clone(),
            })
            .expect("typed input"),
        );
        Some(CaptureSubmission {
            active: self.clone(),
            finished: false,
        })
    }
    // Called after canonical run acquisition, before any snapshot mutation.
    pub(crate) async fn validate_execution_cut(&self, state: &AppState) {
        if serde_json::to_value(&*state.config.lock().await).ok()
            != serde_json::to_value(&self.config).ok()
            || *state.current_workspace.lock().await != self.workspace
        {
            self.session.invalidate("capture-configuration-changed");
            return;
        }
        let definitions = state.tool_server.lock().await.get_tool_defs(None).await;
        if definitions
            .ok()
            .and_then(|definitions| serde_json::to_value(definitions).ok())
            != serde_json::to_value(&self.initial.tools).ok()
        {
            self.session.invalidate("capture-tool-registry-changed");
        }
        let memory = state.conversation_memory.lock().await;
        let current = match memory.as_ref() {
            Some(memory) => read_runtime_anchor(memory, &self.initial.conversation_id).await,
            None => Err(error("capture-store-missing")),
        };
        if current
            .ok()
            .and_then(|anchor| serde_json::to_value(anchor).ok())
            != serde_json::to_value(self.initial.anchor.as_ref().unwrap()).ok()
        {
            self.session.invalidate("capture-anchor-changed");
        }
    }
    pub(crate) async fn validate_resume_cut(&self, state: &AppState) {
        if serde_json::to_value(&*state.config.lock().await).ok()
            != serde_json::to_value(&self.config).ok()
            || *state.current_workspace.lock().await != self.workspace
        {
            self.session.invalidate("capture-configuration-changed");
        }
        let definitions = state.tool_server.lock().await.get_tool_defs(None).await;
        if definitions
            .ok()
            .and_then(|definitions| serde_json::to_value(definitions).ok())
            != serde_json::to_value(&self.initial.tools).ok()
        {
            self.session.invalidate("capture-tool-registry-changed");
        }
        let memory = state.conversation_memory.lock().await;
        let checkpoint = match memory.as_ref() {
            Some(memory) => memory
                .get_interrupt_resume_checkpoint(self.initial.conversation_id.clone(), None)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.0.checkpoint_id.as_str())
            != self.terminal.lock().unwrap().as_deref()
        {
            self.session.invalidate("capture-resume-tip-changed");
        }
    }
    pub(crate) fn validate_tool_definitions(
        &self,
        definitions: &[rig::completion::ToolDefinition],
    ) {
        let current: Vec<_> = definitions
            .iter()
            .filter(|tool| tool.name != "load_tool")
            .map(|tool| tool.name.as_str())
            .collect();
        let captured: Vec<_> = self
            .initial
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        if current != captured {
            self.session.invalidate("capture-tool-registry-changed");
        }
    }
    fn observe(&self, event: &RuntimeEvent) {
        if ["chat-tool-call", "chat-tool-result"].contains(&event.name.as_str()) {
            if self.initial.tools.is_empty() {
                self.session.invalidate("capture-effect-adapter");
            }
            return;
        }
        if !["chat-chunk", "chat-thinking-chunk"].contains(&event.name.as_str()) {
            return;
        }
        let Some(text) = event.payload["text"].as_str() else {
            self.session.invalidate("capture-event-profile");
            return;
        };
        let fields =
            serde_json::from_value(json!({"conv_id":self.initial.conversation_id,"text":text}))
                .expect("gate fields");
        let mut gates = self.gates.lock().unwrap();
        let key = serde_json::to_string(&(event.name.as_str(), &fields)).expect("gate key");
        if gates.0.len() >= 10000 || key.len() > 1024 * 1024 {
            self.session.invalidate("capture-gate-budget");
            return;
        }
        let count = gates
            .0
            .entry(format!("{:x}", Sha256::digest(key.as_bytes())))
            .or_default();
        *count += 1;
        if *count > 10000 {
            self.session.invalidate("capture-gate-budget");
            return;
        }
        let occurrence = *count;
        gates.1 = Some(EventGate {
            name: event.name.clone(),
            fields,
            occurrence,
        });
    }
    pub(crate) fn cancel(&self) {
        let lifecycle = self.lifecycle.lock().unwrap();
        if lifecycle.closed {
            return;
        }
        let gate = self
            .session
            .controls()
            .retry_gate()
            .or_else(|| self.gates.lock().unwrap().1.clone());
        match gate {
            Some(after_event) if lifecycle.running == 1 => self.session.record(
                "action",
                "user-cancel",
                serde_json::to_value(RuntimeAction::Cancel {
                    conversation_id: self.initial.conversation_id.clone(),
                    after_event,
                })
                .expect("typed cancel"),
            ),
            _ => self.session.invalidate("cancel-without-observed-gate"),
        }
    }
}
pub(crate) struct CaptureSubmission {
    active: Arc<ActiveCapture>,
    finished: bool,
}
impl CaptureSubmission {
    pub(crate) fn finish(&mut self) {
        self.finished = true;
    }
}
impl Drop for CaptureSubmission {
    fn drop(&mut self) {
        if !self.finished {
            self.active.session.invalidate("submission-future-dropped");
        }
        self.active.lifecycle.lock().unwrap().running -= 1;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCaptureManifest {
    pub session_id: String,
    pub version: u32,
    pub source_revision: String,
    pub target_version: u32,
    pub runtime_replayable: bool,
    pub initial_sha256: String,
    pub journal_sha256: String,
    pub committed_seq: u64,
}
pub struct RuntimeCapture {
    runtime: Arc<OpenAgentRuntime>,
    active: Arc<ActiveCapture>,
    journal: Option<LiveModelCapture>,
    directory: PathBuf,
    manifest: RuntimeCaptureManifest,
    finished: bool,
    publication: Arc<AtomicU8>,
}
impl Drop for RuntimeCapture {
    fn drop(&mut self) {
        self.runtime
            .state()
            .fault_captures
            .remove(&self.active.initial.conversation_id, &self.active);
        if !self.finished
            && self
                .publication
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.active
                .session
                .invalidate("runtime-capture-owner-dropped");
        }
    }
}
impl RuntimeCapture {
    /// Product hosts select this explicit private root. No global discovery or
    /// persisted switch is performed by the reusable Runtime.
    pub async fn start(
        runtime: Arc<OpenAgentRuntime>,
        root: &Path,
        conversation: &str,
        source_revision: &str,
        include_private_content: bool,
    ) -> Result<Self, ReplayError> {
        if !include_private_content {
            return Err(ReplayError::new(
                "unsupported",
                "private-content-opt-in-required",
            ));
        }
        let state = runtime.state();
        let _arming = state.fault_captures.1.lock().await;
        let _guard = state
            .conversation_run_locks
            .try_acquire(conversation)
            .await
            .map_err(|_| error("capture-active-run"))?;
        if state.fault_captures.get(conversation).is_some() {
            return Err(error("capture-already-armed"));
        }
        let root = super::artifact::canonical_directory(root).await?;
        let mut retained = tokio::fs::read_dir(&root)
            .await
            .map_err(|_| error("capture-root-read"))?;
        let mut count = 0;
        while let Some(entry) = retained
            .next_entry()
            .await
            .map_err(|_| error("capture-root-read"))?
        {
            if entry
                .file_type()
                .await
                .map_err(|_| error("capture-root-read"))?
                .is_dir()
            {
                count += 1;
                if count >= 16 {
                    return Err(error("capture-retention-limit"));
                }
            }
        }
        let config = state.config.lock().await.clone();
        let binding = &config.defaults.chat_model;
        let provider = config
            .providers
            .iter()
            .find(|provider| provider.id == binding.provider_id && provider.enabled)
            .ok_or_else(|| error("capture-model-binding"))?;
        if !["openai", "ollama"].contains(&provider.provider.as_str())
            || (provider.provider == "openai"
                && provider.openai_api_mode != crate::config::OpenAiApiMode::Responses)
            || state.model_backends.contains_key(&provider.id)
            || state.agent_plugin_roots.is_some()
            || !state.mcp_join_handles.lock().await.is_empty()
            || config.context_compaction_enabled
            || config.memory_retrieval_enabled
            || config.multi_agent_v2.enabled
            || config.model_retry.retry_count > 10
            || config.model_retry.chat_queue.len() > 10
            || (config.approval_mode == crate::config::ApprovalMode::Auto
                && config.model_retry.retry_delay_ms != 0)
            || !config.model_retry.flash_queue.is_empty()
            || !config.automation_hooks.is_empty()
            || config.flash_agents.title.enabled
            || config.flash_agents.memory.enabled
            || config.flash_agents.suggestions.enabled
            || config.flash_agents.hook.enabled
            || (config.flash_agents.tool_approval.enabled
                && config.approval_mode != crate::config::ApprovalMode::Auto)
        {
            return Err(ReplayError::new("unsupported", "capture-runtime-profile"));
        }
        // Effect adapters are qualified separately. A bare provider-only
        // capture cannot claim that a tool definition/effect was reproduced.
        let tools = state
            .tool_server
            .lock()
            .await
            .get_tool_defs(None)
            .await
            .map_err(|_| error("capture-tool-registry"))?;
        if tools.len() > 1
            || tools
                .iter()
                .any(|tool| tool.name != "echo" || !tool.parameters.is_object())
        {
            return Err(ReplayError::new("unsupported", "capture-effect-adapter"));
        }
        let memory = state.conversation_memory.lock().await;
        let anchor = read_runtime_anchor(
            memory
                .as_ref()
                .ok_or_else(|| error("capture-store-missing"))?,
            conversation,
        )
        .await?;
        drop(memory);
        let initial = RuntimeInitial {
            retry_models: config
                .model_retry
                .chat_queue
                .iter()
                .map(|queued| {
                    if queued.provider_id != binding.provider_id {
                        return Err(ReplayError::new("unsupported", "capture-retry-provider"));
                    }
                    let agent = crate::config::agent_for_binding(&config, queued)
                        .map_err(|_| error("capture-retry-binding"))?;
                    Ok(RuntimeRetryModel {
                        model: agent.model,
                        reasoning_effort: agent.reasoning_effort,
                        supports_reasoning_effort: agent.supports_reasoning_effort,
                        supports_vision: agent.supports_vision,
                    })
                })
                .collect::<Result<Vec<_>, ReplayError>>()?,
            approvals: if config.approval_mode == crate::config::ApprovalMode::Off {
                None
            } else {
                let classifier = if config.approval_mode == crate::config::ApprovalMode::Auto {
                    if config.defaults.flash_model.provider_id != binding.provider_id {
                        return Err(ReplayError::new(
                            "unsupported",
                            "capture-classifier-provider",
                        ));
                    }
                    Some(
                        crate::commands::effective_flash_agent_config(&config)
                            .map_err(|_| error("capture-classifier-binding"))?,
                    )
                } else {
                    None
                };
                Some(RuntimeApprovalSettings {
                    mode: config.approval_mode,
                    prompt: config.flash_agents.tool_approval.prompt.clone(),
                    classifier_model: classifier.as_ref().map(|agent| agent.model.clone()),
                    classifier_reasoning_effort: classifier
                        .as_ref()
                        .and_then(|agent| agent.reasoning_effort),
                    classifier_supports_reasoning_effort: classifier
                        .as_ref()
                        .is_some_and(|agent| agent.supports_reasoning_effort),
                    classifier_supports_vision: classifier
                        .as_ref()
                        .is_some_and(|agent| agent.supports_vision),
                })
            },
            settings: {
                let agent = crate::config::agent_for_binding(&config, binding)
                    .map_err(|_| error("capture-model-binding"))?;
                Some(RuntimeReplaySettings {
                    agent_turn_limit_enabled: config.agent_turn_limit_enabled,
                    agent_max_turns: config.agent_max_turns,
                    reasoning_effort: agent.reasoning_effort,
                    supports_reasoning_effort: agent.supports_reasoning_effort,
                    supports_vision: agent.supports_vision,
                })
            },
            provider: provider.provider.clone(),
            model: binding.model.clone(),
            language: config.language.clone(),
            retry_count: config.model_retry.retry_count,
            retry_delay_ms: config.model_retry.retry_delay_ms,
            conversation_id: conversation.into(),
            anchor: Some(anchor),
            tools,
            effects: vec![],
        };
        let bytes =
            serde_json::to_vec(&initial).map_err(|_| error("capture-initial-serialization"))?;
        admit_json(&serde_json::to_value(&initial).expect("initial JSON"), 0)?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(error("capture-initial-budget"));
        }
        let journal = LiveModelCapture::start(&root, source_revision, true).await?;
        let target_version = if initial.retry_delay_ms != 0 || !initial.retry_models.is_empty() {
            5
        } else if initial.approvals.is_some() {
            4
        } else if initial.tools.is_empty() {
            2
        } else {
            3
        };
        if target_version >= 3 {
            journal.session().enable_effects();
        }
        if target_version >= 4 {
            journal.session().controls().enable();
        }
        let directory = journal.directory().to_owned();
        let mut file = private_create(&directory.join("initial.json")).await?;
        file.write_all(&bytes)
            .await
            .map_err(|_| error("capture-initial-write"))?;
        file.sync_all()
            .await
            .map_err(|_| error("capture-initial-sync"))?;
        let manifest = RuntimeCaptureManifest {
            session_id: directory
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            version: 1,
            source_revision: source_revision.into(),
            target_version,
            runtime_replayable: false,
            initial_sha256: format!("{:x}", Sha256::digest(&bytes)),
            journal_sha256: String::new(),
            committed_seq: 0,
        };
        write_manifest(&directory, "runtime-manifest", &manifest).await?;
        let active = Arc::new(ActiveCapture {
            session: journal.session(),
            initial,
            config,
            workspace: state.current_workspace.lock().await.clone(),
            gates: Mutex::new((HashMap::new(), None)),
            lifecycle: Mutex::new(CaptureLifecycle::default()),
            terminal: Mutex::new(None),
        });
        state
            .fault_captures
            .0
            .lock()
            .unwrap()
            .insert(conversation.into(), active.clone());
        drop(_guard);
        drop(_arming);
        Ok(Self {
            runtime,
            active,
            journal: Some(journal),
            directory,
            manifest,
            finished: false,
            publication: Arc::new(AtomicU8::new(0)),
        })
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn status(&self) -> ModelJournalStatus {
        self.journal.as_ref().expect("live journal").status()
    }
    pub fn control_status(&self) -> super::control::RuntimeControlStatus {
        self.active.session.control_status()
    }
    pub async fn finish(mut self) -> Result<RuntimeCaptureManifest, ReplayError> {
        let state = self.runtime.state();
        let _guard = state
            .conversation_run_locks
            .try_acquire(&self.active.initial.conversation_id)
            .await
            .map_err(|_| error("capture-active-run"))?;
        state
            .fault_captures
            .remove(&self.active.initial.conversation_id, &self.active);
        {
            let mut lifecycle = self.active.lifecycle.lock().unwrap();
            lifecycle.closed = true;
            if lifecycle.running != 0 || lifecycle.submissions != 1 {
                return Err(error("capture-input-lifecycle"));
            }
        }
        if serde_json::to_value(&*state.config.lock().await).ok()
            != serde_json::to_value(&self.active.config).ok()
            || *state.current_workspace.lock().await != self.active.workspace
        {
            return Err(error("capture-configuration-changed"));
        }
        let journal = self.journal.take().expect("owned journal");
        let manifest = journal.finish().await?;
        let (_, records) = read_model_capture(&self.directory).await?;
        if !records.iter().any(|record| {
            record.kind == "request.begin" && record.payload["operation"] == "model.http"
        }) {
            return Err(error("capture-no-model-request"));
        }
        let memory = state.conversation_memory.lock().await;
        let terminal = memory
            .as_ref()
            .ok_or_else(|| error("capture-store-missing"))?
            .get_interrupt_resume_checkpoint(self.active.initial.conversation_id.clone(), None)
            .await
            .map_err(|_| error("capture-terminal-read"))?
            .ok_or_else(|| error("capture-terminal-missing"))?;
        if terminal.0.checkpoint_id == self.active.initial.anchor.as_ref().unwrap().active_tip
            || self.active.terminal.lock().unwrap().as_deref()
                != Some(terminal.0.checkpoint_id.as_str())
            || !matches!(
                terminal.1.phase,
                Some(
                    crate::checkpoint::CheckpointPhase::FinalCompleted
                        | crate::checkpoint::CheckpointPhase::FinalCancelled
                        | crate::checkpoint::CheckpointPhase::FinalFailed
                )
            )
        {
            return Err(error("capture-terminal-not-committed"));
        }
        if terminal
            .1
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|content| match content {
                crate::checkpoint::SerializableContent::ToolUse { name, .. } => name != "echo",
                crate::checkpoint::SerializableContent::ToolResult { meta, .. } => meta.is_some(),
                _ => false,
            })
        {
            return Err(error("capture-effect-metadata-capability"));
        }
        drop(memory);
        // Target qualification must include actual recorded actions. We never
        // infer an input or cancellation from terminal snapshots/model bytes.
        let mut probe = case_from_capture(
            self.active.initial.clone(),
            records,
            "qualification",
            vec![ReplayAssertion {
                id: "probe".into(),
                path: vec!["phase".into()],
                equals: json!("independently-reviewed-later"),
            }],
        );
        probe.target_version = self.manifest.target_version;
        probe.provenance = Some(RuntimeCaptureProvenance {
            source_revision: self.manifest.source_revision.clone(),
            session_id: self.manifest.session_id.clone(),
            initial_sha256: self.manifest.initial_sha256.clone(),
            journal_sha256: manifest.journal_sha256.clone(),
        });
        validate_case(&probe)?;
        self.manifest.runtime_replayable = true;
        self.manifest.journal_sha256 = manifest.journal_sha256;
        self.manifest.committed_seq = manifest.committed_seq;
        prepare_manifest(&self.directory, "runtime-finalized", &self.manifest).await?;
        let publication = self.publication.clone();
        let directory = self.directory.clone();
        tokio::task::spawn_blocking(move || {
            publication
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| error("runtime-publication-aborted"))?;
            std::fs::rename(
                directory.join("runtime-finalized.tmp"),
                directory.join("runtime-finalized.json"),
            )
            .map_err(|_| error("runtime-publication-failed"))?;
            publication.store(3, Ordering::Release);
            Ok::<_, ReplayError>(())
        })
        .await
        .map_err(|_| error("runtime-publication-task"))??;
        self.finished = true;
        Ok(self.manifest.clone())
    }
}
async fn write_manifest(
    directory: &Path,
    name: &str,
    manifest: &RuntimeCaptureManifest,
) -> Result<(), ReplayError> {
    prepare_manifest(directory, name, manifest).await?;
    tokio::fs::rename(
        directory.join(format!("{name}.tmp")),
        directory.join(format!("{name}.json")),
    )
    .await
    .map_err(|_| error("runtime-manifest-publish"))
}
async fn prepare_manifest(
    directory: &Path,
    name: &str,
    manifest: &RuntimeCaptureManifest,
) -> Result<(), ReplayError> {
    let mut file = private_create(&directory.join(format!("{name}.tmp"))).await?;
    file.write_all(&serde_json::to_vec(manifest).expect("manifest JSON"))
        .await
        .map_err(|_| error("runtime-manifest-write"))?;
    file.sync_all()
        .await
        .map_err(|_| error("runtime-manifest-sync"))?;
    drop(file);
    Ok(())
}
/// Read only. Expectations are supplied separately and never inferred from the
/// faulty outcome; publishing a case remains an explicit private-content review.
pub async fn read_runtime_capture(
    directory: &Path,
    id: &str,
    assertions: Vec<ReplayAssertion>,
) -> Result<ReplayCase, ReplayError> {
    let directory = super::artifact::canonical_directory(directory).await?;
    let directory = directory.as_path();
    let (model, records) = read_model_capture(directory).await?;
    let manifest: RuntimeCaptureManifest =
        serde_json::from_slice(&fixed_read(directory, "runtime-finalized.json", 65536).await?)
            .map_err(|_| error("runtime-capture-manifest"))?;
    let bytes = fixed_read(directory, "initial.json", 16 * 1024 * 1024).await?;
    if manifest.version != 1
        || manifest.session_id != model.session_id
        || ![2, 3, 4, 5].contains(&manifest.target_version)
        || !manifest.runtime_replayable
        || manifest.source_revision != model.source_revision
        || manifest.journal_sha256 != model.journal_sha256
        || manifest.committed_seq != model.committed_seq
        || manifest.initial_sha256 != format!("{:x}", Sha256::digest(&bytes))
    {
        return Err(error("runtime-capture-integrity"));
    }
    let initial: RuntimeInitial =
        serde_json::from_slice(&bytes).map_err(|_| error("runtime-capture-initial"))?;
    let mut case = case_from_capture(initial, records, id, assertions);
    case.target_version = manifest.target_version;
    case.provenance = Some(RuntimeCaptureProvenance {
        source_revision: manifest.source_revision,
        session_id: manifest.session_id,
        initial_sha256: manifest.initial_sha256,
        journal_sha256: manifest.journal_sha256,
    });
    validate_case(&case)?;
    Ok(case)
}
fn case_from_capture(
    initial: RuntimeInitial,
    records: Vec<Record>,
    id: &str,
    assertions: Vec<ReplayAssertion>,
) -> ReplayCase {
    let mut schedule: Vec<ReplayStep> = vec![];
    let mut add = |operation: &str,
                   record: Option<String>,
                   request: Option<String>,
                   assertion: Option<String>| {
        schedule.push(ReplayStep {
            step: format!("step-{}", schedule.len() + 1),
            r#do: operation.into(),
            record,
            request,
            assertion,
            after: schedule
                .last()
                .map(|step| vec![step.step.clone()])
                .unwrap_or_default(),
        });
    };
    for record in &records {
        let observed_outcome = ["request.resolve", "request.reject"]
            .contains(&record.kind.as_str())
            && records.iter().any(|begin| {
                begin.correlation == record.correlation
                    && (begin.payload["operation"] == super::control::RESUME
                        || (begin.payload["operation"] == super::control::RETRY
                            && record.payload["output"]["cancelled"] == true))
            });
        if observed_outcome {
            add("await-observed", Some(record.record_id.clone()), None, None);
            continue;
        }
        match record.kind.as_str() {
            "action" => add("action", Some(record.record_id.clone()), None, None),
            "request.begin" => add(
                "await-request",
                None,
                Some(record.correlation.clone()),
                None,
            ),
            "request.resolve" => add("resolve", Some(record.record_id.clone()), None, None),
            "request.reject" => add("reject", Some(record.record_id.clone()), None, None),
            "event.deliver"
                if [
                    super::control::ACQUIRED,
                    super::control::WAITING,
                    super::control::APPROVAL,
                ]
                .iter()
                .any(|event| record.payload["event"] == *event) =>
            {
                add("await-observed", Some(record.record_id.clone()), None, None)
            }
            "event.deliver"
                if record.payload["event"]
                    .as_str()
                    .is_some_and(|event| event.starts_with("model.http.")) =>
            {
                add("deliver", Some(record.record_id.clone()), None, None)
            }
            _ => {}
        }
    }
    add("drain", None, None, None);
    for assertion in &assertions {
        add("assert", None, None, Some(assertion.id.clone()));
    }
    ReplayCase {
        provenance: None,
        format_version: 1,
        target: "runtime".into(),
        target_version: 2,
        id: id.into(),
        completeness: "full".into(),
        allowed_pending: vec![],
        initial,
        records,
        schedule,
        assertions,
    }
}
