//! hook responsibilities for the shared chat lifecycle.

use super::*;

impl ChatLifecycleHook {
    pub(super) async fn persist_request_checkpoint(
        &self,
        prompt: &rig::completion::Message,
        history: &[rig::completion::Message],
    ) -> Result<(), String> {
        let Some(writer) = &self.checkpoint_writer else {
            return Ok(());
        };
        let previous = writer.latest_checkpoint_id().await;
        writer.persist(prompt, history).await?;
        if let Some(checkpoint_id) = writer.latest_checkpoint_id().await {
            if previous.as_ref() != Some(&checkpoint_id) {
                let memory = writer.conversation_memory.lock().await;
                if let Some(memory) = memory.as_ref() {
                    match memory
                        .get_live_file_changes(self.conv_id.clone(), checkpoint_id)
                        .await
                    {
                        Ok(changes) => {
                            for change in changes {
                                self.events
                                    .emit(
                                        "chat-file-change",
                                        serde_json::json!({
                                            "conv_id": self.conv_id,
                                            "branch_id": writer.branch_id,
                                            "change": change,
                                        }),
                                    )
                                    .ok();
                            }
                        }
                        Err(error) => {
                            tracing::warn!(conv_id = %self.conv_id, %error, "Failed to project live file changes")
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn branch_id(&self) -> Option<&str> {
        self.checkpoint_writer
            .as_ref()
            .and_then(|writer| writer.branch_id.as_deref())
    }

    pub(crate) fn new(
        config: Arc<Mutex<Config>>,
        runtime_handle: SharedRuntimeHandle,
        events: RuntimeEventEmitter,
        conv_id: String,
        checkpoint_writer: Option<PromptCheckpointWriter>,
        force_compaction_after_tool_result: bool,
        context_compaction_threshold: usize,
        turn_control: Arc<ChatCancellation>,
        workspace: WorkspaceArc,
        process_sandbox: Option<SharedProcessSandbox>,
    ) -> Self {
        Self {
            execution_id: uuid::Uuid::new_v4().to_string(),
            model_identity: None,
            model_request_id: Arc::new(Mutex::new(None)),
            config,
            runtime_handle,
            events,
            conv_id,
            parent_conv_id: None,
            role_id: None,
            checkpoint_writer,
            turn_control,
            workspace,
            process_sandbox,
            plugin_roots: None,
            context_compaction_threshold: Arc::new(AtomicUsize::new(context_compaction_threshold)),
            context_usage: Arc::new(Mutex::new(Default::default())),
            response_compaction_turn: Arc::new(AtomicUsize::new(0)),
            context_request_compactable: Arc::new(AtomicBool::new(false)),
            context_system_prompt: String::new(),
            context_model_key: String::new(),
            active_tools: None,
            tool_server_handle: None,
            requires_provider_call_id: false,
            tool_validation_failure: Arc::new(Mutex::new(None)),
            force_compaction_after_tool_result: Arc::new(AtomicBool::new(
                force_compaction_after_tool_result,
            )),
            streamed_tool_call_ids: Arc::new(Mutex::new(HashMap::new())),
            unavailable_tool_call_recoveries: Arc::new(AtomicUsize::new(0)),
            unavailable_tool_calls: Arc::new(Mutex::new(HashMap::new())),
            approval_tool_call_ids_claimed: Arc::new(Mutex::new(HashSet::new())),
            batch_approval_decisions: Arc::new(Mutex::new(HashMap::new())),
            pending_pre_tool_context: Arc::new(Mutex::new(HashMap::new())),
            pending_model_context: Arc::new(Mutex::new(Vec::new())),
            mcp_app_model_context: None,
            after_model_hook_continued: Arc::new(AtomicBool::new(false)),
            session_started_hook_fired: Arc::new(AtomicBool::new(false)),
            prompt_submit_hook_fired: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn with_plugin_roots(
        mut self,
        plugin_roots: Option<crate::agent_plugins::AgentPluginRoots>,
    ) -> Self {
        self.plugin_roots = plugin_roots;
        self
    }

    pub(crate) fn with_conversation_context(
        mut self,
        parent_conv_id: Option<String>,
        role_id: Option<String>,
    ) -> Self {
        self.parent_conv_id = parent_conv_id;
        self.role_id = role_id;
        self
    }

    pub(crate) fn with_mcp_app_context_store(
        mut self,
        context_store: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    ) -> Self {
        self.mcp_app_model_context = Some(context_store);
        self
    }

    pub(crate) fn with_active_tools(mut self, active_tools: Vec<String>) -> Self {
        self.active_tools = Some(Arc::new(active_tools));
        self
    }

    pub(crate) fn with_tool_server_handle(
        mut self,
        tool_server_handle: rig::tool::server::ToolServerHandle,
    ) -> Self {
        self.tool_server_handle = Some(tool_server_handle);
        self
    }

    pub(crate) fn tool_context(&self) -> rig::tool::ToolContext {
        self.tool_server_handle
            .as_ref()
            .map(crate::mcp::tool_context)
            .unwrap_or_default()
    }

    pub(crate) fn with_tool_call_protocol(mut self, agent: &crate::config::AgentConfig) -> Self {
        self.model_identity = Some((agent.provider.clone(), agent.model.clone()));
        self.context_model_key = format!(
            "{}:{}:{}:{}:{:?}",
            agent.provider_id, agent.provider, agent.model, agent.base_url, agent.openai_api_mode
        );
        self.requires_provider_call_id = matches!(agent.provider.as_str(), "chatgpt" | "xai")
            || (agent.provider == "openai"
                && agent.openai_api_mode == crate::config::OpenAiApiMode::Responses);
        self
    }

    pub(super) fn should_handoff_text_delta(&self) -> bool {
        self.turn_control.has_queued_message_pending()
    }

    pub(super) async fn wait_for_tool_approval<T>(
        &self,
        approval: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        if self.turn_control.is_cancelled() {
            return None;
        }

        let mut cancellation_rx = self.turn_control.subscribe();
        tokio::select! {
            biased;
            _ = cancellation_rx.wait_for(|cancelled| *cancelled) => None,
            decision = approval => Some(decision),
        }
    }

    pub(crate) fn set_context_compaction_threshold(&self, threshold: usize) {
        self.context_compaction_threshold
            .store(threshold, Ordering::SeqCst);
        self.response_compaction_turn.store(0, Ordering::SeqCst);
        self.context_request_compactable
            .store(false, Ordering::SeqCst);
    }

    pub(crate) async fn with_context_usage(
        mut self,
        system_prompt: &str,
        memory: Option<&ConversationMemory>,
    ) -> Self {
        self.context_system_prompt = system_prompt.to_string();
        if let Some(memory) = memory {
            match memory.get_context_calibrations(self.conv_id.clone()).await {
                Ok(measurements) => self.context_usage.lock().await.measurements = measurements,
                Err(error) => {
                    tracing::warn!(%error, "context diagnostic calibration unavailable")
                }
            }
        }
        self
    }

    pub(crate) fn take_response_compaction(&self) -> Option<usize> {
        let turn = self.response_compaction_turn.swap(0, Ordering::SeqCst);
        (turn != 0).then_some(turn)
    }

    pub(crate) async fn context_calibration(
        &self,
    ) -> Option<crate::context_compaction::usage::ContextCalibration> {
        self.context_usage.lock().await.measurements.last().cloned()
    }

    pub(crate) async fn compaction_reserved_tokens(&self, include_replay: bool) -> usize {
        let definitions = match self.tool_server_handle.as_ref() {
            Some(server) => server.get_tool_defs(None).await.unwrap_or_default(),
            None => Vec::new(),
        };
        let replay = match self.checkpoint_writer.as_ref().filter(|_| include_replay) {
            Some(writer) => writer.latest_text_user_prompt().await,
            None => None,
        };
        crate::context_compaction::usage::request_overhead_tokens("", &definitions).saturating_add(
            replay.map_or(0, |message| {
                crate::context_compaction::estimate_tokens(&[to_serializable(&message)], "")
            }),
        )
    }

    pub(crate) async fn record_streamed_tool_call(
        &self,
        internal_call_id: &str,
        provider_tool_call_id: &str,
    ) {
        self.streamed_tool_call_ids.lock().await.insert(
            internal_call_id.to_string(),
            provider_tool_call_id.to_string(),
        );
    }
}
