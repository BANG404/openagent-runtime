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
use crate::conversation_memory::{AgentRole, ConversationMemory, SubAgentPersistedConfig};
use crate::state::{ChatCancellation, OpenAgentRuntime, SharedRuntimeHandle};
use crate::tools::{ToolCallError, WorkspaceArc, ACTIVE_CONV_ID};
use openagent_protocol::ChatModelBinding;
use rig::tool::Tool;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify};

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SubAgentSnapshot {
    pub agent_id: String,
    pub task_name: String,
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
    notify: Notify,
}

impl SubAgentRegistry {
    async fn insert(
        &self,
        snapshot: SubAgentSnapshot,
        branch_id: String,
        model_binding: Option<ChatModelBinding>,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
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
        self.notify.notify_waiters();
    }

    async fn update(&self, agent_id: &str, status: &str, output: Option<String>) {
        if let Some(record) = self.records.lock().await.get_mut(agent_id) {
            record.snapshot.status = status.to_string();
            if let Some(output) = output {
                record.output = output.clone();
                record.snapshot.last_message = (!output.trim().is_empty()).then_some(output);
            }
        }
        self.notify.notify_waiters();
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
        let conversations = memory
            .get_child_conversations(parent_conv_id.to_string(), workspace)
            .await?;
        let mut hydrated = Vec::new();
        for conversation in conversations {
            let persisted_config = memory.get_subagent_config(conversation.id.clone()).await?;
            if conversation.flow_kind.as_deref() != Some("subagent_v2")
                && persisted_config.is_none()
            {
                continue;
            }
            let task_name = persisted_config
                .as_ref()
                .and_then(|config| config.task_name.clone())
                .unwrap_or_else(|| {
                    conversation
                        .title
                        .split_once(" · ")
                        .map_or_else(|| conversation.title.clone(), |(name, _)| name.to_string())
                });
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
                    agent_id: conversation.id,
                    task_name,
                    status: status.to_string(),
                    parent_conv_id: conversation.parent_conv_id,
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
        self.notify.notify_waiters();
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
                path_prefix.is_none_or(|prefix| record.snapshot.task_name.starts_with(prefix))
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

    async fn wait_for_update(&self, parent_conv_id: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut notified = Box::pin(self.notify.notified());
        let before = self.list(parent_conv_id, None).await;
        loop {
            let changed = tokio::time::timeout_at(deadline, &mut notified).await;
            if changed.is_err() {
                return false;
            }
            let next_notification = Box::pin(self.notify.notified());
            let after = self.list(parent_conv_id, None).await;
            if after != before {
                return true;
            }
            notified = next_notification;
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
    pub agent_type: Option<String>,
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
        "Spawn a child agent with an isolated child conversation. The child inherits the current workspace, tools, and role resources. Use a unique task_name, then use wait_agent or list_agents to observe it. fork_turns accepts none, all, or a positive integer string; the child receives the task message as its first turn.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "message": { "type": "string", "description": "Detailed task for the child agent." },
                "task_name": { "type": "string", "description": "Stable name used by list_agents, wait_agent, interrupt_agent, and followup_task." },
                "agent_type": { "type": "string", "description": "Optional saved role name." },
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

async fn find_role(
    memory: &Arc<Mutex<Option<ConversationMemory>>>,
    role_name: Option<&str>,
) -> Result<Option<AgentRole>, ToolCallError> {
    let Some(role_name) = role_name.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let db_path = memory
        .lock()
        .await
        .as_ref()
        .map(|value| value.db_path.clone())
        .ok_or_else(|| ToolCallError("Role storage is not initialized".to_string()))?;
    let role_memory = ConversationMemory::from_path(db_path);
    let roles = role_memory
        .list_agent_roles(&["global".to_string()])
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    roles
        .into_iter()
        .find(|role| role.name.eq_ignore_ascii_case(role_name))
        .ok_or_else(|| ToolCallError(format!("Unknown agent_type '{role_name}'")))
        .map(Some)
}

async fn inherited_parent_role(
    memory: &Arc<Mutex<Option<ConversationMemory>>>,
    parent_conv_id: &str,
) -> Result<Option<AgentRole>, ToolCallError> {
    let db_path = memory
        .lock()
        .await
        .as_ref()
        .map(|value| value.db_path.clone())
        .ok_or_else(|| ToolCallError("Role storage is not initialized".to_string()))?;
    let role_memory = ConversationMemory::from_path(db_path);
    let Some(role_id) = role_memory
        .get_conversation(parent_conv_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
        .and_then(|conversation| conversation.role_id)
    else {
        return Ok(None);
    };
    role_memory
        .get_agent_role(&role_id)
        .await
        .map_err(|error| ToolCallError(error.to_string()))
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
    let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
        return Ok(None);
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
    let role = match args.agent_type.as_deref() {
        Some(role_name) => find_role(&context.conversation_memory, Some(role_name)).await?,
        None => inherited_parent_role(&context.conversation_memory, &parent_conv_id).await?,
    };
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
            store
                .get_checkpoint(parent_tip)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .map(|(meta, data)| (meta.checkpoint_id, data))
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
                role_id: role.as_ref().map(|role| role.id.clone()),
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
                "role_id": role.as_ref().map(|role| role.id.clone()),
                "task_msg_id": task_msg_id,
                "asst_msg_id": asst_msg_id,
                "branch_id": branch_id,
                "workspace": workspace,
                "flow_kind": "subagent_v2",
                "started": true,
            }),
        )
        .ok();
    registry
        .insert(
            SubAgentSnapshot {
                agent_id: sub_conv_id.clone(),
                task_name: task_name.clone(),
                status: "running".to_string(),
                parent_conv_id: Some(parent_conv_id.clone()),
                last_message: None,
            },
            branch_id.clone(),
            model_binding.clone(),
            args.reasoning_effort,
        )
        .await;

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
        let outcome = send_chat_message_inner_with_profile(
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
            },
        )
        .await;
        let status = match &outcome {
            Ok(result) if result.was_cancelled => "interrupted",
            Ok(result) if result.stream_error.is_some() => "errored",
            Ok(_) => "completed",
            Err(_) => "errored",
        };
        match outcome {
            Ok(outcome) if outcome.was_cancelled => {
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
                serde_json::json!({ "agent_id": target.0.agent_id, "status": "interrupted" }),
            )
            .ok();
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
        registry.update(&target.0.agent_id, "running", None).await;
        tokio::spawn(async move {
            let result = send_chat_message_inner_with_profile(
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
                    system_prompt_suffix: None,
                    tool_server: None,
                    schedule_flash_agents: false,
                    cancel_on_start: false,
                    cancellation: Some(cancellation),
                    parent_conv_id: None,
                    reasoning_effort_override: target.4,
                    run_guard: Some(run_guard),
                },
            )
            .await;
            let status = match &result {
                Ok(outcome) if outcome.was_cancelled => "interrupted",
                Ok(outcome) if outcome.stream_error.is_some() => "errored",
                Ok(_) => "completed",
                Err(_) => "errored",
            };
            match result {
                Ok(outcome) if outcome.was_cancelled => {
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
                        "agent_id": agent_id,
                        "status": status,
                        "branch_id": branch_id,
                    }),
                )
                .ok();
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
            return Ok(FollowupTaskResult {
                agent_id: target.0.agent_id,
                queued: true,
            });
        }
        FollowupTaskTool(self.0.clone())
            .call(
                _context,
                FollowupTaskArgs {
                    target: args.target,
                    message,
                },
            )
            .await
    }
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
    let agents = runtime
        .state()
        .subagent_registry
        .list(parent_conv_id, None)
        .await;
    let snapshot = agents
        .into_iter()
        .find(|agent| agent.agent_id == target || agent.task_name == target)
        .ok_or_else(|| ToolCallError(format!("Unknown child agent '{target}'")))?;
    runtime
        .state()
        .subagent_registry
        .get(&snapshot.agent_id)
        .await
        .ok_or_else(|| ToolCallError(format!("Unknown child agent '{target}'")))
}

#[cfg(test)]
mod tests {
    use super::validate_fork_turns;
    use crate::config::MultiAgentV2Config;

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
}
