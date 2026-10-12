//! Content-free identity of the selected branch's durable context stage.
use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ContextSession {
    pub version: u32,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_message_id: Option<String>,
}

fn session_id(conversation: &str, branch: Option<&str>, boundary: Option<&str>) -> String {
    let identity = serde_json::to_vec(&(
        "openagent-context-session-v1",
        conversation,
        branch,
        boundary,
    ))
    .expect("string-only session identity");
    format!("{:x}", Sha256::digest(identity))
}

fn from_snapshot(
    conversation: &str,
    branch: Option<&str>,
    messages: &[CheckpointMessage],
    unpersisted: Option<&str>,
) -> ContextSession {
    // A legacy system summary and its tagged user replay are one boundary.
    // Only Runtime-tagged summaries count; authored text containing the marker
    // and the UI compaction notice cannot manufacture a context transition.
    let mut boundaries = messages.iter().rev().filter(|message| {
        Some(message.id.as_str()) != unpersisted
            && message
                .tags
                .contains(&crate::checkpoint::AgentMessageTag::ContextCompaction)
            && (message.role == "system"
                || message.role == "user"
                    && message.content.iter().any(|content| {
                        matches!(content, SerializableContent::Text { text }
                            if crate::checkpoint::is_context_compaction_system_message(text))
                    }))
    });
    let current = boundaries.next().map(|message| message.id.as_str());
    let previous = boundaries.next().map(|message| message.id.as_str());
    ContextSession {
        version: 1,
        id: session_id(conversation, branch, current),
        previous_id: current.map(|_| session_id(conversation, branch, previous)),
        compaction_message_id: current.map(str::to_string),
    }
}

impl PromptCheckpointWriter {
    pub(super) async fn context_session(&self) -> ContextSession {
        let _update = self.snapshot_update_lock.lock().await;
        let unpersisted = self
            .state
            .lock()
            .await
            .unpersisted_compaction_message_id
            .clone();
        let snapshots = self.conversation_snapshots.lock().await;
        let messages = snapshots
            .get(&self.conv_id)
            .map(|snapshot| snapshot.messages.as_slice())
            .unwrap_or(&[]);
        from_snapshot(
            &self.conv_id,
            self.branch_id.as_deref(),
            messages,
            unpersisted.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::AgentMessageTag;

    fn boundary(id: &str) -> CheckpointMessage {
        let mut message = CheckpointMessage::from_provider(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "## Compacted Conversation Context\n\nprivate summary".into(),
            }],
            tag: Some(AgentMessageTag::ContextCompaction),
        });
        message.id = id.into();
        message
    }

    #[test]
    fn sessions_follow_branch_and_successful_compaction_without_content() {
        let root = from_snapshot("conversation", Some("branch"), &[], None);
        let first = boundary("first-boundary");
        let stage = from_snapshot("conversation", Some("branch"), &[first.clone()], None);
        assert_ne!(root.id, stage.id);
        assert_eq!(
            root,
            from_snapshot(
                "conversation",
                Some("branch"),
                &[first.clone()],
                Some("first-boundary")
            )
        );
        assert_eq!(stage.previous_id.as_deref(), Some(root.id.as_str()));
        let next = from_snapshot(
            "conversation",
            Some("branch"),
            &[first, boundary("next")],
            None,
        );
        assert_eq!(next.previous_id.as_deref(), Some(stage.id.as_str()));
        assert_ne!(stage.id, next.id);
        assert_ne!(
            stage.id,
            from_snapshot(
                "conversation",
                Some("fork"),
                &[boundary("first-boundary")],
                None
            )
            .id
        );
        assert_ne!(
            root.id,
            from_snapshot("child", Some("branch"), &[], None).id
        );
        let encoded = serde_json::to_string(&next).unwrap();
        assert!(!encoded.contains("private"));
        assert_eq!(next.id.len(), 64);
    }

    #[test]
    fn legacy_replay_and_authored_marker_do_not_create_extra_sessions() {
        let root = from_snapshot("conversation", Some("branch"), &[], None);
        let mut authored = boundary("authored");
        authored.tags.clear();
        assert_eq!(
            root,
            from_snapshot("conversation", Some("branch"), &[authored], None)
        );
        let mut summary = boundary("legacy-summary");
        summary.role = "system".into();
        let expected = from_snapshot("conversation", Some("branch"), &[summary.clone()], None);
        let replay = CheckpointMessage::from_provider(SerializableMessage::User {
            content: vec![SerializableContent::Text {
                text: "continue".into(),
            }],
            tag: Some(AgentMessageTag::ContextCompaction),
        });
        assert_eq!(
            expected,
            from_snapshot("conversation", Some("branch"), &[summary, replay], None)
        );
    }

    #[tokio::test]
    async fn restored_and_resumed_writers_reuse_durable_session_identity() {
        let snapshots = Arc::new(Mutex::new(HashMap::from([(
            "conversation".into(),
            CheckpointData {
                messages: vec![boundary("durable-boundary")],
                file_change_ids: Vec::new(),
                phase: None,
                flow: None,
            },
        )])));
        let make_writer = || {
            PromptCheckpointWriter::new(
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(HashMap::new())),
                snapshots.clone(),
                "conversation".into(),
                None,
                Vec::new(),
            )
            .with_branch_id(Some("branch".into()))
        };
        let first = make_writer().with_assistant_message_id(Some("first-output".into()));
        let resume = make_writer().with_assistant_message_id(Some("resume-output".into()));
        assert_eq!(
            first.context_session().await,
            resume.context_session().await
        );
        let restored: CheckpointData = serde_json::from_str(
            &serde_json::to_string(&snapshots.lock().await["conversation"]).unwrap(),
        )
        .unwrap();
        snapshots
            .lock()
            .await
            .insert("conversation".into(), restored);
        assert_eq!(
            first.context_session().await,
            make_writer().context_session().await
        );
    }
}
