//! workspace actions responsibilities for the authenticated gateway.

use super::*;

pub(crate) async fn handle_workspace_action(
    runtime: Arc<OpenAgentRuntime>,
    action: RemoteWorkspaceAction,
) -> Result<Option<serde_json::Value>, String> {
    let state = runtime.state();
    match action {
        RemoteWorkspaceAction::InputQueue { conv_id, action } => {
            validate_local_conversation_workspace(state, &conv_id).await?;
            let facade = OpenAgentFacade::new(runtime.clone());
            let snapshot = if let Some(action) = action {
                facade
                    .mutate_input_queue(openagent_protocol::InputQueueRequest { conv_id, action })
                    .await?
            } else {
                facade.input_queue(conv_id).await?
            };
            serde_json::to_value(snapshot)
                .map(Some)
                .map_err(|error| error.to_string())
        }
        RemoteWorkspaceAction::SetConversationUiProps {
            conv_id,
            branch_id,
            message_id,
            props,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            crate::commands::set_conversation_ui_props(
                &runtime, conv_id, branch_id, message_id, props,
            )
            .await
            .map(Some)
        }
        RemoteWorkspaceAction::Submit {
            conv_id,
            text,
            parent_checkpoint_id,
            branch_id,
            user_message_id,
            assistant_message_id,
            attachments,
            contexts,
            model_binding,
            await_outcome,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            mark_remote_conversation_active(&conv_id).await?;
            if !await_outcome {
                emit_chat_run_started(
                    state,
                    &conv_id,
                    &text,
                    &user_message_id,
                    &assistant_message_id,
                    "remote",
                    parent_checkpoint_id.is_none(),
                )
                .await
                .ok();
            }
            if await_outcome {
                let outcome = OpenAgentFacade::new(runtime.clone())
                    .submit_agent_input(AgentInputRequest {
                        conv_id: conv_id.clone(),
                        text,
                        parent_checkpoint_id,
                        branch_id: Some(branch_id),
                        attachments,
                        contexts,
                        model_binding,
                        user_message_id: Some(user_message_id),
                        assistant_message_id: Some(assistant_message_id),
                    })
                    .await;
                clear_remote_conversation_active(&conv_id).await;
                return outcome.and_then(|outcome| {
                    serde_json::to_value(outcome)
                        .map(Some)
                        .map_err(|error| error.to_string())
                });
            }
            let run_runtime = runtime.clone();
            tokio::spawn(async move {
                let sdk = OpenAgentFacade::new(run_runtime);
                if let Err(error) = sdk
                    .submit_agent_input(AgentInputRequest {
                        conv_id: conv_id.clone(),
                        text,
                        parent_checkpoint_id,
                        branch_id: Some(branch_id),
                        attachments,
                        contexts,
                        model_binding,
                        user_message_id: Some(user_message_id),
                        assistant_message_id: Some(assistant_message_id),
                    })
                    .await
                {
                    tracing::error!(%conv_id, %error, "remote gateway run failed");
                }
                clear_remote_conversation_active(&conv_id).await;
            });
            Ok(None)
        }
        RemoteWorkspaceAction::Resume {
            conv_id,
            interrupt_id,
            response,
            branch_id,
            assistant_message_id,
            model_binding,
            await_outcome,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            mark_remote_conversation_active(&conv_id).await?;
            if await_outcome {
                let outcome = OpenAgentFacade::new(runtime.clone())
                    .resume_interrupt(ResumeInterruptRequest {
                        conv_id: conv_id.clone(),
                        interrupt_id,
                        response,
                        branch_id,
                        assistant_message_id,
                        model_binding,
                    })
                    .await;
                clear_remote_conversation_active(&conv_id).await;
                return outcome.map(|_| None);
            }
            let run_runtime = runtime.clone();
            tokio::spawn(async move {
                let sdk = OpenAgentFacade::new(run_runtime);
                if let Err(error) = sdk
                    .resume_interrupt(ResumeInterruptRequest {
                        conv_id: conv_id.clone(),
                        interrupt_id,
                        response,
                        branch_id,
                        assistant_message_id,
                        model_binding,
                    })
                    .await
                {
                    tracing::error!(%conv_id, %error, "remote gateway interrupt resume failed");
                }
                clear_remote_conversation_active(&conv_id).await;
            });
            Ok(None)
        }
        RemoteWorkspaceAction::Cancel { conv_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            cancel_chat_message(state, conv_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::SetStreamPaused { conv_id, paused } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            set_chat_stream_paused(state, conv_id, paused)
                .await
                .map(|_| None)
        }
        RemoteWorkspaceAction::SkipMemoryRetrieval { conv_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            skip_memory_retrieval(state, conv_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::Delete { conv_id } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            if is_remote_conversation_active(&conv_id).await {
                return Err("Cancel the active run before deleting this conversation".to_string());
            }
            delete_conversation(state, conv_id).await.map(|_| None)
        }
        RemoteWorkspaceAction::SwitchBranch {
            conv_id,
            checkpoint_id,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            if is_remote_conversation_active(&conv_id).await {
                return Err("Cannot switch branches while a run is active".to_string());
            }
            switch_local_conversation_branch(&state, &conv_id, &checkpoint_id)
                .await
                .map(|_| None)
        }
        RemoteWorkspaceAction::ForkSubmit {
            conv_id,
            text,
            parent_checkpoint_id,
            parent_branch_id,
            branch_id,
            forked_from_message_id,
            attachments,
            contexts,
            model_binding,
            user_message_id,
            assistant_message_id,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            mark_remote_conversation_active(&conv_id).await?;
            let preparation = async {
                let mut paths = Vec::with_capacity(attachments.len());
                for attachment in attachments {
                    let reference = attachment
                        .locator
                        .starts_with(crate::checkpoint::TEXT_REFERENCE_PREFIX);
                    let locator = attachment
                        .locator
                        .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
                        .unwrap_or(&attachment.locator)
                        .to_string();
                    let path = if locator.starts_with("sha256:") {
                        materialize_attachment_blob(state, locator, attachment.name).await?
                    } else {
                        locator
                    };
                    paths.push(format!(
                        "{}{path}",
                        if reference {
                            crate::checkpoint::TEXT_REFERENCE_PREFIX
                        } else {
                            ""
                        }
                    ));
                }
                let now = now_secs();
                let memory = state.conversation_memory.lock().await;
                memory
                    .as_ref()
                    .ok_or_else(|| "Conversation storage is unavailable".to_string())?
                    .create_branch(BranchMeta {
                        id: branch_id.clone(),
                        conv_id: conv_id.clone(),
                        parent_branch_id: Some(parent_branch_id),
                        forked_from_checkpoint_id: parent_checkpoint_id.clone(),
                        forked_from_message_id: Some(forked_from_message_id),
                        head_checkpoint_id: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                drop(memory);
                restore_local_conversation_branch(
                    &state,
                    &conv_id,
                    parent_checkpoint_id.as_deref(),
                    false,
                )
                .await?;
                Ok::<Vec<String>, String>(paths)
            }
            .await;
            let paths = match preparation {
                Ok(paths) => paths,
                Err(error) => {
                    clear_remote_conversation_active(&conv_id).await;
                    return Err(error);
                }
            };
            emit_chat_run_started(
                state,
                &conv_id,
                &text,
                &user_message_id,
                &assistant_message_id,
                "remote",
                false,
            )
            .await
            .ok();
            let run_runtime = runtime.clone();
            tokio::spawn(async move {
                let sdk = OpenAgentFacade::new(run_runtime);
                if let Err(error) = sdk
                    .submit_agent_input(AgentInputRequest {
                        conv_id: conv_id.clone(),
                        text,
                        parent_checkpoint_id,
                        branch_id: Some(branch_id),
                        attachments: paths,
                        contexts,
                        model_binding,
                        user_message_id: Some(user_message_id),
                        assistant_message_id: Some(assistant_message_id),
                    })
                    .await
                {
                    tracing::error!(%conv_id, %error, "remote gateway forked run failed");
                }
                clear_remote_conversation_active(&conv_id).await;
            });
            Ok(None)
        }
        RemoteWorkspaceAction::SubmitInterruptResponse {
            conv_id,
            interrupt_id,
            response,
        } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            OpenAgentFacade::new(runtime.clone())
                .submit_interrupt_response(openagent_protocol::SubmitInterruptResponseRequest {
                    conv_id,
                    interrupt_id,
                    response,
                })
                .await
                .map(|_| None)
        }
        RemoteWorkspaceAction::OpenPath { conv_id, path } => {
            validate_local_conversation_workspace(&state, &conv_id).await?;
            let workspace = state
                .current_workspace
                .lock()
                .await
                .clone()
                .ok_or_else(|| "Workspace is not active".to_string())?;
            let root = tokio::fs::canonicalize(&workspace)
                .await
                .map_err(|error| error.to_string())?;
            let candidate = crate::wsl::resolve_input_path(&root, &path);
            let resolved = tokio::fs::canonicalize(&candidate)
                .await
                .map_err(|error| format!("Path not found: {} ({error})", candidate.display()))?;
            if !resolved.starts_with(&root) {
                return Err("Open path escapes the active workspace".to_string());
            }
            runtime.open_path(&resolved).map(|_| None)
        }
    }
}
