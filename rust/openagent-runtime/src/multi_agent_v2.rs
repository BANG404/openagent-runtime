//! Codex Multi-Agent V2 collaboration tools.
//!
//! The runtime already has durable child conversations and cancellation
//! propagation. This module adds the V2 control surface on top of those
//! primitives without introducing a second transcript or a message board.

use crate::cancellation::register_child_cancellation;
use crate::checkpoint::{BranchMeta, ChatMessageRecord, CheckpointData, ConversationMeta};
use crate::commands::{
    send_chat_message_inner_with_profile, BackendChatMessagePersistence, ChatRunProfile,
};
use crate::config::{Config, ReasoningEffort};
use crate::conversation_memory::{ConversationMemory, SubAgentPersistedConfig};
use crate::state::{ChatCancellation, OpenAgentRuntime, SharedRuntimeHandle};
use crate::tools::{ToolCallError, WorkspaceArc, ACTIVE_CONV_ID};
use openagent_protocol::ChatModelBinding;
use rig::tool::Tool;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Mutex};

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// The Codex V2 collaboration contract is part of the model-facing Runtime
/// prompt. Keep it separate from plugin metadata so the model can use the
/// built-in tools even when no Agent Plugin is installed.
pub(crate) fn usage_hint(language: &str, subagent: bool) -> &'static str {
    match (language == "en", subagent) {
        (true, false) => {
            "## Multi-Agent Collaboration\n\nYou are `/root`, the primary agent for this conversation. For complex work with independent, well-bounded subtasks or a useful independent review, delegate with `spawn_agent`; use a unique `task_name`, then coordinate with `list_agents`, `wait_agent`, `send_message`, `followup_task`, and `interrupt_agent`. Keep simple work in the current turn and do not split it for ceremony. Child agents share the current workspace, so coordinate ownership and combine their results before replying to the user. `spawn_agent` creates a Runtime task without a saved role binding. Plugins create role-bound participant conversations through the generic conversation bridge; spawning a task does not join a plugin group."
        }
        (false, false) => {
            "## 多智能体协作\n\n你是当前会话的 `/root` 主智能体。对于复杂、边界清晰且可以并行处理的子任务，或需要独立审查的工作，使用 `spawn_agent` 委托；为每个子代理使用唯一的 `task_name`，再用 `list_agents`、`wait_agent`、`send_message`、`followup_task` 和 `interrupt_agent` 协调。简单任务直接在当前回合完成，不要为了形式拆分。子代理共享当前工作区，最终需要整合结果后再回复用户。`spawn_agent` 创建不绑定已保存角色的 Runtime 子任务。插件通过通用会话桥接创建绑定角色的参与者会话；创建子任务不会加入插件群组。"
        }
        (true, true) => {
            "## Multi-Agent Collaboration\n\nYou are a child agent in a Codex-style agent tree. Complete the assigned task independently, keep your work scoped to the request, and report a concise result in your final response for the parent agent. You may spawn descendants for clearly separable work when useful; use the agent paths and coordination tools to communicate with the parent and sibling agents."
        }
        (false, true) => {
            "## 多智能体协作\n\n你是 Codex 风格智能体树中的子代理。独立完成分配的任务，保持改动范围与请求一致，并在最终回复中向父代理报告简洁结果。对于边界清晰的子任务，可以继续创建后代代理；使用智能体路径和协作工具与父代理及兄弟代理沟通。"
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SubAgentSnapshot {
    pub agent_id: String,
    pub task_name: String,
    /// Canonical Codex-style path, for example `/root/research/parser`.
    pub agent_path: String,
    pub status: String,
    pub parent_conv_id: Option<String>,
    pub last_message: Option<String>,
}

#[derive(Clone, Debug)]
struct SubAgentRecord {
    snapshot: SubAgentSnapshot,
    output: String,
    branch_id: String,
    model_binding: Option<ChatModelBinding>,
    reasoning_effort: Option<ReasoningEffort>,
}

/// Live coordination state. ConversationMemory remains authoritative for
/// transcript restoration; unloaded child conversations are hydrated on demand.
#[derive(Default)]
pub struct SubAgentRegistry {
    records: Mutex<HashMap<String, SubAgentRecord>>,
    spawn_lock: Mutex<()>,
    activity: Mutex<HashMap<String, watch::Sender<u64>>>,
}

fn normalize_agent_path(current: &str, reference: &str) -> Option<String> {
    let mut parts = if reference.starts_with('/') {
        Vec::new()
    } else {
        current
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    for part in reference.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.len() <= 1 {
                    return None;
                }
                parts.pop();
            }
            value if !value.chars().any(char::is_control) => parts.push(value.to_string()),
            _ => return None,
        }
    }
    (!parts.is_empty() && parts.first().is_some_and(|part| part == "root"))
        .then(|| format!("/{}", parts.join("/")))
}

impl SubAgentRegistry {
    async fn activity_receiver(&self, parent_conv_id: &str) -> watch::Receiver<u64> {
        let mut activity = self.activity.lock().await;
        activity
            .entry(parent_conv_id.to_string())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe()
    }

    async fn bump_activity(&self, parent_conv_id: Option<&str>) {
        let Some(parent_conv_id) = parent_conv_id else {
            return;
        };
        let mut activity = self.activity.lock().await;
        let sender = activity
            .entry(parent_conv_id.to_string())
            .or_insert_with(|| watch::channel(0).0);
        sender.send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    async fn insert(
        &self,
        snapshot: SubAgentSnapshot,
        branch_id: String,
        model_binding: Option<ChatModelBinding>,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        let parent_conv_id = snapshot.parent_conv_id.clone();
        self.records.lock().await.insert(
            snapshot.agent_id.clone(),
            SubAgentRecord {
                snapshot,
                output: String::new(),
                branch_id,
                model_binding,
                reasoning_effort,
            },
        );
        self.bump_activity(parent_conv_id.as_deref()).await;
    }

    async fn update(&self, agent_id: &str, status: &str, output: Option<String>) {
        let parent_conv_id = {
            let mut records = self.records.lock().await;
            let parent_conv_id = records
                .get(agent_id)
                .and_then(|record| record.snapshot.parent_conv_id.clone());
            if let Some(record) = records.get_mut(agent_id) {
                record.snapshot.status = status.to_string();
                if let Some(output) = output {
                    record.output = output.clone();
                    record.snapshot.last_message = (!output.trim().is_empty()).then_some(output);
                }
            }
            parent_conv_id
        };
        self.bump_activity(parent_conv_id.as_deref()).await;
    }

    async fn get(
        &self,
        agent_id: &str,
    ) -> Option<(
        SubAgentSnapshot,
        String,
        String,
        Option<ChatModelBinding>,
        Option<ReasoningEffort>,
    )> {
        self.records.lock().await.get(agent_id).map(|record| {
            (
                record.snapshot.clone(),
                record.output.clone(),
                record.branch_id.clone(),
                record.model_binding.clone(),
                record.reasoning_effort,
            )
        })
    }

    async fn hydrate(
        &self,
        memory: &ConversationMemory,
        parent_conv_id: &str,
        workspace: Option<String>,
    ) -> anyhow::Result<()> {
        let conversations = memory.get_conversations(workspace).await?;
        let metadata_by_id = conversations
            .iter()
            .map(|conversation| (conversation.id.clone(), conversation))
            .collect::<HashMap<_, _>>();
        let root_id = std::iter::successors(Some(parent_conv_id.to_string()), |id| {
            metadata_by_id
                .get(id)
                .and_then(|conversation| conversation.parent_conv_id.clone())
        })
        .last()
        .unwrap_or_else(|| parent_conv_id.to_string());

        let mut task_names = HashMap::new();
        for conversation in &conversations {
            if conversation.flow_kind.as_deref() != Some("subagent_v2") {
                continue;
            }
            let persisted_config = memory.get_subagent_config(conversation.id.clone()).await?;
            let task_name = persisted_config
                .as_ref()
                .and_then(|config| config.task_name.clone())
                .unwrap_or_else(|| {
                    conversation
                        .title
                        .split_once(" · ")
                        .map_or_else(|| conversation.title.clone(), |(name, _)| name.to_string())
                });
            task_names.insert(conversation.id.clone(), task_name);
        }

        fn belongs_to_root(
            id: &str,
            root_id: &str,
            metadata_by_id: &HashMap<String, &crate::checkpoint::ConversationMeta>,
        ) -> bool {
            let mut current = id;
            let mut seen = std::collections::HashSet::new();
            while current != root_id {
                if !seen.insert(current.to_string()) {
                    return false;
                }
                let Some(parent) = metadata_by_id
                    .get(current)
                    .and_then(|conversation| conversation.parent_conv_id.as_deref())
                else {
                    return false;
                };
                current = parent;
            }
            true
        }

        fn path_for(
            id: &str,
            root_id: &str,
            metadata_by_id: &HashMap<String, &crate::checkpoint::ConversationMeta>,
            task_names: &HashMap<String, String>,
            visiting: &mut std::collections::HashSet<String>,
        ) -> Option<String> {
            if id == root_id {
                return Some("/root".to_string());
            }
            if !visiting.insert(id.to_string()) {
                return None;
            }
            let parent = metadata_by_id
                .get(id)
                .and_then(|conversation| conversation.parent_conv_id.as_deref())?;
            let parent_path = path_for(parent, root_id, metadata_by_id, task_names, visiting)?;
            let task_name = task_names.get(id)?;
            Some(format!("{parent_path}/{task_name}"))
        }

        let mut hydrated = Vec::new();
        for conversation in &conversations {
            if !task_names.contains_key(&conversation.id)
                || !belongs_to_root(&conversation.id, &root_id, &metadata_by_id)
            {
                continue;
            }
            let persisted_config = memory.get_subagent_config(conversation.id.clone()).await?;
            let task_name = task_names
                .get(&conversation.id)
                .cloned()
                .unwrap_or_default();
            let Some(agent_path) = path_for(
                &conversation.id,
                &root_id,
                &metadata_by_id,
                &task_names,
                &mut std::collections::HashSet::new(),
            ) else {
                continue;
            };
            let branches = memory.get_branches(conversation.id.clone()).await?;
            let active_tip = memory
                .get_active_branch_tip(conversation.id.clone())
                .await?;
            let branch_id = active_tip
                .as_deref()
                .and_then(|tip| {
                    branches
                        .iter()
                        .find(|branch| branch.head_checkpoint_id.as_deref() == Some(tip))
                })
                .or_else(|| branches.first())
                .map(|branch| branch.id.clone())
                .unwrap_or_else(|| conversation.id.clone());
            let model_binding = persisted_config
                .as_ref()
                .and_then(|config| config.model_binding.as_deref())
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| {
                    anyhow::anyhow!("invalid persisted child model binding: {error}")
                })?;
            let reasoning_effort = persisted_config
                .as_ref()
                .and_then(|config| config.reasoning_effort.as_deref())
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| {
                    anyhow::anyhow!("invalid persisted child reasoning effort: {error}")
                })?;
            let status = match conversation.flow_status.as_deref() {
                Some("completed") => "completed",
                Some("errored") => "errored",
                Some("interrupted") => "interrupted",
                _ => "unloaded",
            };
            hydrated.push((
                SubAgentSnapshot {
                    agent_id: conversation.id.clone(),
                    task_name,
                    agent_path,
                    status: status.to_string(),
                    parent_conv_id: conversation.parent_conv_id.clone(),
                    last_message: None,
                },
                branch_id,
                model_binding,
                reasoning_effort,
            ));
        }
        let mut records = self.records.lock().await;
        for (snapshot, branch_id, model_binding, reasoning_effort) in hydrated {
            records
                .entry(snapshot.agent_id.clone())
                .or_insert_with(|| SubAgentRecord {
                    snapshot,
                    output: String::new(),
                    branch_id,
                    model_binding,
                    reasoning_effort,
                });
        }
        drop(records);
        self.bump_activity(Some(parent_conv_id)).await;
        Ok(())
    }

    async fn list(&self, parent_conv_id: &str, path_prefix: Option<&str>) -> Vec<SubAgentSnapshot> {
        let mut agents = self
            .records
            .lock()
            .await
            .values()
            .filter(|record| record.snapshot.parent_conv_id.as_deref() == Some(parent_conv_id))
            .filter(|record| {
                path_prefix.is_none_or(|prefix| {
                    record.snapshot.agent_path.starts_with(prefix)
                        || record.snapshot.task_name.starts_with(prefix)
                })
            })
            .map(|record| record.snapshot.clone())
            .collect::<Vec<_>>();
        agents.sort_by(|left, right| left.task_name.cmp(&right.task_name));
        agents
    }

    async fn active_count(&self, parent_conv_id: &str) -> usize {
        self.records
            .lock()
            .await
            .values()
            .filter(|record| record.snapshot.parent_conv_id.as_deref() == Some(parent_conv_id))
            .filter(|record| matches!(record.snapshot.status.as_str(), "pending_init" | "running"))
            .count()
    }

    async fn path_for(&self, agent_id: &str) -> Option<String> {
        self.records
            .lock()
            .await
            .get(agent_id)
            .map(|record| record.snapshot.agent_path.clone())
    }

    async fn wait_for_update(&self, parent_conv_id: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut activity = self.activity_receiver(parent_conv_id).await;
        let before = *activity.borrow();
        loop {
            if *activity.borrow() != before {
                return true;
            }
            let changed = tokio::time::timeout_at(deadline, activity.changed()).await;
            if changed.is_err() {
                return false;
            }
            if changed.is_ok() && *activity.borrow_and_update() != before {
                return true;
            }
        }
    }
}

#[derive(Clone)]
pub struct MultiAgentV2ToolContext {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub runtime_handle: SharedRuntimeHandle,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub cancel_flags: Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
}

impl MultiAgentV2ToolContext {
    async fn runtime(&self) -> Result<Arc<OpenAgentRuntime>, ToolCallError> {
        self.runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("OpenAgent runtime not initialized".to_string()))
    }

    fn parent_conv_id() -> Result<String, ToolCallError> {
        ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("The tool has no owning conversation".to_string()))
    }

    async fn hydrate_registry(&self, parent_conv_id: &str) -> Result<(), ToolCallError> {
        let memory = self
            .conversation_memory
            .lock()
            .await
            .as_ref()
            .cloned()
            .ok_or_else(|| ToolCallError("Conversation storage is unavailable".to_string()))?;
        let workspace = self.workspace.lock().await.clone();
        self.runtime()
            .await?
            .state()
            .subagent_registry
            .hydrate(&memory, parent_conv_id, workspace)
            .await
            .map_err(|error| ToolCallError(error.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentArgs {
    pub message: String,
    pub task_name: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub fork_turns: Option<String>,
}

#[derive(Serialize)]
pub struct SpawnAgentResult {
    pub agent_id: String,
    pub task_name: String,
    pub status: String,
}

#[derive(Clone)]
pub struct SpawnAgentTool(pub MultiAgentV2ToolContext);

impl Tool for SpawnAgentTool {
    const NAME: &'static str = "spawn_agent";
    type Error = ToolCallError;
    type Args = SpawnAgentArgs;
    type Output = SpawnAgentResult;

    fn description(&self) -> String {
        "Spawn a child agent with an isolated child conversation. The child inherits the current workspace and Runtime configuration without a saved role binding. Saved-role conversations are created through the plugin host bridge. Use a unique task_name, then use wait_agent or list_agents to observe it. fork_turns accepts none, all, or a positive integer string; the child receives the task message as its first turn.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "message": { "type": "string", "description": "Detailed task for the child agent." },
                "task_name": { "type": "string", "description": "Stable name used by list_agents, wait_agent, interrupt_agent, and followup_task." },
                "model": { "type": "string", "description": "Optional configured model override." },
                "reasoning_effort": { "type": "string", "enum": ["low", "medium", "high", "xhigh", "max"] },
                "fork_turns": { "type": "string", "description": "none, all, or a positive integer string." }
            },
            "required": ["message", "task_name"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: SpawnAgentArgs,
    ) -> Result<SpawnAgentResult, ToolCallError> {
        spawn_agent(&self.0, args).await
    }
}

fn forked_checkpoint(mut data: CheckpointData, fork_turns: Option<&str>) -> CheckpointData {
    let mode = fork_turns
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("all");
    if mode.eq_ignore_ascii_case("none") {
        return CheckpointData {
            messages: Vec::new(),
            file_change_ids: Vec::new(),
            phase: None,
            flow: None,
        };
    }
    // File-change records belong to the originating conversation checkpoint.
    // A child fork receives the message history, while its own terminal turn
    // must create and own any new file-change records.
    data.file_change_ids.clear();
    if !mode.eq_ignore_ascii_case("all") {
        if let Ok(turns) = mode.parse::<usize>() {
            let user_positions = data
                .messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.role == "user")
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            if turns < user_positions.len() {
                let start = user_positions[user_positions.len() - turns];
                data.messages = data.messages.split_off(start);
            }
        }
    }
    data.flow = None;
    data.phase = None;
    data
}

fn validate_fork_turns(value: Option<&str>) -> Result<(), ToolCallError> {
    let value = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("all");
    if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("all") {
        return Ok(());
    }
    let turns = value.parse::<usize>().map_err(|_| {
        ToolCallError("fork_turns must be `none`, `all`, or a positive integer string".to_string())
    })?;
    if turns == 0 {
        return Err(ToolCallError(
            "fork_turns must be `none`, `all`, or a positive integer string".to_string(),
        ));
    }
    Ok(())
}

fn resolve_model_binding(
    config: &Config,
    model: Option<&str>,
) -> Result<Option<ChatModelBinding>, ToolCallError> {
    let requested = model.map(str::trim).filter(|model| !model.is_empty());
    let inherited = (!config.defaults.chat_model.provider_id.trim().is_empty()
        && !config.defaults.chat_model.model.trim().is_empty())
    .then(|| ChatModelBinding {
        provider_id: config.defaults.chat_model.provider_id.clone(),
        model: config.defaults.chat_model.model.clone(),
    });
    let Some(model) = requested else {
        return Ok(inherited);
    };
    let provider = config
        .providers
        .iter()
        .find(|provider| {
            provider.enabled && provider.models.iter().any(|candidate| candidate == model)
        })
        .ok_or_else(|| ToolCallError(format!("Model override '{model}' is not configured")))?;
    Ok(Some(ChatModelBinding {
        provider_id: provider.id.clone(),
        model: model.to_string(),
    }))
}

async fn set_durable_flow_status(context: &MultiAgentV2ToolContext, agent_id: &str, status: &str) {
    let memory = context.conversation_memory.lock().await.as_ref().cloned();
    if let Some(memory) = memory {
        if let Err(error) = memory
            .set_conversation_flow_status(agent_id.to_string(), Some(status.to_string()))
            .await
        {
            tracing::warn!(agent_id, %error, "failed to persist sub-agent flow status");
        }
    }
}

async fn emit_subagent_activity(
    runtime: &Arc<OpenAgentRuntime>,
    registry: &SubAgentRegistry,
    agent_id: &str,
    kind: &str,
) {
    let Some((snapshot, _, _, _, _)) = registry.get(agent_id).await else {
        return;
    };
    runtime
        .state()
        .events
        .emit(
            "subagent-activity",
            serde_json::json!({
                "parent_conv_id": snapshot.parent_conv_id,
                "agent_id": snapshot.agent_id,
                "agent_path": snapshot.agent_path,
                "task_name": snapshot.task_name,
                "status": snapshot.status,
                "kind": kind,
            }),
        )
        .ok();
}

async fn spawn_agent(
    context: &MultiAgentV2ToolContext,
    args: SpawnAgentArgs,
) -> Result<SpawnAgentResult, ToolCallError> {
    let runtime = context.runtime().await?;
    let parent_conv_id = MultiAgentV2ToolContext::parent_conv_id()?;
    let task = args.message.trim().to_string();
    let task_name = args.task_name.trim().to_string();
    if task.is_empty() {
        return Err(ToolCallError("message is empty".to_string()));
    }
    if task_name.is_empty() || task_name.len() > 120 || task_name.contains('/') {
        return Err(ToolCallError(
            "task_name must be a non-empty name without '/'".to_string(),
        ));
    }
    validate_fork_turns(args.fork_turns.as_deref())?;
    let (config, model_binding) = {
        let config = context.config.lock().await.clone();
        if !config.multi_agent_v2.enabled {
            return Err(ToolCallError(
                "Multi-Agent V2 is disabled in settings".to_string(),
            ));
        }
        let binding = resolve_model_binding(&config, args.model.as_deref())?;
        (config, binding)
    };
    let registry = &runtime.state().subagent_registry;
    let _spawn_guard = registry.spawn_lock.lock().await;
    context.hydrate_registry(&parent_conv_id).await?;
    if registry.active_count(&parent_conv_id).await
        >= config.multi_agent_v2.max_concurrent_threads_per_session
    {
        return Err(ToolCallError(format!(
            "Maximum concurrent child agents reached ({})",
            config.multi_agent_v2.max_concurrent_threads_per_session
        )));
    }
    if registry
        .list(&parent_conv_id, None)
        .await
        .iter()
        .any(|agent| agent.task_name == task_name)
    {
        return Err(ToolCallError(format!(
            "task_name '{task_name}' is already in use"
        )));
    }
    let parent_agent_path = registry
        .path_for(&parent_conv_id)
        .await
        .unwrap_or_else(|| "/root".to_string());
    let agent_path = format!("{parent_agent_path}/{task_name}");
    let fork_source = if args
        .fork_turns
        .as_deref()
        .is_none_or(|value| !value.trim().eq_ignore_ascii_case("none"))
    {
        let memory = context.conversation_memory.lock().await;
        let store = memory
            .as_ref()
            .ok_or_else(|| ToolCallError("Conversation storage is unavailable".to_string()))?;
        let parent_tip = store
            .get_active_branch_tip(parent_conv_id.clone())
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        if let Some(parent_tip) = parent_tip {
            let durable = store
                .get_checkpoint(parent_tip.clone())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .map(|(meta, data)| (meta.checkpoint_id, data));
            let live = runtime
                .state()
                .conversation_snapshots
                .lock()
                .await
                .get(&parent_conv_id)
                .cloned()
                .map(|data| (parent_tip, data));
            live.or(durable)
        } else {
            None
        }
    } else {
        None
    };
    let sub_conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let task_msg_id = uuid::Uuid::new_v4().to_string();
    let asst_msg_id = uuid::Uuid::new_v4().to_string();
    let workspace = context.workspace.lock().await.clone().unwrap_or_default();
    let title = format!(
        "{task_name} · {}",
        task.chars().take(48).collect::<String>()
    );
    let mut child_parent_checkpoint_id = None;
    {
        let memory = context.conversation_memory.lock().await;
        let store = memory
            .as_ref()
            .ok_or_else(|| ToolCallError("Conversation storage is unavailable".to_string()))?;
        let now = now_millis() / 1_000;
        store
            .create_conversation(ConversationMeta {
                id: sub_conv_id.clone(),
                title: title.clone(),
                workspace: workspace.clone(),
                created_at: now,
                updated_at: now,
                pinned: false,
                is_last_active: false,
                parent_conv_id: Some(parent_conv_id.clone()),
                compacted_from_conv_id: None,
                flow_kind: Some("subagent_v2".to_string()),
                flow_status: Some("running".to_string()),
                role_id: None,
            })
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        store
            .create_branch(BranchMeta {
                id: branch_id.clone(),
                conv_id: sub_conv_id.clone(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        if let Some((parent_checkpoint_id, data)) = fork_source.as_ref() {
            let fork_checkpoint_id = uuid::Uuid::new_v4().to_string();
            let forked = forked_checkpoint(data.clone(), args.fork_turns.as_deref());
            store
                .create_checkpoint(
                    sub_conv_id.clone(),
                    fork_checkpoint_id.clone(),
                    Some(parent_checkpoint_id.clone()),
                    serde_json::json!({"source": "multi_agent_v2_fork"}).to_string(),
                    &forked,
                )
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
            store
                .set_branch_head(branch_id.clone(), fork_checkpoint_id.clone())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
            store
                .set_active_branch_tip(sub_conv_id.clone(), fork_checkpoint_id)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
            child_parent_checkpoint_id = store
                .get_active_branch_tip(sub_conv_id.clone())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
        }
    }
    {
        let memory = context.conversation_memory.lock().await;
        if let Some(store) = memory.as_ref() {
            store
                .set_subagent_config(
                    sub_conv_id.clone(),
                    SubAgentPersistedConfig {
                        task_name: Some(task_name.clone()),
                        model_binding: model_binding
                            .as_ref()
                            .and_then(|value| serde_json::to_string(value).ok()),
                        reasoning_effort: args
                            .reasoning_effort
                            .and_then(|value| serde_json::to_string(&value).ok()),
                    },
                )
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
            store
                .set_conversation_flow_status(sub_conv_id.clone(), Some("running".to_string()))
                .await
                .map_err(|error| ToolCallError(error.to_string()))?;
        }
    }
    let child_cancellation =
        register_child_cancellation(&context.cancel_flags, Some(&parent_conv_id), &sub_conv_id)
            .await;
    let initial_status = if child_cancellation.is_cancelled() {
        "interrupted"
    } else {
        "running"
    };
    registry
        .insert(
            SubAgentSnapshot {
                agent_id: sub_conv_id.clone(),
                task_name: task_name.clone(),
                agent_path: agent_path.clone(),
                status: initial_status.to_string(),
                parent_conv_id: Some(parent_conv_id.clone()),
                last_message: None,
            },
            branch_id.clone(),
            model_binding.clone(),
            args.reasoning_effort,
        )
        .await;
    runtime
        .state()
        .events
        .emit(
            "subagent-started",
            serde_json::json!({
                "parent_conv_id": parent_conv_id,
                "sub_conv_id": sub_conv_id,
                "title": title,
                "task": task,
                "task_name": task_name,
                "agent_path": agent_path,
                "role_id": null,
                "task_msg_id": task_msg_id,
                "asst_msg_id": asst_msg_id,
                "branch_id": branch_id,
                "workspace": workspace,
                "flow_kind": "subagent_v2",
                "started": true,
            }),
        )
        .ok();
    if child_cancellation.is_cancelled() {
        set_durable_flow_status(context, &sub_conv_id, "interrupted").await;
        runtime
            .state()
            .events
            .emit(
                "subagent-stopped",
                serde_json::json!({
                    "agent_id": sub_conv_id.clone(),
                    "status": "interrupted",
                    "agent_path": agent_path,
                    "branch_id": branch_id,
                }),
            )
            .ok();
        return Ok(SpawnAgentResult {
            agent_id: sub_conv_id,
            task_name,
            status: "interrupted".to_string(),
        });
    }

    let user_message = ChatMessageRecord {
        id: task_msg_id.clone(),
        conv_id: sub_conv_id.clone(),
        checkpoint_id: None,
        role: "user".to_string(),
        content: task.clone(),
        items: None,
        aborted: false,
        timestamp: now_millis(),
        first_token_at: None,
        completed_at: None,
        system_prompt: None,
        tools: None,
        tags: Vec::new(),
        plugin_tags: Vec::new(),
    };
    let registry_for_task = registry.clone();
    let runtime_for_task = runtime.clone();
    let context_for_task = context.clone();
    let role_instructions = config
        .multi_agent_v2
        .subagent_developer_instructions
        .clone();
    let reasoning_effort = args.reasoning_effort;
    let task_agent_id = sub_conv_id.clone();
    let task_conv_id = sub_conv_id.clone();
    let event_branch_id = branch_id.clone();
    tokio::spawn(async move {
        let outcome = crate::model::scope_model_backends(
            runtime_for_task.state().model_backends.clone(),
            send_chat_message_inner_with_profile(
                runtime_for_task.clone(),
                runtime_for_task.state(),
                task_conv_id,
                "subagent_v2",
                task,
                child_parent_checkpoint_id,
                Some(branch_id),
                Vec::new(),
                Vec::new(),
                model_binding,
                BackendChatMessagePersistence {
                    user_msg: Some(user_message),
                    assistant_msg_id: Some(asst_msg_id),
                },
                Some(task_msg_id),
                None,
                None,
                ChatRunProfile {
                    system_prompt_suffix: (!role_instructions.trim().is_empty())
                        .then_some(role_instructions),
                    tool_server: None,
                    schedule_flash_agents: false,
                    cancel_on_start: false,
                    cancellation: Some(child_cancellation),
                    parent_conv_id: None,
                    reasoning_effort_override: reasoning_effort,
                    run_guard: None,
                    plugin_message: None,
                    control_tag: None,
                    plugin_owned: false,
                },
            ),
        )
        .await;
        let status = match &outcome {
            Ok(result) if result.was_cancelled || result.interrupted => "interrupted",
            Ok(result) if result.stream_error.is_some() => "errored",
            Ok(_) => "completed",
            Err(_) => "errored",
        };
        match outcome {
            Ok(outcome) if outcome.was_cancelled || outcome.interrupted => {
                registry_for_task
                    .update(
                        &task_agent_id,
                        "interrupted",
                        Some(outcome.persisted_response),
                    )
                    .await;
                set_durable_flow_status(&context_for_task, &task_agent_id, "interrupted").await;
            }
            Ok(outcome) => {
                let status = if outcome.stream_error.is_some() {
                    "errored"
                } else {
                    "completed"
                };
                registry_for_task
                    .update(&task_agent_id, status, Some(outcome.persisted_response))
                    .await;
                set_durable_flow_status(&context_for_task, &task_agent_id, status).await;
            }
            Err(error) => {
                registry_for_task
                    .update(&task_agent_id, "errored", Some(error))
                    .await;
                set_durable_flow_status(&context_for_task, &task_agent_id, "errored").await;
            }
        }
        runtime_for_task
            .state()
            .events
            .emit(
                "subagent-stopped",
                serde_json::json!({
                    "agent_id": task_agent_id,
                    "status": status,
                    "branch_id": event_branch_id,
                }),
            )
            .ok();
        emit_subagent_activity(
            &runtime_for_task,
            &registry_for_task,
            &task_agent_id,
            "completed",
        )
        .await;
    });
    Ok(SpawnAgentResult {
        agent_id: sub_conv_id,
        task_name,
        status: "running".to_string(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListAgentsArgs {
    #[serde(default)]
    pub path_prefix: Option<String>,
}

#[derive(Clone)]
pub struct ListAgentsTool(pub MultiAgentV2ToolContext);

impl Tool for ListAgentsTool {
    const NAME: &'static str = "list_agents";
    type Error = ToolCallError;
    type Args = ListAgentsArgs;
    type Output = Vec<SubAgentSnapshot>;

    fn description(&self) -> String {
        "List child agents spawned by the current conversation. Optionally filter by task_name prefix.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "path_prefix": { "type": "string" } }
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ListAgentsArgs,
    ) -> Result<Vec<SubAgentSnapshot>, ToolCallError> {
        let parent = MultiAgentV2ToolContext::parent_conv_id()?;
        let runtime = self.0.runtime().await?;
        self.0.hydrate_registry(&parent).await?;
        Ok(runtime
            .state()
            .subagent_registry
            .list(&parent, args.path_prefix.as_deref())
            .await)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitAgentArgs {
    #[serde(default)]
    pub timeout_ms: Option<i64>,
}

#[derive(Serialize)]
pub struct WaitAgentResult {
    pub message: String,
    pub timed_out: bool,
}

#[derive(Clone)]
pub struct WaitAgentTool(pub MultiAgentV2ToolContext);

impl Tool for WaitAgentTool {
    const NAME: &'static str = "wait_agent";
    type Error = ToolCallError;
    type Args = WaitAgentArgs;
    type Output = WaitAgentResult;

    fn description(&self) -> String {
        "Wait for a child-agent status update or completion. The wait returns a short summary and does not include private child transcript content.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "timeout_ms": { "type": "integer", "minimum": 0 } }
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: WaitAgentArgs,
    ) -> Result<WaitAgentResult, ToolCallError> {
        let parent = MultiAgentV2ToolContext::parent_conv_id()?;
        let runtime = self.0.runtime().await?;
        self.0.hydrate_registry(&parent).await?;
        let config = self.0.config.lock().await.clone();
        let requested = args.timeout_ms;
        let max = config.multi_agent_v2.max_wait_timeout_ms as i64;
        if requested.is_some_and(|value| value > max) {
            return Err(ToolCallError(format!("timeout_ms must be at most {max}")));
        }
        let timeout_ms = requested
            .unwrap_or(config.multi_agent_v2.default_wait_timeout_ms as i64)
            .max(config.multi_agent_v2.min_wait_timeout_ms as i64);
        let timeout_ms = timeout_ms.min(max).max(0) as u64;
        let _ = runtime.state().subagent_registry.list(&parent, None).await;
        let changed = runtime
            .state()
            .subagent_registry
            .wait_for_update(&parent, Duration::from_millis(timeout_ms))
            .await;
        Ok(WaitAgentResult {
            message: if changed {
                "Wait completed.".to_string()
            } else {
                "Wait timed out.".to_string()
            },
            timed_out: !changed,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptAgentArgs {
    pub target: String,
}

#[derive(Serialize)]
pub struct InterruptAgentResult {
    pub previous_status: String,
}

#[derive(Clone)]
pub struct InterruptAgentTool(pub MultiAgentV2ToolContext);

impl Tool for InterruptAgentTool {
    const NAME: &'static str = "interrupt_agent";
    type Error = ToolCallError;
    type Args = InterruptAgentArgs;
    type Output = InterruptAgentResult;

    fn description(&self) -> String {
        "Interrupt a child agent's current turn. The child remains available for followup_task."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "target": { "type": "string" } },
            "required": ["target"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: InterruptAgentArgs,
    ) -> Result<InterruptAgentResult, ToolCallError> {
        let parent = MultiAgentV2ToolContext::parent_conv_id()?;
        let runtime = self.0.runtime().await?;
        let target = resolve_target(&self.0, &runtime, &parent, &args.target).await?;
        let previous_status = target.0.status.clone();
        if let Some(flag) = self
            .0
            .cancel_flags
            .lock()
            .await
            .get(&target.0.agent_id)
            .cloned()
        {
            flag.cancel();
            flag.clear_queued_user_messages().await;
        }
        runtime
            .state()
            .subagent_registry
            .update(&target.0.agent_id, "interrupted", None)
            .await;
        set_durable_flow_status(&self.0, &target.0.agent_id, "interrupted").await;
        runtime
            .state()
            .events
            .emit(
                "subagent-stopped",
                serde_json::json!({ "agent_id": target.0.agent_id.clone(), "agent_path": target.0.agent_path.clone(), "status": "interrupted" }),
            )
            .ok();
        emit_subagent_activity(
            &runtime,
            &runtime.state().subagent_registry,
            &target.0.agent_id,
            "interrupted",
        )
        .await;
        Ok(InterruptAgentResult { previous_status })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowupTaskArgs {
    pub target: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct FollowupTaskResult {
    pub agent_id: String,
    pub queued: bool,
}

#[derive(Clone)]
pub struct FollowupTaskTool(pub MultiAgentV2ToolContext);

impl Tool for FollowupTaskTool {
    const NAME: &'static str = "followup_task";
    type Error = ToolCallError;
    type Args = FollowupTaskArgs;
    type Output = FollowupTaskResult;

    fn description(&self) -> String {
        "Send a follow-up task to a child agent and trigger another turn when it is idle. If it is still running, the task is queued for the next model boundary.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "target": { "type": "string" },
                "message": { "type": "string" }
            },
            "required": ["target", "message"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: FollowupTaskArgs,
    ) -> Result<FollowupTaskResult, ToolCallError> {
        let message = args.message.trim().to_string();
        if message.is_empty() {
            return Err(ToolCallError("message is empty".to_string()));
        }
        let parent = MultiAgentV2ToolContext::parent_conv_id()?;
        let runtime = self.0.runtime().await?;
        let target = resolve_target(&self.0, &runtime, &parent, &args.target).await?;
        let flag = if let Some(flag) = self
            .0
            .cancel_flags
            .lock()
            .await
            .get(&target.0.agent_id)
            .cloned()
        {
            flag
        } else {
            register_child_cancellation(&self.0.cancel_flags, Some(&parent), &target.0.agent_id)
                .await
        };
        let run_guard = match runtime
            .state()
            .conversation_run_locks
            .try_acquire(&target.0.agent_id)
            .await
        {
            Ok(guard) => guard,
            Err(()) => {
                if !flag.enqueue_user_message(message).await {
                    return Err(ToolCallError("Target agent is interrupted".to_string()));
                }
                runtime
                    .state()
                    .subagent_registry
                    .bump_activity(target.0.parent_conv_id.as_deref())
                    .await;
                emit_subagent_activity(
                    &runtime,
                    &runtime.state().subagent_registry,
                    &target.0.agent_id,
                    "message",
                )
                .await;
                return Ok(FollowupTaskResult {
                    agent_id: target.0.agent_id,
                    queued: true,
                });
            }
        };
        if self
            .0
            .cancel_flags
            .lock()
            .await
            .get(&parent)
            .is_some_and(|parent_flag| parent_flag.is_cancelled())
        {
            return Err(ToolCallError("Target agent is interrupted".to_string()));
        }
        // Reuse the child cancellation handle, but clear a completed
        // interruption before starting its next turn.
        flag.reset();
        let memory = self
            .0
            .conversation_memory
            .lock()
            .await
            .as_ref()
            .cloned()
            .ok_or_else(|| ToolCallError("Conversation storage is unavailable".to_string()))?;
        let parent_checkpoint_id = memory
            .get_active_branch_tip(target.0.agent_id.clone())
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        let queued_messages = flag.take_user_messages().await;
        let message = queued_messages
            .into_iter()
            .chain(std::iter::once(message))
            .collect::<Vec<_>>()
            .join("\n\n");
        let task_msg_id = uuid::Uuid::new_v4().to_string();
        let asst_msg_id = uuid::Uuid::new_v4().to_string();
        let record = ChatMessageRecord {
            id: task_msg_id,
            conv_id: target.0.agent_id.clone(),
            checkpoint_id: None,
            role: "user".to_string(),
            content: message.clone(),
            items: None,
            aborted: false,
            timestamp: now_millis(),
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: Vec::new(),
            plugin_tags: Vec::new(),
        };
        let runtime_for_task = runtime.clone();
        let context_for_task = self.0.clone();
        let registry = runtime.state().subagent_registry.clone();
        let registry_for_task = registry.clone();
        let agent_id = target.0.agent_id.clone();
        let branch_id = target.2.clone();
        let cancellation = flag.clone();
        let role_instructions = self
            .0
            .config
            .lock()
            .await
            .multi_agent_v2
            .subagent_developer_instructions
            .clone();
        registry.update(&target.0.agent_id, "running", None).await;
        tokio::spawn(async move {
            let result = crate::model::scope_model_backends(
                runtime_for_task.state().model_backends.clone(),
                send_chat_message_inner_with_profile(
                    runtime_for_task.clone(),
                    runtime_for_task.state(),
                    agent_id.clone(),
                    "subagent_v2_followup",
                    message,
                    parent_checkpoint_id,
                    Some(target.2.clone()),
                    Vec::new(),
                    Vec::new(),
                    target.3.clone(),
                    BackendChatMessagePersistence {
                        user_msg: Some(record),
                        assistant_msg_id: Some(asst_msg_id),
                    },
                    None,
                    None,
                    None,
                    ChatRunProfile {
                        system_prompt_suffix: (!role_instructions.trim().is_empty())
                            .then_some(role_instructions),
                        tool_server: None,
                        schedule_flash_agents: false,
                        cancel_on_start: false,
                        cancellation: Some(cancellation),
                        parent_conv_id: None,
                        reasoning_effort_override: target.4,
                        run_guard: Some(run_guard),
                        plugin_message: None,
                        control_tag: None,
                        plugin_owned: false,
                    },
                ),
            )
            .await;
            let status = match &result {
                Ok(outcome) if outcome.was_cancelled || outcome.interrupted => "interrupted",
                Ok(outcome) if outcome.stream_error.is_some() => "errored",
                Ok(_) => "completed",
                Err(_) => "errored",
            };
            match result {
                Ok(outcome) if outcome.was_cancelled || outcome.interrupted => {
                    registry_for_task
                        .update(&agent_id, "interrupted", Some(outcome.persisted_response))
                        .await;
                }
                Ok(outcome) => {
                    registry_for_task
                        .update(
                            &agent_id,
                            if outcome.stream_error.is_some() {
                                "errored"
                            } else {
                                "completed"
                            },
                            Some(outcome.persisted_response),
                        )
                        .await;
                }
                Err(error) => {
                    registry_for_task
                        .update(&agent_id, "errored", Some(error))
                        .await
                }
            }
            set_durable_flow_status(&context_for_task, &agent_id, status).await;
            runtime_for_task
                .state()
                .events
                .emit(
                    "subagent-stopped",
                    serde_json::json!({
                        "agent_id": agent_id.clone(),
                        "status": status,
                        "branch_id": branch_id,
                    }),
                )
                .ok();
            emit_subagent_activity(
                &runtime_for_task,
                &registry_for_task,
                &agent_id,
                "completed",
            )
            .await;
        });
        Ok(FollowupTaskResult {
            agent_id: target.0.agent_id,
            queued: false,
        })
    }
}

#[derive(Clone)]
pub struct SendMessageTool(pub MultiAgentV2ToolContext);

impl Tool for SendMessageTool {
    const NAME: &'static str = "send_message";
    type Error = ToolCallError;
    type Args = FollowupTaskArgs;
    type Output = FollowupTaskResult;

    fn description(&self) -> String {
        "Queue a message for an existing child agent without starting a new turn. The message is delivered at the next model boundary.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "target": { "type": "string" },
                "message": { "type": "string" }
            },
            "required": ["target", "message"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: FollowupTaskArgs,
    ) -> Result<FollowupTaskResult, ToolCallError> {
        let message = args.message.trim().to_string();
        if message.is_empty() {
            return Err(ToolCallError("message is empty".to_string()));
        }
        let parent = MultiAgentV2ToolContext::parent_conv_id()?;
        let runtime = self.0.runtime().await?;
        let target = resolve_target(&self.0, &runtime, &parent, &args.target).await?;
        let flag = if let Some(flag) = self
            .0
            .cancel_flags
            .lock()
            .await
            .get(&target.0.agent_id)
            .cloned()
        {
            flag
        } else {
            register_child_cancellation(&self.0.cancel_flags, Some(&parent), &target.0.agent_id)
                .await
        };
        if runtime
            .state()
            .conversation_run_locks
            .is_active(&target.0.agent_id)
            .await
        {
            if !flag.enqueue_user_message(message).await {
                return Err(ToolCallError("Target agent is interrupted".to_string()));
            }
            runtime
                .state()
                .subagent_registry
                .bump_activity(target.0.parent_conv_id.as_deref())
                .await;
            emit_subagent_activity(
                &runtime,
                &runtime.state().subagent_registry,
                &target.0.agent_id,
                "message",
            )
            .await;
            return Ok(FollowupTaskResult {
                agent_id: target.0.agent_id,
                queued: true,
            });
        }
        if !flag.enqueue_user_message(message).await {
            return Err(ToolCallError("Target agent is interrupted".to_string()));
        }
        runtime
            .state()
            .subagent_registry
            .bump_activity(target.0.parent_conv_id.as_deref())
            .await;
        emit_subagent_activity(
            &runtime,
            &runtime.state().subagent_registry,
            &target.0.agent_id,
            "message",
        )
        .await;
        Ok(FollowupTaskResult {
            agent_id: target.0.agent_id,
            queued: true,
        })
    }
}

pub(crate) async fn resolve_hook_target(
    context: &MultiAgentV2ToolContext,
    runtime: &Arc<OpenAgentRuntime>,
    parent_conv_id: &str,
    target: &str,
) -> Result<String, ToolCallError> {
    resolve_target(context, runtime, parent_conv_id, target)
        .await
        .map(|record| record.0.agent_id)
}

async fn resolve_target(
    context: &MultiAgentV2ToolContext,
    runtime: &Arc<OpenAgentRuntime>,
    parent_conv_id: &str,
    target: &str,
) -> Result<
    (
        SubAgentSnapshot,
        String,
        String,
        Option<ChatModelBinding>,
        Option<ReasoningEffort>,
    ),
    ToolCallError,
> {
    let target = target.trim();
    if target.is_empty() {
        return Err(ToolCallError("target is empty".to_string()));
    }
    context.hydrate_registry(parent_conv_id).await?;
    let registry = &runtime.state().subagent_registry;
    let records = registry.records.lock().await;
    let current_path = records
        .get(parent_conv_id)
        .map(|record| record.snapshot.agent_path.clone())
        .unwrap_or_else(|| "/root".to_string());

    fn top_agent_id(agent_id: &str, records: &HashMap<String, SubAgentRecord>) -> String {
        let mut current = agent_id.to_string();
        let mut seen = std::collections::HashSet::new();
        while seen.insert(current.clone()) {
            let Some(parent) = records
                .get(&current)
                .and_then(|record| record.snapshot.parent_conv_id.clone())
            else {
                break;
            };
            current = parent;
            if !records.contains_key(&current) {
                break;
            }
        }
        current
    }

    let current_root = top_agent_id(parent_conv_id, &records);
    let direct = records.values().find(|record| {
        record.snapshot.parent_conv_id.as_deref() == Some(parent_conv_id)
            && (record.snapshot.agent_id == target || record.snapshot.task_name == target)
    });
    let selected = direct
        .or_else(|| {
            records.values().find(|record| {
                record.snapshot.agent_id == target
                    && top_agent_id(&record.snapshot.agent_id, &records) == current_root
            })
        })
        .or_else(|| {
            let path = normalize_agent_path(&current_path, target)?;
            records.values().find(|record| {
                record.snapshot.agent_path == path
                    && top_agent_id(&record.snapshot.agent_id, &records) == current_root
            })
        });
    let record =
        selected.ok_or_else(|| ToolCallError(format!("Unknown child agent '{target}'")))?;
    Ok((
        record.snapshot.clone(),
        record.output.clone(),
        record.branch_id.clone(),
        record.model_binding.clone(),
        record.reasoning_effort,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_agent_path, usage_hint, validate_fork_turns, SubAgentRegistry, SubAgentSnapshot,
    };
    use crate::config::MultiAgentV2Config;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn usage_hint_identifies_root_and_child_agents() {
        assert!(usage_hint("zh", false).contains("/root"));
        assert!(usage_hint("zh", false).contains("spawn_agent"));
        assert!(usage_hint("zh", true).contains("子代理"));
        assert!(usage_hint("en", true).contains("child agent"));
    }

    #[tokio::test]
    async fn spawned_runtime_task_has_no_saved_role_binding_from_its_parent() {
        use super::*;
        let storage = tempfile::tempdir().unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .sqlite_store(storage.path())
            .unwrap()
            .workspace("workspace")
            .build()
            .unwrap()
            .runtime;
        {
            let memory = runtime.state().conversation_memory.lock().await;
            let memory = memory.as_ref().unwrap();
            let role = memory
                .save_agent_role(
                    None,
                    "global".into(),
                    "Product".into(),
                    "Review products".into(),
                    vec![],
                    vec![],
                    None,
                )
                .await
                .unwrap();
            memory
                .create_conversation(ConversationMeta {
                    id: "parent".into(),
                    title: "Parent".into(),
                    workspace: "workspace".into(),
                    created_at: 1,
                    updated_at: 1,
                    pinned: false,
                    is_last_active: false,
                    parent_conv_id: None,
                    compacted_from_conv_id: None,
                    flow_kind: None,
                    flow_status: None,
                    role_id: Some(role.id),
                })
                .await
                .unwrap();
        }
        // Cancellation prevents a provider request while exercising actual spawn persistence.
        let cancellation = Arc::new(ChatCancellation::new());
        cancellation.cancel();
        runtime
            .state()
            .cancel_flags
            .lock()
            .await
            .insert("parent".into(), cancellation);
        let context = MultiAgentV2ToolContext {
            config: runtime.state().config.clone(),
            workspace: runtime.state().current_workspace.clone(),
            runtime_handle: runtime.state().runtime_handle.clone(),
            conversation_memory: runtime.state().conversation_memory.clone(),
            cancel_flags: runtime.state().cancel_flags.clone(),
        };
        let tool = SpawnAgentTool(context.clone());
        assert!(tool.parameters()["properties"].get("agent_type").is_none());
        assert!(serde_json::from_value::<SpawnAgentArgs>(serde_json::json!({
            "message":"Inspect", "task_name":"worker", "agent_type":"Product"
        }))
        .is_err());
        let args = serde_json::from_value(serde_json::json!({
            "message":"Inspect", "task_name":"worker", "fork_turns":"none"
        }))
        .unwrap();
        let spawned = ACTIVE_CONV_ID
            .scope("parent".into(), spawn_agent(&context, args))
            .await
            .unwrap();
        assert_eq!(spawned.status, "interrupted");
        let memory = runtime.state().conversation_memory.lock().await;
        let child = memory
            .as_ref()
            .unwrap()
            .get_conversation(spawned.agent_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.role_id, None);
        assert_eq!(child.parent_conv_id.as_deref(), Some("parent"));
        assert_eq!(child.flow_kind.as_deref(), Some("subagent_v2"));
    }

    #[test]
    fn v2_fork_turns_accepts_codex_values() {
        assert!(validate_fork_turns(Some("none")).is_ok());
        assert!(validate_fork_turns(Some("all")).is_ok());
        assert!(validate_fork_turns(Some("2")).is_ok());
        assert!(validate_fork_turns(Some("0")).is_err());
        assert!(validate_fork_turns(Some("bad")).is_err());
    }

    #[test]
    fn v2_wait_defaults_to_codex_timeout() {
        assert_eq!(
            MultiAgentV2Config::default().default_wait_timeout_ms,
            30_000
        );
    }

    #[test]
    fn agent_paths_support_canonical_and_ancestor_relative_references() {
        assert_eq!(
            normalize_agent_path("/root/worker/parser", "/root/reviewer"),
            Some("/root/reviewer".to_string())
        );
        assert_eq!(
            normalize_agent_path("/root/worker/parser", "../../reviewer"),
            Some("/root/reviewer".to_string())
        );
        assert_eq!(normalize_agent_path("/root", "../../escape"), None);
        assert_eq!(
            normalize_agent_path("/root", "bad/name!"),
            Some("/root/bad/name!".to_string())
        );
    }

    #[tokio::test]
    async fn wait_activity_does_not_lose_a_notification_before_subscription() {
        let registry = Arc::new(SubAgentRegistry::default());
        registry
            .insert(
                SubAgentSnapshot {
                    agent_id: "child".to_string(),
                    task_name: "child".to_string(),
                    agent_path: "/root/child".to_string(),
                    status: "running".to_string(),
                    parent_conv_id: Some("parent".to_string()),
                    last_message: None,
                },
                "branch".to_string(),
                None,
                None,
            )
            .await;
        let waiter = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move {
                registry
                    .wait_for_update("parent", Duration::from_millis(50))
                    .await
            }
        });
        tokio::task::yield_now().await;
        registry
            .update("child", "completed", Some("done".to_string()))
            .await;
        assert!(waiter.await.expect("waiter task should finish"));
    }
}
