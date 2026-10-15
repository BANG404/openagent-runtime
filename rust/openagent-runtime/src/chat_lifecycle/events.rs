//! events responsibilities for the shared chat lifecycle.

use super::*;

pub(super) fn is_observable_model_response(content: &SerializableContent) -> bool {
    match content {
        SerializableContent::Text { text } => !text.is_empty(),
        SerializableContent::Reasoning {
            text,
            provider_content,
            ..
        } => !text.is_empty() || !provider_content.is_empty(),
        SerializableContent::ToolUse { .. } => true,
        _ => false,
    }
}

impl AgentHook for ChatLifecycleHook {
    async fn on_tool_call_delta(
        &self,
        _ctx: &rig::agent::HookContext,
        event: ToolCallDelta<'_>,
    ) -> ObservationAction {
        self.streamed_tool_call_ids.lock().await.insert(
            event.internal_call_id.to_string(),
            event.tool_call_id.to_string(),
        );
        ObservationAction::continue_run()
    }

    async fn on_text_delta(
        &self,
        _ctx: &rig::agent::HookContext,
        _event: TextDelta<'_>,
    ) -> ObservationAction {
        if self.should_handoff_text_delta() {
            ObservationAction::stop(QUEUED_MESSAGE_HANDOFF_REASON)
        } else {
            ObservationAction::continue_run()
        }
    }

    async fn on_model_turn_finished(
        &self,
        ctx: &rig::agent::HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        let config = self.config.lock().await.clone();
        let input_tokens = crate::checkpoint::input_context_tokens(event.usage);
        let active_tokens = input_tokens.saturating_add(event.usage.output_tokens);
        let should_compact = config.context_compaction_enabled
            && input_tokens > 0
            && self.context_request_compactable.load(Ordering::SeqCst)
            && active_tokens >= self.context_compaction_threshold.load(Ordering::SeqCst) as u64;
        self.response_compaction_turn.store(
            if should_compact { event.turn } else { 0 },
            Ordering::SeqCst,
        );
        // Publish the provider's per-request usage before tool execution or a
        // follow-up model round. The desktop composer uses this event for its
        // live context indicator; the full trace remains Inspector-only.
        if event.usage.has_values() {
            self.context_usage.lock().await.observe(
                usize::try_from(crate::checkpoint::input_context_tokens(event.usage))
                    .unwrap_or(usize::MAX),
            );
            self.events
                .emit(
                    "chat-model-usage",
                    serde_json::json!({
                        "conv_id": self.conv_id,
                        "turn": event.turn,
                        "usage": crate::checkpoint::TaskTokenUsage::from(event.usage),
                    }),
                )
                .ok();
        }
        if let Some(reason) = self.validate_model_tool_calls(event.content).await {
            return ModelTurnAction::stop(reason);
        }
        let mut calls = event
            .content
            .iter()
            .filter_map(|item| {
                let rig::message::AssistantContent::ToolCall(call) = item else {
                    return None;
                };
                Some(crate::tool_approval::ApprovalCall {
                    id: call.id.clone(),
                    tool_name: call.function.name.clone(),
                    args: serde_json::to_string(&call.function.arguments)
                        .unwrap_or_else(|_| "{}".to_string()),
                })
            })
            .collect::<Vec<_>>();
        let has_tool_calls = !calls.is_empty();
        if config.approval_mode == ApprovalMode::Auto && calls.len() >= 2 {
            let definitions = match self.tool_server_handle.as_ref() {
                Some(server) => server.get_tool_defs(None).await.unwrap_or_default(),
                None => Vec::new(),
            };
            calls.retain(|call| {
                super::tool_validation::tool_argument_validation_error(
                    &definitions,
                    &call.tool_name,
                    &call.args,
                )
                .is_none()
            });
        }
        if config.approval_mode == ApprovalMode::Auto && calls.len() >= 2 {
            let Some(decisions) = self
                .wait_for_tool_approval(crate::tool_approval::classify_batch_with_flash(
                    &config, &calls,
                ))
                .await
            else {
                return ModelTurnAction::stop(
                    "Tool calls did not run because the chat was cancelled during approval",
                );
            };
            self.batch_approval_decisions.lock().await.extend(decisions);
        }

        let run_id = ctx.run_id().to_string();
        let (model_request_id, model_observation) = self.finish_model_observation(&event).await;
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::AfterModel,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    context_session: None,
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: event.turn,
                    phase: None,
                    tool_name: None,
                    tool_use_id: None,
                    tool_input: None,
                    tool_response: None,
                    model_observation: Some(model_observation),
                    model_request_id,
                },
            )
            .await;
        if context.is_empty() {
            return ModelTurnAction::continue_run();
        }
        let messages = context.into_all();
        if !has_tool_calls {
            if !self.after_model_hook_continued.swap(true, Ordering::SeqCst) {
                return ModelTurnAction::retry_with_feedback(messages.join("\n\n"));
            }
        } else {
            self.pending_model_context.lock().await.extend(messages);
        }
        ModelTurnAction::continue_run()
    }

    /// Answer a tool call this turn cannot dispatch with an ordinary tool
    /// result instead of failing the run.
    ///
    /// Rig abandons the rejected turn, commits the synthetic result to its own
    /// history, and continues with the next model call, so the model sees what
    /// it got wrong and can repair the call.
    async fn on_invalid_tool_call(
        &self,
        _ctx: &rig::agent::HookContext,
        event: &rig::agent::InvalidToolCallContext,
    ) -> Option<rig::agent::InvalidToolCallAction> {
        let call = super::unavailable_tools::rejected_tool_call(
            &event.chat_history,
            &event.tool_name,
            event.tool_call_id.as_deref(),
            event.args.as_deref(),
        );
        if let Some(reason) = super::tool_validation::rejected_tool_protocol_error(
            &event.chat_history,
            &call,
            self.requires_provider_call_id,
        ) {
            if let Some(reason) = self.stop_for_tool_validation(reason).await {
                return Some(rig::agent::InvalidToolCallAction::stop(reason));
            }
        }
        self.recover_unavailable_tool_call(
            &event.tool_name,
            event.tool_call_id.as_deref(),
            event.internal_call_id.as_deref(),
            event.args.as_deref(),
            &event.available_tools,
            &event.allowed_tools,
            &event.chat_history,
        )
        .await
    }

    async fn on_tool_call(
        &self,
        ctx: &rig::agent::HookContext,
        event: ToolCall<'_>,
    ) -> ToolCallAction {
        if let Some(error) = self.tool_argument_error(event.tool_name, event.args).await {
            return ToolCallAction::skip(error);
        }
        self.note_dispatched_tool_call();
        let run_id = ctx.run_id().to_string();
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::BeforeTool,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    context_session: None,
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: ctx.turn(),
                    phase: None,
                    tool_name: Some(event.tool_name),
                    tool_use_id: event.tool_call_id.or(Some(event.internal_call_id)),
                    tool_input: serde_json::from_str(event.args).ok(),
                    tool_response: None,
                    model_observation: None,
                    model_request_id: None,
                },
            )
            .await;
        let messages = self.split_automation_context(context).await;
        if !messages.is_empty() {
            self.pending_pre_tool_context
                .lock()
                .await
                .insert(event.internal_call_id.to_string(), messages);
        }
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::PermissionRequest,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    context_session: None,
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: ctx.turn(),
                    phase: None,
                    tool_name: Some(event.tool_name),
                    tool_use_id: event.tool_call_id.or(Some(event.internal_call_id)),
                    tool_input: serde_json::from_str(event.args).ok(),
                    tool_response: None,
                    model_observation: None,
                    model_request_id: None,
                },
            )
            .await;
        let permission_context = self.split_automation_context(context).await;
        if !permission_context.is_empty() {
            self.pending_pre_tool_context
                .lock()
                .await
                .entry(event.internal_call_id.to_string())
                .or_default()
                .extend(permission_context);
        }
        let streamed_tool_call_id = self
            .streamed_tool_call_ids
            .lock()
            .await
            .get(event.internal_call_id)
            .cloned();
        let cached_id = event.tool_call_id.or(streamed_tool_call_id.as_deref());
        let cached_decision = if let Some(id) = cached_id {
            self.batch_approval_decisions.lock().await.remove(id)
        } else {
            None
        };
        let decision = if let Some(decision) = cached_decision {
            Some(decision)
        } else {
            let config = self.config.lock().await.clone();
            self.wait_for_tool_approval(crate::tool_approval::classify(
                &config,
                event.tool_name,
                event.args,
            ))
            .await
        };
        match decision {
            None => ToolCallAction::skip(
                "Tool call did not run because the chat was cancelled during approval",
            ),
            Some(crate::tool_approval::ApprovalDecision::Allow) => ToolCallAction::run(),
            Some(crate::tool_approval::ApprovalDecision::Deny(reason)) => ToolCallAction::skip(
                format!("Tool call denied because the tool approval task is disabled: {reason}"),
            ),
            Some(crate::tool_approval::ApprovalDecision::Require(reason)) => {
                let claimed = self.approval_tool_call_ids_claimed.lock().await.clone();
                let snapshot_tool_call_id = if streamed_tool_call_id.is_none() {
                    if let Some(writer) = self.checkpoint_writer.as_ref() {
                        let expected_args =
                            serde_json::from_str::<serde_json::Value>(event.args).ok();
                        writer
                            .live_history()
                            .await
                            .iter()
                            .rev()
                            .find_map(|message| {
                                let rig::completion::Message::Assistant { content, .. } = message
                                else {
                                    return None;
                                };
                                content.iter().find_map(|item| {
                                    let rig::message::AssistantContent::ToolCall(call) = item
                                    else {
                                        return None;
                                    };
                                    (call.function.name == event.tool_name
                                        && expected_args.as_ref() == Some(&call.function.arguments))
                                    .then_some(call.id.clone())
                                    .filter(|id| !claimed.contains(id))
                                })
                            })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let durable_tool_call_id = streamed_tool_call_id
                    .as_deref()
                    .or(snapshot_tool_call_id.as_deref())
                    .or(event.tool_call_id);
                if let Some(id) = durable_tool_call_id {
                    self.approval_tool_call_ids_claimed
                        .lock()
                        .await
                        .insert(id.to_string());
                }
                crate::tool_approval::approval_interrupt(
                    &self.runtime_handle,
                    event.tool_name,
                    durable_tool_call_id,
                    event.args,
                    &reason,
                )
                .map(ToolCallAction::skip)
                .unwrap_or_else(|| {
                    ToolCallAction::skip(format!(
                        "Tool call requires approval but no interactive chat is available: {reason}"
                    ))
                })
            }
        }
    }

    async fn on_tool_result(
        &self,
        ctx: &rig::agent::HookContext,
        event: ToolResultEvent<'_>,
    ) -> ToolResultAction {
        let mut messages = self
            .pending_pre_tool_context
            .lock()
            .await
            .remove(event.internal_call_id)
            .unwrap_or_default();
        let run_id = ctx.run_id().to_string();
        let context = self
            .run_automation_invocation(
                AutomationHookEvent::AfterTool,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    context_session: None,
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: ctx.turn(),
                    phase: None,
                    tool_name: Some(event.tool_name),
                    tool_use_id: event.tool_call_id.or(Some(event.internal_call_id)),
                    tool_input: serde_json::from_str(event.args).ok(),
                    tool_response: Some(event.presentation.render()),
                    model_observation: None,
                    model_request_id: None,
                },
            )
            .await;
        messages.extend(self.split_automation_context(context).await);
        if messages.is_empty() {
            return ToolResultAction::keep();
        }
        let mut content = event.presentation.as_content().clone();
        content.push(rig::message::ToolResultContent::text(messages.join("\n\n")));
        ToolResultAction::rewrite_output(ToolOutput::content(content))
    }

    async fn on_completion_call(
        &self,
        ctx: &rig::agent::HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // Rig emits this event for every model request, including the
        // follow-up request after a tool result. Notify the webview here so
        // its thinking status accurately spans every request round.
        self.events
            .emit(
                "chat-response-started",
                serde_json::json!({ "conv_id": self.conv_id }),
            )
            .ok();
        let prompt = event.prompt;
        let history = event.history;
        let run_id = ctx.run_id().to_string();
        let mut lifecycle_context = Vec::new();
        if !self.session_started_hook_fired.swap(true, Ordering::SeqCst) {
            lifecycle_context.extend(
                self.run_automation_event(AutomationHookEvent::SessionStart, &run_id, event.turn)
                    .await,
            );
        }
        if !self.prompt_submit_hook_fired.swap(true, Ordering::SeqCst) {
            lifecycle_context.extend(
                self.run_automation_event(
                    AutomationHookEvent::UserPromptSubmit,
                    &run_id,
                    event.turn,
                )
                .await,
            );
        }
        let terminal_poll_history =
            crate::terminal::cache_stable_terminal_poll_history(history, prompt);
        let provider_history = terminal_poll_history.as_deref().unwrap_or(history);
        let config = self.config.lock().await.clone();
        let mut messages = provider_history.to_vec();
        if !messages.last().is_some_and(|message| {
            crate::checkpoint::to_serializable(message)
                .has_same_payload(&crate::checkpoint::to_serializable(prompt))
        }) {
            messages.push(prompt.clone());
        }
        let runtime_messages = messages
            .iter()
            .map(crate::checkpoint::to_serializable)
            .collect::<Vec<_>>();
        let tool_defs = match self.tool_server_handle.as_ref() {
            Some(server) => server
                .get_tool_defs(None)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|tool| {
                    self.active_tools
                        .as_ref()
                        .is_none_or(|names| names.contains(&tool.name))
                })
                .collect(),
            None => Vec::new(),
        };
        let overhead = crate::context_compaction::usage::request_overhead_tokens(
            &self.context_system_prompt,
            &tool_defs,
        );
        let model_key = self.context_model_key.clone();
        self.context_usage.lock().await.pending = Some(
            crate::context_compaction::usage::ContextCalibration::request(
                model_key,
                &runtime_messages,
                overhead,
            ),
        );
        let latest_compaction_boundary = latest_context_compaction_boundary(&runtime_messages);
        let has_new_input_after_boundary = latest_compaction_boundary.is_some_and(|index| {
            runtime_messages.iter().skip(index + 1).any(|message| {
                matches!(
                    message,
                    crate::checkpoint::SerializableMessage::User { content, .. }
                        if !content.is_empty()
                )
            })
        });
        let force_after_tool_result = self
            .force_compaction_after_tool_result
            .load(Ordering::SeqCst)
            && runtime_messages.iter().any(|message| match message {
                crate::checkpoint::SerializableMessage::System { .. } => false,
                crate::checkpoint::SerializableMessage::User { content, .. } => {
                    content.iter().any(|item| {
                        matches!(
                            item,
                            crate::checkpoint::SerializableContent::ToolResult { .. }
                        )
                    })
                }
                crate::checkpoint::SerializableMessage::Assistant { .. } => false,
            });
        let request_compactable = terminal_poll_history.is_none()
            && (latest_compaction_boundary.is_none() || has_new_input_after_boundary);
        self.context_request_compactable
            .store(request_compactable, Ordering::SeqCst);
        let measured_compaction = self.take_response_compaction().is_some();
        let should_compact = if terminal_poll_history.is_some() {
            false
        } else if force_after_tool_result {
            self.force_compaction_after_tool_result
                .store(false, Ordering::SeqCst);
            true
        } else if config.context_compaction_enabled
            && request_compactable
            && runtime_messages.len() >= 2
            && measured_compaction
        {
            true
        } else {
            false
        };
        // The stream reducer owns every tool result before Rig starts this
        // completion. Persist the canonical snapshot as-is; `prompt` is only
        // a provider projection and must not be materialized a second time.
        if should_compact {
            let _ = self
                .run_automation_event(AutomationHookEvent::PreCompact, &run_id, event.turn)
                .await;
            if let Err(error) = self.persist_request_checkpoint(prompt, history).await {
                return CompletionCallAction::stop(format!(
                    "openagent:checkpoint-persistence-failed: {error}"
                ));
            }
            if let Some(writer) = &self.checkpoint_writer {
                writer.stage_compaction(prompt, history).await;
            }
            let _ = self
                .run_automation_event(AutomationHookEvent::PostCompact, &run_id, event.turn)
                .await;
            return CompletionCallAction::stop(CONTEXT_COMPACTION_INTERRUPT_REASON);
        }
        if let Err(error) = self.persist_request_checkpoint(prompt, history).await {
            return CompletionCallAction::stop(format!(
                "openagent:checkpoint-persistence-failed: {error}"
            ));
        }
        let mut request_patch = RequestPatch::new();
        let mut has_request_patch = false;
        if let Some(message) = self.turn_control.take_user_message().await {
            let queued = crate::checkpoint::SerializableMessage::User {
                content: vec![crate::checkpoint::SerializableContent::Text {
                    text: message.clone(),
                }],
                tag: Some(crate::checkpoint::AgentMessageTag::QueuedUserMessage),
            };
            if let Some(writer) = &self.checkpoint_writer {
                writer.append_stream_message(queued.clone()).await;
            }
            request_patch = RequestPatch::new().context(rig::completion::Document {
                id: format!("queued-user-message-{}", event.turn),
                text: message,
                additional_props: HashMap::new(),
            });
            has_request_patch = true;
        }
        let mut automation_context = std::mem::take(&mut *self.pending_model_context.lock().await);
        let mut consumed_mcp_app_context = false;
        if let Some(store) = &self.mcp_app_model_context {
            if let Some(value) = store.lock().await.remove(&self.conv_id) {
                consumed_mcp_app_context = true;
                automation_context.push(format!(
                    "MCP App model context update:\n{}",
                    serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
                ));
            }
        }
        if let Some(writer) = &self.checkpoint_writer {
            let memory = writer.conversation_memory.lock().await.clone();
            if let Some(memory) = memory {
                if let Some(value) = memory
                    .take_mcp_app_model_context(self.conv_id.clone())
                    .await
                    .unwrap_or(None)
                {
                    if !consumed_mcp_app_context {
                        automation_context.push(format!(
                            "MCP App model context update:\n{}",
                            serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
                        ));
                    }
                }
            }
        }
        automation_context.extend(lifecycle_context);
        let (model_request_id, model_observation) = self.begin_model_observation(&messages).await;
        automation_context.extend(
            self.run_automation_invocation(
                AutomationHookEvent::BeforeModel,
                crate::automation_hooks::AutomationHookInvocation {
                    conversation_id: &self.conv_id,
                    execution_id: &self.execution_id,
                    branch_id: self.branch_id(),
                    context_session: None,
                    parent_conv_id: self.parent_conv_id.as_deref(),
                    role_id: self.role_id.as_deref(),
                    run_id: &run_id,
                    turn: event.turn,
                    phase: None,
                    tool_name: None,
                    tool_use_id: None,
                    tool_input: None,
                    tool_response: None,
                    model_observation: Some(model_observation),
                    model_request_id: Some(model_request_id),
                },
            )
            .await
            .into_all(),
        );
        for (index, text) in automation_context.into_iter().enumerate() {
            request_patch = request_patch.context(rig::completion::Document {
                id: format!("automation-hook-{}-{index}", event.turn),
                text,
                additional_props: HashMap::new(),
            });
            has_request_patch = true;
        }
        if let Some(history) = terminal_poll_history {
            request_patch = request_patch.history(history);
            request_patch = request_patch.tool_choice(TERMINAL_POLL_TOOL_CHOICE);
            has_request_patch = true;
        }
        // A poll continuation round advertises the ordinary active surface: the
        // continuation requirement lives in the polling tool's instruction, not
        // in narrowing what the model may call.
        let active_tools = if let Some(tool_server) = &self.tool_server_handle {
            let mut names = self
                .active_tools
                .as_deref()
                .map(|tools| tools.to_vec())
                .unwrap_or_default();
            let allow_view_image = names.iter().any(|name| name == "view_image");
            if let Ok(definitions) = tool_server.get_tool_defs(None).await {
                crate::agent_plugins::extend_advertised_tool_names(
                    &config,
                    &mut names,
                    definitions.into_iter().map(|definition| definition.name),
                    |name| !(name == "view_image" && !allow_view_image),
                );
            }
            Some(names)
        } else {
            self.active_tools.as_deref().map(|tools| tools.to_vec())
        };
        if let Some(active_tools) = active_tools {
            request_patch = request_patch.active_tools(active_tools);
            has_request_patch = true;
        }
        if has_request_patch {
            return CompletionCallAction::patch(request_patch);
        }
        CompletionCallAction::continue_run()
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::CompletionCall
                | StepEventKind::ModelTurnFinished
                | StepEventKind::ToolCall
                | StepEventKind::ToolResult
                | StepEventKind::ToolCallDelta
                | StepEventKind::TextDelta
        )
    }
}
