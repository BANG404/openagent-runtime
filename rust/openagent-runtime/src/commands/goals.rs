use super::*;
use crate::cancellation::register_child_cancellation;

const MAX_AUTONOMOUS_ITERATIONS: u32 = 50;

#[derive(Serialize)]
struct GoalRunUpdatedEvent<'a> {
    conv_id: &'a str,
    kind: &'a str,
    status: String,
    flow: FlowState,
}

pub(crate) fn emit_goal_run_updated(state: &AppState, conv_id: &str, kind: &str, flow: FlowState) {
    // A package flow owns its own status vocabulary, so its raw label is what
    // the badge shows; the builtin flows keep their coarse run status.
    let status = match &flow {
        FlowState::Plugin(plugin) => plugin.status.clone(),
        _ => flow.status().as_str().to_string(),
    };
    state
        .events
        .emit(
            "goal-run-updated",
            GoalRunUpdatedEvent {
                conv_id,
                kind,
                status,
                flow,
            },
        )
        .ok();
}

pub(super) fn emit_goal_iteration_started(
    state: &AppState,
    conv_id: &str,
    kind: &str,
    iteration: u32,
    message: &str,
    user_message_id: &str,
    assistant_message_id: &str,
) {
    state
        .events
        .emit(
            "goal-loop-iteration-started",
            serde_json::json!({
                "conv_id": conv_id,
                "kind": kind,
                "iteration": iteration,
                "message": message,
                "msg_id": user_message_id,
                "asst_msg_id": assistant_message_id,
                "hidden_message": true
            }),
        )
        .ok();
}

pub(super) async fn start_goal_or_graph_loop(
    app: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    kind: String,
    objective: String,
    user_text: Option<String>,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    user_message_id: Option<String>,
    assistant_message_id: Option<String>,
) -> Result<(), String> {
    let Some(plugin) = crate::agent_plugins::builtin_plugin(&kind).filter(|plugin| {
        matches!(
            plugin.runtime,
            crate::agent_plugins::BuiltinPluginRuntime::Goal
                | crate::agent_plugins::BuiltinPluginRuntime::Graph
        )
    }) else {
        return Err(format!("Unknown builtin flow plugin: {kind}"));
    };
    let plugin_enabled = {
        let config = state.config.lock().await;
        crate::config::agent_plugin_enabled(&config, plugin.id)
    };
    if !plugin_enabled {
        return Err(format!("{kind} plugin is disabled"));
    }
    let initial_flow = if kind == "graph" {
        FlowState::Graph(GraphState::new(objective.clone()))
    } else {
        FlowState::Goal(GoalState::new(objective.clone()))
    };
    emit_goal_run_updated(state, &conv_id, &kind, initial_flow);

    if plugin.runtime == crate::agent_plugins::BuiltinPluginRuntime::Graph {
        run_graph_loop(
            app,
            state,
            conv_id,
            objective,
            user_text,
            parent_checkpoint_id,
            branch_id,
            attachment_paths,
            contexts,
            model_binding,
            user_message_id,
            assistant_message_id,
        )
        .await
    } else {
        run_goal_loop(
            app,
            state,
            conv_id,
            objective,
            user_text,
            parent_checkpoint_id,
            branch_id,
            attachment_paths,
            contexts,
            model_binding,
            user_message_id,
            assistant_message_id,
            None,
            None,
            true,
        )
        .await
    }
}

pub(super) async fn run_goal_loop(
    app: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    objective: String,
    user_text: Option<String>,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    user_message_id: Option<String>,
    assistant_message_id: Option<String>,
    initial_goal: Option<GoalState>,
    initial_prompt: Option<String>,
    initial_first: bool,
) -> Result<(), String> {
    let mut conv_id = conv_id;
    let mut prompt = initial_prompt
        .or(user_text)
        .unwrap_or_else(|| format!("/goal {objective}"));
    let mut parent_checkpoint_id = parent_checkpoint_id;
    let mut first = initial_first;
    let mut goal = initial_goal.unwrap_or_else(|| GoalState::new(objective));

    for iteration in 1..=MAX_AUTONOMOUS_ITERATIONS {
        goal.iteration = iteration;
        let assistant_msg_id =
            flow_iteration_assistant_message_id(first, assistant_message_id.as_deref());
        let user_msg_id = if first {
            user_message_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let display_user_msg = first.then(|| ChatMessageRecord {
            id: user_msg_id.clone(),
            conv_id: conv_id.clone(),
            checkpoint_id: None,
            role: "user".to_string(),
            content: prompt.clone(),
            items: None,
            aborted: false,
            timestamp: now_millis(),
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: Vec::new(),
            plugin_tags: Vec::new(),
        });
        if !first {
            emit_goal_iteration_started(
                state,
                &conv_id,
                "goal",
                iteration,
                &prompt,
                &user_msg_id,
                &assistant_msg_id,
            );
        }
        let outcome = send_chat_message_inner(
            app.clone(),
            state,
            conv_id.clone(),
            "goal",
            prompt.clone(),
            parent_checkpoint_id.clone(),
            branch_id.clone(),
            if first {
                attachment_paths.clone()
            } else {
                Vec::new()
            },
            if first { contexts.clone() } else { Vec::new() },
            model_binding.clone(),
            BackendChatMessagePersistence {
                user_msg: display_user_msg,
                assistant_msg_id: Some(assistant_msg_id),
            },
            Some(user_msg_id),
            Some(FlowState::Goal(goal.clone())),
            None,
        )
        .await?;

        conv_id = outcome.conv_id.clone();
        if let Some(current) = checkpoint_goal_state(state, &conv_id).await {
            goal = current;
        }
        emit_goal_run_updated(state, &conv_id, "goal", FlowState::Goal(goal.clone()));
        if outcome.was_cancelled || outcome.interrupted || outcome.stream_error.is_some() {
            break;
        }
        if goal.status.is_terminal() {
            break;
        }
        if iteration == MAX_AUTONOMOUS_ITERATIONS {
            tracing::warn!(
                conv_id,
                "goal remained running after the autonomous iteration limit"
            );
            break;
        }

        parent_checkpoint_id = latest_checkpoint_id(state, &conv_id).await;
        prompt = build_goal_continuation_prompt(&goal, &outcome.persisted_response);
        first = false;
    }
    Ok(())
}

pub(super) async fn continue_running_goal_after_chat(
    app: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    previous_output: String,
) -> Result<(), String> {
    let Some(goal) = checkpoint_goal_state(state, &conv_id).await else {
        return Ok(());
    };
    if goal.status.is_terminal() {
        return Ok(());
    }
    let prompt = build_goal_continuation_prompt(&goal, &previous_output);
    let parent_checkpoint_id = latest_checkpoint_id(state, &conv_id).await;
    run_goal_loop(
        app,
        state,
        conv_id,
        goal.objective.clone(),
        None,
        parent_checkpoint_id,
        None,
        Vec::new(),
        Vec::new(),
        None,
        None,
        None,
        Some(goal),
        Some(prompt),
        false,
    )
    .await
}

pub(super) async fn run_graph_loop(
    app: Arc<OpenAgentRuntime>,
    state: &AppState,
    conv_id: String,
    objective: String,
    user_text: Option<String>,
    parent_checkpoint_id: Option<String>,
    branch_id: Option<String>,
    attachment_paths: Vec<String>,
    contexts: Vec<UserMessageContext>,
    model_binding: Option<ChatModelBinding>,
    user_message_id: Option<String>,
    assistant_message_id: Option<String>,
) -> Result<(), String> {
    let mut conv_id = conv_id;
    let mut prompt = user_text.unwrap_or_else(|| format!("/graph {objective}"));
    let mut parent_checkpoint_id = parent_checkpoint_id;
    let mut first = true;
    let mut graph = GraphState::new(objective);

    for iteration in 1..=MAX_AUTONOMOUS_ITERATIONS {
        graph.iteration = iteration;
        let assistant_msg_id =
            flow_iteration_assistant_message_id(first, assistant_message_id.as_deref());
        let user_msg_id = if first {
            user_message_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let display_user_msg = first.then(|| ChatMessageRecord {
            id: user_msg_id.clone(),
            conv_id: conv_id.clone(),
            checkpoint_id: None,
            role: "user".to_string(),
            content: prompt.clone(),
            items: None,
            aborted: false,
            timestamp: now_millis(),
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: Vec::new(),
            plugin_tags: Vec::new(),
        });
        if !first {
            emit_goal_iteration_started(
                state,
                &conv_id,
                "graph",
                iteration,
                &prompt,
                &user_msg_id,
                &assistant_msg_id,
            );
        }
        let outcome = send_chat_message_inner(
            app.clone(),
            state,
            conv_id.clone(),
            "graph",
            prompt.clone(),
            parent_checkpoint_id.clone(),
            branch_id.clone(),
            if first {
                attachment_paths.clone()
            } else {
                Vec::new()
            },
            if first { contexts.clone() } else { Vec::new() },
            model_binding.clone(),
            BackendChatMessagePersistence {
                user_msg: display_user_msg,
                assistant_msg_id: Some(assistant_msg_id),
            },
            Some(user_msg_id),
            Some(FlowState::Graph(graph.clone())),
            None,
        )
        .await?;

        conv_id = outcome.conv_id.clone();
        if let Some(current) = checkpoint_graph_state(state, &conv_id).await {
            graph = current;
        }
        emit_goal_run_updated(&state, &conv_id, "graph", FlowState::Graph(graph.clone()));
        if outcome.was_cancelled || outcome.interrupted || outcome.stream_error.is_some() {
            break;
        }
        if !graph.nodes.is_empty() || graph.status.is_terminal() {
            break;
        }
        if iteration == MAX_AUTONOMOUS_ITERATIONS {
            tracing::warn!(
                conv_id,
                "graph planning remained running after the autonomous iteration limit"
            );
            break;
        }

        parent_checkpoint_id = latest_checkpoint_id(state, &conv_id).await;
        prompt = format!(
            "You are continuing OpenAgent /graph planning because the checkpoint Graph still has no executable nodes and remains running.\n\nOriginal user instruction:\n{}\n\nPrevious planning output:\n{}\n\nCall create_goal_graph with an executable dependency graph. Do not execute node work in this planning turn.",
            graph.objective, outcome.persisted_response
        );
        first = false;
    }
    Ok(())
}

pub(crate) async fn cancel_goal_graph_state(
    state: &AppState,
    conv_id: &str,
    run_id: &str,
) -> Result<GraphState, String> {
    let session = state
        .graph_runs
        .lock()
        .await
        .get(run_id)
        .filter(|session| session.conv_id == conv_id)
        .cloned();
    if let Some(session) = session.as_ref() {
        session.request_cancel();
    }

    let graph = {
        let mut snapshots = state.conversation_snapshots.lock().await;
        let snapshot = snapshots
            .get_mut(conv_id)
            .ok_or_else(|| "The active checkpoint is unavailable".to_string())?;
        let Some(FlowState::Graph(graph)) = snapshot.flow.as_mut() else {
            return Err("The active checkpoint does not contain a Graph".to_string());
        };
        if graph.run_id.as_deref() != Some(run_id) {
            return Err(format!("Graph run {run_id} is no longer active"));
        }
        if graph.status.is_terminal() {
            return Ok(graph.clone());
        }
        for node in &mut graph.nodes {
            if !node.status.is_terminal() {
                node.status = RunStatus::Cancelled;
            }
        }
        graph.status = RunStatus::Cancelled;
        graph.clone()
    };
    if let Some(session) = session {
        session.cancel(graph.clone()).await;
    }
    emit_goal_run_updated(state, conv_id, "graph", FlowState::Graph(graph.clone()));
    Ok(graph)
}

pub(crate) async fn cancel_active_goal_graph(
    state: &AppState,
    conv_id: &str,
) -> Result<Option<GraphState>, String> {
    let run_id = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .and_then(|snapshot| match snapshot.flow.as_ref() {
            Some(FlowState::Graph(graph)) if !graph.status.is_terminal() => graph.run_id.clone(),
            _ => None,
        });
    match run_id {
        Some(run_id) => cancel_goal_graph_state(state, conv_id, &run_id)
            .await
            .map(Some),
        None => Ok(None),
    }
}

async fn graph_run_should_stop(
    state: &AppState,
    conv_id: &str,
    graph_run: Option<&crate::goal::GraphRunSession>,
) -> bool {
    let Some(session) = graph_run else {
        return false;
    };
    if session.is_cancel_requested() {
        return true;
    }
    let remains_active = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .is_some_and(|snapshot| {
            matches!(
                snapshot.flow.as_ref(),
                Some(FlowState::Graph(graph))
                    if graph.run_id.as_deref() == Some(session.id.as_str())
            )
        });
    if !remains_active {
        session.request_cancel();
    }
    !remains_active
}

async fn drain_cancelled_graph_node_tasks<T: 'static>(handles: &mut tokio::task::JoinSet<T>) {
    while let Some(result) = handles.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error, "cancelled Graph node task failed while finishing");
        }
    }
}

pub(crate) async fn execute_goal_graph_from_tool(
    app: Arc<OpenAgentRuntime>,
    conv_id: String,
    graph_json: String,
    graph_run: Option<Arc<crate::goal::GraphRunSession>>,
) -> Result<String, String> {
    let state = app.state();
    let graph_config = parse_graph_config(&graph_json)?;
    let levels = graph_levels(&graph_config)?;
    let objective = checkpoint_graph_state(&state, &conv_id)
        .await
        .map(|graph| graph.objective)
        .unwrap_or_default();
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .unwrap_or_default();
    let model_binding: Option<ChatModelBinding> = None;
    for level in levels {
        if graph_run_should_stop(&state, &conv_id, graph_run.as_deref()).await {
            break;
        }
        let dependency_outputs = checkpoint_graph_state(&state, &conv_id)
            .await
            .map(|graph| {
                graph
                    .nodes
                    .into_iter()
                    .filter_map(|node| node.result.map(|result| (node.id, result)))
                    .collect::<std::collections::HashMap<_, _>>()
            })
            .unwrap_or_default();
        let mut runnable = Vec::new();
        {
            let graph = checkpoint_graph_state(&state, &conv_id)
                .await
                .ok_or_else(|| "Graph state disappeared from the active checkpoint".to_string())?;
            for node in level {
                let Some(current) = graph.nodes.iter().find(|current| current.id == node.id) else {
                    continue;
                };
                if current.started || current.status != RunStatus::Running {
                    continue;
                }
                if node.depends_on.iter().all(|dependency| {
                    graph.nodes.iter().any(|candidate| {
                        candidate.id == *dependency && candidate.status == RunStatus::Completed
                    })
                }) {
                    runnable.push(node);
                }
            }
        }
        if runnable.is_empty() {
            continue;
        }
        let graph = mark_graph_nodes_started(&state, &conv_id, &runnable).await?;
        if graph_run_should_stop(&state, &conv_id, graph_run.as_deref()).await {
            break;
        }
        if let Ok(writer) = crate::tools::ACTIVE_CHECKPOINT_WRITER.try_with(Clone::clone) {
            writer.persist_current_snapshot_and_select().await?;
        }
        emit_goal_run_updated(&state, &conv_id, "graph", FlowState::Graph(graph.clone()));
        if let Some(session) = graph_run.as_ref() {
            session
                .record_nodes_started(graph, runnable.iter().map(|node| node.id.clone()).collect())
                .await;
        }
        let mut handles = tokio::task::JoinSet::new();
        for node in runnable {
            let app_clone = app.clone();
            let model_binding = model_binding.clone();
            let objective = objective.clone();
            let graph_json = graph_json.clone();
            let workspace = workspace.clone();
            let parent_conv_id = conv_id.clone();
            let node_id = node.id.clone();
            let task = node.task.clone();
            let dependency_context = node
                .depends_on
                .iter()
                .filter_map(|id| {
                    dependency_outputs
                        .get(id)
                        .map(|output| format!("{id}:\n{output}"))
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            handles.spawn(async move {
                run_graph_node(
                    app_clone,
                    parent_conv_id,
                    workspace,
                    objective,
                    graph_json,
                    node_id,
                    task,
                    dependency_context,
                    model_binding,
                )
                .await
            });
        }

        let mut level_stops_graph = false;
        while let Some(result) = handles.join_next().await {
            if graph_run_should_stop(&state, &conv_id, graph_run.as_deref()).await {
                // Each child owns its cancelled checkpoint and terminal event.
                // Dropping or aborting the JoinSet would leave durable child
                // conversations stuck in their running state.
                drain_cancelled_graph_node_tasks(&mut handles).await;
                break;
            }
            let result = result.map_err(|error| error.to_string())??;
            update_graph_node_state(&state, &conv_id, &result).await?;
            if let Some(graph) = checkpoint_graph_state(&state, &conv_id).await {
                if let Ok(writer) = crate::tools::ACTIVE_CHECKPOINT_WRITER.try_with(Clone::clone) {
                    writer.persist_current_snapshot_and_select().await?;
                }
                if let Some(session) = graph_run.as_ref() {
                    if let Some(node) = graph
                        .nodes
                        .iter()
                        .find(|node| node.id == result.node_id)
                        .cloned()
                    {
                        session.record_node_finished(graph.clone(), node).await;
                    }
                }
                emit_goal_run_updated(&state, &conv_id, "graph", FlowState::Graph(graph));
            }
            if result.status.stops_graph() {
                level_stops_graph = true;
            }
        }
        if graph_run_should_stop(&state, &conv_id, graph_run.as_deref()).await {
            break;
        }
        let graph = checkpoint_graph_state(&state, &conv_id)
            .await
            .ok_or_else(|| "Graph state disappeared from the active checkpoint".to_string())?;
        if let Ok(writer) = crate::tools::ACTIVE_CHECKPOINT_WRITER.try_with(Clone::clone) {
            writer.persist_current_snapshot_and_select().await?;
        }
        emit_goal_run_updated(&state, &conv_id, "graph", FlowState::Graph(graph.clone()));
        if level_stops_graph {
            if let Some(session) = graph_run.as_ref() {
                session.finish(graph.clone()).await;
            }
            return Ok(graph_tool_result(&conv_id, &graph));
        }
    }

    let graph = checkpoint_graph_state(&state, &conv_id)
        .await
        .ok_or_else(|| "Graph state disappeared from the active checkpoint".to_string())?;
    if let Ok(writer) = crate::tools::ACTIVE_CHECKPOINT_WRITER.try_with(Clone::clone) {
        writer.persist_current_snapshot_and_select().await?;
    }
    emit_goal_run_updated(&state, &conv_id, "graph", FlowState::Graph(graph.clone()));
    if let Some(session) = graph_run.as_ref() {
        session.finish(graph.clone()).await;
    }
    Ok(graph_tool_result(&conv_id, &graph))
}

async fn mark_graph_nodes_started(
    state: &AppState,
    conv_id: &str,
    nodes: &[crate::goal::GraphNode],
) -> Result<GraphState, String> {
    let mut snapshots = state.conversation_snapshots.lock().await;
    let snapshot = snapshots
        .get_mut(conv_id)
        .ok_or_else(|| "The parent Graph checkpoint is unavailable".to_string())?;
    let Some(FlowState::Graph(graph)) = snapshot.flow.as_mut() else {
        return Err("The parent checkpoint does not contain a Graph".to_string());
    };
    if graph.status == RunStatus::Cancelled {
        return Ok(graph.clone());
    }
    for node in nodes {
        if let Some(current) = graph.nodes.iter_mut().find(|current| current.id == node.id) {
            current.started = true;
        }
    }
    Ok(graph.clone())
}

struct GraphNodeResult {
    node_id: String,
    output: String,
    status: RunStatus,
    child_conv_id: String,
    child_checkpoint_id: Option<String>,
}

async fn run_graph_node(
    app: Arc<OpenAgentRuntime>,
    parent_conv_id: String,
    workspace: String,
    objective: String,
    graph_json: String,
    node_id: String,
    task: String,
    dependency_context: String,
    model_binding: Option<ChatModelBinding>,
) -> Result<GraphNodeResult, String> {
    let app_for_state = app.clone();
    let state = app_for_state.state();
    let mut conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    let mut goal = GoalState::for_graph_node(task.clone(), node_id.clone());
    let dependency_section = if dependency_context.trim().is_empty() {
        "This node has no dependency results.".to_string()
    } else {
        format!("Completed dependency results:\n{dependency_context}")
    };
    let mut prompt = format!(
        "You are executing one node from an OpenAgent /graph run.\n\nOriginal user instruction:\n{objective}\n\nFull graph config:\n{graph_json}\n\nCurrent node id: {node_id}\nCurrent node objective:\n{task}\n\n{dependency_section}\n\n\
The checkpoint Goal starts with this node objective and an empty To-Do list. Call update_goal to create stable To-Dos before claiming completion, keep each To-Do current, and execute only this node. OpenAgent completes the node only when the To-Do list is non-empty and every To-Do is completed. Use failed for unrecoverable failure or blocked when user input/external state is required."
    );
    {
        let memory = state.conversation_memory.lock().await;
        if let Some(memory) = memory.as_ref() {
            memory
                .create_conversation(ConversationMeta {
                    id: conv_id.clone(),
                    title: format!("Graph node {node_id}"),
                    workspace: workspace.clone(),
                    created_at: now,
                    updated_at: now,
                    pinned: false,
                    is_last_active: false,
                    parent_conv_id: Some(parent_conv_id.clone()),
                    compacted_from_conv_id: None,
                    flow_kind: Some("graph-node".to_string()),
                    flow_status: Some("running".to_string()),
                    role_id: None,
                })
                .await
                .map_err(|error| error.to_string())?;
            memory
                .create_branch(BranchMeta {
                    id: branch_id.clone(),
                    conv_id: conv_id.clone(),
                    parent_branch_id: None,
                    forked_from_checkpoint_id: None,
                    forked_from_message_id: None,
                    head_checkpoint_id: None,
                    created_at: now,
                    updated_at: now,
                })
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    let child_cancellation =
        register_child_cancellation(&state.cancel_flags, Some(&parent_conv_id), &conv_id).await;
    let mut parent_checkpoint_id = None;
    let mut final_output = String::new();

    for iteration in 1..=MAX_AUTONOMOUS_ITERATIONS {
        goal.iteration = iteration;
        let user_msg_id = uuid::Uuid::new_v4().to_string();
        let assistant_msg_id = uuid::Uuid::new_v4().to_string();
        let hidden_user_msg = ChatMessageRecord {
            id: user_msg_id.clone(),
            conv_id: conv_id.clone(),
            checkpoint_id: None,
            role: "user".to_string(),
            content: prompt.clone(),
            items: None,
            aborted: false,
            timestamp: 0,
            first_token_at: None,
            completed_at: None,
            system_prompt: None,
            tools: None,
            tags: Vec::new(),
            plugin_tags: Vec::new(),
        };
        if iteration == 1 {
            state
                .events
                .emit(
                    "subagent-started",
                    serde_json::json!({
                        "parent_conv_id": parent_conv_id,
                        "sub_conv_id": conv_id,
                        "title": format!("Graph node {node_id}"),
                        "task": prompt,
                        "task_msg_id": user_msg_id,
                        "asst_msg_id": assistant_msg_id,
                        "branch_id": branch_id,
                        "workspace": workspace,
                        "hidden_task": true,
                        "flow_kind": "graph-node"
                    }),
                )
                .ok();
        } else {
            emit_goal_iteration_started(
                &state,
                &conv_id,
                "graph-node",
                iteration,
                &prompt,
                &user_msg_id,
                &assistant_msg_id,
            );
        }

        let outcome = send_chat_message_inner_with_profile(
            app.clone(),
            &state,
            conv_id.clone(),
            "graph-node",
            hidden_user_msg.content.clone(),
            parent_checkpoint_id.clone(),
            Some(branch_id.clone()),
            Vec::new(),
            Vec::new(),
            model_binding.clone(),
            BackendChatMessagePersistence {
                user_msg: (iteration == 1).then_some(hidden_user_msg),
                assistant_msg_id: Some(assistant_msg_id),
            },
            Some(user_msg_id),
            Some(FlowState::Goal(goal.clone())),
            None,
            ChatRunProfile {
                cancellation: Some(child_cancellation.clone()),
                ..ChatRunProfile::default()
            },
        )
        .await?;
        conv_id = outcome.conv_id.clone();
        final_output = outcome.persisted_response;
        if let Some(current) = checkpoint_goal_state(&state, &conv_id).await {
            goal = current;
        }
        emit_goal_run_updated(
            &state,
            &conv_id,
            "graph-node",
            FlowState::Goal(goal.clone()),
        );
        if outcome.was_cancelled || outcome.interrupted || outcome.stream_error.is_some() {
            break;
        }
        if goal.status.is_terminal() {
            break;
        }
        if iteration == MAX_AUTONOMOUS_ITERATIONS {
            tracing::warn!(
                conv_id,
                node_id,
                "graph node remained running after the autonomous iteration limit"
            );
            break;
        }

        parent_checkpoint_id = latest_checkpoint_id(&state, &conv_id).await;
        prompt = build_goal_continuation_prompt(&goal, &final_output);
    }

    Ok(GraphNodeResult {
        node_id,
        output: final_output,
        status: goal.status,
        child_checkpoint_id: latest_checkpoint_id(&state, &conv_id).await,
        child_conv_id: conv_id,
    })
}

async fn update_graph_node_state(
    state: &AppState,
    conv_id: &str,
    result: &GraphNodeResult,
) -> Result<(), String> {
    let mut snapshots = state.conversation_snapshots.lock().await;
    let snapshot = snapshots
        .get_mut(conv_id)
        .ok_or_else(|| "The parent Graph checkpoint is unavailable".to_string())?;
    let Some(FlowState::Graph(graph)) = snapshot.flow.as_mut() else {
        return Err("The parent checkpoint does not contain a Graph".to_string());
    };
    if graph.status == RunStatus::Cancelled {
        return Ok(());
    }
    let node = graph
        .nodes
        .iter_mut()
        .find(|node| node.id == result.node_id)
        .ok_or_else(|| format!("Graph node '{}' is missing", result.node_id))?;
    node.status = result.status;
    node.result = Some(result.output.clone());
    node.child_conv_id = Some(result.child_conv_id.clone());
    node.child_checkpoint_id = result.child_checkpoint_id.clone();
    graph.reconcile_status();
    Ok(())
}

async fn checkpoint_goal_state(state: &AppState, conv_id: &str) -> Option<GoalState> {
    let mut goal = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .and_then(|snapshot| match snapshot.flow.as_ref() {
            Some(FlowState::Goal(goal)) => Some(goal.clone()),
            _ => None,
        })?;
    goal.reconcile_status();
    Some(goal)
}

async fn checkpoint_graph_state(state: &AppState, conv_id: &str) -> Option<GraphState> {
    let mut graph = state
        .conversation_snapshots
        .lock()
        .await
        .get(conv_id)
        .and_then(|snapshot| match snapshot.flow.as_ref() {
            Some(FlowState::Graph(graph)) => Some(graph.clone()),
            _ => None,
        })?;
    graph.reconcile_status();
    Some(graph)
}

fn build_goal_continuation_prompt(goal: &GoalState, previous_output: &str) -> String {
    let serialized = serde_json::to_string_pretty(goal)
        .unwrap_or_else(|_| "{\"status\":\"running\"}".to_string());
    let todo_instruction = if goal.todos.is_empty() {
        "The Goal still has no To-Dos. Call update_goal now to create a concrete, stable To-Do list before continuing."
    } else {
        "Continue the pending or in-progress To-Dos and call update_goal whenever their state changes."
    };
    format!(
        "The checkpoint Goal is still active and this user message is an OpenAgent control continuation.\n\nCurrent Goal state:\n{serialized}\n\nPrevious execution output:\n{previous_output}\n\n{todo_instruction}\nOpenAgent derives completion only after the To-Do list is non-empty and every To-Do is completed."
    )
}

fn graph_tool_result(conv_id: &str, graph: &GraphState) -> String {
    serde_json::json!({
        "conv_id": conv_id,
        "status": graph.status.as_str(),
        "graph": graph,
        "node_outputs": graph.nodes
            .iter()
            .filter_map(|node| node.result.as_ref().map(|output| {
                serde_json::json!({ "id": node.id, "output": output })
            }))
            .collect::<Vec<_>>()
    })
    .to_string()
}

pub(super) fn flow_iteration_assistant_message_id(
    first: bool,
    initial_assistant_message_id: Option<&str>,
) -> String {
    if first {
        if let Some(message_id) = initial_assistant_message_id {
            return message_id.to_string();
        }
    }
    uuid::Uuid::new_v4().to_string()
}

pub(super) async fn latest_checkpoint_id(state: &AppState, conv_id: &str) -> Option<String> {
    let memory = state.conversation_memory.lock().await;
    let memory = memory.as_ref()?;
    memory
        .get_latest_checkpoint(conv_id.to_string())
        .await
        .ok()
        .flatten()
        .map(|(meta, _)| meta.checkpoint_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goal::{GoalTodo, GraphConfig, TodoStatus};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[test]
    fn goal_run_update_serializes_the_complete_live_flow() {
        let mut goal = GoalState::new("show live progress");
        goal.todos.push(GoalTodo {
            id: "frontend".into(),
            task: "Refresh the panel".into(),
            status: TodoStatus::InProgress,
            result: None,
        });
        let event = GoalRunUpdatedEvent {
            conv_id: "conversation",
            kind: "goal",
            status: goal.status.as_str().to_string(),
            flow: FlowState::Goal(goal),
        };

        let payload = serde_json::to_value(event).unwrap();

        assert_eq!(payload["status"], "running");
        assert_eq!(payload["flow"]["kind"], "goal");
        assert_eq!(payload["flow"]["state"]["objective"], "show live progress");
        assert_eq!(payload["flow"]["state"]["todos"][0]["id"], "frontend");
        assert_eq!(
            payload["flow"]["state"]["todos"][0]["status"],
            "in_progress"
        );
    }

    #[test]
    fn plugin_run_update_carries_the_package_state_verbatim() {
        let event = GoalRunUpdatedEvent {
            conv_id: "conversation",
            kind: "plugin-flow",
            status: "awaiting_review".to_string(),
            flow: FlowState::Plugin(crate::goal::PluginFlowState {
                plugin_id: "goal".into(),
                flow_id: "goal".into(),
                title: "Ship the release".into(),
                status: "awaiting_review".into(),
                items: vec![crate::goal::PluginFlowItem {
                    id: "1".into(),
                    label: "Cut the tag".into(),
                    status: "settled".into(),
                    detail: Some("v1.2.0".into()),
                }],
                summary: None,
            }),
        };

        let payload = serde_json::to_value(event).unwrap();

        assert_eq!(payload["flow"]["kind"], "plugin");
        assert_eq!(payload["flow"]["state"]["title"], "Ship the release");
        assert_eq!(payload["flow"]["state"]["items"][0]["label"], "Cut the tag");
        assert_eq!(payload["flow"]["state"]["items"][0]["detail"], "v1.2.0");
    }

    #[test]
    fn graph_run_update_serializes_nodes_as_started_before_execution() {
        let mut graph = GraphState::new("show active nodes");
        graph.configure(&GraphConfig {
            nodes: vec![crate::goal::GraphNode {
                id: "frontend".into(),
                task: "Refresh the panel".into(),
                depends_on: Vec::new(),
            }],
        });
        graph.nodes[0].started = true;
        let event = GoalRunUpdatedEvent {
            conv_id: "conversation",
            kind: "graph",
            status: graph.status.as_str().to_string(),
            flow: FlowState::Graph(graph),
        };

        let payload = serde_json::to_value(event).unwrap();

        assert_eq!(payload["flow"]["state"]["nodes"][0]["status"], "running");
        assert_eq!(payload["flow"]["state"]["nodes"][0]["started"], true);
    }

    #[test]
    fn flow_bootstrap_reuses_the_preallocated_assistant_message_id() {
        let preallocated = "assistant-bootstrap";

        assert_eq!(
            flow_iteration_assistant_message_id(true, Some(preallocated)),
            preallocated
        );
        assert_ne!(
            flow_iteration_assistant_message_id(false, Some(preallocated)),
            preallocated
        );
    }

    #[tokio::test]
    async fn cancelled_graph_drains_started_node_tasks() {
        let finished = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut handles = tokio::task::JoinSet::new();
        let task_finished = finished.clone();
        handles.spawn(async move {
            release_rx.await.expect("release node cleanup");
            task_finished.store(true, Ordering::SeqCst);
        });

        let release_finished = finished.clone();
        let release = tokio::spawn(async move {
            tokio::task::yield_now().await;
            assert!(!release_finished.load(Ordering::SeqCst));
            release_tx.send(()).expect("node cleanup receiver");
        });

        drain_cancelled_graph_node_tasks(&mut handles).await;
        release.await.expect("release task");

        assert!(finished.load(Ordering::SeqCst));
        assert!(handles.is_empty());
    }
}
