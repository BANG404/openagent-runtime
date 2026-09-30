//! Runtime mechanics shared by package-owned Agent Plugin flows.
//!
//! The package supplies prompts and state projections. These helpers only emit
//! generic lifecycle events and resolve checkpoint identities needed by the
//! common flow loop.

use crate::plugin_flow::FlowState;
use crate::state::AppState;
use serde::Serialize;

#[derive(Serialize)]
struct PluginFlowUpdatedEvent<'a> {
    conv_id: &'a str,
    flow_id: &'a str,
    status: String,
    flow: FlowState,
}

pub(crate) fn emit_plugin_flow_updated(
    state: &AppState,
    conv_id: &str,
    flow_id: &str,
    flow: FlowState,
) {
    let status = match &flow {
        FlowState::Plugin(plugin) => plugin.status.clone(),
        _ => flow.status().as_str().to_string(),
    };
    state
        .events
        .emit(
            "plugin-flow-updated",
            PluginFlowUpdatedEvent {
                conv_id,
                flow_id,
                status,
                flow,
            },
        )
        .ok();
}

pub(crate) fn emit_plugin_flow_iteration_started(
    state: &AppState,
    conv_id: &str,
    flow_id: &str,
    iteration: u32,
    message: &str,
    user_message_id: &str,
    assistant_message_id: &str,
) {
    state
        .events
        .emit(
            "plugin-flow-iteration-started",
            serde_json::json!({
                "conv_id": conv_id,
                "flow_id": flow_id,
                "iteration": iteration,
                "message": message,
                "msg_id": user_message_id,
                "asst_msg_id": assistant_message_id,
                "hidden_message": true
            }),
        )
        .ok();
}

pub(crate) fn flow_iteration_assistant_message_id(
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

pub(crate) async fn latest_checkpoint_id(state: &AppState, conv_id: &str) -> Option<String> {
    let memory = state.conversation_memory.lock().await;
    let memory = memory.as_ref()?;
    memory
        .get_latest_checkpoint(conv_id.to_string())
        .await
        .ok()
        .flatten()
        .map(|(meta, _)| meta.checkpoint_id)
}
