use crate::checkpoint::SerializableContent;
use crate::state::OpenAgentRuntime;
use crate::{AgentInputRequest, CreateConversationRequest};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct ChannelConversationRouter {
    runtime: Arc<OpenAgentRuntime>,
    platform: &'static str,
    state_path: PathBuf,
    state: Arc<Mutex<ChannelConversationState>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ChannelConversationState {
    #[serde(default)]
    conversations: HashMap<String, ConversationLink>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ConversationLink {
    conversation_id: String,
    workspace: String,
}

impl ChannelConversationRouter {
    pub(super) async fn load(
        runtime: Arc<OpenAgentRuntime>,
        platform: &'static str,
        state_path: PathBuf,
    ) -> Result<Self, String> {
        let state = read_json_optional(&state_path).await?.unwrap_or_default();
        Ok(Self {
            runtime,
            platform,
            state_path,
            state: Arc::new(Mutex::new(state)),
        })
    }

    pub(super) async fn handle_text(
        &self,
        peer_key: &str,
        identity: &str,
        text: &str,
        max_chars: usize,
    ) -> Result<Vec<String>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        if text == "/whoami" {
            return Ok(vec![format!("{} ID: {identity}", self.platform)]);
        }
        if text == "/help" {
            return Ok(vec![format!(
                "OpenAgent {} commands:\n/new — start a new conversation\n/whoami — show this channel identity\n/help — show commands",
                self.platform
            )]);
        }

        let workspace = self
            .runtime
            .state()
            .current_workspace
            .lock()
            .await
            .clone()
            .filter(|workspace| !workspace.trim().is_empty())
            .ok_or("OpenAgent has no active workspace")?;
        let facade = self.runtime.facade();
        let mut state = self.state.lock().await;

        if text == "/new" {
            let link = create_conversation(&facade, self.platform, identity, &workspace).await?;
            state.conversations.insert(peer_key.to_string(), link);
            write_private_json(&self.state_path, &*state).await?;
            return Ok(vec!["Started a new OpenAgent conversation.".to_string()]);
        }

        let link = match state.conversations.get(peer_key) {
            Some(link)
                if link.workspace == workspace
                    && facade
                        .conversation(link.conversation_id.clone())
                        .await?
                        .is_some() =>
            {
                link.clone()
            }
            _ => {
                let link =
                    create_conversation(&facade, self.platform, identity, &workspace).await?;
                state
                    .conversations
                    .insert(peer_key.to_string(), link.clone());
                write_private_json(&self.state_path, &*state).await?;
                link
            }
        };

        let assistant_message_id = Uuid::new_v4().to_string();
        facade
            .submit_agent_input(AgentInputRequest {
                conv_id: link.conversation_id.clone(),
                text: text.to_string(),
                parent_checkpoint_id: None,
                branch_id: None,
                attachments: Vec::new(),
                model_binding: None,
                user_message_id: Some(Uuid::new_v4().to_string()),
                assistant_message_id: Some(assistant_message_id.clone()),
            })
            .await?;
        let checkpoints = facade
            .renderable_checkpoints(link.conversation_id.clone())
            .await?;
        let response = checkpoints
            .iter()
            .rev()
            .flat_map(|checkpoint| checkpoint.data.messages.iter().rev())
            .find(|item| item.id == assistant_message_id)
            .map(|item| render_message_text(&item.content))
            .filter(|response| !response.trim().is_empty())
            .ok_or("OpenAgent completed without a text response")?;
        Ok(split_message(&response, max_chars))
    }
}

pub(super) fn is_allowed(allowlist: &[String], identity: &str) -> bool {
    allowlist.is_empty() || allowlist.iter().any(|allowed| allowed == identity)
}

pub(super) fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0;
    for character in text.chars() {
        if current_len == max_chars {
            chunks.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current.push(character);
        current_len += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn render_message_text(content: &[SerializableContent]) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            SerializableContent::Text { text } => Some(text.as_str()),
            SerializableContent::RuntimeError { reason }
            | SerializableContent::RuntimeInterrupted { reason } => Some(reason.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn create_conversation(
    facade: &crate::commands::OpenAgentFacade,
    platform: &str,
    identity: &str,
    workspace: &str,
) -> Result<ConversationLink, String> {
    let conversation_id = Uuid::new_v4().to_string();
    facade
        .create_conversation(CreateConversationRequest {
            id: conversation_id.clone(),
            title: format!("{platform} · {identity}"),
            workspace: workspace.to_string(),
            parent_conv_id: None,
            role_id: None,
        })
        .await?;
    Ok(ConversationLink {
        conversation_id,
        workspace: workspace.to_string(),
    })
}

async fn read_json_optional<T: for<'de> Deserialize<'de>>(
    path: &Path,
) -> Result<Option<T>, String> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read {}: {error}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("Invalid {}: {error}", path.display()))
}

async fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| format!("Failed to create {}: {error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    tokio::fs::write(path, bytes)
        .await
        .map_err(|error| format!("Failed to write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|error| format!("Failed to protect {}: {error}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_allowlist_allows_and_non_empty_list_matches_exactly() {
        assert!(is_allowed(&[], "abc"));
        assert!(is_allowed(&["abc".into()], "abc"));
        assert!(!is_allowed(&["abc".into()], "ABC"));
    }

    #[test]
    fn split_message_preserves_unicode_codepoints() {
        assert_eq!(split_message("你好吗abc", 3), vec!["你好吗", "abc"]);
    }
}
