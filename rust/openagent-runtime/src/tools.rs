use crate::checkpoint::{checkpoint_message_display_text, CheckpointData};
use crate::config::{self, Config};
use crate::conversation_memory::{
    normalize_agent_memory_content, AgentMemoryEntry, AgentMemorySaveOutcome, ConversationMemory,
};
use crate::goal::{
    parse_graph_value, validate_graph, FlowState, GoalState, GoalTodo, GraphConfig,
    GraphRunSession, GraphRuns, GraphState, RunStatus, TodoStatus,
};
use crate::permissions::FileSystemAccess;
use crate::state::{
    InterruptChannels, PendingInterrupt, ScheduledChatHookDefinition, ScheduledChatHookRecord,
    ScheduledChatHookState, SharedRuntimeHandle, TriggeredChatConversation,
};
use base64::Engine;
use glob::Pattern;
use rig::message::{ImageMediaType, ToolResultContent};
use rig::tool::{Tool, ToolExecutionError, ToolOutput};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use walkdir::WalkDir;

/// Shared handle to the currently-active workspace path. Tools read this on every
/// call so that path resolution always reflects the latest user selection.
pub type WorkspaceArc = Arc<Mutex<Option<String>>>;

/// Close JSON Schema object definitions before they are sent to a model
/// provider. Schemars intentionally leaves objects open unless a Rust type
/// opts into `deny_unknown_fields`; tool calls should never silently accept
/// invented argument names.
pub(crate) fn complete_tool_schema(mut schema: serde_json::Value) -> serde_json::Value {
    fn close_objects(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Array(values) => {
                for value in values {
                    close_objects(value);
                }
            }
            serde_json::Value::Object(object) => {
                for value in object.values_mut() {
                    close_objects(value);
                }
                if object.contains_key("properties") && !object.contains_key("additionalProperties")
                {
                    object.insert(
                        "additionalProperties".to_string(),
                        serde_json::Value::Bool(false),
                    );
                }
            }
            _ => {}
        }
    }

    close_objects(&mut schema);
    schema
}

tokio::task_local! {
    /// Conversation id for the in-flight chat turn. `submit_agent_input` scopes
    /// the agent invocation with this so per-conv tools (currently `ask_user`)
    /// can include it in events without threading the id through tool args.
    pub static ACTIVE_CONV_ID: String;
    /// Branch id for the in-flight chat turn, when the caller selected one.
    /// Background terminal sessions record it so a product host can show each
    /// branch only its own sessions. Absent means "unknown owner", never "root
    /// branch": callers that cannot supply a branch leave the session
    /// unattributed rather than mislabelling it.
    pub static ACTIVE_BRANCH_ID: Option<String>;
    /// Checkpoint writer for the in-flight outer run. Long-running tools can
    /// durably advance checkpoint-owned state before performing nested work.
    pub static ACTIVE_CHECKPOINT_WRITER: crate::chat_lifecycle::PromptCheckpointWriter;
}

/// Normalize a path to use `/` as the separator, even on Windows.
/// Used for glob pattern matching, which expects a single forward-slash convention.
fn to_forward_slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

// ─── Shared error type ────────────────────────────────────────────────────────

/// Shared tool-call failure envelope.
///
/// OpenAgent intentionally exposes the complete diagnostic to the model. Rig
/// preserves an existing `ToolExecutionError`, including its model-facing
/// output, when it erases a concrete tool implementation. The resulting tool
/// result is therefore also preserved verbatim in conversation checkpoints.
pub type ToolCallError = ToolExecutionError;

#[allow(non_snake_case)]
pub fn ToolCallError(message: String) -> ToolCallError {
    ToolExecutionError::other(message)
}

#[cfg(test)]
mod tool_call_error_tests {
    use super::ToolCallError;
    use rig::tool::{ToolErrorKind, ToolExecutionError, ToolResult};

    #[test]
    fn raw_diagnostic_is_the_model_visible_tool_result() {
        let diagnostic = "The active checkpoint already has a running Goal or Graph";
        let mapped = ToolExecutionError::from_error(ToolCallError(diagnostic.to_string()));

        assert_eq!(mapped.kind(), ToolErrorKind::Other);
        assert_eq!(mapped.message(), diagnostic);
        assert_eq!(mapped.model_feedback(), Some(diagnostic));
        assert_eq!(
            ToolResult::failed(mapped).output().as_text(),
            Some(diagnostic)
        );
    }
}

// Time utility helper (needs unix_now_secs)
fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ─── Atomic write helper ──────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct SearchConversationMessagesArgs {
    pub query: Option<String>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

pub struct SearchConversationMessagesTool {
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
}

#[derive(Deserialize)]
pub struct CreateGoalArgs {
    pub objective: String,
    pub summary: Option<String>,
}

pub struct CreateGoalTool {
    pub runtime_handle: SharedRuntimeHandle,
}

impl Tool for CreateGoalTool {
    const NAME: &'static str = "create_goal";
    type Error = ToolCallError;
    type Args = CreateGoalArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create a checkpoint-owned OpenAgent Goal for the current conversation when ongoing goal tracking is useful. Use this proactively for multi-step work discovered from context, then call update_goal to create and maintain its To-Dos."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["objective"],
            "properties": {
                "objective": {
                    "type": "string",
                    "description": "Clear objective the current conversation should track."
                },
                "summary": {
                    "type": "string",
                    "description": "Optional initial note explaining why this goal was created or what has been observed so far."
                }
            }
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: CreateGoalArgs,
    ) -> Result<String, ToolCallError> {
        let objective = args.objective.trim().to_string();
        if objective.is_empty() {
            return Err(ToolCallError("objective must not be empty".to_string()));
        }
        if args
            .summary
            .as_deref()
            .is_some_and(|summary| summary.trim().is_empty())
        {
            return Err(ToolCallError(
                "summary must not be empty when provided".to_string(),
            ));
        }
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("Runtime handle not initialized".to_string()))?;
        let state = app.state();
        let mut goal = GoalState::new(objective.clone());
        goal.summary = args.summary.clone();
        {
            let mut snapshots = state.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .entry(conv_id.clone())
                .or_insert_with(|| CheckpointData {
                    messages: Vec::new(),
                    file_change_ids: Vec::new(),
                    phase: None,
                    flow: None,
                });
            if snapshot
                .flow
                .as_ref()
                .is_some_and(|flow| !flow.status().is_terminal())
            {
                return Err(ToolCallError(
                    "The active checkpoint already has a running Goal or Graph".to_string(),
                ));
            }
            snapshot.flow = Some(FlowState::Goal(goal.clone()));
        }
        crate::commands::emit_goal_run_updated(state, &conv_id, "goal", FlowState::Goal(goal));

        Ok(serde_json::json!({
            "conv_id": conv_id,
            "kind": "goal",
            "objective": objective,
            "status": "running",
            "summary": args.summary
        })
        .to_string())
    }
}

#[derive(Deserialize)]
pub struct GoalTodoUpdate {
    pub id: String,
    pub task: Option<String>,
    pub status: Option<String>,
    pub result: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateGoalArgs {
    #[serde(default)]
    pub todos: Vec<GoalTodoUpdate>,
    #[serde(default)]
    pub remove_todos: Vec<String>,
    pub status: Option<String>,
    pub summary: Option<String>,
}

fn normalize_goal_result(result: Option<String>) -> Option<String> {
    result
        .map(|result| result.trim().to_string())
        .filter(|result| !result.is_empty())
}

pub struct UpdateGoalTool {
    pub runtime_handle: SharedRuntimeHandle,
}

impl Tool for UpdateGoalTool {
    const NAME: &'static str = "update_goal";
    type Error = ToolCallError;
    type Args = UpdateGoalArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create or update stable To-Dos in the current checkpoint Goal. OpenAgent derives completed only when the To-Do list is non-empty and every To-Do is completed. Set failed only for unrecoverable failure or blocked when user input or external state is required."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "Atomic additions or updates. New ids require task; existing ids may update status/result without repeating task.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["id"],
                        "properties": {
                            "id": { "type": "string", "minLength": 1 },
                            "task": { "type": "string", "minLength": 1 },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"]
                            },
                            "result": {
                                "type": "string",
                                "minLength": 1,
                                "description": "Concise result or verification evidence. Omit this field until a concrete result exists."
                            }
                        }
                    }
                },
                "remove_todos": {
                    "type": "array",
                    "description": "Remove existing To-Dos by id.",
                    "items": { "type": "string", "minLength": 1 }
                },
                "status": {
                    "type": "string",
                    "enum": ["running", "completed", "failed", "blocked"],
                    "description": "Optional terminal intent. completed is accepted only when all persisted To-Dos are completed."
                },
                "summary": {
                    "type": "string",
                    "description": "Concise result of this single execution round, evidence, remaining work, or summary."
                }
            }
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: UpdateGoalArgs,
    ) -> Result<String, ToolCallError> {
        if args.todos.is_empty()
            && args.remove_todos.is_empty()
            && args.status.is_none()
            && args.summary.is_none()
        {
            return Err(ToolCallError(
                "Provide at least one To-Do update, status, or summary".to_string(),
            ));
        }
        if args
            .summary
            .as_deref()
            .is_some_and(|summary| summary.trim().is_empty())
        {
            return Err(ToolCallError(
                "summary must not be empty when provided".to_string(),
            ));
        }
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("Runtime handle not initialized".to_string()))?;
        let state = app.state();
        let goal = {
            let mut snapshots = state.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&conv_id)
                .ok_or_else(|| ToolCallError("The active checkpoint is unavailable".to_string()))?;
            let Some(FlowState::Goal(current)) = snapshot.flow.as_ref() else {
                return Err(ToolCallError(
                    "The active checkpoint does not contain a Goal".to_string(),
                ));
            };
            let mut next = current.clone();
            let mut removed = HashSet::new();
            for id in args.remove_todos {
                if id.trim().is_empty() || id.trim() != id {
                    return Err(ToolCallError(
                        "To-Do id must be non-empty without surrounding whitespace".to_string(),
                    ));
                }
                if !removed.insert(id.clone()) {
                    return Err(ToolCallError(format!(
                        "To-Do '{id}' is listed more than once"
                    )));
                }
                if !next.todos.iter().any(|todo| todo.id == id) {
                    return Err(ToolCallError(format!("To-Do '{id}' does not exist")));
                }
            }
            for update in args.todos {
                let id = update.id.trim();
                if id.is_empty() || id != update.id {
                    return Err(ToolCallError(
                        "To-Do id must be non-empty without surrounding whitespace".to_string(),
                    ));
                }
                let status = update
                    .status
                    .as_deref()
                    .map(parse_todo_status)
                    .transpose()?;
                let result = normalize_goal_result(update.result);
                if let Some(todo) = next.todos.iter_mut().find(|todo| todo.id == id) {
                    if let Some(task) = update.task {
                        let task = task.trim();
                        if task.is_empty() {
                            return Err(ToolCallError("To-Do task must not be empty".to_string()));
                        }
                        todo.task = task.to_string();
                    }
                    if let Some(status) = status {
                        todo.status = status;
                    }
                    if let Some(result) = result {
                        todo.result = Some(result);
                    }
                } else {
                    let task = update
                        .task
                        .as_deref()
                        .map(str::trim)
                        .filter(|task| !task.is_empty())
                        .ok_or_else(|| {
                            ToolCallError(format!("New To-Do '{id}' requires a non-empty task"))
                        })?;
                    next.todos.push(GoalTodo {
                        id: id.to_string(),
                        task: task.to_string(),
                        status: status.unwrap_or(TodoStatus::Pending),
                        result,
                    });
                }
            }
            next.todos.retain(|todo| !removed.contains(&todo.id));
            if let Some(summary) = args.summary {
                next.summary = Some(summary);
            }
            let requested_status = args
                .status
                .as_deref()
                .map(|status| {
                    RunStatus::parse(status).ok_or_else(|| {
                        ToolCallError(
                            "status must be one of running, completed, failed, blocked".to_string(),
                        )
                    })
                })
                .transpose()?;
            match requested_status {
                Some(RunStatus::Failed | RunStatus::Blocked) => {
                    next.status = requested_status.expect("matched terminal status");
                    next.terminal_reason = next.summary.clone();
                }
                _ => {
                    next.status = RunStatus::Running;
                    next.terminal_reason = None;
                    next.reconcile_status();
                    if requested_status == Some(RunStatus::Completed)
                        && next.status != RunStatus::Completed
                    {
                        return Err(ToolCallError(
                            "Goal cannot complete until it has at least one To-Do and every To-Do is completed"
                                .to_string(),
                        ));
                    }
                }
            }
            snapshot.flow = Some(FlowState::Goal(next.clone()));
            next
        };
        crate::commands::emit_goal_run_updated(
            state,
            &conv_id,
            "goal",
            FlowState::Goal(goal.clone()),
        );
        Ok(serde_json::json!({
            "conv_id": conv_id,
            "goal": goal
        })
        .to_string())
    }
}

#[derive(Deserialize)]
pub struct GraphNodeMutation {
    pub id: String,
    pub task: Option<String>,
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct UpdateGoalGraphArgs {
    #[serde(default)]
    pub add_nodes: Vec<GraphNodeMutation>,
    #[serde(default)]
    pub update_nodes: Vec<GraphNodeMutation>,
    #[serde(default)]
    pub remove_node_ids: Vec<String>,
    pub summary: Option<String>,
}

pub struct UpdateGoalGraphTool {
    pub runtime_handle: SharedRuntimeHandle,
}

impl Tool for UpdateGoalGraphTool {
    const NAME: &'static str = "update_goal_graph";
    type Error = ToolCallError;
    type Args = UpdateGoalGraphArgs;
    type Output = String;

    fn description(&self) -> String {
        "Add, update, or remove not-yet-started nodes in the active Graph. The graph is revalidated and persisted after each mutation. Use this when new work is discovered during execution.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "add_nodes": { "type": "array", "items": {
                    "type": "object", "required": ["id", "task"], "additionalProperties": false,
                    "properties": { "id": { "type": "string", "minLength": 1 }, "task": { "type": "string", "minLength": 1 }, "depends_on": { "type": "array", "items": { "type": "string" } } }
                }},
                "update_nodes": { "type": "array", "items": {
                    "type": "object", "required": ["id"], "additionalProperties": false,
                    "properties": { "id": { "type": "string", "minLength": 1 }, "task": { "type": "string", "minLength": 1 }, "depends_on": { "type": "array", "items": { "type": "string" } } }
                }},
                "remove_node_ids": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                "summary": { "type": "string", "minLength": 1 }
            }
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: UpdateGoalGraphArgs,
    ) -> Result<String, ToolCallError> {
        if args.add_nodes.is_empty()
            && args.update_nodes.is_empty()
            && args.remove_node_ids.is_empty()
            && args.summary.is_none()
        {
            return Err(ToolCallError(
                "Provide at least one graph mutation or summary".to_string(),
            ));
        }
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("Runtime handle not initialized".to_string()))?
            .clone();
        let state = app.state();
        let graph = {
            let mut snapshots = state.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&conv_id)
                .ok_or_else(|| ToolCallError("The active checkpoint is unavailable".to_string()))?;
            let Some(FlowState::Graph(graph)) = snapshot.flow.as_mut() else {
                return Err(ToolCallError(
                    "The active checkpoint does not contain a Graph".to_string(),
                ));
            };
            let mut next = graph.clone();
            if let Some(summary) = args.summary {
                if summary.trim().is_empty() {
                    return Err(ToolCallError("summary must not be empty".to_string()));
                }
                next.summary = Some(summary);
            }
            let mut touched = HashSet::new();
            for id in &args.remove_node_ids {
                validate_graph_id(id)?;
                if !touched.insert(id.clone()) {
                    return Err(ToolCallError(format!(
                        "Graph node '{id}' is listed more than once"
                    )));
                }
                let node = next
                    .nodes
                    .iter()
                    .find(|node| node.id == *id)
                    .ok_or_else(|| ToolCallError(format!("Graph node '{id}' does not exist")))?;
                if node.started {
                    return Err(ToolCallError(format!(
                        "Graph node '{id}' has already started"
                    )));
                }
                if next.nodes.iter().any(|candidate| {
                    candidate
                        .depends_on
                        .iter()
                        .any(|dep| dep == id && candidate.id != *id)
                }) {
                    return Err(ToolCallError(format!(
                        "Graph node '{id}' is still required by another node"
                    )));
                }
            }
            next.nodes
                .retain(|node| !args.remove_node_ids.iter().any(|id| id == &node.id));
            for node in args.add_nodes {
                validate_graph_id(&node.id)?;
                if node
                    .task
                    .as_deref()
                    .map(str::trim)
                    .filter(|task| !task.is_empty())
                    .is_none()
                {
                    return Err(ToolCallError(format!(
                        "Graph node '{}' requires a non-empty task",
                        node.id
                    )));
                }
                if !touched.insert(node.id.clone()) {
                    return Err(ToolCallError(format!(
                        "Graph node '{}' is listed more than once",
                        node.id
                    )));
                }
                next.nodes.push(crate::goal::GraphNodeState {
                    id: node.id,
                    task: node.task.unwrap().trim().to_string(),
                    depends_on: node.depends_on.unwrap_or_default(),
                    status: RunStatus::Running,
                    started: false,
                    child_conv_id: None,
                    child_checkpoint_id: None,
                    result: None,
                });
            }
            for node in args.update_nodes {
                validate_graph_id(&node.id)?;
                if !touched.insert(node.id.clone()) {
                    return Err(ToolCallError(format!(
                        "Graph node '{}' is listed more than once",
                        node.id
                    )));
                }
                let current = next
                    .nodes
                    .iter_mut()
                    .find(|candidate| candidate.id == node.id)
                    .ok_or_else(|| {
                        ToolCallError(format!("Graph node '{}' does not exist", node.id))
                    })?;
                if current.started {
                    return Err(ToolCallError(format!(
                        "Graph node '{}' has already started",
                        node.id
                    )));
                }
                if let Some(task) = node.task {
                    if task.trim().is_empty() {
                        return Err(ToolCallError(format!(
                            "Graph node '{}' task must not be empty",
                            node.id
                        )));
                    }
                    current.task = task.trim().to_string();
                }
                if let Some(depends_on) = node.depends_on {
                    current.depends_on = depends_on;
                }
            }
            let config = GraphConfig {
                nodes: next
                    .nodes
                    .iter()
                    .map(|node| crate::goal::GraphNode {
                        id: node.id.clone(),
                        task: node.task.clone(),
                        depends_on: node.depends_on.clone(),
                    })
                    .collect(),
            };
            validate_graph(&config).map_err(ToolCallError)?;
            next.status = RunStatus::Running;
            snapshot.flow = Some(FlowState::Graph(next.clone()));
            next
        };
        let writer = ACTIVE_CHECKPOINT_WRITER
            .try_with(Clone::clone)
            .map_err(|_| {
                ToolCallError("No active checkpoint writer for Graph mutation".to_string())
            })?;
        writer
            .persist_current_snapshot_and_select()
            .await
            .map_err(ToolCallError)?;
        crate::commands::emit_goal_run_updated(
            state,
            &conv_id,
            "graph",
            FlowState::Graph(graph.clone()),
        );
        let graph_json = serde_json::json!({ "nodes": graph.nodes.iter().map(|node| serde_json::json!({"id": node.id, "task": node.task, "depends_on": node.depends_on})).collect::<Vec<_>>() }).to_string();
        crate::commands::execute_goal_graph_from_tool(app, conv_id, graph_json, None)
            .await
            .map_err(ToolCallError)
    }
}

fn validate_graph_id(id: &str) -> Result<(), ToolCallError> {
    if id.trim().is_empty() || id.trim() != id {
        return Err(ToolCallError(
            "Graph node id must be non-empty without surrounding whitespace".to_string(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct CreateGoalGraphArgs {
    pub objective: Option<String>,
    pub graph: serde_json::Value,
}

pub struct CreateGoalGraphTool {
    pub runtime_handle: SharedRuntimeHandle,
}

impl Tool for CreateGoalGraphTool {
    const NAME: &'static str = "create_goal_graph";
    type Error = ToolCallError;
    type Args = CreateGoalGraphArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create and start an OpenAgent /graph run in the background. Use this proactively when the agent determines the task should be decomposed into dependency-aware graph nodes, even when the user did not type /graph. The call returns a run id immediately; use graph_read with its cursor to wait for incremental node progress until the Graph finishes. Do not add fallback/summarizer nodes just to collect results."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["graph"],
            "properties": {
                "objective": {
                    "type": "string",
                    "description": "Optional objective for the graph run. Required when no current goal/graph run exists; otherwise the existing objective is reused."
                },
                "graph": {
                    "type": "object",
                    "description": "Executable graph config.",
                    "required": ["nodes"],
                    "additionalProperties": false,
                    "properties": {
                        "nodes": {
                            "type": "array",
                            "minItems": 1,
                            "description": "Dependency-aware graph nodes.",
                            "items": {
                                "type": "object",
                                "required": ["id", "task"],
                                "additionalProperties": false,
                                "properties": {
                                    "id": { "type": "string", "minLength": 1 },
                                    "task": { "type": "string", "minLength": 1 },
                                    "depends_on": {
                                        "type": "array",
                                        "items": { "type": "string", "minLength": 1 },
                                        "default": []
                                    }
                                }
                            }
                        }
                    }
                }
            }
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: CreateGoalGraphArgs,
    ) -> Result<String, ToolCallError> {
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let graph_config: GraphConfig = parse_graph_value(args.graph.clone())
            .map_err(|e| ToolCallError(format!("Invalid graph config: {e}")))?;
        validate_graph(&graph_config).map_err(ToolCallError)?;
        let graph = serde_json::to_string_pretty(&args.graph)
            .map_err(|e| ToolCallError(format!("Invalid graph config: {e}")))?;
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("Runtime handle not initialized".to_string()))?
            .clone();
        let state = app.state();
        let existing_objective = state
            .conversation_snapshots
            .lock()
            .await
            .get(&conv_id)
            .and_then(|snapshot| snapshot.flow.as_ref())
            .map(|flow| match flow {
                FlowState::Goal(goal) => goal.objective.clone(),
                FlowState::Graph(graph) => graph.objective.clone(),
            });
        let objective = args
            .objective
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or(existing_objective)
            .unwrap_or_else(|| {
                graph_config
                    .nodes
                    .iter()
                    .map(|node| node.task.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        let run_id = uuid::Uuid::new_v4().to_string();
        let graph_state = {
            let mut snapshots = state.conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&conv_id)
                .ok_or_else(|| ToolCallError("The active checkpoint is unavailable".to_string()))?;
            let iteration = match snapshot.flow.as_ref() {
                Some(FlowState::Graph(existing)) => existing.iteration,
                _ => 0,
            };
            let mut graph_state = GraphState::new(objective);
            graph_state.run_id = Some(run_id.clone());
            graph_state.iteration = iteration;
            graph_state.configure(&graph_config);
            snapshot.flow = Some(FlowState::Graph(graph_state.clone()));
            graph_state
        };
        ACTIVE_CHECKPOINT_WRITER
            .try_with(Clone::clone)
            .map_err(|_| {
                ToolCallError("No active checkpoint writer for Graph execution".to_string())
            })?
            .persist_current_snapshot_and_select()
            .await
            .map_err(ToolCallError)?;
        crate::commands::emit_goal_run_updated(
            state,
            &conv_id,
            "graph",
            FlowState::Graph(graph_state.clone()),
        );
        let writer = ACTIVE_CHECKPOINT_WRITER
            .try_with(Clone::clone)
            .map_err(|_| {
                ToolCallError("No active checkpoint writer for Graph execution".to_string())
            })?;
        let session = Arc::new(GraphRunSession::new(
            run_id.clone(),
            conv_id.clone(),
            unix_now_secs(),
            graph_state.clone(),
        ));
        state
            .graph_runs
            .lock()
            .await
            .insert(run_id.clone(), session.clone());
        let background_conv_id = conv_id.clone();
        let cleanup_run_id = run_id.clone();
        let graph_runs = state.graph_runs.clone();
        tokio::spawn(ACTIVE_CONV_ID.scope(
            background_conv_id.clone(),
            ACTIVE_CHECKPOINT_WRITER.scope(writer, async move {
                if let Err(error) = crate::commands::execute_goal_graph_from_tool(
                    app,
                    background_conv_id,
                    graph,
                    Some(session.clone()),
                )
                .await
                {
                    session.fail(error).await;
                }
                schedule_terminal_graph_session_cleanup(graph_runs, cleanup_run_id, session);
            }),
        ));
        Ok(serde_json::json!({
            "run_id": run_id,
            "conv_id": conv_id,
            "status": "running",
            "next_cursor": 0,
            "graph": graph_state
        })
        .to_string())
    }
}

const TERMINAL_GRAPH_SESSION_RETENTION_SECS: u64 = 300;

async fn remove_graph_session_if_same(
    graph_runs: &GraphRuns,
    run_id: &str,
    expected: &Arc<GraphRunSession>,
) -> bool {
    let mut graph_runs = graph_runs.lock().await;
    let should_remove = graph_runs
        .get(run_id)
        .is_some_and(|current| Arc::ptr_eq(current, expected));
    if should_remove {
        graph_runs.remove(run_id);
    }
    should_remove
}

fn schedule_terminal_graph_session_cleanup(
    graph_runs: GraphRuns,
    run_id: String,
    session: Arc<GraphRunSession>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(TERMINAL_GRAPH_SESSION_RETENTION_SECS)).await;
        if session.is_terminal().await {
            remove_graph_session_if_same(&graph_runs, &run_id, &session).await;
        }
    });
}

async fn scoped_graph_session(
    runtime_handle: &SharedRuntimeHandle,
    run_id: &str,
    conv_id: &str,
) -> Result<(Arc<crate::OpenAgentRuntime>, Arc<GraphRunSession>), ToolCallError> {
    let app = runtime_handle
        .get()
        .ok_or_else(|| ToolCallError("Runtime handle not initialized".to_string()))?
        .clone();
    let session = app
        .state()
        .graph_runs
        .lock()
        .await
        .get(run_id)
        .filter(|session| session.conv_id == conv_id)
        .cloned()
        .ok_or_else(|| ToolCallError(format!("Unknown graph run_id: {run_id}")))?;
    Ok((app, session))
}

#[derive(Deserialize)]
pub struct GraphRunArgs {
    pub run_id: String,
}

pub struct CancelGoalGraphTool {
    pub runtime_handle: SharedRuntimeHandle,
}

impl Tool for CancelGoalGraphTool {
    const NAME: &'static str = "cancel_goal_graph";
    type Error = ToolCallError;
    type Args = GraphRunArgs;
    type Output = String;

    fn description(&self) -> String {
        "Cancel the active background Graph run and all of its running node conversations. The Graph and every unfinished node are durably marked cancelled."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "run_id": { "type": "string", "description": "Run id returned by create_goal_graph." }
            },
            "required": ["run_id"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GraphRunArgs,
    ) -> Result<String, ToolCallError> {
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let (app, session) =
            scoped_graph_session(&self.runtime_handle, &args.run_id, &conv_id).await?;
        if session.is_terminal().await {
            return Err(ToolCallError(format!(
                "Graph run {} is already terminal",
                args.run_id
            )));
        }
        session.request_cancel();
        crate::commands::cancel_descendant_chat_messages(app.state(), &conv_id)
            .await
            .map_err(ToolCallError)?;
        let graph = crate::commands::cancel_goal_graph_state(app.state(), &conv_id, &args.run_id)
            .await
            .map_err(ToolCallError)?;
        ACTIVE_CHECKPOINT_WRITER
            .try_with(Clone::clone)
            .map_err(|_| {
                ToolCallError("No active checkpoint writer for Graph cancellation".to_string())
            })?
            .persist_current_snapshot_and_select()
            .await
            .map_err(ToolCallError)?;
        Ok(serde_json::json!({
            "run_id": args.run_id,
            "conv_id": conv_id,
            "status": graph.status,
            "graph": graph
        })
        .to_string())
    }
}

pub struct DeleteGoalGraphTool {
    pub runtime_handle: SharedRuntimeHandle,
}

impl Tool for DeleteGoalGraphTool {
    const NAME: &'static str = "delete_goal_graph";
    type Error = ToolCallError;
    type Args = GraphRunArgs;
    type Output = String;

    fn description(&self) -> String {
        "Remove a terminal Graph from the active checkpoint and release its temporary run session. Earlier checkpoints remain available in conversation history."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "run_id": { "type": "string", "description": "Terminal run id returned by create_goal_graph." }
            },
            "required": ["run_id"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GraphRunArgs,
    ) -> Result<String, ToolCallError> {
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let (app, session) =
            scoped_graph_session(&self.runtime_handle, &args.run_id, &conv_id).await?;
        if !session.is_terminal().await {
            return Err(ToolCallError(format!(
                "Graph run {} is still running; cancel it before deletion",
                args.run_id
            )));
        }
        {
            let mut snapshots = app.state().conversation_snapshots.lock().await;
            let snapshot = snapshots
                .get_mut(&conv_id)
                .ok_or_else(|| ToolCallError("The active checkpoint is unavailable".to_string()))?;
            let Some(FlowState::Graph(graph)) = snapshot.flow.as_ref() else {
                return Err(ToolCallError(
                    "The active checkpoint does not contain a Graph".to_string(),
                ));
            };
            if graph.run_id.as_deref() != Some(args.run_id.as_str()) {
                return Err(ToolCallError(format!(
                    "Graph run {} is no longer active",
                    args.run_id
                )));
            }
            if !graph.status.is_terminal() {
                return Err(ToolCallError(format!(
                    "Graph run {} is still running; cancel it before deletion",
                    args.run_id
                )));
            }
            snapshot.flow = None;
        }
        ACTIVE_CHECKPOINT_WRITER
            .try_with(Clone::clone)
            .map_err(|_| {
                ToolCallError("No active checkpoint writer for Graph deletion".to_string())
            })?
            .persist_current_snapshot_and_select()
            .await
            .map_err(ToolCallError)?;
        remove_graph_session_if_same(&app.state().graph_runs, &args.run_id, &session).await;
        Ok(serde_json::json!({
            "run_id": args.run_id,
            "conv_id": conv_id,
            "deleted": true,
            "history_preserved": true
        })
        .to_string())
    }
}

const DEFAULT_GRAPH_READ_WAIT_SECS: u64 = 10;
const MAX_GRAPH_READ_WAIT_SECS: u64 = 60;

#[derive(Deserialize)]
pub struct GraphReadArgs {
    pub run_id: String,
    #[serde(default)]
    pub from_cursor: Option<usize>,
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

#[derive(Serialize)]
pub struct GraphReadOutput {
    pub run_id: String,
    pub conv_id: String,
    pub updates: Vec<crate::goal::GraphProgressUpdate>,
    pub next_cursor: usize,
    pub status: RunStatus,
    pub temporary: bool,
    pub graph: GraphState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub metadata: GraphPollMetadata,
}

#[derive(Serialize)]
pub struct GraphPollMetadata {
    pub kind: String,
    pub run_id: String,
    pub started_at: i64,
    pub execution_time_ms: i64,
}

pub struct GraphReadTool {
    pub runtime_handle: SharedRuntimeHandle,
}

async fn wait_for_graph_session(session: &GraphRunSession, wait_secs: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
    while !session.is_terminal().await && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

impl Tool for GraphReadTool {
    const NAME: &'static str = "graph_read";
    type Error = ToolCallError;
    type Args = GraphReadArgs;
    type Output = GraphReadOutput;

    fn description(&self) -> String {
        "Wait for incremental progress from a background Graph run. Pass `from_cursor` from the previous `next_cursor`. While the Graph is running, the call waits for the full `wait_secs` even when nodes update; it returns early only when the Graph completes, fails, or blocks. A running observation is temporary and must be followed by another graph_read.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "run_id": { "type": "string", "description": "Run id returned by create_goal_graph." },
                "from_cursor": { "type": "integer", "minimum": 0, "description": "Incremental event cursor (use next_cursor from the previous read)." },
                "wait_secs": { "type": "integer", "minimum": 0, "maximum": MAX_GRAPH_READ_WAIT_SECS, "description": "While the Graph is running, wait this full duration before returning accumulated updates (default 10, max 60). A terminal Graph returns early. Use 0 for an immediate snapshot." }
            },
            "required": ["run_id"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GraphReadArgs,
    ) -> Result<GraphReadOutput, ToolCallError> {
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("Runtime handle not initialized".to_string()))?;
        let session = app
            .state()
            .graph_runs
            .lock()
            .await
            .get(&args.run_id)
            .cloned()
            .ok_or_else(|| ToolCallError(format!("Unknown graph run_id: {}", args.run_id)))?;
        let from_cursor = args.from_cursor.unwrap_or(0);
        session.observe(from_cursor).await.map_err(ToolCallError)?;
        let wait_secs = args
            .wait_secs
            .unwrap_or(DEFAULT_GRAPH_READ_WAIT_SECS)
            .min(MAX_GRAPH_READ_WAIT_SECS);
        wait_for_graph_session(&session, wait_secs).await;
        let observation = session.observe(from_cursor).await.map_err(ToolCallError)?;
        let temporary = observation.status == RunStatus::Running;
        Ok(GraphReadOutput {
            run_id: session.id.clone(),
            conv_id: session.conv_id.clone(),
            updates: observation.updates,
            next_cursor: observation.next_cursor,
            status: observation.status,
            temporary,
            graph: observation.graph,
            error: observation.error,
            metadata: GraphPollMetadata {
                kind: "graph_poll".to_string(),
                run_id: session.id.clone(),
                started_at: session.started_at,
                execution_time_ms: unix_now_secs()
                    .saturating_sub(session.started_at)
                    .saturating_mul(1_000),
            },
        })
    }
}

fn parse_todo_status(status: &str) -> Result<TodoStatus, ToolCallError> {
    match status.trim().to_ascii_lowercase().as_str() {
        "pending" => Ok(TodoStatus::Pending),
        "in_progress" => Ok(TodoStatus::InProgress),
        "completed" => Ok(TodoStatus::Completed),
        _ => Err(ToolCallError(
            "To-Do status must be one of pending, in_progress, completed".to_string(),
        )),
    }
}

#[cfg(test)]
mod goal_tool_tests {
    use super::{normalize_goal_result, remove_graph_session_if_same, wait_for_graph_session};
    use crate::goal::{GraphRunSession, GraphRuns, GraphState};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn blank_todo_results_are_treated_as_omitted() {
        assert_eq!(normalize_goal_result(Some(String::new())), None);
        assert_eq!(normalize_goal_result(Some("   ".to_string())), None);
    }

    #[test]
    fn concrete_todo_results_are_trimmed() {
        assert_eq!(
            normalize_goal_result(Some("  Three sources verified.  ".to_string())).as_deref(),
            Some("Three sources verified.")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graph_wait_ignores_incremental_updates_until_the_requested_deadline() {
        let graph = GraphState::new("test graph");
        let session = Arc::new(GraphRunSession::new(
            "run-1".to_string(),
            "conv-1".to_string(),
            0,
            graph.clone(),
        ));
        session
            .record_nodes_started(graph, vec!["node-1".to_string()])
            .await;

        let waiting = tokio::spawn({
            let session = session.clone();
            async move { wait_for_graph_session(&session, 5).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        tokio::time::advance(Duration::from_secs(2)).await;
        waiting.await.expect("graph wait task");
    }

    #[tokio::test(start_paused = true)]
    async fn graph_wait_returns_when_the_run_finishes() {
        let graph = GraphState::new("test graph");
        let session = Arc::new(GraphRunSession::new(
            "run-1".to_string(),
            "conv-1".to_string(),
            0,
            graph.clone(),
        ));
        let waiting = tokio::spawn({
            let session = session.clone();
            async move { wait_for_graph_session(&session, 60).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        let mut completed = graph;
        completed.status = crate::goal::RunStatus::Completed;
        session.finish(completed).await;
        tokio::time::advance(Duration::from_millis(100)).await;
        waiting.await.expect("graph wait task");
    }

    #[tokio::test]
    async fn graph_session_cleanup_does_not_remove_a_replacement_run() {
        let graph = GraphState::new("test graph");
        let original = Arc::new(GraphRunSession::new(
            "run-1".to_string(),
            "conv-1".to_string(),
            0,
            graph.clone(),
        ));
        let replacement = Arc::new(GraphRunSession::new(
            "run-1".to_string(),
            "conv-1".to_string(),
            1,
            graph,
        ));
        let graph_runs: GraphRuns = Arc::new(tokio::sync::Mutex::new(HashMap::from([(
            "run-1".to_string(),
            replacement.clone(),
        )])));

        assert!(!remove_graph_session_if_same(&graph_runs, "run-1", &original).await);
        assert!(Arc::ptr_eq(
            graph_runs.lock().await.get("run-1").unwrap(),
            &replacement
        ));
        assert!(remove_graph_session_if_same(&graph_runs, "run-1", &replacement).await);
        assert!(graph_runs.lock().await.is_empty());
    }
}

impl Tool for SearchConversationMessagesTool {
    const NAME: &'static str = "search_conversation_messages";
    type Error = ToolCallError;
    type Args = SearchConversationMessagesArgs;
    type Output = String;

    fn description(&self) -> String {
        "Search or page through the current conversation's complete user-visible messages. Use this when a checkpoint summary omits exact wording, identifiers, earlier decisions, or other details."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": { "type": "string", "description": "Optional case-insensitive text to search for. Omit to list messages." },
                "offset": { "type": "integer", "minimum": 0, "description": "Zero-based offset within matched messages." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum messages to return (default 20)." }
            }
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: SearchConversationMessagesArgs,
    ) -> Result<String, ToolCallError> {
        let conv_id = ACTIVE_CONV_ID
            .try_with(Clone::clone)
            .map_err(|_| ToolCallError("No active conversation".to_string()))?;
        let mut messages = {
            let memory = self.conversation_memory.lock().await;
            let memory = memory
                .as_ref()
                .ok_or_else(|| ToolCallError("Conversation storage is unavailable".to_string()))?;
            let mut lineage = Vec::new();
            let mut current = Some(conv_id);
            let mut visited = std::collections::HashSet::new();
            while let Some(id) = current {
                if !visited.insert(id.clone()) {
                    break;
                }
                let metas = memory
                    .get_checkpoint_metas(id.clone())
                    .await
                    .map_err(|e| ToolCallError(e.to_string()))?;
                for meta in metas {
                    if let Some((_, data)) = memory
                        .get_checkpoint(meta.checkpoint_id.clone())
                        .await
                        .map_err(|e| ToolCallError(e.to_string()))?
                    {
                        lineage.extend(
                            data.messages
                                .into_iter()
                                .filter(|message| message.timestamp > 0)
                                .map(|message| (meta.checkpoint_id.clone(), message)),
                        );
                    }
                }
                current = memory
                    .get_conversation(id)
                    .await
                    .map_err(|e| ToolCallError(e.to_string()))?
                    .and_then(|meta| meta.compacted_from_conv_id);
            }
            lineage
        };
        messages.sort_by_key(|(_, message)| message.timestamp);

        let query = args
            .query
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty());
        let matched = messages
            .into_iter()
            .filter(|(_, message)| {
                query
                    .as_ref()
                    .map(|query| {
                        checkpoint_message_display_text(message)
                            .to_lowercase()
                            .contains(query)
                    })
                    .unwrap_or(true)
            })
            .collect::<Vec<_>>();
        let total = matched.len();
        let offset = args.offset.unwrap_or(0).min(total);
        let limit = args.limit.unwrap_or(20).clamp(1, 100);
        let results = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(checkpoint_id, message)| {
                serde_json::json!({
                    "id": message.id,
                    "role": message.role,
                    "content": checkpoint_message_display_text(&message),
                    "checkpoint_id": checkpoint_id,
                    "status": message.status,
                    "timestamp": message.timestamp
                })
            })
            .collect::<Vec<_>>();

        serde_json::to_string_pretty(&serde_json::json!({
            "total": total,
            "offset": offset,
            "returned": results.len(),
            "has_more": offset + results.len() < total,
            "messages": results
        }))
        .map_err(|e| ToolCallError(e.to_string()))
    }
}

async fn atomic_write(path: &Path, content: &[u8]) -> Result<(), ToolCallError> {
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    {
        let mut f = fs::File::create(&tmp)
            .await
            .map_err(|e| ToolCallError(format!("Cannot create temp file: {}", e)))?;
        f.write_all(content)
            .await
            .map_err(|e| ToolCallError(format!("Cannot write temp file: {}", e)))?;
        f.flush()
            .await
            .map_err(|e| ToolCallError(format!("Cannot flush temp file: {}", e)))?;
        f.sync_all()
            .await
            .map_err(|e| ToolCallError(format!("Cannot sync temp file: {}", e)))?;
    }
    match fs::rename(&tmp, path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Windows does not replace an existing destination through rename.
            // Keep the normal atomic path where possible, while preserving
            // Codex's overwrite semantics for Add and Move operations.
            fs::remove_file(path)
                .await
                .map_err(|e| ToolCallError(format!("Cannot replace destination: {e}")))?;
            fs::rename(&tmp, path)
                .await
                .map_err(|e| ToolCallError(format!("Cannot rename temp file: {e}")))?;
        }
        Err(error) => return Err(ToolCallError(format!("Cannot rename temp file: {error}"))),
    }
    Ok(())
}

// ─── get_skill_descriptions ───────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct SkillDescriptionRequest {
    pub category: String,
    pub skill_names: Vec<String>,
}

#[derive(Deserialize)]
pub struct GetSkillDescriptionsArgs {
    pub requests: Vec<SkillDescriptionRequest>,
}

#[derive(Serialize)]
struct SkillDescriptionResult {
    category: String,
    name: String,
    description: String,
    scope: String,
    path: String,
}

#[derive(Serialize)]
struct MissingSkillDescription {
    category: String,
    name: String,
}

pub struct GetSkillDescriptionsTool {
    pub workspace: WorkspaceArc,
    pub plugin_roots: Option<crate::agent_plugins::AgentPluginRoots>,
}

impl Tool for GetSkillDescriptionsTool {
    const NAME: &'static str = "get_skill_descriptions";
    type Error = ToolCallError;
    type Args = GetSkillDescriptionsArgs;
    type Output = String;

    fn description(&self) -> String {
        "Retrieve discovery details for one or more available skills by category and skill name. Returns each matching skill's description, scope, and SKILL.md path. Use this before reading full skill instructions."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "requests": {
                    "type": "array",
                    "minItems": 1,
                    "description": "One or more category/name lookups.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "category": {
                                "type": "string",
                                "description": "Category exactly as shown in the available Skills catalog."
                            },
                            "skill_names": {
                                "type": "array",
                                "minItems": 1,
                                "items": { "type": "string" },
                                "description": "One or more skill names from this category."
                            }
                        },
                        "required": ["category", "skill_names"]
                    }
                }
            },
            "required": ["requests"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GetSkillDescriptionsArgs,
    ) -> Result<String, ToolCallError> {
        if args.requests.is_empty() {
            return Err(ToolCallError(
                "At least one skill description request is required".to_string(),
            ));
        }
        let workspace = self.workspace.lock().await.clone();
        let skills = crate::skills::load_skills_for_lookup(workspace.as_deref()).await;
        let mut found = Vec::new();
        let mut not_found = Vec::new();

        for request in args.requests {
            let requested_category = request.category.trim();
            if requested_category.is_empty() || request.skill_names.is_empty() {
                return Err(ToolCallError(
                    "Every request requires a category and at least one skill name".to_string(),
                ));
            }
            for requested_name in request.skill_names {
                let requested_name = requested_name.trim();
                if requested_name.is_empty() {
                    return Err(ToolCallError("Skill names must not be empty".to_string()));
                }
                let mut matched = false;
                for skill in &skills {
                    let category_matches = skill
                        .category
                        .as_deref()
                        .is_some_and(|category| category.eq_ignore_ascii_case(requested_category));
                    if category_matches && skill.name.eq_ignore_ascii_case(requested_name) {
                        matched = true;
                        found.push(SkillDescriptionResult {
                            category: skill.category.clone().unwrap_or_default(),
                            name: skill.name.clone(),
                            description: skill.description.clone(),
                            scope: skill.scope.clone(),
                            path: Path::new(&skill.path)
                                .join("SKILL.md")
                                .to_string_lossy()
                                .to_string(),
                        });
                    }
                }
                if !matched {
                    not_found.push(MissingSkillDescription {
                        category: requested_category.to_string(),
                        name: requested_name.to_string(),
                    });
                }
            }
        }

        serde_json::to_string_pretty(&serde_json::json!({
            "skills": found,
            "not_found": not_found,
        }))
        .map_err(|error| ToolCallError(format!("Failed to serialize skill descriptions: {error}")))
    }
}

// ─── read_file ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ReadFileArgs {
    pub file_path: String,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

pub struct ReadFileTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for ReadFileTool {
    const NAME: &'static str = "read_file";
    type Error = ToolCallError;
    type Args = ReadFileArgs;
    type Output = String;

    fn description(&self) -> String {
        "Read file contents with line numbers. Use offset/limit for pagination. Relative paths resolve against the current workspace."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "file_path": { "type": "string", "description": "Path to file (relative paths resolve against the workspace)" },
                "offset": { "type": "integer", "description": "Start line (0-indexed)" },
                "limit": { "type": "integer", "description": "Max lines to read (default 2000)" }
            },
            "required": ["file_path"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ReadFileArgs,
    ) -> Result<String, ToolCallError> {
        let path = crate::workspace_fs::authorize_workspace_path(
            &args.file_path,
            FileSystemAccess::Read,
            &self.workspace,
            &self.config,
        )
        .await?;
        let content = fs::read_to_string(&path)
            .await
            .map_err(|e| ToolCallError(format!("Cannot read {}: {}", path.display(), e)))?;

        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let offset = args.offset.unwrap_or(0);
        let limit = args.limit.unwrap_or(2000);

        let numbered: Vec<String> = lines
            .iter()
            .enumerate()
            .skip(offset)
            .take(limit)
            .map(|(i, line)| format!("{}| {}", i + 1, line))
            .collect();

        let body = numbered.join("\n");
        if offset + limit < total {
            Ok(format!(
                "{}\n\n... ({} more lines, use offset={} to continue)",
                body,
                total - offset - limit,
                offset + limit
            ))
        } else {
            Ok(body)
        }
    }
}

// ─── write_file ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct WriteFileArgs {
    pub file_path: String,
    pub content: String,
}

pub struct WriteFileTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for WriteFileTool {
    const NAME: &'static str = "write_file";
    type Error = ToolCallError;
    type Args = WriteFileArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create a new file. Returns error if file already exists — use edit_file for existing files. Relative paths resolve against the current workspace."
                    .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "file_path": { "type": "string", "description": "Path to new file (relative paths resolve against the workspace)" },
                "content": { "type": "string", "description": "File content" }
            },
            "required": ["file_path", "content"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: WriteFileArgs,
    ) -> Result<String, ToolCallError> {
        let path = crate::workspace_fs::authorize_workspace_path(
            &args.file_path,
            FileSystemAccess::Write,
            &self.workspace,
            &self.config,
        )
        .await?;
        if path.exists() {
            return Err(ToolCallError(format!(
                "{} already exists — use edit_file to modify it",
                path.display()
            )));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| ToolCallError(format!("Cannot create directories: {}", e)))?;
        }
        atomic_write(&path, args.content.as_bytes()).await?;
        Ok(format!("Created {}", path.display()))
    }
}

// ─── edit_file ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct EditFileArgs {
    pub file_path: String,
    pub old_string: String,
    pub new_string: String,
    pub replace_all: Option<bool>,
}

pub struct EditFileTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for EditFileTool {
    const NAME: &'static str = "edit_file";
    type Error = ToolCallError;
    type Args = EditFileArgs;
    type Output = String;

    fn description(&self) -> String {
        "Replace exact string in a file. If old_string appears multiple times and replace_all is false, returns error. Relative paths resolve against the current workspace.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "file_path": { "type": "string", "description": "Path to file (relative paths resolve against the workspace)" },
                "old_string": { "type": "string", "description": "Exact text to replace" },
                "new_string": { "type": "string", "description": "Replacement text" },
                "replace_all": { "type": "boolean", "description": "Replace all occurrences (default false)" }
            },
            "required": ["file_path", "old_string", "new_string"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: EditFileArgs,
    ) -> Result<String, ToolCallError> {
        let path = crate::workspace_fs::authorize_workspace_path(
            &args.file_path,
            FileSystemAccess::Write,
            &self.workspace,
            &self.config,
        )
        .await?;
        let content = fs::read_to_string(&path)
            .await
            .map_err(|e| ToolCallError(format!("Cannot read {}: {}", path.display(), e)))?;

        if !content.contains(args.old_string.as_str()) {
            return Err(ToolCallError(format!(
                "old_string not found in {}",
                path.display()
            )));
        }

        let replace_all = args.replace_all.unwrap_or(false);
        let count = content.matches(args.old_string.as_str()).count();

        if count > 1 && !replace_all {
            return Err(ToolCallError(format!(
                "old_string appears {} times — add more context to make it unique, or set replace_all=true",
                count
            )));
        }

        let new_content = if replace_all {
            content.replace(args.old_string.as_str(), &args.new_string)
        } else {
            content.replacen(args.old_string.as_str(), &args.new_string, 1)
        };

        atomic_write(&path, new_content.as_bytes()).await?;

        Ok(format!(
            "Replaced {} occurrence(s) in {}",
            if replace_all { count } else { 1 },
            path.display()
        ))
    }
}

// ─── ls ───────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct LsArgs {
    pub path: Option<String>,
}

#[derive(Serialize)]
pub struct LsEntry {
    pub path: String,
    pub is_dir: bool,
}

pub struct LsTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for LsTool {
    const NAME: &'static str = "ls";
    type Error = ToolCallError;
    type Args = LsArgs;
    type Output = Vec<LsEntry>;

    fn description(&self) -> String {
        "List directory contents (non-recursive). Directories appear first. Defaults to the workspace root; relative paths resolve against the workspace."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": { "type": "string", "description": "Directory to list (default: workspace root, or '.' if no workspace)" }
            }
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: LsArgs,
    ) -> Result<Vec<LsEntry>, ToolCallError> {
        let raw = args.path.as_deref().unwrap_or(".");
        let path = crate::workspace_fs::authorize_workspace_path(
            raw,
            FileSystemAccess::Read,
            &self.workspace,
            &self.config,
        )
        .await?;
        let mut entries = Vec::new();

        let mut dir = fs::read_dir(&path)
            .await
            .map_err(|e| ToolCallError(format!("Cannot read {}: {}", path.display(), e)))?;

        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| ToolCallError(e.to_string()))?
        {
            let ft = entry
                .file_type()
                .await
                .map_err(|e| ToolCallError(e.to_string()))?;
            entries.push(LsEntry {
                path: entry.path().to_string_lossy().to_string(),
                is_dir: ft.is_dir(),
            });
        }

        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.path.cmp(&b.path)));
        Ok(entries)
    }
}

// ─── glob ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct GlobArgs {
    pub pattern: String,
    pub path: Option<String>,
}

pub struct GlobTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for GlobTool {
    const NAME: &'static str = "glob";
    type Error = ToolCallError;
    type Args = GlobArgs;
    type Output = Vec<String>;

    fn description(&self) -> String {
        "Find files matching a glob pattern (supports *, **, ?, [abc]). Defaults to the workspace root."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern e.g. **/*.rs" },
                "path": { "type": "string", "description": "Root directory (default: workspace root, or '.' if no workspace)" }
            },
            "required": ["pattern"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GlobArgs,
    ) -> Result<Vec<String>, ToolCallError> {
        let raw = args.path.as_deref().unwrap_or(".");
        let root = crate::workspace_fs::authorize_workspace_path(
            raw,
            FileSystemAccess::Read,
            &self.workspace,
            &self.config,
        )
        .await?;
        let root_fwd = to_forward_slash(&root);
        let full_pattern = if args.pattern.starts_with('/') || args.pattern.contains(":/") {
            args.pattern.replace('\\', "/")
        } else {
            format!(
                "{}/{}",
                root_fwd.trim_end_matches('/'),
                args.pattern.replace('\\', "/")
            )
        };

        let pat = Pattern::new(&full_pattern)
            .map_err(|e| ToolCallError(format!("Invalid glob pattern: {}", e)))?;

        let results: Vec<String> = WalkDir::new(&root)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| to_forward_slash(e.path()))
            .filter(|p| pat.matches(p))
            .collect();

        Ok(results)
    }
}

// ─── grep ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct GrepArgs {
    pub pattern: String,
    pub path: String,
    pub glob: Option<String>,
}

#[derive(Serialize)]
pub struct GrepMatch {
    pub file: String,
    pub line: usize,
    pub content: String,
}

pub struct GrepTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for GrepTool {
    const NAME: &'static str = "grep";
    type Error = ToolCallError;
    type Args = GrepArgs;
    type Output = Vec<GrepMatch>;

    fn description(&self) -> String {
        "Search for literal text in files. Uses ripgrep if available. Returns file, line number, and matched content. Relative paths resolve against the workspace.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "pattern": { "type": "string", "description": "Literal text to search for" },
                "path": { "type": "string", "description": "File or directory to search (relative paths resolve against the workspace)" },
                "glob": { "type": "string", "description": "File filter e.g. *.rs or src/**/*.ts" }
            },
            "required": ["pattern", "path"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GrepArgs,
    ) -> Result<Vec<GrepMatch>, ToolCallError> {
        let resolved = crate::workspace_fs::authorize_workspace_path(
            &args.path,
            FileSystemAccess::Read,
            &self.workspace,
            &self.config,
        )
        .await?;
        let resolved_args = GrepArgs {
            pattern: args.pattern,
            path: resolved.to_string_lossy().to_string(),
            glob: args.glob,
        };
        if let Ok(rg) = which::which("rg") {
            return grep_with_rg(&rg, &resolved_args).await;
        }
        grep_native(&resolved_args).await
    }
}

async fn grep_with_rg(
    rg: &std::path::Path,
    args: &GrepArgs,
) -> Result<Vec<GrepMatch>, ToolCallError> {
    // Use --json so paths containing ':' (e.g. Windows drive letters) parse correctly.
    let mut cmd = tokio::process::Command::new(rg);
    cmd.args(["--json", "--fixed-strings", "--max-count", "100"]);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Some(g) = &args.glob {
        cmd.args(["--glob", g]);
    }
    cmd.arg(&args.pattern).arg(&args.path);

    let out = cmd
        .output()
        .await
        .map_err(|e| ToolCallError(e.to_string()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);

    let mut results = Vec::new();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("match") {
            continue;
        }
        let data = match v.get("data") {
            Some(d) => d,
            None => continue,
        };
        let file = data
            .pointer("/path/text")
            .and_then(|p| p.as_str())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let line_no = data
            .get("line_number")
            .and_then(|n| n.as_u64())
            .unwrap_or(0) as usize;
        let content = data
            .pointer("/lines/text")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim_end_matches('\n')
            .to_string();
        if file.is_empty() || line_no == 0 {
            continue;
        }
        results.push(GrepMatch {
            file,
            line: line_no,
            content,
        });
    }
    Ok(results)
}

// ─── apply_patch ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ApplyPatchArgs {
    pub patch: String,
}

#[derive(Debug)]
enum PatchOperation {
    Add {
        path: String,
        lines: Vec<String>,
    },
    Update {
        path: String,
        move_path: Option<String>,
        hunks: Vec<PatchHunk>,
    },
    Delete {
        path: String,
    },
}

#[derive(Debug)]
struct PatchHunk {
    lines: Vec<String>,
    context: Option<String>,
    old_start: Option<usize>,
    old_count: Option<usize>,
    new_count: Option<usize>,
    end_of_file: bool,
}

#[derive(Debug)]
struct PlannedPatchChange {
    path: PathBuf,
    content: String,
    delete: bool,
    display_path: String,
    move_from: Option<PathBuf>,
}

/// Apply exact-context edits through one compact, workspace-authorized tool.
pub struct ApplyPatchTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for ApplyPatchTool {
    const NAME: &'static str = "apply_patch";
    type Error = ToolCallError;
    type Args = ApplyPatchArgs;
    type Output = String;

    fn description(&self) -> String {
        "Apply a Codex-compatible patch. Use *** Begin Patch and *** End Patch with one *** Add File: path, *** Update File: path, or *** Delete File: path operation per path. Add lines start with +; update hunks may use @@, @@ context, or standard @@ -old_start,old_count +new_start,new_count @@ headers. Updates may include *** Move to: path and *** End of File. Every blank content line must retain its + or leading-space marker. Paths are relative to the workspace.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "patch": { "type": "string", "description": "Codex-compatible apply_patch text. Supports Add File, Update File, Delete File, Move to, @@ context hunks, and End of File. Every added or context line, including blank lines, must have its marker." }
            },
            "required": ["patch"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ApplyPatchArgs,
    ) -> Result<String, ToolCallError> {
        let operations = parse_apply_patch(&args.patch)?;
        if operations.is_empty() {
            return Err(ToolCallError("Patch contains no file operations".into()));
        }

        let mut changes = Vec::with_capacity(operations.len());
        let mut seen_paths = HashSet::new();
        for operation in operations {
            match operation {
                PatchOperation::Add { path, lines } => {
                    let resolved = crate::workspace_fs::authorize_workspace_path(
                        &path,
                        FileSystemAccess::Write,
                        &self.workspace,
                        &self.config,
                    )
                    .await?;
                    if !seen_paths.insert(resolved.clone()) {
                        return Err(ToolCallError(format!(
                            "Patch contains more than one operation for {path}"
                        )));
                    }
                    changes.push(PlannedPatchChange {
                        path: resolved,
                        content: lines.into_iter().map(|line| format!("{line}\n")).collect(),
                        delete: false,
                        display_path: path,
                        move_from: None,
                    });
                }
                PatchOperation::Update {
                    path,
                    move_path,
                    hunks,
                } => {
                    let source = crate::workspace_fs::authorize_workspace_path(
                        &path,
                        FileSystemAccess::Write,
                        &self.workspace,
                        &self.config,
                    )
                    .await?;
                    let original = fs::read_to_string(&source)
                        .await
                        .map_err(|e| ToolCallError(format!("Cannot read {path} for patch: {e}")))?;
                    let content = apply_update_contents(&original, &hunks, &path)?;
                    if !seen_paths.insert(source.clone()) {
                        return Err(ToolCallError(format!(
                            "Patch contains more than one operation for {path}"
                        )));
                    }
                    let (target, display_path, move_from) = match move_path {
                        Some(move_path) => {
                            let target = crate::workspace_fs::authorize_workspace_path(
                                &move_path,
                                FileSystemAccess::Write,
                                &self.workspace,
                                &self.config,
                            )
                            .await?;
                            if target == source || !seen_paths.insert(target.clone()) {
                                return Err(ToolCallError(format!(
                                    "Patch move destination must be distinct: {move_path}"
                                )));
                            }
                            (target, move_path, Some(source.clone()))
                        }
                        None => (source.clone(), path, None),
                    };
                    changes.push(PlannedPatchChange {
                        path: target,
                        content,
                        delete: false,
                        display_path,
                        move_from,
                    });
                }
                PatchOperation::Delete { path } => {
                    let resolved = crate::workspace_fs::authorize_workspace_path(
                        &path,
                        FileSystemAccess::Write,
                        &self.workspace,
                        &self.config,
                    )
                    .await?;
                    let metadata = fs::metadata(&resolved)
                        .await
                        .map_err(|e| ToolCallError(format!("Cannot delete {path}: {e}")))?;
                    if metadata.is_dir() {
                        return Err(ToolCallError(format!(
                            "Cannot delete {path}: path is a directory"
                        )));
                    }
                    if !seen_paths.insert(resolved.clone()) {
                        return Err(ToolCallError(format!(
                            "Patch contains more than one operation for {path}"
                        )));
                    }
                    changes.push(PlannedPatchChange {
                        path: resolved,
                        content: String::new(),
                        delete: true,
                        display_path: path,
                        move_from: None,
                    });
                }
            }
        }

        let mut changed_paths = Vec::new();
        for change in changes {
            if change.delete {
                fs::remove_file(&change.path).await.map_err(|e| {
                    ToolCallError(format!("Cannot delete {}: {e}", change.display_path))
                })?;
            } else {
                if let Some(parent) = change.path.parent() {
                    fs::create_dir_all(parent).await.map_err(|e| {
                        ToolCallError(format!("Cannot create parent directory: {e}"))
                    })?;
                }
                atomic_write(&change.path, change.content.as_bytes()).await?;
                if let Some(source) = change.move_from {
                    fs::remove_file(&source).await.map_err(|e| {
                        ToolCallError(format!(
                            "Cannot remove moved source {}: {e}",
                            source.display()
                        ))
                    })?;
                }
            }
            changed_paths.push(change.display_path);
        }
        Ok(format!(
            "Applied patch to {} file{}: {}",
            changed_paths.len(),
            if changed_paths.len() == 1 { "" } else { "s" },
            changed_paths.join(", ")
        ))
    }
}

fn parse_apply_patch(input: &str) -> Result<Vec<PatchOperation>, ToolCallError> {
    let lines = input.trim().lines().collect::<Vec<_>>();
    if lines.first().map(|line| line.trim()) != Some("*** Begin Patch")
        || lines.last().map(|line| line.trim()) != Some("*** End Patch")
    {
        return Err(ToolCallError(
            "Patch must start with *** Begin Patch and end with *** End Patch".into(),
        ));
    }
    let mut operations = Vec::new();
    let mut index = 1;
    while index + 1 < lines.len() {
        let header = lines[index].trim();
        if let Some(environment_id) = header.strip_prefix("*** Environment ID:") {
            if environment_id.trim().is_empty() {
                return Err(ToolCallError(
                    "Patch environment ID must not be empty".into(),
                ));
            }
            return Err(ToolCallError(
                "Patch environment selection is unavailable in OpenAgent".into(),
            ));
        }
        let (kind, path) = if let Some(path) = header.strip_prefix("*** Add File: ") {
            ("add", path.trim())
        } else if let Some(path) = header.strip_prefix("*** Update File: ") {
            ("update", path.trim())
        } else if let Some(path) = header.strip_prefix("*** Delete File: ") {
            ("delete", path.trim())
        } else {
            return Err(ToolCallError(format!("Unknown patch header: {header}")));
        };
        if path.is_empty() {
            return Err(ToolCallError("Patch file path must not be empty".into()));
        }
        index += 1;
        let start = index;
        while index < lines.len() - 1
            && lines[index].trim() != "*** End Patch"
            && !is_patch_file_header(lines[index])
        {
            index += 1;
        }
        let body = &lines[start..index];
        if operations.iter().any(|operation| match operation {
            PatchOperation::Add { path: existing, .. }
            | PatchOperation::Update { path: existing, .. }
            | PatchOperation::Delete { path: existing } => existing == path,
        }) {
            return Err(ToolCallError(format!(
                "Patch contains more than one operation for {path}; combine updates into one operation"
            )));
        }
        match kind {
            "add" => {
                let mut added = Vec::with_capacity(body.len());
                for (body_line, line) in body.iter().enumerate() {
                    let Some(line) = line.strip_prefix('+') else {
                        return Err(ToolCallError(format!(
                            "Add File {path} line {} is not prefixed with +; blank lines must be written as +"
                            , body_line + 1
                        )));
                    };
                    added.push(line.to_string());
                }
                operations.push(PatchOperation::Add {
                    path: path.to_string(),
                    lines: added,
                });
            }
            "update" => {
                let mut hunks = Vec::new();
                let mut current: Option<PatchHunk> = None;
                let mut move_path = None;
                for (body_line, line) in body.iter().enumerate() {
                    if line.starts_with("@@") {
                        if let Some(hunk) = current.take() {
                            validate_patch_hunk(&hunk, path)?;
                            hunks.push(hunk);
                        }
                        let (context, old_start, old_count, new_count) =
                            parse_hunk_header(line, path)?;
                        current = Some(PatchHunk {
                            lines: Vec::new(),
                            context,
                            old_start,
                            old_count,
                            new_count,
                            end_of_file: false,
                        });
                    } else if hunks.is_empty() && current.is_none() && move_path.is_none() {
                        if let Some(destination) = line.trim().strip_prefix("*** Move to: ") {
                            let destination = destination.trim();
                            if destination.is_empty() {
                                return Err(ToolCallError(format!(
                                    "Update File {path} has an empty move destination"
                                )));
                            }
                            move_path = Some(destination.to_string());
                        } else if line.trim() == "*** End of File" {
                            return Err(ToolCallError(format!(
                                "Update File {path} has an end-of-file marker without a hunk"
                            )));
                        } else if line.starts_with([' ', '+', '-']) {
                            current = Some(PatchHunk {
                                lines: vec![line.to_string()],
                                context: None,
                                old_start: None,
                                old_count: None,
                                new_count: None,
                                end_of_file: false,
                            });
                        } else if line.is_empty() {
                            current = Some(PatchHunk {
                                lines: vec![" ".to_string()],
                                context: None,
                                old_start: None,
                                old_count: None,
                                new_count: None,
                                end_of_file: false,
                            });
                        } else if !line.starts_with("\\ No newline") {
                            return Err(ToolCallError(format!(
                                "Update File {path} line {} is malformed; every hunk line must start with a space, +, or -",
                                body_line + 1
                            )));
                        }
                    } else if line.trim() == "*** End of File" {
                        let Some(hunk) = current.as_mut() else {
                            return Err(ToolCallError(format!(
                                "Update File {path} has an end-of-file marker without a hunk"
                            )));
                        };
                        hunk.end_of_file = true;
                    } else if line.starts_with([' ', '+', '-']) {
                        current
                            .get_or_insert_with(|| PatchHunk {
                                lines: Vec::new(),
                                context: None,
                                old_start: None,
                                old_count: None,
                                new_count: None,
                                end_of_file: false,
                            })
                            .lines
                            .push(line.to_string());
                    } else if line.is_empty() {
                        current
                            .get_or_insert_with(|| PatchHunk {
                                lines: Vec::new(),
                                context: None,
                                old_start: None,
                                old_count: None,
                                new_count: None,
                                end_of_file: false,
                            })
                            .lines
                            .push(" ".to_string());
                    } else if !line.starts_with("\\ No newline") {
                        return Err(ToolCallError(format!(
                            "Update File {path} line {} is malformed; every hunk line must start with a space, +, or -",
                            body_line + 1
                        )));
                    }
                }
                if let Some(hunk) = current {
                    validate_patch_hunk(&hunk, path)?;
                    hunks.push(hunk);
                }
                if hunks.is_empty() {
                    return Err(ToolCallError(format!("Update File {path} has no hunks")));
                }
                operations.push(PatchOperation::Update {
                    path: path.to_string(),
                    move_path,
                    hunks,
                });
            }
            _ => {
                if !body.is_empty() {
                    return Err(ToolCallError(format!(
                        "Delete File {path} must not contain patch content"
                    )));
                }
                operations.push(PatchOperation::Delete {
                    path: path.to_string(),
                });
            }
        }
    }
    Ok(operations)
}

fn is_patch_file_header(line: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('+') || line.starts_with('-') {
        return false;
    }
    let line = line.trim();
    line.starts_with("*** Add File: ")
        || line.starts_with("*** Update File: ")
        || line.starts_with("*** Delete File: ")
}

fn parse_hunk_header(
    header: &str,
    path: &str,
) -> Result<(Option<String>, Option<usize>, Option<usize>, Option<usize>), ToolCallError> {
    if header == "@@" || header == "@@ @@" {
        return Ok((None, None, None, None));
    }
    let Some(body) = header.strip_prefix("@@ ") else {
        return Err(ToolCallError(format!(
            "Update File {path} has malformed hunk header {header}"
        )));
    };
    if let Some((ranges, _)) = body.split_once(" @@") {
        let mut ranges = ranges.split_whitespace();
        let old = ranges.next();
        let new = ranges.next();
        if ranges.next().is_none() && old.is_some() && new.is_some() {
            if let (Ok((old_start, old_count)), Ok((_, new_count))) = (
                parse_hunk_range(old.unwrap(), '-'),
                parse_hunk_range(new.unwrap(), '+'),
            ) {
                return Ok((None, Some(old_start), Some(old_count), Some(new_count)));
            }
        }
    }
    if body.is_empty() {
        return Err(ToolCallError(format!(
            "Update File {path} has malformed hunk header {header}"
        )));
    }
    Ok((Some(body.to_string()), None, None, None))
}

fn parse_hunk_range(value: &str, prefix: char) -> Result<(usize, usize), ToolCallError> {
    let Some(value) = value.strip_prefix(prefix) else {
        return Err(ToolCallError(format!("Malformed hunk range {value}")));
    };
    let mut parts = value.split(',');
    let start = parts
        .next()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| ToolCallError(format!("Malformed hunk range {prefix}{value}")))?;
    let count = match parts.next() {
        Some(value) if !value.is_empty() => value
            .parse::<usize>()
            .map_err(|_| ToolCallError(format!("Malformed hunk range {prefix}{value}")))?,
        Some(_) => {
            return Err(ToolCallError(format!(
                "Malformed hunk range {prefix}{value}"
            )));
        }
        None => 1,
    };
    if parts.next().is_some() {
        return Err(ToolCallError(format!(
            "Malformed hunk range {prefix}{value}"
        )));
    }
    Ok((start, count))
}

fn validate_patch_hunk(hunk: &PatchHunk, path: &str) -> Result<(), ToolCallError> {
    let old_count = hunk
        .lines
        .iter()
        .filter(|line| line.starts_with([' ', '-']))
        .count();
    let new_count = hunk
        .lines
        .iter()
        .filter(|line| line.starts_with([' ', '+']))
        .count();
    if hunk.old_count != Some(old_count) && hunk.old_count.is_some() {
        return Err(ToolCallError(format!(
            "Update File {path} hunk removes {} lines but its header declares {}",
            old_count,
            hunk.old_count.unwrap()
        )));
    }
    if hunk.new_count != Some(new_count) && hunk.new_count.is_some() {
        return Err(ToolCallError(format!(
            "Update File {path} hunk adds {} lines but its header declares {}",
            new_count,
            hunk.new_count.unwrap()
        )));
    }
    if hunk.lines.is_empty() {
        return Err(ToolCallError(format!(
            "Update File {path} contains an empty hunk"
        )));
    }
    Ok(())
}

fn apply_update_contents(
    original: &str,
    hunks: &[PatchHunk],
    path: &str,
) -> Result<String, ToolCallError> {
    let mut lines = original.split('\n').map(str::to_string).collect::<Vec<_>>();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let mut line_index = 0usize;
    let mut line_offset = 0isize;

    for hunk in hunks {
        if let Some(context) = &hunk.context {
            line_index =
                seek_patch_sequence(&lines, std::slice::from_ref(context), line_index, false)
                    .ok_or_else(|| {
                        ToolCallError(format!("Patch context did not match {path}: {context}"))
                    })?
                    + 1;
        }

        let mut old = Vec::new();
        let mut new = Vec::new();
        for line in &hunk.lines {
            let (prefix, text) = line.split_at(1);
            match prefix {
                " " => {
                    old.push(text.to_string());
                    new.push(text.to_string());
                }
                "-" => old.push(text.to_string()),
                "+" => new.push(text.to_string()),
                _ => unreachable!(),
            }
        }

        let expected_position = hunk
            .old_start
            .map(|start| (start.saturating_sub(1) as isize + line_offset).max(0) as usize);
        let position = if old.is_empty() {
            expected_position.unwrap_or_else(|| {
                if hunk.context.is_some() {
                    line_index
                } else {
                    lines.len()
                }
            })
        } else if let Some(expected) = expected_position {
            if lines
                .get(expected..expected.saturating_add(old.len()))
                .is_some_and(|window| window == old.as_slice())
            {
                expected
            } else {
                return Err(ToolCallError(format!(
                    "Patch context did not match {path} at expected line {}",
                    expected + 1
                )));
            }
        } else {
            let mut pattern = old.as_slice();
            let mut found = seek_patch_sequence(&lines, pattern, line_index, hunk.end_of_file);
            if found.is_none() && pattern.last().is_some_and(String::is_empty) {
                pattern = &pattern[..pattern.len() - 1];
                found = seek_patch_sequence(&lines, pattern, line_index, hunk.end_of_file);
            }
            found.ok_or_else(|| {
                ToolCallError(format!(
                    "Patch context did not match {path}:\n{}",
                    old.join("\n")
                ))
            })?
        };

        if position > lines.len() {
            return Err(ToolCallError(format!(
                "Patch insertion point is outside {path} at line {}",
                position + 1
            )));
        }
        lines.splice(position..position + old.len(), new.clone());
        line_index = position + new.len();
        if let (Some(old_count), Some(new_count)) = (hunk.old_count, hunk.new_count) {
            line_offset += new_count as isize - old_count as isize;
        }
    }

    if !lines.last().is_some_and(String::is_empty) {
        lines.push(String::new());
    }
    Ok(lines.join("\n"))
}

fn seek_patch_sequence(
    lines: &[String],
    pattern: &[String],
    start: usize,
    end_of_file: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start.min(lines.len()));
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let last = lines.len() - pattern.len();
    let mut candidates = Vec::new();
    if end_of_file {
        candidates.push(last);
    }
    for index in start.min(last)..=last {
        if !candidates.contains(&index) {
            candidates.push(index);
        }
    }

    for mode in 0..3 {
        for index in &candidates {
            let matches = pattern.iter().enumerate().all(|(offset, expected)| {
                let actual = &lines[*index + offset];
                match mode {
                    0 => actual == expected,
                    1 => actual.trim_end() == expected.trim_end(),
                    _ => actual.trim() == expected.trim(),
                }
            });
            if matches {
                return Some(*index);
            }
        }
    }
    None
}

fn apply_patch_hunk(
    lines: &mut Vec<String>,
    hunk: &[String],
    path: &str,
) -> Result<(), ToolCallError> {
    apply_patch_hunk_at(lines, hunk, path, None)
}

fn apply_patch_hunk_at(
    lines: &mut Vec<String>,
    hunk: &[String],
    path: &str,
    expected_position: Option<usize>,
) -> Result<(), ToolCallError> {
    let mut old = Vec::new();
    let mut new = Vec::new();
    for line in hunk {
        let (prefix, text) = line.split_at(1);
        match prefix {
            " " => {
                old.push(text.to_string());
                new.push(text.to_string());
            }
            "-" => old.push(text.to_string()),
            "+" => new.push(text.to_string()),
            _ => unreachable!(),
        }
    }
    let position = if old.is_empty() {
        expected_position.unwrap_or(lines.len())
    } else if let Some(expected) = expected_position {
        if lines
            .get(expected..expected.saturating_add(old.len()))
            .is_some_and(|window| window == old.as_slice())
        {
            expected
        } else {
            return Err(ToolCallError(format!(
                "Patch context did not match {path} at expected line {}",
                expected + 1
            )));
        }
    } else if let Some(position) = lines
        .windows(old.len())
        .position(|window| window == old.as_slice())
    {
        position
    } else {
        return Err(ToolCallError(format!("Patch context did not match {path}")));
    };
    if position > lines.len() {
        return Err(ToolCallError(format!(
            "Patch insertion point is outside {path} at line {}",
            position + 1
        )));
    }
    lines.splice(position..position + old.len(), new);
    Ok(())
}

// ─── view_image ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ViewImageArgs {
    pub path: String,
}

pub struct ViewImageTool {
    pub workspace: WorkspaceArc,
    pub config: Arc<Mutex<Config>>,
}

impl Tool for ViewImageTool {
    const NAME: &'static str = "view_image";
    type Error = ToolCallError;
    type Args = ViewImageArgs;
    type Output = ToolOutput;

    fn description(&self) -> String {
        "Load an image from a workspace path and return it as multimodal tool output. Supported formats are PNG, JPEG, GIF, and WebP.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": { "type": "string", "description": "Image path, relative to the current workspace." }
            },
            "required": ["path"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ViewImageArgs,
    ) -> Result<ToolOutput, ToolCallError> {
        const MAX_IMAGE_BYTES: u64 = 12 * 1024 * 1024;
        let path = crate::workspace_fs::authorize_workspace_path(
            &args.path,
            FileSystemAccess::Read,
            &self.workspace,
            &self.config,
        )
        .await?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|e| ToolCallError(format!("Cannot inspect {}: {e}", path.display())))?;
        if !metadata.is_file() {
            return Err(ToolCallError(format!("{} is not a file", path.display())));
        }
        if metadata.len() > MAX_IMAGE_BYTES {
            return Err(ToolCallError(format!(
                "Image is too large ({} bytes; maximum is {MAX_IMAGE_BYTES})",
                metadata.len()
            )));
        }
        let media_type = image_media_type(&path)?;
        let bytes = fs::read(&path)
            .await
            .map_err(|e| ToolCallError(format!("Cannot read {}: {e}", path.display())))?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(ToolOutput::one(ToolResultContent::image_base64(
            encoded,
            Some(media_type),
            None,
        )))
    }
}

fn image_media_type(path: &Path) -> Result<ImageMediaType, ToolCallError> {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Ok(ImageMediaType::PNG),
        Some("jpg") | Some("jpeg") => Ok(ImageMediaType::JPEG),
        Some("gif") => Ok(ImageMediaType::GIF),
        Some("webp") => Ok(ImageMediaType::WEBP),
        _ => Err(ToolCallError(
            "Unsupported image format; use PNG, JPEG, GIF, or WebP".into(),
        )),
    }
}

// ─── save_agent_memory ────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct SaveAgentMemoryArgs {
    pub scope: String,
    pub content: String,
}

pub struct SaveAgentMemoryTool {
    pub db_path: PathBuf,
    /// The resolved workspace path, used to map scope "project" → actual DB scope key.
    /// If None, "project" falls back to "global".
    pub workspace_path: Option<String>,
    pub embedding_model: crate::state::EmbeddingModel,
}

impl Tool for SaveAgentMemoryTool {
    const NAME: &'static str = "save_agent_memory";
    type Error = ToolCallError;
    type Args = SaveAgentMemoryArgs;
    type Output = String;

    fn description(&self) -> String {
        "Persist a new memory entry. Call once per distinct fact. Do NOT duplicate existing entries or contradict user-written memory.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        let scope_desc = if self.workspace_path.is_some() {
            "Memory scope: 'global' for user-wide facts (preferences, habits, skills that apply across all projects); 'project' for facts specific to the current workspace/project."
        } else {
            "Memory scope: use 'global' (no workspace is active, so 'project' also resolves to global)."
        };
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["global", "project"],
                    "description": scope_desc
                },
                "content": {
                    "type": "string",
                    "description": "A concise, self-contained memory statement (one fact per call)."
                }
            },
            "required": ["scope", "content"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: SaveAgentMemoryArgs,
    ) -> Result<String, ToolCallError> {
        let content = args.content;
        let normalized_content = normalize_agent_memory_content(&content);
        if normalized_content.is_empty() {
            return Err(ToolCallError("Memory content is empty".into()));
        }
        let scope = match args.scope.as_str() {
            "project" => self
                .workspace_path
                .clone()
                .unwrap_or_else(|| "global".to_string()),
            _ => "global".to_string(),
        };

        let model_opt = self.embedding_model.lock().await.clone();
        let content_for_embed = content.clone();
        let vector_blob: Option<Vec<u8>> = if let Some(model) = model_opt {
            tokio::task::spawn_blocking(move || {
                model
                    .embed(vec![content_for_embed.as_str()], None)
                    .ok()
                    .and_then(|v| v.into_iter().next())
                    .map(|e| e.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>())
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        let outcome = ConversationMemory::from_path(self.db_path.clone())
            .save_agent_memory_with_similarity_filter(scope, content, vector_blob, 0.94, None)
            .await
            .map_err(|e| ToolCallError(e.to_string()))?;

        Ok(match outcome {
            AgentMemorySaveOutcome::Saved { id } => format!("Memory saved (id: {id})"),
            AgentMemorySaveOutcome::DuplicateExact { id, scope } => {
                format!("Memory already exists (id: {id}, scope: {scope})")
            }
            AgentMemorySaveOutcome::MergedSimilar {
                id,
                scope,
                similarity,
            } => format!(
                "Memory skipped as too similar to existing memory (id: {id}, scope: {scope}, similarity: {similarity:.3})"
            ),
        })
    }
}

// ─── agent memory search ──────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct SearchAgentMemoryArgs {
    pub query: String,
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub struct SearchAgentMemoryTool {
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub workspace: WorkspaceArc,
    pub embedding_model: crate::state::EmbeddingModel,
}

impl Tool for SearchAgentMemoryTool {
    const NAME: &'static str = "search_agent_memory";
    type Error = ToolCallError;
    type Args = SearchAgentMemoryArgs;
    type Output = Vec<AgentMemoryEntry>;

    fn description(&self) -> String {
        "RAG search long-term agent memories. Use this to retrieve user-wide or project-specific memory before answering, planning, or updating memory.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": { "type": "string", "description": "Search query describing the memory needed." },
                "scopes": {
                    "type": "array",
                    "items": { "type": "string", "enum": ["global", "project", "all"] },
                    "description": "Memory scopes to search. Defaults to global and current project. 'all' searches every stored scope."
                },
                "limit": { "type": "integer", "description": "Maximum memories to return (default 5, max 20)." }
            },
            "required": ["query"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: SearchAgentMemoryArgs,
    ) -> Result<Vec<AgentMemoryEntry>, ToolCallError> {
        let query = args.query.trim().to_string();
        if query.is_empty() {
            return Err(ToolCallError("query is empty".into()));
        }

        let requested = args.scopes.unwrap_or_default();
        let search_all = requested.iter().any(|s| s == "all");
        let mut scopes = Vec::new();
        if !search_all {
            if requested.is_empty() || requested.iter().any(|s| s == "global") {
                scopes.push("global".to_string());
            }
            if requested.is_empty() || requested.iter().any(|s| s == "project") {
                if let Some(wp) = self.workspace.lock().await.clone() {
                    scopes.push(wp);
                }
            }
        }

        let limit = args.limit.unwrap_or(5).clamp(1, 20);
        let db_path = {
            let mem = self.conversation_memory.lock().await;
            mem.as_ref().map(|cm| cm.db_path.clone())
        };
        let Some(db_path) = db_path else {
            return Ok(Vec::new());
        };
        let cm = ConversationMemory::from_path(db_path);

        if search_all {
            scopes = cm
                .active_agent_memory_scopes()
                .await
                .map_err(|e| ToolCallError(e.to_string()))?;
        }

        let query_embedding: Option<Vec<f32>> = {
            let model_opt = self.embedding_model.lock().await.clone();
            if let Some(model) = model_opt {
                let q = query.clone();
                tokio::task::spawn_blocking(move || {
                    model
                        .embed(vec![q.as_str()], None)
                        .ok()
                        .and_then(|v| v.into_iter().next())
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            }
        };

        cm.hybrid_search_agent_memories(&query, query_embedding, scopes, limit)
            .await
            .map_err(|e| ToolCallError(e.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateAgentMemoryAction {
    Save,
    Update,
    Delete,
}

#[derive(Deserialize)]
pub struct UpdateAgentMemoryArgs {
    pub action: UpdateAgentMemoryAction,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

pub struct UpdateAgentMemoryTool {
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub workspace: WorkspaceArc,
    pub embedding_model: crate::state::EmbeddingModel,
}

impl Tool for UpdateAgentMemoryTool {
    const NAME: &'static str = "update_agent_memory";
    type Error = ToolCallError;
    type Args = UpdateAgentMemoryArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create, update, or delete structured long-term agent memory. Prefer search_agent_memory first to avoid duplicates. Use one concise independent fact per save/update.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": { "type": "string", "enum": ["save", "update", "delete"] },
                "id": { "type": "string", "description": "Required for update and delete." },
                "scope": { "type": "string", "enum": ["global", "project"], "description": "Required for save; optional for update." },
                "content": { "type": "string", "description": "Required for save and update." }
            },
            "required": ["action"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: UpdateAgentMemoryArgs,
    ) -> Result<String, ToolCallError> {
        match args.action {
            UpdateAgentMemoryAction::Save => {
                let scope = args.scope.unwrap_or_else(|| "global".to_string());
                let content = args
                    .content
                    .ok_or_else(|| ToolCallError("content is required for save".into()))?;
                let (db_path, workspace_path) = {
                    let mem = self.conversation_memory.lock().await;
                    let db_path = mem.as_ref().map(|cm| cm.db_path.clone()).ok_or_else(|| {
                        ToolCallError("Conversation memory is not initialised".into())
                    })?;
                    (db_path, self.workspace.lock().await.clone())
                };
                SaveAgentMemoryTool {
                    db_path,
                    workspace_path,
                    embedding_model: self.embedding_model.clone(),
                }
                .call(
                    &mut rig::tool::ToolContext::new(),
                    SaveAgentMemoryArgs { scope, content },
                )
                .await
            }
            UpdateAgentMemoryAction::Delete => {
                let id = args
                    .id
                    .ok_or_else(|| ToolCallError("id is required for delete".into()))?;
                let db_path = {
                    let mem = self.conversation_memory.lock().await;
                    mem.as_ref().map(|cm| cm.db_path.clone()).ok_or_else(|| {
                        ToolCallError("Conversation memory is not initialised".into())
                    })?
                };
                tokio::task::spawn_blocking(move || {
                    let conn =
                        Connection::open(&db_path).map_err(|e| ToolCallError(e.to_string()))?;
                    let changed = conn
                        .execute("DELETE FROM agent_memories WHERE id = ?1", params![id])
                        .map_err(|e| ToolCallError(e.to_string()))?;
                    Ok::<String, ToolCallError>(format!("Deleted {changed} memory record(s)"))
                })
                .await
                .map_err(|e| ToolCallError(e.to_string()))?
            }
            UpdateAgentMemoryAction::Update => {
                let id = args
                    .id
                    .ok_or_else(|| ToolCallError("id is required for update".into()))?;
                let content = args
                    .content
                    .ok_or_else(|| ToolCallError("content is required for update".into()))?;
                let normalized = normalize_agent_memory_content(&content);
                if normalized.is_empty() {
                    return Err(ToolCallError("Memory content is empty".into()));
                }
                let scope = args.scope.map(|s| match s.as_str() {
                    "project" => "project".to_string(),
                    _ => "global".to_string(),
                });
                let scope = match scope {
                    Some(s) if s == "project" => Some(
                        self.workspace
                            .lock()
                            .await
                            .clone()
                            .unwrap_or_else(|| "global".to_string()),
                    ),
                    other => other,
                };

                let model_opt = self.embedding_model.lock().await.clone();
                let content_for_embed = content.clone();
                let vector_blob: Option<Vec<u8>> = if let Some(model) = model_opt {
                    tokio::task::spawn_blocking(move || {
                        model
                            .embed(vec![content_for_embed.as_str()], None)
                            .ok()
                            .and_then(|v| v.into_iter().next())
                            .map(|e| e.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>())
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };

                let db_path = {
                    let mem = self.conversation_memory.lock().await;
                    mem.as_ref().map(|cm| cm.db_path.clone()).ok_or_else(|| {
                        ToolCallError("Conversation memory is not initialised".into())
                    })?
                };
                tokio::task::spawn_blocking(move || {
                    let conn = Connection::open(&db_path).map_err(|e| ToolCallError(e.to_string()))?;
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    let changed = if let Some(scope) = scope {
                        conn.execute(
                            "UPDATE agent_memories SET scope = ?1, content = ?2, vector = ?3, updated_at = ?4 WHERE id = ?5",
                            params![scope, content, vector_blob, ts, id],
                        )
                    } else {
                        conn.execute(
                            "UPDATE agent_memories SET content = ?1, vector = ?2, updated_at = ?3 WHERE id = ?4",
                            params![content, vector_blob, ts, id],
                        )
                    }
                    .map_err(|e| ToolCallError(e.to_string()))?;
                    Ok::<String, ToolCallError>(format!("Updated {changed} memory record(s)"))
                })
                .await
                .map_err(|e| ToolCallError(e.to_string()))?
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScheduleChatHookArgs {
    pub message: String,
    #[serde(default)]
    pub delay_minutes: Option<u64>,
    #[serde(default)]
    pub run_at: Option<String>,
    #[serde(default)]
    pub recurrence: Option<String>,
    #[serde(default)]
    pub interval_minutes: Option<u64>,
    #[serde(default)]
    pub time_of_day: Option<String>,
    #[serde(default)]
    pub weekdays: Option<Vec<String>>,
    #[serde(default)]
    pub conv_id: Option<String>,
    #[serde(default)]
    pub role_id: Option<String>,
}

pub struct ScheduleChatHookTool {
    pub runtime_handle: SharedRuntimeHandle,
}

#[derive(Clone)]
enum ChatHookSchedule {
    Once(Duration),
    Interval(Duration),
    Calendar {
        weekdays: Vec<chrono::Weekday>,
        time: chrono::NaiveTime,
    },
}

impl ChatHookSchedule {
    fn is_recurring(&self) -> bool {
        !matches!(self, ChatHookSchedule::Once(_))
    }

    fn next_delay(&self) -> Duration {
        match self {
            ChatHookSchedule::Once(delay) | ChatHookSchedule::Interval(delay) => *delay,
            ChatHookSchedule::Calendar { weekdays, time } => next_calendar_delay(weekdays, *time),
        }
    }
}

fn parse_run_at_delay(run_at: &str) -> Result<Duration, ToolCallError> {
    use chrono::{DateTime, Local, NaiveDateTime, TimeZone};

    let now = Local::now();
    let target: DateTime<Local> = if let Ok(dt) = DateTime::parse_from_rfc3339(run_at) {
        dt.with_timezone(&Local)
    } else if let Ok(ndt) = NaiveDateTime::parse_from_str(run_at, "%Y-%m-%d %H:%M:%S") {
        Local.from_local_datetime(&ndt).single().ok_or_else(|| {
            ToolCallError("run_at is ambiguous or invalid in local timezone".into())
        })?
    } else if let Ok(ndt) = NaiveDateTime::parse_from_str(run_at, "%Y-%m-%d %H:%M") {
        Local.from_local_datetime(&ndt).single().ok_or_else(|| {
            ToolCallError("run_at is ambiguous or invalid in local timezone".into())
        })?
    } else {
        return Err(ToolCallError(
            "run_at must be RFC3339 or 'YYYY-MM-DD HH:MM[:SS]'".into(),
        ));
    };

    let delta = target.signed_duration_since(now);
    Ok(delta.to_std().unwrap_or_else(|_| Duration::from_secs(0)))
}

fn parse_time_of_day(raw: &str) -> Result<chrono::NaiveTime, ToolCallError> {
    chrono::NaiveTime::parse_from_str(raw, "%H:%M:%S")
        .or_else(|_| chrono::NaiveTime::parse_from_str(raw, "%H:%M"))
        .map_err(|_| ToolCallError("time_of_day must be 'HH:MM' or 'HH:MM:SS'".into()))
}

fn parse_weekday(raw: &str) -> Result<chrono::Weekday, ToolCallError> {
    match raw.trim().to_lowercase().as_str() {
        "mon" | "monday" | "1" => Ok(chrono::Weekday::Mon),
        "tue" | "tues" | "tuesday" | "2" => Ok(chrono::Weekday::Tue),
        "wed" | "wednesday" | "3" => Ok(chrono::Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" | "4" => Ok(chrono::Weekday::Thu),
        "fri" | "friday" | "5" => Ok(chrono::Weekday::Fri),
        "sat" | "saturday" | "6" => Ok(chrono::Weekday::Sat),
        "sun" | "sunday" | "7" => Ok(chrono::Weekday::Sun),
        other => Err(ToolCallError(format!("Invalid weekday: {other}"))),
    }
}

fn next_calendar_delay(weekdays: &[chrono::Weekday], time: chrono::NaiveTime) -> Duration {
    use chrono::{Datelike, Local, TimeZone};

    let now = Local::now();
    let today = now.date_naive();
    for offset in 0..=14 {
        let date = today + chrono::Duration::days(offset);
        if !weekdays.contains(&date.weekday()) {
            continue;
        }
        let naive = date.and_time(time);
        let target = match Local.from_local_datetime(&naive) {
            chrono::LocalResult::Single(dt) => dt,
            chrono::LocalResult::Ambiguous(earliest, _) => earliest,
            chrono::LocalResult::None => continue,
        };
        if target > now {
            return target
                .signed_duration_since(now)
                .to_std()
                .unwrap_or_else(|_| Duration::from_secs(0));
        }
    }
    Duration::from_secs(24 * 60 * 60)
}

fn build_chat_hook_schedule(
    args: &ScheduleChatHookArgs,
) -> Result<(ChatHookSchedule, String), ToolCallError> {
    match args.recurrence.as_deref() {
        Some("interval_minutes") => {
            let minutes = args
                .interval_minutes
                .or(args.delay_minutes)
                .ok_or_else(|| ToolCallError("interval_minutes is required".into()))?;
            if minutes == 0 {
                return Err(ToolCallError(
                    "interval_minutes must be greater than 0".into(),
                ));
            }
            Ok((
                ChatHookSchedule::Interval(Duration::from_secs(minutes.saturating_mul(60))),
                format!("every {minutes} minute(s)"),
            ))
        }
        Some("daily") => {
            let raw_time = args.time_of_day.as_deref().ok_or_else(|| {
                ToolCallError("time_of_day is required for daily recurrence".into())
            })?;
            let time = parse_time_of_day(raw_time)?;
            Ok((
                ChatHookSchedule::Calendar {
                    weekdays: vec![
                        chrono::Weekday::Mon,
                        chrono::Weekday::Tue,
                        chrono::Weekday::Wed,
                        chrono::Weekday::Thu,
                        chrono::Weekday::Fri,
                        chrono::Weekday::Sat,
                        chrono::Weekday::Sun,
                    ],
                    time,
                },
                format!("daily at {raw_time}"),
            ))
        }
        Some("weekdays") => {
            let raw_time = args.time_of_day.as_deref().ok_or_else(|| {
                ToolCallError("time_of_day is required for weekdays recurrence".into())
            })?;
            let time = parse_time_of_day(raw_time)?;
            Ok((
                ChatHookSchedule::Calendar {
                    weekdays: vec![
                        chrono::Weekday::Mon,
                        chrono::Weekday::Tue,
                        chrono::Weekday::Wed,
                        chrono::Weekday::Thu,
                        chrono::Weekday::Fri,
                    ],
                    time,
                },
                format!("weekdays at {raw_time}"),
            ))
        }
        Some("weekly") => {
            let raw_time = args.time_of_day.as_deref().ok_or_else(|| {
                ToolCallError("time_of_day is required for weekly recurrence".into())
            })?;
            let raw_days = args.weekdays.as_ref().ok_or_else(|| {
                ToolCallError("weekdays is required for weekly recurrence".into())
            })?;
            let mut weekdays = Vec::new();
            for day in raw_days {
                let parsed = parse_weekday(day)?;
                if !weekdays.contains(&parsed) {
                    weekdays.push(parsed);
                }
            }
            if weekdays.is_empty() {
                return Err(ToolCallError("weekdays cannot be empty".into()));
            }
            let time = parse_time_of_day(raw_time)?;
            Ok((
                ChatHookSchedule::Calendar { weekdays, time },
                format!("weekly on {:?} at {raw_time}", raw_days),
            ))
        }
        Some(other) => Err(ToolCallError(format!(
            "Unsupported recurrence '{other}'. Use interval_minutes, daily, weekdays, or weekly"
        ))),
        None => {
            let delay = if let Some(minutes) = args.delay_minutes {
                Duration::from_secs(minutes.saturating_mul(60))
            } else if let Some(run_at) = args.run_at.as_deref() {
                parse_run_at_delay(run_at)?
            } else {
                return Err(ToolCallError(
                    "delay_minutes, run_at, or recurrence is required".into(),
                ));
            };
            Ok((
                ChatHookSchedule::Once(delay),
                format!("once in {} seconds", delay.as_secs()),
            ))
        }
    }
}

fn scheduled_chat_hooks_path() -> PathBuf {
    config::config_dir().join("scheduled_chat_hooks.json")
}

pub async fn persist_scheduled_chat_hooks(
    state: &crate::state::AppState,
) -> Result<(), ToolCallError> {
    let definitions = {
        let hooks = state.scheduled_chat_hooks.lock().await;
        let mut definitions = hooks
            .values()
            .map(|item| ScheduledChatHookDefinition {
                record: item.record.clone(),
                args: item.args.clone(),
            })
            .collect::<Vec<_>>();
        definitions.sort_by_key(|definition| definition.record.next_run_at);
        definitions
    };

    let path = scheduled_chat_hooks_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
    }
    let content = serde_json::to_vec_pretty(&definitions)
        .map_err(|e| ToolCallError(format!("Cannot serialize scheduled hooks: {e}")))?;
    atomic_write(&path, &content).await
}

async fn load_persisted_scheduled_chat_hooks(
) -> Result<Vec<ScheduledChatHookDefinition>, ToolCallError> {
    let path = scheduled_chat_hooks_path();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path)
        .await
        .map_err(|e| ToolCallError(format!("Cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&content)
        .map_err(|e| ToolCallError(format!("Cannot parse {}: {e}", path.display())))
}

fn spawn_scheduled_chat_hook(
    app: Arc<crate::state::OpenAgentRuntime>,
    hook_id: String,
    conv_id: Option<String>,
    role_id: Option<String>,
    message: String,
    schedule: ChatHookSchedule,
    recurring: bool,
    first_delay: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut next_delay = first_delay;
        loop {
            tokio::time::sleep(next_delay).await;
            match crate::commands::run_background_chat_hook(
                app.clone(),
                conv_id.clone(),
                role_id.clone(),
                message.clone(),
            )
            .await
            {
                Ok(result) => {
                    let state = app.state();
                    {
                        let mut hooks = state.scheduled_chat_hooks.lock().await;
                        if let Some(item) = hooks.get_mut(&hook_id) {
                            item.record
                                .triggered_conversations
                                .push(TriggeredChatConversation {
                                    conv_id: result.conv_id,
                                    title: result.title,
                                    triggered_at: result.triggered_at,
                                });
                        }
                    }
                    let _ = persist_scheduled_chat_hooks(state).await;
                }
                Err(err) => {
                    let _ = app.state().events.emit(
                        "scheduled-chat-hook-error",
                        serde_json::json!({
                            "hook_id": hook_id,
                            "error": err,
                        }),
                    );
                }
            }
            if !recurring {
                break;
            }
            next_delay = schedule.next_delay();
            {
                let state = app.state();
                {
                    let mut hooks = state.scheduled_chat_hooks.lock().await;
                    if let Some(item) = hooks.get_mut(&hook_id) {
                        item.record.next_run_at = unix_now_secs() + next_delay.as_secs() as i64;
                    }
                }
                let _ = persist_scheduled_chat_hooks(state).await;
            }
        }
        if !recurring {
            {
                let state = app.state();
                {
                    let mut hooks = state.scheduled_chat_hooks.lock().await;
                    hooks.remove(&hook_id);
                }
                let _ = persist_scheduled_chat_hooks(state).await;
            }
        }
    })
}

async fn register_scheduled_chat_hook(
    app: Arc<crate::state::OpenAgentRuntime>,
    mut args: ScheduleChatHookArgs,
    hook_id: Option<String>,
    created_at: Option<i64>,
    first_delay_override: Option<Duration>,
    triggered_conversations: Vec<TriggeredChatConversation>,
    persist: bool,
) -> Result<(String, String), ToolCallError> {
    let message = args.message.trim().to_string();
    if message.is_empty() {
        return Err(ToolCallError("message is empty".into()));
    }
    args.message = message.clone();

    let (schedule, schedule_desc) = build_chat_hook_schedule(&args)?;
    let hook_id = hook_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let conv_id = args.conv_id.clone().filter(|id| !id.trim().is_empty());
    args.conv_id = conv_id.clone();
    let role_id = args.role_id.clone().filter(|id| !id.trim().is_empty());
    if let Some(role_id) = role_id.as_deref() {
        let state = app.state();
        let db_path = {
            let memory = state.conversation_memory.lock().await;
            memory.as_ref().map(|value| value.db_path.clone())
        };
        let role_exists = if let Some(db_path) = db_path {
            crate::conversation_memory::ConversationMemory::from_path(db_path)
                .get_agent_role(role_id)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .is_some()
        } else {
            false
        };
        if !role_exists {
            return Err(ToolCallError(format!("Unknown role id: {role_id}")));
        }
    }
    args.role_id = role_id.clone();

    let recurring = schedule.is_recurring();
    let first_delay = first_delay_override.unwrap_or_else(|| schedule.next_delay());
    let created_at = created_at.unwrap_or_else(unix_now_secs);
    let record = ScheduledChatHookRecord {
        id: hook_id.clone(),
        message: message.clone(),
        conv_id: conv_id.clone(),
        role_id: role_id.clone(),
        schedule: schedule_desc.clone(),
        recurring,
        created_at,
        next_run_at: unix_now_secs() + first_delay.as_secs() as i64,
        triggered_conversations,
    };

    let handle = spawn_scheduled_chat_hook(
        app.clone(),
        hook_id.clone(),
        conv_id,
        role_id,
        message,
        schedule,
        recurring,
        first_delay,
    );
    let state = app.state();
    let replaced = {
        let mut hooks = state.scheduled_chat_hooks.lock().await;
        hooks.insert(
            hook_id.clone(),
            ScheduledChatHookState {
                record,
                args,
                handle,
            },
        )
    };
    if let Some(previous) = replaced {
        previous.handle.abort();
    }
    if persist {
        persist_scheduled_chat_hooks(&state).await?;
    }

    Ok((hook_id, schedule_desc))
}

pub async fn update_scheduled_chat_hook(
    app: Arc<crate::state::OpenAgentRuntime>,
    hook_id: String,
    args: ScheduleChatHookArgs,
) -> Result<String, ToolCallError> {
    let (created_at, triggered_conversations) = {
        let hooks = app.state().scheduled_chat_hooks.lock().await;
        let existing = hooks
            .get(&hook_id)
            .ok_or_else(|| ToolCallError(format!("Unknown scheduled chat hook: {hook_id}")))?;
        (
            existing.record.created_at,
            existing.record.triggered_conversations.clone(),
        )
    };
    let (_, schedule_desc) = register_scheduled_chat_hook(
        app,
        args,
        Some(hook_id),
        Some(created_at),
        None,
        triggered_conversations,
        true,
    )
    .await?;
    Ok(schedule_desc)
}

pub async fn restore_scheduled_chat_hooks(
    app: Arc<crate::state::OpenAgentRuntime>,
) -> Result<usize, ToolCallError> {
    let definitions = load_persisted_scheduled_chat_hooks().await?;
    let now = unix_now_secs();
    let mut restored = 0usize;

    for definition in definitions {
        let first_delay = if definition.record.next_run_at <= now {
            Duration::from_secs(0)
        } else {
            Duration::from_secs((definition.record.next_run_at - now) as u64)
        };
        let mut args = definition.args;
        args.conv_id = definition.record.conv_id.clone();
        if register_scheduled_chat_hook(
            app.clone(),
            args,
            Some(definition.record.id),
            Some(definition.record.created_at),
            Some(first_delay),
            definition.record.triggered_conversations,
            false,
        )
        .await
        .is_ok()
        {
            restored += 1;
        }
    }

    persist_scheduled_chat_hooks(app.state()).await?;

    Ok(restored)
}

impl Tool for ScheduleChatHookTool {
    const NAME: &'static str = "schedule_chat_hook";
    type Error = ToolCallError;
    type Args = ScheduleChatHookArgs;
    type Output = String;

    fn description(&self) -> String {
        "Schedule a user message that will later trigger the chat agent in the background. Supports one-shot schedules with delay_minutes/run_at and recurring schedules with recurrence=interval_minutes|daily|weekdays|weekly.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "message": { "type": "string", "description": "User message to send to the chat agent when the hook fires." },
                "delay_minutes": { "type": "integer", "description": "One-shot relative delay in minutes. Also accepted as the interval when recurrence='interval_minutes'." },
                "run_at": { "type": "string", "description": "One-shot concrete time, RFC3339 or local 'YYYY-MM-DD HH:MM[:SS]'." },
                "recurrence": { "type": "string", "enum": ["interval_minutes", "daily", "weekdays", "weekly"], "description": "Recurring schedule type. Omit for one-shot scheduling." },
                "interval_minutes": { "type": "integer", "description": "Repeat every N minutes when recurrence='interval_minutes'." },
                "time_of_day": { "type": "string", "description": "Local time 'HH:MM' or 'HH:MM:SS' for daily/weekdays/weekly recurrence." },
                "weekdays": { "type": "array", "items": { "type": "string" }, "description": "Days for recurrence='weekly'. Accepts mon/tue/.../sun, full names, or 1-7." },
                "conv_id": { "type": "string", "description": "Optional target conversation id. Omit to create a new conversation each time the hook fires." },
                "role_id": { "type": "string", "description": "Optional saved role id to bind to the scheduled conversation and inject into its system prompt." }
            },
            "required": ["message"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: ScheduleChatHookArgs,
    ) -> Result<String, ToolCallError> {
        let app = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("Runtime handle is not initialised yet".into()))?
            .clone();
        let (hook_id, schedule_desc) =
            register_scheduled_chat_hook(app, args, None, None, None, Vec::new(), true).await?;
        Ok(format!("Scheduled chat hook {hook_id}: {schedule_desc}"))
    }
}

// ─── render_mermaid ──────────────────────────────────────────────────────────
//
// Direct-render tool: the model supplies Mermaid source, the active webview
// validates it with the exact UI renderer, and this call waits for that
// structured result so the model can repair invalid diagrams in the same turn.
const MAX_MERMAID_SOURCE_BYTES: usize = 100_000;
const MERMAID_RENDER_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct RenderMermaidArgs {
    #[serde(default)]
    pub title: Option<String>,
    pub source: String,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct MermaidRenderRequestPayload {
    pub request_id: String,
    pub conv_id: String,
    pub title: Option<String>,
    pub source: String,
}

pub struct RenderMermaidTool {
    pub runtime_handle: SharedRuntimeHandle,
    pub interrupt_channels: InterruptChannels,
}

impl RenderMermaidTool {
    fn failure(code: &str, message: impl Into<String>) -> String {
        serde_json::json!({
            "ok": false,
            "status": "error",
            "error": {
                "code": code,
                "message": message.into()
            }
        })
        .to_string()
    }
}

impl Tool for RenderMermaidTool {
    const NAME: &'static str = "render_mermaid";
    type Error = ToolCallError;
    type Args = RenderMermaidArgs;
    type Output = String;

    fn description(&self) -> String {
        "Render a Mermaid diagram directly in the chat without creating a file. Pass the complete Mermaid source in `source`. The exact frontend Mermaid engine validates and displays it; the tool result reports success or a structured parse/render error with location details when available. If it fails, fix the source and call this tool again. Use this tool for Mermaid diagrams instead of emitting a fenced `mermaid` code block in the final response."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Optional short title shown above the diagram."
                },
                "source": {
                    "type": "string",
                    "description": "Complete Mermaid source, beginning with a supported declaration such as `flowchart TB` or `sequenceDiagram`."
                }
            },
            "required": ["source"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: RenderMermaidArgs,
    ) -> Result<String, ToolCallError> {
        let source = args.source.trim();
        if source.is_empty() {
            return Ok(Self::failure(
                "empty_source",
                "render_mermaid requires non-empty Mermaid source",
            ));
        }
        if args.source.len() > MAX_MERMAID_SOURCE_BYTES {
            return Ok(Self::failure(
                "source_too_large",
                format!(
                    "Mermaid source is {} bytes; the maximum is {} bytes",
                    args.source.len(),
                    MAX_MERMAID_SOURCE_BYTES
                ),
            ));
        }

        let runtime = match self.runtime_handle.get() {
            Some(runtime) => runtime,
            None => {
                return Ok(Self::failure(
                    "renderer_unavailable",
                    "The application renderer is not initialized",
                ))
            }
        };

        let conv_id = match ACTIVE_CONV_ID.try_with(Clone::clone) {
            Ok(conv_id) => conv_id,
            Err(_) => {
                return Ok(Self::failure(
                    "renderer_unavailable",
                    "The Mermaid renderer has no owning conversation",
                ))
            }
        };
        if let Some(result) = runtime
            .state()
            .frontend_tool_results
            .lock()
            .await
            .get_mut(&conv_id)
            .and_then(|results| results.pop_front())
        {
            return Ok(result);
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.interrupt_channels.lock().await.insert(
            request_id.clone(),
            PendingInterrupt {
                conv_id: conv_id.clone(),
                sender,
            },
        );

        let payload = MermaidRenderRequestPayload {
            request_id: request_id.clone(),
            conv_id,
            title: args.title,
            source: args.source,
        };
        if let Err(error) = runtime
            .state()
            .events
            .emit("chat-mermaid-render-request", &payload)
        {
            self.interrupt_channels.lock().await.remove(&request_id);
            return Ok(Self::failure(
                "renderer_unavailable",
                format!("Failed to contact the Mermaid renderer: {error}"),
            ));
        }

        match tokio::time::timeout(MERMAID_RENDER_TIMEOUT, receiver).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => {
                self.interrupt_channels.lock().await.remove(&request_id);
                Ok(Self::failure(
                    "renderer_disconnected",
                    "The Mermaid renderer disconnected before returning a result",
                ))
            }
            Err(_) => {
                self.interrupt_channels.lock().await.remove(&request_id);
                Ok(Self::failure(
                    "renderer_timeout",
                    "The Mermaid renderer did not respond within 20 seconds",
                ))
            }
        }
    }
}

#[cfg(test)]
mod render_mermaid_tests {
    use super::{RenderMermaidArgs, RenderMermaidTool, MAX_MERMAID_SOURCE_BYTES};

    #[test]
    fn args_require_source_and_reject_unknown_fields() {
        assert!(serde_json::from_str::<RenderMermaidArgs>(r#"{"source":"flowchart TB"}"#).is_ok());
        assert!(serde_json::from_str::<RenderMermaidArgs>(r#"{"title":"x"}"#).is_err());
        assert!(serde_json::from_str::<RenderMermaidArgs>(
            r#"{"source":"flowchart TB","path":"diagram.mmd"}"#
        )
        .is_err());
    }

    #[test]
    fn failures_are_structured_tool_results() {
        let failure = RenderMermaidTool::failure(
            "source_too_large",
            format!("maximum is {MAX_MERMAID_SOURCE_BYTES} bytes"),
        );
        let value: serde_json::Value = serde_json::from_str(&failure).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["status"], "error");
        assert_eq!(value["error"]["code"], "source_too_large");
    }
}

// ─── ask_user ─────────────────────────────────────────────────────────────────
//
// Interactive tool: agent surfaces a form and returns an interrupt envelope.
// The lifecycle persists the pending call and resumes it after the user answers.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AskUserField {
    Text {
        name: String,
        label: String,
        #[serde(default)]
        placeholder: Option<String>,
        #[serde(default)]
        default: Option<String>,
        #[serde(default)]
        required: Option<bool>,
    },
    Textarea {
        name: String,
        label: String,
        #[serde(default)]
        placeholder: Option<String>,
        #[serde(default)]
        default: Option<String>,
        #[serde(default)]
        required: Option<bool>,
    },
    Select {
        name: String,
        label: String,
        #[serde(deserialize_with = "deserialize_ask_user_options")]
        options: Vec<String>,
        #[serde(default)]
        default: Option<String>,
        #[serde(default)]
        required: Option<bool>,
    },
    Checkbox {
        name: String,
        label: String,
        #[serde(default)]
        default: Option<bool>,
    },
    CheckboxGroup {
        name: String,
        label: String,
        #[serde(deserialize_with = "deserialize_ask_user_options")]
        options: Vec<String>,
        #[serde(default)]
        default: Option<Vec<String>>,
    },
    Date {
        name: String,
        label: String,
        #[serde(default)]
        default: Option<String>,
        #[serde(default)]
        required: Option<bool>,
    },
    Confirm {
        name: String,
        label: String,
        #[serde(default)]
        default: Option<bool>,
    },
}

/// Accept the string arrays documented in the tool schema, plus the common
/// `{ label, value }` and `{ text }` shapes emitted by some OpenAI-compatible
/// providers.
///
/// We keep the public representation as `Vec<String>` so the frontend and
/// persisted interrupt payloads remain unchanged.
fn deserialize_ask_user_options<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;

    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| match value {
            serde_json::Value::String(value) => Ok(value),
            serde_json::Value::Object(object) => object
                .get("value")
                .or_else(|| object.get("label"))
                .or_else(|| object.get("text"))
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    <D::Error as serde::de::Error>::custom(format!(
                        "ask_user options[{index}] must be a string or an object with a string 'value', 'label', or 'text'"
                    ))
                }),
            _ => Err(<D::Error as serde::de::Error>::custom(format!(
                "ask_user options[{index}] must be a string or an object with a string 'value', 'label', or 'text'"
            ))),
        })
        .collect()
}

#[derive(Deserialize)]
pub struct AskUserArgs {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub fields: Vec<AskUserField>,
    #[serde(default)]
    pub submit_label: Option<String>,
    #[serde(default)]
    pub cancel_label: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct AskUserRequestPayload {
    pub request_id: String,
    pub conv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub fields: Vec<AskUserField>,
    pub submit_label: Option<String>,
    pub cancel_label: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct AskUserInterruptEnvelope {
    #[serde(rename = "__openagent_interrupt")]
    pub marker: bool,
    pub kind: String,
    pub request: AskUserRequestPayload,
}

pub struct AskUserTool {
    pub runtime_handle: SharedRuntimeHandle,
    #[allow(dead_code)]
    pub interrupt_channels: InterruptChannels,
}

impl Tool for AskUserTool {
    const NAME: &'static str = "ask_user";
    type Error = ToolCallError;
    type Args = AskUserArgs;
    type Output = String;

    fn description(&self) -> String {
        "Ask the user for input via an interactive form. PROACTIVELY use this whenever the request is ambiguous, has multiple reasonable interpretations, needs a key technical decision, requires missing parameters, or is about to perform an irreversible/high-cost action. Asking up-front is almost always cheaper than guessing wrong and redoing work. Prefer structured field types (`select`, `confirm`, `checkbox_group`, `date`) over free-form `text` so the user can click instead of typing. Group related questions into one form — don't drip-feed one question at a time. Skip this tool only when the answer is obvious, derivable from code/context, or has exactly one reasonable path. Returns JSON: {\"cancelled\":true} if dismissed, otherwise {\"values\":{<field_name>:<value>}}. Blocks until the user responds — do not poll. Field `type`s: 'text' | 'textarea' | 'select' | 'checkbox' | 'checkbox_group' | 'date' | 'confirm'."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "title": { "type": "string", "description": "Short heading shown above the form." },
                "description": { "type": "string", "description": "Optional helper text explaining what you need." },
                "submit_label": { "type": "string", "description": "Label for the submit button (default: 'Submit')." },
                "cancel_label": { "type": "string", "description": "Label for the cancel button (default: 'Cancel')." },
                "fields": {
                    "type": "array",
                    "description": "Form fields. Each field uses a `type` from the enum. For select and checkbox_group, `options` MUST be an array of plain strings, e.g. [\"Option A\", \"Option B\"]. Do not use {label, value} objects. Defaults are intentionally omitted because their string, boolean, and string-array union is not portable across provider tool schemas.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["type", "name", "label"],
                        "properties": {
                            "type": { "type": "string", "enum": ["text", "textarea", "select", "checkbox", "checkbox_group", "date", "confirm"] },
                            "name": { "type": "string" },
                            "label": { "type": "string" },
                            "placeholder": { "type": "string" },
                            "options": { "type": "array", "items": { "type": "string" }, "description": "Required for select and checkbox_group. Use plain strings only." },
                            "required": { "type": "boolean" }
                        }
                    }
                }
            },
            "required": ["fields"]
        })
    }
    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: AskUserArgs,
    ) -> Result<String, ToolCallError> {
        let runtime = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("OpenAgent runtime is not initialised yet".into()))?;

        if args.fields.is_empty() {
            return Err(ToolCallError(
                "ask_user requires at least one field; nothing to render".into(),
            ));
        }

        let payload = AskUserRequestPayload {
            request_id: uuid::Uuid::new_v4().to_string(),
            conv_id: ACTIVE_CONV_ID.try_with(|c| c.clone()).ok(),
            kind: Some("ask_user".to_string()),
            title: args.title,
            description: args.description,
            fields: args.fields,
            submit_label: args.submit_label,
            cancel_label: args.cancel_label,
        };

        if let Err(e) = runtime
            .state()
            .events
            .emit("chat-user-input-request", &payload)
        {
            return Err(ToolCallError(format!(
                "Failed to emit user-input-request event: {}",
                e
            )));
        }

        serde_json::to_string(&AskUserInterruptEnvelope {
            marker: true,
            kind: "ask_user".to_string(),
            request: payload,
        })
        .map_err(|e| ToolCallError(e.to_string()))
    }
}

#[cfg(test)]
mod ask_user_tests {
    use super::{AskUserArgs, AskUserField};

    #[test]
    fn ask_user_select_accepts_plain_string_options() {
        let args: AskUserArgs = serde_json::from_str(
            r#"{"fields":[{"type":"select","name":"source","label":"Source","options":["GitHub","GitLab"]}]}"#,
        )
        .unwrap();

        assert!(matches!(
            args.fields.as_slice(),
            [AskUserField::Select { options, .. }] if options == &["GitHub", "GitLab"]
        ));
    }

    #[test]
    fn ask_user_select_accepts_label_value_options() {
        let args: AskUserArgs = serde_json::from_str(
            r#"{"fields":[{"type":"select","name":"source","label":"Source","options":[{"label":"GitHub","value":"github"},{"label":"GitLab"}]}]}"#,
        )
        .unwrap();

        assert!(matches!(
            args.fields.as_slice(),
            [AskUserField::Select { options, .. }] if options == &["github", "GitLab"]
        ));
    }

    #[test]
    fn ask_user_fields_accept_text_options_from_compatible_providers() {
        let args: AskUserArgs = serde_json::from_str(
            r#"{"fields":[{"type":"select","name":"source","label":"Source","options":[{"text":"GitHub"},{"text":"GitLab"}]},{"type":"checkbox_group","name":"features","label":"Features","options":[{"text":"Issues"},{"text":"Pull requests"}]}]}"#,
        )
        .unwrap();

        assert!(matches!(
            args.fields.as_slice(),
            [
                AskUserField::Select { options: sources, .. },
                AskUserField::CheckboxGroup { options: features, .. }
            ] if sources == &["GitHub", "GitLab"] && features == &["Issues", "Pull requests"]
        ));
    }

    #[test]
    fn ask_user_options_report_the_invalid_index() {
        let result = serde_json::from_str::<AskUserArgs>(
            r#"{"fields":[{"type":"select","name":"source","label":"Source","options":[{"label":true}]}]}"#,
        );
        let error = match result {
            Ok(_) => panic!("non-string option label should be rejected"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("options[0]"));
    }
}

async fn grep_native(args: &GrepArgs) -> Result<Vec<GrepMatch>, ToolCallError> {
    let search_path = PathBuf::from(&args.path);
    // Normalize the user's glob to forward-slash form so patterns like
    // `src/**/*.rs` match the same way on Windows and Unix.
    let glob_pat = args
        .glob
        .as_deref()
        .map(|g| g.replace('\\', "/"))
        .and_then(|g| Pattern::new(&g).ok());

    let mut results = Vec::new();

    for entry in WalkDir::new(&search_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
    {
        let file_path = entry.path();

        if let Some(ref pat) = glob_pat {
            // Match against the path relative to search_path (forward-slash form)
            // as well as the bare file name, so callers can use either style.
            let rel = file_path.strip_prefix(&search_path).unwrap_or(file_path);
            let rel_fwd = to_forward_slash(rel);
            let name = file_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !pat.matches(&rel_fwd) && !pat.matches(&name) {
                continue;
            }
        }

        if let Ok(content) = fs::read_to_string(file_path).await {
            for (i, line) in content.lines().enumerate() {
                if line.contains(args.pattern.as_str()) {
                    results.push(GrepMatch {
                        file: file_path.to_string_lossy().to_string(),
                        line: i + 1,
                        content: line.to_string(),
                    });
                    if results.len() >= 1000 {
                        return Ok(results);
                    }
                }
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod agent_tool_surface_tests {
    use super::{
        apply_patch_hunk, apply_update_contents, image_media_type, parse_apply_patch,
        PatchOperation,
    };
    use rig::message::ImageMediaType;

    #[test]
    fn parses_multi_file_apply_patch() {
        let operations = parse_apply_patch(
            "*** Begin Patch\n*** Add File: notes.txt\n+hello\n*** Update File: src/main.rs\n@@\n-old\n+new\n*** End Patch",
        )
        .expect("patch parses");
        assert!(matches!(operations[0], PatchOperation::Add { .. }));
        assert!(matches!(operations[1], PatchOperation::Update { .. }));
    }

    #[test]
    fn applies_exact_context_and_rejects_stale_context() {
        let mut lines = vec!["before".to_string(), "old".to_string(), "after".to_string()];
        apply_patch_hunk(
            &mut lines,
            &[
                " before".into(),
                "-old".into(),
                "+new".into(),
                " after".into(),
            ],
            "file.txt",
        )
        .expect("context applies");
        assert_eq!(lines, vec!["before", "new", "after"]);
        assert!(
            apply_patch_hunk(&mut lines, &["-missing".into(), "+x".into()], "file.txt").is_err()
        );
    }

    #[test]
    fn preserves_marked_blank_lines_in_added_files() {
        let operations = parse_apply_patch(
            "*** Begin Patch\n*** Add File: notes.txt\n+first\n+\n+last\n*** End Patch",
        )
        .expect("patch parses");
        let PatchOperation::Add { lines, .. } = &operations[0] else {
            panic!("expected add operation");
        };
        assert_eq!(lines, &["first", "", "last"]);
    }

    #[test]
    fn accepts_codex_blank_context_lines() {
        let operations = parse_apply_patch(
            "*** Begin Patch\n*** Update File: notes.txt\n # title\n\n+body\n*** End Patch",
        )
        .expect("Codex treats a bare blank update line as context");
        assert!(matches!(operations[0], PatchOperation::Update { .. }));
    }

    #[test]
    fn uses_standard_hunk_ranges_to_disambiguate_repeated_context() {
        let operations = parse_apply_patch(
            "*** Begin Patch\n*** Update File: notes.txt\n@@ -3,2 +3,2 @@\n same\n-old\n+new\n*** End Patch",
        )
        .expect("patch parses");
        let PatchOperation::Update { hunks, .. } = &operations[0] else {
            panic!("expected update operation");
        };
        let mut lines = vec![
            "same".to_string(),
            "old".to_string(),
            "same".to_string(),
            "old".to_string(),
        ];
        super::apply_patch_hunk_at(&mut lines, &hunks[0].lines, "notes.txt", Some(2))
            .expect("hunk applies at its declared line");
        assert_eq!(lines, ["same", "old", "same", "new"]);
    }

    #[test]
    fn rejects_duplicate_file_operations() {
        let error = parse_apply_patch(
            "*** Begin Patch\n*** Update File: notes.txt\n-old\n+new\n*** Update File: notes.txt\n-new\n+newer\n*** End Patch",
        )
        .expect_err("duplicate file operations must be rejected");
        assert!(error.to_string().contains("more than one operation"));
    }

    #[test]
    fn parses_codex_context_move_and_end_of_file_markers() {
        let operations = parse_apply_patch(
            "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n@@ function\n-old\n+new\n*** End of File\n*** End Patch",
        )
        .expect("Codex patch parses");
        let PatchOperation::Update {
            move_path, hunks, ..
        } = &operations[0]
        else {
            panic!("expected update operation");
        };
        assert_eq!(move_path.as_deref(), Some("new.txt"));
        assert_eq!(hunks[0].context.as_deref(), Some("function"));
        assert!(hunks[0].end_of_file);
    }

    #[test]
    fn applies_codex_context_hunks_with_fuzzy_whitespace_matching() {
        let original = "before\n  function  \nold\nafter\n";
        let operations = parse_apply_patch(
            "*** Begin Patch\n*** Update File: file.txt\n@@ function\n-old\n+new\n*** End Patch",
        )
        .expect("Codex patch parses");
        let PatchOperation::Update { hunks, .. } = &operations[0] else {
            panic!("expected update operation");
        };
        assert_eq!(
            apply_update_contents(original, hunks, "file.txt").unwrap(),
            "before\n  function  \nnew\nafter\n"
        );
    }

    #[test]
    fn image_format_is_explicit() {
        assert!(matches!(
            image_media_type(std::path::Path::new("x.PNG")),
            Ok(ImageMediaType::PNG)
        ));
        assert!(image_media_type(std::path::Path::new("x.bmp")).is_err());
    }
}
