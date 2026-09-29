use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;

pub type GraphRuns = Arc<Mutex<HashMap<String, Arc<GraphRunSession>>>>;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GraphProgressUpdate {
    pub cursor: usize,
    pub kind: String,
    pub status: RunStatus,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub node_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<GraphNodeState>,
}

#[derive(Debug)]
pub struct GraphRunObservation {
    pub updates: Vec<GraphProgressUpdate>,
    pub next_cursor: usize,
    pub status: RunStatus,
    pub graph: GraphState,
    pub error: Option<String>,
}

#[derive(Debug)]
struct GraphRunProgress {
    updates: Vec<GraphProgressUpdate>,
    status: RunStatus,
    graph: GraphState,
    error: Option<String>,
}

#[derive(Debug)]
pub struct GraphRunSession {
    pub id: String,
    pub conv_id: String,
    pub started_at: i64,
    cancel_requested: AtomicBool,
    progress: Mutex<GraphRunProgress>,
}

impl GraphRunSession {
    pub fn new(id: String, conv_id: String, started_at: i64, graph: GraphState) -> Self {
        Self {
            id,
            conv_id,
            started_at,
            cancel_requested: AtomicBool::new(false),
            progress: Mutex::new(GraphRunProgress {
                updates: Vec::new(),
                status: RunStatus::Running,
                graph,
                error: None,
            }),
        }
    }

    pub async fn record_nodes_started(&self, graph: GraphState, node_ids: Vec<String>) {
        self.push_update("nodes_started", graph, node_ids, None)
            .await;
    }

    pub async fn record_node_finished(&self, graph: GraphState, node: GraphNodeState) {
        self.push_update("node_finished", graph, Vec::new(), Some(node))
            .await;
    }

    pub async fn finish(&self, graph: GraphState) {
        self.push_update("graph_finished", graph, Vec::new(), None)
            .await;
    }

    pub fn request_cancel(&self) {
        self.cancel_requested.store(true, Ordering::Release);
    }

    pub fn is_cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::Acquire)
    }

    pub async fn cancel(&self, graph: GraphState) {
        self.request_cancel();
        self.push_update("graph_cancelled", graph, Vec::new(), None)
            .await;
    }

    pub async fn fail(&self, error: String) {
        let mut progress = self.progress.lock().await;
        if progress.status == RunStatus::Cancelled {
            return;
        }
        progress.status = RunStatus::Failed;
        progress.error = Some(error);
        let cursor = progress.updates.len() + 1;
        progress.updates.push(GraphProgressUpdate {
            cursor,
            kind: "graph_failed".to_string(),
            status: RunStatus::Failed,
            node_ids: Vec::new(),
            node: None,
        });
    }

    async fn push_update(
        &self,
        kind: &str,
        graph: GraphState,
        node_ids: Vec<String>,
        node: Option<GraphNodeState>,
    ) {
        let mut progress = self.progress.lock().await;
        if progress.status == RunStatus::Cancelled {
            return;
        }
        let cursor = progress.updates.len() + 1;
        progress.status = graph.status;
        progress.graph = graph;
        let status = progress.status;
        progress.updates.push(GraphProgressUpdate {
            cursor,
            kind: kind.to_string(),
            status,
            node_ids,
            node,
        });
    }

    pub async fn observe(&self, from_cursor: usize) -> Result<GraphRunObservation, String> {
        let progress = self.progress.lock().await;
        if from_cursor > progress.updates.len() {
            return Err(format!(
                "from_cursor {from_cursor} is beyond the latest cursor {}",
                progress.updates.len()
            ));
        }
        Ok(GraphRunObservation {
            updates: progress.updates[from_cursor..].to_vec(),
            next_cursor: progress.updates.len(),
            status: progress.status,
            graph: progress.graph.clone(),
            error: progress.error.clone(),
        })
    }

    pub async fn is_terminal(&self) -> bool {
        self.progress.lock().await.status.is_terminal()
    }
}

pub fn build_goal_prompt(objective: &str, previous_output: Option<&str>) -> String {
    let mut prompt = format!(
        "You are running OpenAgent /goal mode.\n\nOriginal user goal:\n{objective}\n\n\
Persisted workflow requirements:\n\
1. Work toward the goal directly in the current workspace.\n\
2. The checkpoint Goal starts with this objective and an empty To-Do list. Call update_goal to create stable, concrete To-Dos before claiming completion, and keep their status current as you work.\n\
3. OpenAgent derives completion: the Goal completes only when the To-Do list is non-empty and every To-Do is completed. Use failed only for unrecoverable implementation failure, or blocked when user input/external state is required.\n\
4. End your assistant response with a concise summary of this single execution round: what changed, verification run, and remaining work if any.\n\
5. Do not create a todo graph file for /goal unless it is independently useful; the Goal and its To-Dos are persisted in the conversation checkpoint."
    );
    if let Some(output) = previous_output.filter(|value| !value.trim().is_empty()) {
        prompt.push_str("\n\nPrevious agent output from the prior goal round:\n");
        prompt.push_str(output);
        prompt.push_str("\n\nContinue from that state and make concrete progress.");
    }
    prompt
}

pub fn build_graph_planning_prompt(objective: &str) -> String {
    format!(
        "You are running OpenAgent /graph planning mode.\n\nOriginal user instruction:\n{objective}\n\n\
Create and execute an executable graph by calling create_goal_graph. The graph must include a nodes array. \
Each node should have id and task; depends_on is optional. Independent nodes may share the same dependency level. \
Graph status defaults to running; if you cannot create the graph in this turn, explain what is missing and the host will continue the planning context. \
Use update_goal_graph when execution discovers additional work or an obsolete not-yet-started node. \
Do not create a fallback, collector, or summarizer node solely to gather outputs: create_goal_graph starts the Graph in the background and graph_read returns its incremental node results. \
After create_goal_graph returns, call graph_read with the returned run id and cursor until the Graph reaches a terminal status, then summarize the execution briefly. Do not implement graph nodes directly in this planning turn."
    )
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Blocked,
    Cancelled,
}

impl RunStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "blocked" => Some(Self::Blocked),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Blocked | Self::Cancelled
        )
    }

    pub fn stops_graph(self) -> bool {
        matches!(
            self,
            Self::Failed | Self::Blocked | Self::Cancelled | Self::Running
        )
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GoalTodo {
    pub id: String,
    pub task: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GoalState {
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_node_id: Option<String>,
    #[serde(default)]
    pub todos: Vec<GoalTodo>,
    pub status: RunStatus,
    #[serde(default)]
    pub iteration: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<String>,
}

impl GoalState {
    pub fn new(objective: impl Into<String>) -> Self {
        Self {
            objective: objective.into(),
            graph_node_id: None,
            todos: Vec::new(),
            status: RunStatus::Running,
            iteration: 0,
            summary: None,
            terminal_reason: None,
        }
    }

    pub fn for_graph_node(objective: impl Into<String>, node_id: impl Into<String>) -> Self {
        let mut goal = Self::new(objective);
        goal.graph_node_id = Some(node_id.into());
        goal
    }

    pub fn reconcile_status(&mut self) {
        if matches!(
            self.status,
            RunStatus::Failed | RunStatus::Blocked | RunStatus::Cancelled
        ) {
            return;
        }
        self.status = if !self.todos.is_empty()
            && self
                .todos
                .iter()
                .all(|todo| todo.status == TodoStatus::Completed)
        {
            RunStatus::Completed
        } else {
            RunStatus::Running
        };
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GraphNodeState {
    pub id: String,
    pub task: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub status: RunStatus,
    #[serde(default)]
    pub started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_conv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GraphState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub objective: String,
    #[serde(default)]
    pub nodes: Vec<GraphNodeState>,
    pub status: RunStatus,
    #[serde(default)]
    pub iteration: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl GraphState {
    pub fn new(objective: impl Into<String>) -> Self {
        Self {
            run_id: None,
            objective: objective.into(),
            nodes: Vec::new(),
            status: RunStatus::Running,
            iteration: 0,
            summary: None,
        }
    }

    pub fn configure(&mut self, graph: &GraphConfig) {
        self.nodes = graph
            .nodes
            .iter()
            .map(|node| GraphNodeState {
                id: node.id.clone(),
                task: node.task.clone(),
                depends_on: node.depends_on.clone(),
                status: RunStatus::Running,
                started: false,
                child_conv_id: None,
                child_checkpoint_id: None,
                result: None,
            })
            .collect();
        self.status = RunStatus::Running;
    }

    pub fn reconcile_status(&mut self) {
        if self.status == RunStatus::Cancelled {
            return;
        }
        self.status = if self.nodes.is_empty() {
            RunStatus::Running
        } else if self
            .nodes
            .iter()
            .any(|node| node.status == RunStatus::Failed)
        {
            RunStatus::Failed
        } else if self
            .nodes
            .iter()
            .any(|node| node.status == RunStatus::Blocked)
        {
            RunStatus::Blocked
        } else if self
            .nodes
            .iter()
            .all(|node| node.status == RunStatus::Completed)
        {
            RunStatus::Completed
        } else {
            RunStatus::Running
        };
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "state", rename_all = "snake_case")]
pub enum FlowState {
    Goal(GoalState),
    Graph(GraphState),
    Plugin(PluginFlowState),
}

/// Display projection a package flow steps returns for the UI.
///
/// The Runtime carries this to the event stream and the conversation
/// checkpoint without interpreting it: the package owns the item vocabulary,
/// the status names, and the completion rule, and this is only what it chose to
/// show.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PluginFlowState {
    pub plugin_id: String,
    pub flow_id: String,
    pub title: String,
    pub status: String,
    #[serde(default)]
    pub items: Vec<PluginFlowItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PluginFlowItem {
    pub id: String,
    pub label: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl FlowState {
    pub fn status(&self) -> RunStatus {
        match self {
            Self::Goal(goal) => {
                let mut goal = goal.clone();
                goal.reconcile_status();
                goal.status
            }
            Self::Graph(graph) => {
                let mut graph = graph.clone();
                graph.reconcile_status();
                graph.status
            }
            // A package owns its own status vocabulary, so only the values the
            // coarse run status shares are recognized here. The package's own
            // string reaches the UI unchanged through the flow's serialized
            // state.
            Self::Plugin(plugin) => RunStatus::parse(&plugin.status).unwrap_or(RunStatus::Running),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphConfig {
    pub nodes: Vec<GraphNode>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphNode {
    pub id: String,
    pub task: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Parse a graph supplied by a tool call and report the offending JSON field.
///
/// Serde's default error for a `Vec` only says "expected a sequence", which is
/// unhelpful when a provider generated a large nested tool payload.
pub fn parse_graph_value(value: Value) -> Result<GraphConfig, String> {
    let graph = value
        .as_object()
        .ok_or_else(|| "graph must be an object".to_string())?;
    for field in graph.keys() {
        if field != "nodes" {
            return Err(format!("graph.{field} is not a supported field"));
        }
    }
    let nodes = graph
        .get("nodes")
        .ok_or_else(|| "graph.nodes is required".to_string())?;
    let nodes = nodes
        .as_array()
        .ok_or_else(|| format!("graph.nodes must be an array, got {}", json_type(nodes)))?;

    for (index, node) in nodes.iter().enumerate() {
        let node = node.as_object().ok_or_else(|| {
            format!(
                "graph.nodes[{index}] must be an object, got {}",
                json_type(node)
            )
        })?;
        for field in node.keys() {
            if !matches!(field.as_str(), "id" | "task" | "depends_on") {
                return Err(format!(
                    "graph.nodes[{index}].{field} is not a supported field"
                ));
            }
        }
        for field in ["id", "task"] {
            match node.get(field) {
                Some(Value::String(_)) => {}
                Some(value) => {
                    return Err(format!(
                        "graph.nodes[{index}].{field} must be a string, got {}",
                        json_type(value)
                    ));
                }
                None => return Err(format!("graph.nodes[{index}].{field} is required")),
            }
        }
        if let Some(depends_on) = node.get("depends_on") {
            let dependencies = depends_on.as_array().ok_or_else(|| {
                format!(
                    "graph.nodes[{index}].depends_on must be an array of strings, got {}",
                    json_type(depends_on)
                )
            })?;
            for (dependency_index, dependency) in dependencies.iter().enumerate() {
                if !dependency.is_string() {
                    return Err(format!(
                        "graph.nodes[{index}].depends_on[{dependency_index}] must be a string, got {}",
                        json_type(dependency)
                    ));
                }
            }
        }
    }

    serde_json::from_value(Value::Object(graph.clone()))
        .map_err(|error| format!("graph has invalid fields: {error}"))
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub fn parse_graph_config(graph_json: &str) -> Result<GraphConfig, String> {
    let value: Value = serde_json::from_str(graph_json)
        .map_err(|e| format!("Stored graph config is invalid JSON: {e}"))?;
    let graph =
        parse_graph_value(value).map_err(|e| format!("Stored graph config is invalid: {e}"))?;
    validate_graph(&graph)?;
    Ok(graph)
}

pub fn validate_graph(graph: &GraphConfig) -> Result<(), String> {
    if graph.nodes.is_empty() {
        return Err("Graph must contain at least one node".to_string());
    }

    let mut ids = HashSet::new();
    for node in &graph.nodes {
        let id = node.id.trim();
        if id.is_empty() {
            return Err("Graph node id must not be empty".to_string());
        }
        if id != node.id {
            return Err(format!(
                "Graph node id '{id}' must not have leading or trailing whitespace"
            ));
        }
        if !ids.insert(id.to_string()) {
            return Err(format!("Graph contains duplicate node id '{id}'"));
        }
        if node.task.trim().is_empty() {
            return Err(format!("Graph node '{id}' task must not be empty"));
        }
    }

    for node in &graph.nodes {
        let node_id = node.id.trim();
        let mut local_deps = HashSet::new();
        for dep in &node.depends_on {
            let dep_id = dep.trim();
            if dep_id.is_empty() {
                return Err(format!("Graph node '{node_id}' has an empty dependency"));
            }
            if dep_id != dep {
                return Err(format!(
                    "Graph node '{node_id}' dependency '{dep_id}' must not have leading or trailing whitespace"
                ));
            }
            if dep_id == node_id {
                return Err(format!("Graph node '{node_id}' cannot depend on itself"));
            }
            if !ids.contains(dep_id) {
                return Err(format!(
                    "Graph node '{node_id}' depends on missing node '{dep_id}'"
                ));
            }
            if !local_deps.insert(dep_id.to_string()) {
                return Err(format!(
                    "Graph node '{node_id}' repeats dependency '{dep_id}'"
                ));
            }
        }
    }

    graph_levels(graph).map(|_| ())
}

pub fn graph_levels(graph: &GraphConfig) -> Result<Vec<Vec<GraphNode>>, String> {
    let mut remaining = graph.nodes.clone();
    let mut completed = HashSet::new();
    let mut levels = Vec::new();

    while !remaining.is_empty() {
        let (ready, blocked): (Vec<_>, Vec<_>) = remaining
            .into_iter()
            .partition(|node| node.depends_on.iter().all(|dep| completed.contains(dep)));
        if ready.is_empty() {
            return Err("Graph has cyclic dependencies".to_string());
        }
        for node in &ready {
            completed.insert(node.id.clone());
        }
        levels.push(ready);
        remaining = blocked;
    }

    Ok(levels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(id: &str, depends_on: &[&str]) -> GraphNode {
        GraphNode {
            id: id.to_string(),
            task: format!("task {id}"),
            depends_on: depends_on.iter().map(|dep| dep.to_string()).collect(),
        }
    }

    #[test]
    fn goal_completion_requires_a_non_empty_completed_todo_list() {
        let mut goal = GoalState::new("ship checkpoint goals");

        goal.reconcile_status();
        assert_eq!(goal.status, RunStatus::Running);

        goal.todos.push(GoalTodo {
            id: "implement".into(),
            task: "Implement checkpoint state".into(),
            status: TodoStatus::Pending,
            result: None,
        });
        goal.reconcile_status();
        assert_eq!(goal.status, RunStatus::Running);

        goal.todos[0].status = TodoStatus::Completed;
        goal.todos[0].result = Some("cargo check passed".into());
        goal.reconcile_status();
        assert_eq!(goal.status, RunStatus::Completed);
    }

    #[test]
    fn terminal_goal_status_is_not_overwritten_by_todo_reconciliation() {
        let mut goal = GoalState::new("wait for user input");
        goal.status = RunStatus::Blocked;
        goal.terminal_reason = Some("needs approval".into());

        goal.reconcile_status();

        assert_eq!(goal.status, RunStatus::Blocked);
    }

    #[test]
    fn graph_status_is_derived_from_node_goal_results() {
        let config = GraphConfig {
            nodes: vec![node("a", &[]), node("b", &["a"])],
        };
        let mut graph = GraphState::new("execute graph");
        graph.configure(&config);
        graph.nodes[0].status = RunStatus::Completed;
        graph.reconcile_status();
        assert_eq!(graph.status, RunStatus::Running);

        graph.nodes[1].status = RunStatus::Completed;
        graph.reconcile_status();
        assert_eq!(graph.status, RunStatus::Completed);
    }

    #[tokio::test]
    async fn graph_run_observation_returns_only_updates_after_its_cursor() {
        let config = GraphConfig {
            nodes: vec![node("a", &[])],
        };
        let mut graph = GraphState::new("execute graph");
        graph.configure(&config);
        let session =
            GraphRunSession::new("run-1".to_string(), "conv-1".to_string(), 0, graph.clone());

        graph.nodes[0].started = true;
        session
            .record_nodes_started(graph.clone(), vec!["a".to_string()])
            .await;
        let first = session.observe(0).await.unwrap();
        assert_eq!(first.next_cursor, 1);
        assert_eq!(first.updates[0].kind, "nodes_started");

        graph.nodes[0].status = RunStatus::Completed;
        graph.nodes[0].result = Some("done".to_string());
        graph.reconcile_status();
        session
            .record_node_finished(graph.clone(), graph.nodes[0].clone())
            .await;
        session.finish(graph).await;

        let incremental = session.observe(first.next_cursor).await.unwrap();
        assert_eq!(incremental.next_cursor, 3);
        assert_eq!(incremental.updates.len(), 2);
        assert_eq!(incremental.updates[0].kind, "node_finished");
        assert_eq!(incremental.updates[1].kind, "graph_finished");
        assert_eq!(incremental.status, RunStatus::Completed);
    }

    #[tokio::test]
    async fn graph_cancellation_is_terminal_and_cannot_be_overwritten() {
        let config = GraphConfig {
            nodes: vec![node("a", &[])],
        };
        let mut graph = GraphState::new("execute graph");
        graph.run_id = Some("run-1".to_string());
        graph.configure(&config);
        graph.nodes[0].status = RunStatus::Cancelled;
        graph.status = RunStatus::Cancelled;
        let session =
            GraphRunSession::new("run-1".to_string(), "conv-1".to_string(), 0, graph.clone());

        session.cancel(graph.clone()).await;
        let mut completed = graph;
        completed.status = RunStatus::Completed;
        session.finish(completed).await;

        let observation = session.observe(0).await.unwrap();
        assert!(session.is_cancel_requested());
        assert_eq!(observation.status, RunStatus::Cancelled);
        assert_eq!(observation.updates.len(), 1);
        assert_eq!(observation.updates[0].kind, "graph_cancelled");
    }

    #[test]
    fn graph_reconciliation_preserves_cancelled_status() {
        let config = GraphConfig {
            nodes: vec![node("a", &[])],
        };
        let mut graph = GraphState::new("cancelled graph");
        graph.configure(&config);
        graph.status = RunStatus::Cancelled;

        graph.reconcile_status();

        assert_eq!(graph.status, RunStatus::Cancelled);
        assert!(RunStatus::parse("cancelled").unwrap().is_terminal());
    }

    #[test]
    fn flow_state_serializes_with_an_explicit_kind() {
        let encoded = serde_json::to_value(FlowState::Goal(GoalState::new("persist me"))).unwrap();

        assert_eq!(encoded["kind"], "goal");
        assert_eq!(encoded["state"]["objective"], "persist me");
        assert_eq!(encoded["state"]["status"], "running");
    }

    #[test]
    fn plugin_flow_status_falls_back_for_a_package_vocabulary() {
        let mut state = PluginFlowState {
            plugin_id: "goal".into(),
            flow_id: "goal".into(),
            title: "Objective".into(),
            status: "awaiting_review".into(),
            items: Vec::new(),
            summary: None,
        };

        assert_eq!(
            FlowState::Plugin(state.clone()).status(),
            RunStatus::Running
        );

        state.status = "completed".into();
        let flow = FlowState::Plugin(state);
        assert_eq!(flow.status(), RunStatus::Completed);
        assert!(flow.status().is_terminal());
        let encoded = serde_json::to_value(&flow).unwrap();
        assert_eq!(encoded["state"]["status"], "completed");
    }

    #[test]
    fn graph_levels_groups_independent_nodes() {
        let graph = GraphConfig {
            nodes: vec![node("a", &[]), node("b", &[]), node("c", &["a", "b"])],
        };

        let levels = graph_levels(&graph).unwrap();

        assert_eq!(
            levels
                .iter()
                .map(|level| level
                    .iter()
                    .map(|node| node.id.as_str())
                    .collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            vec![vec!["a", "b"], vec!["c"]]
        );
    }

    #[test]
    fn graph_nodes_default_to_unstarted_and_legacy_payloads_restore() {
        let config = GraphConfig {
            nodes: vec![node("a", &[])],
        };
        let mut graph = GraphState::new("execute graph");
        graph.configure(&config);
        assert!(!graph.nodes[0].started);

        let legacy = serde_json::json!({
            "objective": "legacy",
            "nodes": [{"id": "a", "task": "task a", "depends_on": [], "status": "running"}],
            "status": "running"
        });
        let restored: GraphState = serde_json::from_value(legacy).unwrap();
        assert!(!restored.nodes[0].started);
        assert_eq!(restored.run_id, None);
    }

    #[test]
    fn validate_graph_rejects_duplicate_ids() {
        let graph = GraphConfig {
            nodes: vec![node("a", &[]), node("a", &[])],
        };

        assert!(validate_graph(&graph)
            .unwrap_err()
            .contains("duplicate node id"));
    }

    #[test]
    fn validate_graph_rejects_missing_dependency() {
        let graph = GraphConfig {
            nodes: vec![node("a", &["missing"])],
        };

        assert!(validate_graph(&graph)
            .unwrap_err()
            .contains("depends on missing node"));
    }

    #[test]
    fn validate_graph_rejects_cycles() {
        let graph = GraphConfig {
            nodes: vec![node("a", &["b"]), node("b", &["a"])],
        };

        assert!(validate_graph(&graph).unwrap_err().contains("cyclic"));
    }

    #[test]
    fn parse_graph_value_names_the_nodes_field_when_an_object_is_supplied() {
        let error = parse_graph_value(json!({ "nodes": { "plan": {} } })).unwrap_err();
        assert_eq!(error, "graph.nodes must be an array, got object");
    }

    #[test]
    fn parse_graph_value_names_nested_invalid_fields() {
        let error = parse_graph_value(json!({
            "nodes": [{ "id": "plan", "task": "Plan", "depends_on": [1] }]
        }))
        .unwrap_err();
        assert_eq!(
            error,
            "graph.nodes[0].depends_on[0] must be a string, got number"
        );
    }
}
