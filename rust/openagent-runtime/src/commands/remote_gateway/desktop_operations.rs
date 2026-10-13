//! desktop operations responsibilities for the authenticated gateway.

use super::*;

pub(super) fn desktop_operation_arg<T: serde::de::DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<T, String> {
    serde_json::from_value(args.get(name).cloned().unwrap_or(Value::Null))
        .map_err(|error| format!("Desktop product operation argument {name} was invalid: {error}"))
}

pub(super) fn desktop_operation_value<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value)
        .map_err(|error| format!("Desktop product operation response was invalid: {error}"))
}

pub(super) async fn desktop_product_operation(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<DesktopProductOperationRequest>,
) -> Result<Json<Value>, GatewayError> {
    authorize_bearer(&state, &headers)?;
    let runtime_state = state.runtime.state();
    let result: Result<Value, String> = async {
        match request.operation.as_str() {
            "report_frontend_diagnostic" => {
                let event_name: String = desktop_operation_arg(&request.args, "eventName")?;
                let component: String = desktop_operation_arg(&request.args, "component")?;
                let error_kind: String = desktop_operation_arg(&request.args, "errorKind")?;
                crate::commands::report_frontend_diagnostic(&event_name, &component, &error_kind);
                Ok(Value::Null)
            }
            "submit_problem_report" => {
                let description = desktop_operation_arg(&request.args, "description")?;
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::submit_problem_report(runtime_state, description, conv_id)
                        .await?,
                )
            }
            "resolve_agent_input" => {
                let text = desktop_operation_arg(&request.args, "text")?;
                let resolved =
                    crate::commands::resolve_agent_input_text(text).map_err(|error| {
                        serde_json::to_string(&error).unwrap_or_else(|_| error.to_string())
                    })?;
                desktop_operation_value(resolved)
            }
            "get_conversations" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    crate::commands::get_conversations(runtime_state, workspace).await?,
                )
            }
            "get_conversation_page" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let cursor = desktop_operation_arg(&request.args, "cursor")?;
                let limit = desktop_operation_arg(&request.args, "limit")?;
                let search_query = desktop_operation_arg(&request.args, "searchQuery")?;
                let filter_by_role = desktop_operation_arg(&request.args, "filterByRole")?;
                let role_id = desktop_operation_arg(&request.args, "roleId")?;
                desktop_operation_value(
                    crate::commands::get_conversation_page(
                        runtime_state,
                        workspace,
                        cursor,
                        limit,
                        search_query,
                        filter_by_role,
                        role_id,
                    )
                    .await?,
                )
            }
            "get_conversation_meta" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::get_conversation_meta(runtime_state, conv_id).await?,
                )
            }
            "get_child_conversations" => {
                let parent_conv_id = desktop_operation_arg(&request.args, "parentConvId")?;
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    crate::commands::get_child_conversations(
                        runtime_state,
                        parent_conv_id,
                        workspace,
                    )
                    .await?,
                )
            }
            "create_conversation" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let title = desktop_operation_arg(&request.args, "title")?;
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let parent_conv_id = desktop_operation_arg(&request.args, "parentConvId")?;
                let role_id = desktop_operation_arg(&request.args, "roleId")?;
                desktop_operation_value(
                    crate::commands::create_conversation(
                        runtime_state,
                        id,
                        title,
                        workspace,
                        parent_conv_id,
                        role_id,
                    )
                    .await?,
                )
            }
            "update_conversation" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let patch = desktop_operation_arg(&request.args, "patch")?;
                desktop_operation_value(
                    crate::commands::update_conversation(runtime_state, conv_id, patch).await?,
                )
            }
            "create_branch" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let parent_branch_id = desktop_operation_arg(&request.args, "parentBranchId")?;
                let forked_from_checkpoint_id =
                    desktop_operation_arg(&request.args, "forkedFromCheckpointId")?;
                let forked_from_message_id =
                    desktop_operation_arg(&request.args, "forkedFromMessageId")?;
                desktop_operation_value(
                    crate::commands::create_branch(
                        runtime_state,
                        id,
                        conv_id,
                        parent_branch_id,
                        forked_from_checkpoint_id,
                        forked_from_message_id,
                    )
                    .await?,
                )
            }
            "get_branches" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::get_branches(runtime_state, conv_id).await?,
                )
            }
            "set_active_branch_tip" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    crate::commands::set_active_branch_tip(runtime_state, conv_id, checkpoint_id)
                        .await?,
                )
            }
            "get_active_branch_tip" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::get_active_branch_tip(runtime_state, conv_id).await?,
                )
            }
            "delete_conversation" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::delete_conversation(runtime_state, conv_id).await?,
                )
            }
            "export_conversation_trace" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::export_conversation_trace(runtime_state, conv_id).await?,
                )
            }
            "get_task_traces" => {
                let cursor = desktop_operation_arg(&request.args, "cursor")?;
                let limit = desktop_operation_arg(&request.args, "limit")?;
                desktop_operation_value(
                    crate::commands::get_task_traces(runtime_state, cursor, limit).await?,
                )
            }
            "get_task_trace" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(crate::commands::get_task_trace(runtime_state, id).await?)
            }
            "debug_disconnect_model_requests" => {
                if !cfg!(debug_assertions) {
                    return Err(
                        "Debug model controls are unavailable in release builds".to_string()
                    );
                }
                desktop_operation_value(
                    crate::commands::debug_disconnect_model_requests(runtime_state).await?,
                )
            }
            "debug_create_context_compaction_diagnostic" => {
                if !cfg!(debug_assertions) {
                    return Err("Debug diagnostics are unavailable in release builds".to_string());
                }
                desktop_operation_value(
                    crate::commands::create_context_compaction_diagnostic(
                        state.runtime.clone(),
                        runtime_state,
                    )
                    .await?,
                )
            }
            "inspector_database_overview" => {
                if !cfg!(debug_assertions) {
                    return Err("Database inspection is unavailable in release builds".to_string());
                }
                desktop_operation_value(
                    crate::commands::inspector_database_overview(runtime_state).await?,
                )
            }
            "inspector_table_data" => {
                if !cfg!(debug_assertions) {
                    return Err("Database inspection is unavailable in release builds".to_string());
                }
                let table_name = desktop_operation_arg(&request.args, "tableName")?;
                let search = desktop_operation_arg(&request.args, "search")?;
                let sort_column = desktop_operation_arg(&request.args, "sortColumn")?;
                let sort_direction = desktop_operation_arg(&request.args, "sortDirection")?;
                let offset = desktop_operation_arg(&request.args, "offset")?;
                let limit = desktop_operation_arg(&request.args, "limit")?;
                desktop_operation_value(
                    crate::commands::inspector_table_data(
                        runtime_state,
                        table_name,
                        search,
                        sort_column,
                        sort_direction,
                        offset,
                        limit,
                    )
                    .await?,
                )
            }
            "get_chat_task_usages" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::get_chat_task_usages(runtime_state, conv_id).await?,
                )
            }
            "get_renderable_checkpoints" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::get_renderable_checkpoints(runtime_state, conv_id).await?,
                )
            }
            "get_checkpoint_view" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    crate::commands::get_checkpoint_view(runtime_state, conv_id, checkpoint_id)
                        .await?,
                )
            }
            "rollback_to_checkpoint" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    crate::commands::rollback_to_checkpoint(runtime_state, conv_id, checkpoint_id)
                        .await?,
                )
            }
            "restore_agent_history" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let checkpoint_id = desktop_operation_arg(&request.args, "checkpointId")?;
                desktop_operation_value(
                    crate::commands::restore_agent_history(runtime_state, conv_id, checkpoint_id)
                        .await?,
                )
            }
            "get_file_changes" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::get_file_changes(runtime_state, conv_id).await?,
                )
            }
            "cancel_chat_message" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::cancel_chat_message(runtime_state, conv_id).await?,
                )
            }
            "set_chat_queue_pending" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let pending = desktop_operation_arg(&request.args, "pending")?;
                desktop_operation_value(
                    crate::commands::set_chat_queue_pending(runtime_state, conv_id, pending)
                        .await?,
                )
            }
            "save_workspace_prefs" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let recent_workspaces = desktop_operation_arg(&request.args, "recentWorkspaces")?;
                desktop_operation_value(
                    crate::commands::save_workspace_prefs(
                        runtime_state,
                        workspace,
                        recent_workspaces,
                    )
                    .await?,
                )
            }
            "set_active_conversation" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    crate::commands::set_active_conversation(runtime_state, conv_id, workspace)
                        .await?,
                )
            }
            "get_active_conv_id" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    crate::commands::get_active_conv_id(runtime_state, workspace).await?,
                )
            }
            "get_new_conversation_suggestions" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                let language = desktop_operation_arg(&request.args, "language")?;
                desktop_operation_value(
                    crate::commands::get_new_conversation_suggestions(
                        runtime_state,
                        workspace,
                        language,
                    )
                    .await?,
                )
            }
            "set_workspace" => {
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(
                    crate::commands::set_workspace(state.runtime.clone(), path).await?,
                )
            }
            "get_workspace_context" => desktop_operation_value(
                crate::commands::get_workspace_context(runtime_state).await?,
            ),
            "list_background_terminals" => desktop_operation_value(
                crate::commands::list_background_terminals(runtime_state).await?,
            ),
            "read_background_terminal" => {
                let session_id = desktop_operation_arg(&request.args, "sessionId")?;
                let from_byte = desktop_operation_arg(&request.args, "fromByte")?;
                desktop_operation_value(
                    crate::commands::read_background_terminal(runtime_state, session_id, from_byte)
                        .await?,
                )
            }
            "write_background_terminal" => {
                let session_id = desktop_operation_arg(&request.args, "sessionId")?;
                let data = desktop_operation_arg(&request.args, "data")?;
                let append_newline = desktop_operation_arg(&request.args, "appendNewline")?;
                desktop_operation_value(
                    crate::commands::write_background_terminal(
                        runtime_state,
                        session_id,
                        data,
                        append_newline,
                    )
                    .await?,
                )
            }
            "kill_background_terminal" => {
                let session_id = desktop_operation_arg(&request.args, "sessionId")?;
                desktop_operation_value(
                    crate::commands::kill_background_terminal(runtime_state, session_id).await?,
                )
            }
            "get_workspace_launch_context" => {
                desktop_operation_value(crate::commands::get_workspace_launch_context())
            }
            "get_embedding_resource_status" => {
                desktop_operation_value(state.runtime.embedding_resource_status().await?)
            }
            "prepare_embedding_resource" => {
                desktop_operation_value(state.runtime.prepare_embedding_resource().await?)
            }
            "resolve_open_path" => {
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(
                    crate::commands::resolve_open_path(path, runtime_state).await?,
                )
            }
            "get_settings" => {
                desktop_operation_value(crate::commands::get_settings(runtime_state).await?)
            }
            "save_settings" => {
                let config = desktop_operation_arg(&request.args, "config")?;
                let base_config = desktop_operation_arg(&request.args, "baseConfig")?;
                desktop_operation_value(
                    crate::commands::save_settings(runtime_state, config, base_config).await?,
                )
            }
            "set_default_chat_model" => {
                let binding = desktop_operation_arg(&request.args, "binding")?;
                desktop_operation_value(
                    crate::commands::set_default_chat_model(runtime_state, binding).await?,
                )
            }
            "set_model_reasoning_effort" => {
                let provider_id = desktop_operation_arg(&request.args, "providerId")?;
                let model = desktop_operation_arg(&request.args, "model")?;
                let effort = desktop_operation_arg(&request.args, "effort")?;
                desktop_operation_value(
                    crate::commands::set_model_reasoning_effort(
                        runtime_state,
                        provider_id,
                        model,
                        effort,
                    )
                    .await?,
                )
            }
            "test_provider_connection" => {
                let probe = desktop_operation_arg(&request.args, "request")?;
                desktop_operation_value(
                    crate::commands::test_provider_connection(state.runtime.as_ref(), probe)
                        .await?,
                )
            }
            "fetch_provider_models" => {
                let probe = desktop_operation_arg(&request.args, "request")?;
                desktop_operation_value(
                    crate::commands::fetch_provider_models(state.runtime.as_ref(), probe).await?,
                )
            }
            "get_chatgpt_auth_status" => {
                desktop_operation_value(crate::commands::get_chatgpt_auth_status().await?)
            }
            "logout_chatgpt" => desktop_operation_value(crate::commands::logout_chatgpt().await?),
            "get_channel_statuses" => {
                desktop_operation_value(crate::channels::get_channel_statuses(runtime_state).await)
            }
            "get_wechat_channel_status" => desktop_operation_value(
                crate::channels::get_wechat_channel_status(runtime_state).await,
            ),
            "reset_wechat_channel" => {
                desktop_operation_value(crate::channels::reset_wechat_channel(runtime_state).await?)
            }
            "get_remote_gateway_status" => {
                desktop_operation_value(crate::commands::get_remote_gateway_status().await?)
            }
            "rotate_remote_gateway_pairing_code" => desktop_operation_value(
                crate::commands::rotate_remote_gateway_pairing_code().await?,
            ),
            "list_scheduled_chat_hooks" => desktop_operation_value(
                crate::commands::list_scheduled_chat_hooks(runtime_state).await?,
            ),
            "cancel_scheduled_chat_hook" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(
                    crate::commands::cancel_scheduled_chat_hook(runtime_state, id).await?,
                )
            }
            "schedule_chat_hook" => {
                let args = desktop_operation_arg(&request.args, "args")?;
                desktop_operation_value(
                    crate::commands::schedule_chat_hook(runtime_state, args).await?,
                )
            }
            "update_scheduled_chat_hook" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let args = desktop_operation_arg(&request.args, "args")?;
                desktop_operation_value(
                    crate::commands::update_scheduled_chat_hook(runtime_state, id, args).await?,
                )
            }
            "list_agent_roles" => {
                desktop_operation_value(crate::commands::list_agent_roles(runtime_state).await?)
            }
            "list_agent_roles_for_workspace" => {
                let workspace = desktop_operation_arg(&request.args, "workspace")?;
                desktop_operation_value(
                    crate::commands::list_agent_roles_for_workspace(runtime_state, workspace)
                        .await?,
                )
            }
            "list_skills" => {
                desktop_operation_value(crate::commands::list_skills(runtime_state).await?)
            }
            "list_agent_plugins" => {
                desktop_operation_value(crate::commands::list_agent_plugins(runtime_state).await?)
            }
            "refresh_local_agent_plugins" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(
                    crate::commands::refresh_local_agent_plugins(runtime_state, id).await?,
                )
            }
            "complete_local_plugin_refresh_preparation" => {
                let token = desktop_operation_arg(&request.args, "token")?;
                let error = desktop_operation_arg(&request.args, "error")?;
                crate::commands::complete_local_plugin_refresh_preparation(
                    runtime_state,
                    token,
                    error,
                )
                .await?;
                desktop_operation_value(())
            }
            "get_agent_plugin_configuration" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                desktop_operation_value(
                    crate::commands::get_agent_plugin_configuration(runtime_state, plugin_id)
                        .await?,
                )
            }
            "save_agent_plugin_configuration" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let values = desktop_operation_arg(&request.args, "values")?;
                let revision = desktop_operation_arg(&request.args, "revision")?;
                desktop_operation_value(
                    crate::commands::save_agent_plugin_configuration(
                        runtime_state,
                        plugin_id,
                        values,
                        revision,
                    )
                    .await?,
                )
            }
            "test_agent_plugin_connector"
            | "begin_agent_plugin_oauth"
            | "get_agent_plugin_oauth_status"
            | "revoke_agent_plugin_oauth" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let server_name = desktop_operation_arg(&request.args, "server_name")?;
                match request.operation.as_str() {
                    "test_agent_plugin_connector" => desktop_operation_value(
                        crate::commands::test_agent_plugin_connector(
                            runtime_state,
                            plugin_id,
                            server_name,
                        )
                        .await?,
                    ),
                    "begin_agent_plugin_oauth" => desktop_operation_value(
                        crate::commands::begin_agent_plugin_oauth(
                            runtime_state,
                            plugin_id,
                            server_name,
                        )
                        .await?,
                    ),
                    "get_agent_plugin_oauth_status" => desktop_operation_value(
                        crate::commands::get_agent_plugin_oauth_status(
                            runtime_state,
                            plugin_id,
                            server_name,
                        )
                        .await?,
                    ),
                    _ => desktop_operation_value(
                        crate::commands::revoke_agent_plugin_oauth(
                            runtime_state,
                            plugin_id,
                            server_name,
                        )
                        .await?,
                    ),
                }
            }
            "list_agent_plugin_marketplaces" => desktop_operation_value(
                crate::commands::list_agent_plugin_marketplaces(runtime_state).await?,
            ),
            "check_agent_plugin_updates" => desktop_operation_value(
                crate::commands::check_agent_plugin_updates(runtime_state).await?,
            ),
            "update_agent_plugin" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(
                    crate::commands::update_agent_plugin(runtime_state, id).await?,
                )
            }
            "install_agent_plugin" => {
                let source = desktop_operation_arg(&request.args, "source")?;
                desktop_operation_value(
                    crate::commands::install_agent_plugin(runtime_state, source).await?,
                )
            }
            "install_marketplace_agent_plugin" => {
                let marketplace_path = desktop_operation_arg(&request.args, "marketplace_path")?;
                let plugin_name = desktop_operation_arg(&request.args, "plugin_name")?;
                desktop_operation_value(
                    crate::commands::install_marketplace_agent_plugin(
                        runtime_state,
                        marketplace_path,
                        plugin_name,
                    )
                    .await?,
                )
            }
            "install_official_agent_plugin" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let display_name = desktop_operation_arg(&request.args, "display_name")?;
                let source_url = desktop_operation_arg(&request.args, "source_url")?;
                desktop_operation_value(
                    crate::commands::install_official_agent_plugin(
                        runtime_state,
                        plugin_id,
                        display_name,
                        source_url,
                    )
                    .await?,
                )
            }
            "uninstall_agent_plugin" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(
                    crate::commands::uninstall_agent_plugin(runtime_state, id).await?,
                )
            }
            "read_agent_plugin_asset" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let entry = desktop_operation_arg(&request.args, "entry")?;
                desktop_operation_value(
                    crate::commands::read_agent_plugin_asset(runtime_state, plugin_id, entry)
                        .await?,
                )
            }
            "set_conversation_ui_props" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                let branch_id = desktop_operation_arg(&request.args, "branchId")?;
                let message_id = desktop_operation_arg(&request.args, "messageId")?;
                let props = desktop_operation_arg(&request.args, "props")?;
                crate::commands::set_conversation_ui_props(
                    &state.runtime,
                    conv_id,
                    branch_id,
                    message_id,
                    props,
                )
                .await
            }
            "save_agent_role" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                let description = desktop_operation_arg(&request.args, "description")?;
                let skill_ids = desktop_operation_arg(&request.args, "skillIds")?;
                let mcp_server_ids = desktop_operation_arg(&request.args, "mcpServerIds")?;
                desktop_operation_value(
                    crate::commands::save_agent_role(
                        runtime_state,
                        id,
                        name,
                        description,
                        skill_ids,
                        mcp_server_ids,
                    )
                    .await?,
                )
            }
            "delete_agent_role" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(
                    crate::commands::delete_agent_role(runtime_state, id).await?,
                )
            }
            "trigger_memory_agent" => {
                let conv_id = desktop_operation_arg(&request.args, "convId")?;
                desktop_operation_value(
                    crate::commands::trigger_memory_agent(
                        state.runtime.as_ref(),
                        runtime_state,
                        conv_id,
                    )
                    .await?,
                )
            }
            "get_memory_status" => {
                desktop_operation_value(crate::commands::get_memory_status(runtime_state).await?)
            }
            "get_memory" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    crate::commands::get_memory(state.runtime.as_ref(), runtime_state, scope)
                        .await?,
                )
            }
            "save_memory" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                desktop_operation_value(
                    crate::commands::save_memory(
                        state.runtime.as_ref(),
                        runtime_state,
                        scope,
                        content,
                    )
                    .await?,
                )
            }
            "get_agent_memories" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                let query = desktop_operation_arg(&request.args, "query")?;
                desktop_operation_value(
                    crate::commands::get_agent_memories(runtime_state, scope, query).await?,
                )
            }
            "delete_agent_memory" => {
                let id = desktop_operation_arg(&request.args, "id")?;
                desktop_operation_value(
                    crate::commands::delete_agent_memory(runtime_state, id).await?,
                )
            }
            "export_memory_backup" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    crate::commands::export_memory_backup(
                        state.runtime.as_ref(),
                        runtime_state,
                        scope,
                    )
                    .await?,
                )
            }
            "import_memory_backup" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                let replace = desktop_operation_arg(&request.args, "replace")?;
                desktop_operation_value(
                    crate::commands::import_memory_backup(
                        state.runtime.as_ref(),
                        runtime_state,
                        scope,
                        content,
                        replace,
                    )
                    .await?,
                )
            }
            "clear_memory" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    crate::commands::clear_memory(state.runtime.as_ref(), runtime_state, scope)
                        .await?,
                )
            }
            "list_project_drafts" => {
                let scope = desktop_operation_arg(&request.args, "scope")?;
                desktop_operation_value(
                    crate::commands::list_project_drafts(
                        state.runtime.as_ref(),
                        runtime_state,
                        scope,
                    )
                    .await?,
                )
            }
            "list_workspace_files" => {
                let query = desktop_operation_arg(&request.args, "query")?;
                desktop_operation_value(
                    crate::commands::list_workspace_files(runtime_state, query).await?,
                )
            }
            "test_mcp_server" => {
                let server = desktop_operation_arg(&request.args, "server")?;
                desktop_operation_value(
                    crate::commands::test_mcp_server(runtime_state, server).await?,
                )
            }
            "begin_mcp_oauth" => {
                let server = desktop_operation_arg(&request.args, "server")?;
                desktop_operation_value(crate::commands::begin_mcp_oauth(server).await?)
            }
            "get_mcp_oauth_status" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(crate::commands::get_mcp_oauth_status(server_id).await?)
            }
            "refresh_mcp_servers" => {
                crate::commands::skills_files_mcp::refresh_mcp_servers(
                    runtime_state,
                    "desktop_explicit_refresh",
                )
                .await?;
                desktop_operation_value(())
            }
            "call_mcp_tool" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let tool_name = desktop_operation_arg(&request.args, "tool_name")?;
                let arguments = desktop_operation_arg(&request.args, "arguments")?;
                desktop_operation_value(
                    crate::commands::call_mcp_ui_tool(
                        runtime_state,
                        server_id,
                        tool_name,
                        arguments,
                    )
                    .await?,
                )
            }
            "call_agent_plugin_tool" => {
                let plugin_id = desktop_operation_arg(&request.args, "plugin_id")?;
                let tool_name = desktop_operation_arg(&request.args, "tool_name")?;
                let arguments = desktop_operation_arg(&request.args, "arguments")?;
                desktop_operation_value(
                    crate::commands::call_agent_plugin_tool(
                        runtime_state,
                        plugin_id,
                        tool_name,
                        arguments,
                    )
                    .await?,
                )
            }
            "read_mcp_resource" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let uri = desktop_operation_arg(&request.args, "uri")?;
                desktop_operation_value(
                    crate::commands::read_mcp_resource(runtime_state, server_id, uri).await?,
                )
            }
            "list_mcp_prompts" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(
                    crate::commands::list_mcp_prompts(runtime_state, server_id).await?,
                )
            }
            "get_mcp_prompt" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                let arguments = request
                    .args
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                desktop_operation_value(
                    crate::commands::get_mcp_prompt(runtime_state, server_id, name, arguments)
                        .await?,
                )
            }
            "list_mcp_resources" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(
                    crate::commands::list_mcp_resources(runtime_state, server_id).await?,
                )
            }
            "list_mcp_resource_templates" => {
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                desktop_operation_value(
                    crate::commands::list_mcp_resource_templates(runtime_state, server_id).await?,
                )
            }
            "get_mcp_app_state" => {
                let conversation_id = desktop_operation_arg(&request.args, "conversation_id")?;
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let resource_uri = desktop_operation_arg(&request.args, "resource_uri")?;
                desktop_operation_value(
                    crate::commands::get_mcp_app_state(
                        runtime_state,
                        conversation_id,
                        server_id,
                        resource_uri,
                    )
                    .await?,
                )
            }
            "set_mcp_app_state" => {
                let conversation_id = desktop_operation_arg(&request.args, "conversation_id")?;
                let server_id = desktop_operation_arg(&request.args, "server_id")?;
                let resource_uri = desktop_operation_arg(&request.args, "resource_uri")?;
                let widget_state = desktop_operation_arg(&request.args, "widget_state")?;
                crate::commands::set_mcp_app_state(
                    runtime_state,
                    conversation_id,
                    server_id,
                    resource_uri,
                    widget_state,
                )
                .await?;
                desktop_operation_value(())
            }
            "update_mcp_app_model_context" => {
                let conversation_id = desktop_operation_arg(&request.args, "conversation_id")?;
                let content = desktop_operation_arg(&request.args, "content")?;
                let structured_content =
                    desktop_operation_arg(&request.args, "structured_content")?;
                crate::commands::update_mcp_app_model_context(
                    runtime_state,
                    conversation_id,
                    content,
                    structured_content,
                )
                .await?;
                desktop_operation_value(())
            }
            "mcp_app_import_file" => {
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(
                    crate::commands::mcp_app_import_file(runtime_state, path).await?,
                )
            }
            "mcp_app_upload_file" => {
                let name = desktop_operation_arg(&request.args, "name")?;
                let mime_type = desktop_operation_arg(&request.args, "mime_type")?;
                let content_base64 = desktop_operation_arg(&request.args, "content_base64")?;
                desktop_operation_value(
                    crate::commands::mcp_app_upload_file(
                        runtime_state,
                        name,
                        mime_type,
                        content_base64,
                    )
                    .await?,
                )
            }
            "mcp_app_get_file_download_url" => {
                let file_id = desktop_operation_arg(&request.args, "file_id")?;
                desktop_operation_value(
                    crate::commands::mcp_app_get_file_download_url(runtime_state, file_id).await?,
                )
            }
            "save_pasted_attachment" => {
                let name = desktop_operation_arg(&request.args, "name")?;
                let content_base64 = desktop_operation_arg(&request.args, "contentBase64")?;
                desktop_operation_value(
                    crate::commands::save_pasted_attachment(name, content_base64).await?,
                )
            }
            "materialize_attachment_blob" => {
                let blob_id = desktop_operation_arg(&request.args, "blobId")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                desktop_operation_value(
                    crate::commands::materialize_attachment_blob(runtime_state, blob_id, name)
                        .await?,
                )
            }
            "repair_attachment_blob" => {
                let blob_id = desktop_operation_arg(&request.args, "blobId")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                let path = desktop_operation_arg(&request.args, "path")?;
                desktop_operation_value(
                    crate::commands::repair_attachment_blob(runtime_state, blob_id, name, path)
                        .await?,
                )
            }
            "read_attachment_preview" => {
                let locator = desktop_operation_arg(&request.args, "locator")?;
                let name = desktop_operation_arg(&request.args, "name")?;
                desktop_operation_value(
                    crate::commands::read_attachment_preview(runtime_state, locator, name).await?,
                )
            }
            "submit_quick_chat" => {
                let submission = desktop_operation_arg(&request.args, "request")?;
                desktop_operation_value(
                    crate::commands::submit_quick_chat(state.runtime.clone(), submission).await?,
                )
            }
            _ => Err("Desktop product operation is not supported".to_string()),
        }
    }
    .await;
    result.map(Json).map_err(GatewayError::bad_request)
}
