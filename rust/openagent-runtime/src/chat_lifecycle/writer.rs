//! writer responsibilities for the shared chat lifecycle.

use super::*;

impl PromptCheckpointWriter {
    pub(super) fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }

    pub(crate) fn new(
        conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
        conversation_histories: Arc<Mutex<HashMap<String, Vec<SerializableMessage>>>>,
        conversation_snapshots: Arc<Mutex<HashMap<String, CheckpointData>>>,
        conv_id: String,
        parent_checkpoint_id: Option<String>,
        initial_display_messages: Vec<CheckpointMessage>,
    ) -> Self {
        Self {
            conversation_memory,
            conversation_histories,
            conversation_snapshots,
            conv_id,
            branch_id: None,
            select_active_tip: true,
            assistant_message_id: None,
            turn_response_message_id: None,
            provider_roles: Arc::new(Vec::new()),
            state: Arc::new(Mutex::new(PromptCheckpointState {
                parent_checkpoint_id,
                initial_display_messages,
                ..Default::default()
            })),
            snapshot_update_lock: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) fn with_branch_id(mut self, branch_id: Option<String>) -> Self {
        self.branch_id = branch_id;
        self
    }

    pub(crate) fn with_select_active_tip(mut self, select_active_tip: bool) -> Self {
        self.select_active_tip = select_active_tip;
        self
    }

    pub(crate) fn with_assistant_message_id(
        mut self,
        assistant_message_id: Option<String>,
    ) -> Self {
        self.assistant_message_id = assistant_message_id;
        self
    }

    pub(crate) fn with_turn_response_message_id(
        mut self,
        turn_response_message_id: Option<String>,
    ) -> Self {
        self.turn_response_message_id = turn_response_message_id;
        self
    }

    pub(crate) fn with_provider_roles(mut self, roles: Vec<ProviderRoleReference>) -> Self {
        self.provider_roles = Arc::new(roles);
        self
    }
}
