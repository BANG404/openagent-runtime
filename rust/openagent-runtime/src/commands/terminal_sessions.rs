use super::*;
use crate::terminal::{
    TerminalKillArgs, TerminalKillOutput, TerminalKillTool, TerminalListArgs, TerminalListEntry,
    TerminalListTool, TerminalReadArgs, TerminalReadOutput, TerminalReadTool, TerminalWriteArgs,
    TerminalWriteOutput, TerminalWriteTool,
};

fn terminal_command_error(error: crate::tools::ToolCallError) -> String {
    error.to_string()
}

pub async fn list_background_terminals(state: &AppState) -> Result<Vec<TerminalListEntry>, String> {
    TerminalListTool {
        sessions: state.terminal_sessions.clone(),
    }
    .call(&mut rig::tool::ToolContext::new(), TerminalListArgs {})
    .await
    .map_err(terminal_command_error)
}

pub async fn read_background_terminal(
    state: &AppState,
    session_id: String,
    from_byte: Option<usize>,
) -> Result<TerminalReadOutput, String> {
    TerminalReadTool {
        sessions: state.terminal_sessions.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        TerminalReadArgs {
            session_id,
            from_byte,
            wait_secs: Some(0),
        },
    )
    .await
    .map_err(terminal_command_error)
}

pub async fn write_background_terminal(
    state: &AppState,
    session_id: String,
    data: String,
    append_newline: Option<bool>,
) -> Result<TerminalWriteOutput, String> {
    TerminalWriteTool {
        sessions: state.terminal_sessions.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        TerminalWriteArgs {
            session_id,
            data,
            append_newline,
        },
    )
    .await
    .map_err(terminal_command_error)
}

pub async fn kill_background_terminal(
    state: &AppState,
    session_id: String,
) -> Result<TerminalKillOutput, String> {
    TerminalKillTool {
        sessions: state.terminal_sessions.clone(),
    }
    .call(
        &mut rig::tool::ToolContext::new(),
        TerminalKillArgs { session_id },
    )
    .await
    .map_err(terminal_command_error)
}
