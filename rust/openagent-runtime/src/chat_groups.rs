//! Optional chat-group collaboration capability.
//!
//! Groups are a durable message log separate from conversation checkpoints.
//! `chat_group_start` records the group and its requested role roster; later
//! sends lazily create and wake only the explicit targets.

use crate::cancellation::register_child_cancellation;
use crate::checkpoint::{BranchMeta, ConversationMeta};
use crate::commands::OpenAgentFacade;
use crate::config::Config;
use crate::conversation_memory::ConversationMemory;
use crate::state::{OpenAgentRuntime, SharedRuntimeHandle};
use crate::tools::{ToolCallError, WorkspaceArc, ACTIVE_CONV_ID};
use openagent_protocol::AgentInputRequest;
use rig::tool::{Tool, ToolContext};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const MAX_READ_WAIT_SECS: u64 = 60;
const DEFAULT_READ_WAIT_SECS: u64 = 10;
const DEFAULT_READ_LIMIT: usize = 50;
const MAX_READ_LIMIT: usize = 200;
const DEFAULT_ROLE_NAME: &str = "OpenAgent";
const GROUP_WAKE_RETRY_LIMIT: usize = 20;
const GROUP_WAKE_RETRY_DELAY: Duration = Duration::from_millis(100);

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn is_active_run_conflict(error: &str) -> bool {
    error.contains("already active for this conversation")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroup {
    pub id: String,
    pub workspace: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroupMember {
    pub id: String,
    pub group_id: String,
    pub conversation_id: String,
    /// Dedicated branch used for this group's role wake-ups.
    /// Legacy members are populated lazily on their first wake-up.
    pub branch_id: Option<String>,
    pub role_id: Option<String>,
    pub role_name: String,
    pub joined_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatGroupRoleTarget {
    pub role_id: String,
    pub role_name: String,
    pub position: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGroupMessage {
    pub id: String,
    pub group_id: String,
    pub seq: i64,
    pub sender_type: String,
    pub sender_id: Option<String>,
    pub content: String,
    pub mentions: Vec<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessageSendResult {
    pub conversation_id: String,
    pub accepted: bool,
}

fn ensure_enabled(
    config: &Arc<Mutex<Config>>,
) -> impl std::future::Future<Output = Result<(), ToolCallError>> + '_ {
    async move {
        let plugin_enabled = {
            let config_guard = config.lock().await;
            crate::config::agent_plugin_enabled(&config_guard, crate::agent_plugins::CHAT_GROUPS_ID)
        };
        if plugin_enabled {
            Ok(())
        } else {
            Err(ToolCallError("Chat groups are disabled in settings".into()))
        }
    }
}

impl ConversationMemory {
    pub async fn get_chat_group(&self, group_id: String) -> anyhow::Result<Option<ChatGroup>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            conn.query_row(
                "SELECT id, workspace, title, created_at, updated_at FROM chat_groups WHERE id = ?1",
                rusqlite::params![group_id],
                |row| {
                    Ok(ChatGroup {
                        id: row.get(0)?,
                        workspace: row.get(1)?,
                        title: row.get(2)?,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn conversation_workspace(
        &self,
        conversation_id: String,
    ) -> anyhow::Result<Option<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            conn.query_row(
                "SELECT workspace FROM conversations WHERE id = ?1",
                rusqlite::params![conversation_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn list_chat_group_conversation_senders(
        &self,
        group_id: String,
    ) -> anyhow::Result<Vec<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT DISTINCT sender_id FROM chat_group_messages WHERE group_id = ?1 AND sender_type = 'conversation' AND sender_id IS NOT NULL",
            )?;
            let rows = stmt.query_map(rusqlite::params![group_id], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
        })
        .await?
    }

    pub async fn find_conversation_for_role_name(
        &self,
        workspace: String,
        role_name: String,
    ) -> anyhow::Result<Option<ConversationMeta>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            conn.query_row(
                "SELECT c.id, c.title, c.workspace, c.created_at, c.updated_at, c.pinned, c.is_last_active, c.parent_conv_id, c.compacted_from_conv_id, c.flow_kind, c.flow_status, c.role_id
                 FROM conversations c
                 JOIN agent_roles r ON r.id = c.role_id
                 WHERE c.workspace = ?1 AND r.name = ?2 COLLATE NOCASE
                 ORDER BY c.updated_at DESC, c.id DESC
                 LIMIT 1",
                rusqlite::params![workspace, role_name],
                |row| {
                    Ok(ConversationMeta {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        workspace: row.get(2)?,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                        pinned: row.get::<_, i64>(5)? != 0,
                        is_last_active: row.get::<_, i64>(6).unwrap_or(0) != 0,
                        parent_conv_id: row.get(7).unwrap_or(None),
                        compacted_from_conv_id: row.get(8).unwrap_or(None),
                        flow_kind: row.get(9).unwrap_or(None),
                        flow_status: row.get(10).unwrap_or(None),
                        role_id: row.get(11).unwrap_or(None),
                    })
                },
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .await?
    }

    pub async fn create_chat_group(
        &self,
        workspace: String,
        title: String,
    ) -> anyhow::Result<ChatGroup> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let id = uuid::Uuid::new_v4().to_string();
            let now = now_millis();
            conn.execute(
                "INSERT INTO chat_groups (id, workspace, title, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
                rusqlite::params![id, workspace, title, now],
            )?;
            Ok(ChatGroup { id, workspace, title, created_at: now, updated_at: now })
        })
        .await?
    }

    pub async fn list_chat_groups(
        &self,
        workspace: Option<String>,
    ) -> anyhow::Result<Vec<ChatGroup>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, workspace, title, created_at, updated_at FROM chat_groups WHERE (?1 IS NULL OR workspace = ?1) ORDER BY updated_at DESC, id DESC",
            )?;
            let rows = stmt.query_map(rusqlite::params![workspace], |row| {
                Ok(ChatGroup {
                    id: row.get(0)?, workspace: row.get(1)?, title: row.get(2)?,
                    created_at: row.get(3)?, updated_at: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }

    pub(crate) async fn replace_chat_group_roles(
        &self,
        group_id: String,
        roles: Vec<(String, String)>,
    ) -> anyhow::Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = rusqlite::Connection::open(db_path)?;
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM chat_group_roles WHERE group_id = ?1",
                rusqlite::params![group_id],
            )?;
            let now = now_millis();
            for (position, (role_id, role_name)) in roles.into_iter().enumerate() {
                tx.execute(
                    "INSERT INTO chat_group_roles (id, group_id, role_id, role_name, position, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        uuid::Uuid::new_v4().to_string(),
                        group_id,
                        role_id,
                        role_name,
                        position as i64,
                        now
                    ],
                )?;
            }
            tx.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub(crate) async fn list_chat_group_roles(
        &self,
        group_id: String,
    ) -> anyhow::Result<Vec<ChatGroupRoleTarget>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT role_id, role_name, position FROM chat_group_roles WHERE group_id = ?1 ORDER BY position, id",
            )?;
            let rows = stmt.query_map(rusqlite::params![group_id], |row| {
                Ok(ChatGroupRoleTarget {
                    role_id: row.get(0)?,
                    role_name: row.get(1)?,
                    position: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }

    pub async fn delete_chat_group(&self, group_id: String) -> anyhow::Result<()> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = rusqlite::Connection::open(db_path)?;
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM chat_group_messages WHERE group_id = ?1",
                rusqlite::params![group_id],
            )?;
            tx.execute(
                "DELETE FROM chat_group_members WHERE group_id = ?1",
                rusqlite::params![group_id],
            )?;
            tx.execute(
                "DELETE FROM chat_group_roles WHERE group_id = ?1",
                rusqlite::params![group_id],
            )?;
            tx.execute(
                "DELETE FROM chat_groups WHERE id = ?1",
                rusqlite::params![group_id],
            )?;
            tx.commit()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    pub async fn add_chat_group_member(
        &self,
        group_id: String,
        conversation_id: String,
        role_id: Option<String>,
        role_name: String,
    ) -> anyhow::Result<ChatGroupMember> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let id = uuid::Uuid::new_v4().to_string();
            let now = now_millis();
            conn.execute(
                "INSERT INTO chat_group_members (id, group_id, conversation_id, role_id, role_name, joined_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(group_id, conversation_id) DO UPDATE SET role_id = excluded.role_id, role_name = excluded.role_name",
                rusqlite::params![id, group_id, conversation_id, role_id, role_name, now],
            )?;
            conn.query_row(
                "SELECT id, group_id, conversation_id, branch_id, role_id, role_name, joined_at FROM chat_group_members WHERE group_id = ?1 AND conversation_id = ?2",
                rusqlite::params![group_id, conversation_id],
                |row| Ok(ChatGroupMember {
                    id: row.get(0)?, group_id: row.get(1)?, conversation_id: row.get(2)?,
                    branch_id: row.get(3)?, role_id: row.get(4)?, role_name: row.get(5)?, joined_at: row.get(6)?,
                }),
            ).map_err(Into::into)
        })
        .await?
    }

    pub async fn list_chat_group_members(
        &self,
        group_id: String,
    ) -> anyhow::Result<Vec<ChatGroupMember>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT members.id, members.group_id, members.conversation_id,
                        members.branch_id,
                        COALESCE(members.role_id, conversations.role_id),
                        CASE WHEN members.role_name IS NULL OR members.role_name = '' OR members.role_name = 'role'
                             THEN COALESCE(roles.name, conversations.title, 'role')
                             ELSE members.role_name END,
                        members.joined_at
                 FROM chat_group_members AS members
                 LEFT JOIN conversations ON conversations.id = members.conversation_id
                 LEFT JOIN agent_roles AS roles ON roles.id = COALESCE(members.role_id, conversations.role_id)
                 WHERE members.group_id = ?1
                 ORDER BY members.joined_at, members.id",
            )?;
            let rows = stmt.query_map(rusqlite::params![group_id], |row| {
                Ok(ChatGroupMember {
                    id: row.get(0)?, group_id: row.get(1)?, conversation_id: row.get(2)?,
                    branch_id: row.get(3)?, role_id: row.get(4)?, role_name: row.get(5)?, joined_at: row.get(6)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }

    pub async fn set_chat_group_member_branch(
        &self,
        member_id: String,
        branch_id: String,
    ) -> anyhow::Result<Option<ChatGroupMember>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            conn.execute(
                "UPDATE chat_group_members SET branch_id = ?1 WHERE id = ?2",
                rusqlite::params![branch_id, member_id],
            )?;
            conn.query_row(
                "SELECT members.id, members.group_id, members.conversation_id,
                        members.branch_id,
                        COALESCE(members.role_id, conversations.role_id),
                        CASE WHEN members.role_name IS NULL OR members.role_name = '' OR members.role_name = 'role'
                             THEN COALESCE(roles.name, conversations.title, 'role')
                             ELSE members.role_name END,
                        members.joined_at
                 FROM chat_group_members AS members
                 LEFT JOIN conversations ON conversations.id = members.conversation_id
                 LEFT JOIN agent_roles AS roles ON roles.id = COALESCE(members.role_id, conversations.role_id)
                 WHERE members.id = ?1",
                rusqlite::params![member_id],
                |row| Ok(ChatGroupMember {
                    id: row.get(0)?, group_id: row.get(1)?, conversation_id: row.get(2)?,
                    branch_id: row.get(3)?, role_id: row.get(4)?, role_name: row.get(5)?, joined_at: row.get(6)?,
                }),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
    }

    pub async fn append_chat_group_message(
        &self,
        group_id: String,
        sender_type: String,
        sender_id: Option<String>,
        content: String,
        mentions: Vec<String>,
    ) -> anyhow::Result<ChatGroupMessage> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = rusqlite::Connection::open(db_path)?;
            let tx = conn.transaction()?;
            let seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_group_messages WHERE group_id = ?1",
                rusqlite::params![group_id], |row| row.get(0),
            )?;
            let id = uuid::Uuid::new_v4().to_string();
            let created_at = now_millis();
            let mentions_json = serde_json::to_string(&mentions)?;
            tx.execute(
                "INSERT INTO chat_group_messages (id, group_id, seq, sender_type, sender_id, content, mentions, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![id, group_id, seq, sender_type, sender_id, content, mentions_json, created_at],
            )?;
            tx.execute("UPDATE chat_groups SET updated_at = ?1 WHERE id = ?2", rusqlite::params![created_at, group_id])?;
            tx.commit()?;
            Ok(ChatGroupMessage { id, group_id, seq, sender_type, sender_id, content, mentions, created_at })
        })
        .await?
    }

    pub async fn read_chat_group_messages(
        &self,
        group_id: String,
        from_seq: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<ChatGroupMessage>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open(db_path)?;
            let mut stmt = conn.prepare(
                "SELECT id, group_id, seq, sender_type, sender_id, content, mentions, created_at FROM chat_group_messages WHERE group_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
            )?;
            let rows = stmt.query_map(rusqlite::params![group_id, from_seq, limit as i64], |row| {
                let raw_mentions: String = row.get(6)?;
                Ok(ChatGroupMessage {
                    id: row.get(0)?, group_id: row.get(1)?, seq: row.get(2)?, sender_type: row.get(3)?,
                    sender_id: row.get(4)?, content: row.get(5)?,
                    mentions: serde_json::from_str(&raw_mentions).unwrap_or_default(), created_at: row.get(7)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }
}

pub(crate) async fn store(
    memory: &Arc<Mutex<Option<ConversationMemory>>>,
) -> Result<ConversationMemory, ToolCallError> {
    let db_path = memory
        .lock()
        .await
        .as_ref()
        .map(|value| value.db_path.clone())
        .ok_or_else(|| ToolCallError("Chat group storage is not initialized".into()))?;
    Ok(ConversationMemory::from_path(db_path))
}

async fn current_workspace(workspace: &WorkspaceArc) -> String {
    workspace.lock().await.clone().unwrap_or_default()
}

async fn validate_content_mentions(
    memory: &ConversationMemory,
    content: &str,
) -> Result<(), ToolCallError> {
    let mentions = openagent_protocol::extract_mentions(content);
    if mentions.is_empty() {
        return Ok(());
    }
    let roles = memory
        .list_agent_roles(&["global".to_string()])
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    for mention in mentions {
        if !roles
            .iter()
            .any(|role| role.name.eq_ignore_ascii_case(&mention))
        {
            return Err(ToolCallError(format!("Unknown role '{mention}'")));
        }
    }
    Ok(())
}

async fn require_group(
    memory: &ConversationMemory,
    group_id: &str,
    workspace: &str,
) -> Result<ChatGroup, ToolCallError> {
    let group = memory
        .get_chat_group(group_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
        .ok_or_else(|| ToolCallError("Chat group not found".into()))?;
    if group.workspace != workspace {
        return Err(ToolCallError(
            "Chat group is outside the current workspace".into(),
        ));
    }
    Ok(group)
}

fn emit_message(runtime_handle: &SharedRuntimeHandle, message: &ChatGroupMessage) {
    if let Some(runtime) = runtime_handle.get() {
        let _ = runtime.state().events.emit("chat-group-message", message);
    }
}

fn should_wake_member(
    member: &ChatGroupMember,
    mentions: &[String],
    sender_conversation_id: Option<&str>,
) -> bool {
    sender_conversation_id != Some(member.conversation_id.as_str())
        && mentions.iter().any(|id| id == &member.id)
}

fn resolve_wake_targets(
    requested: Vec<String>,
    members: &[ChatGroupMember],
) -> Result<Vec<String>, ToolCallError> {
    let requested = requested
        .into_iter()
        .map(|target| target.trim().to_string())
        .filter(|target| !target.is_empty())
        .collect::<Vec<_>>();
    if requested
        .iter()
        .any(|target| target.eq_ignore_ascii_case("all"))
    {
        return Ok(members.iter().map(|member| member.id.clone()).collect());
    }

    let mut targets = Vec::new();
    for target in requested {
        let member_id = members
            .iter()
            .find(|member| {
                member.id == target
                    || member.role_id.as_deref() == Some(target.as_str())
                    || member.role_name.eq_ignore_ascii_case(&target)
            })
            .map(|member| member.id.clone())
            .ok_or_else(|| {
                ToolCallError(
                    "mentions must reference members of this chat group, a role id/name, or 'all'"
                        .into(),
                )
            })?;
        if !targets.contains(&member_id) {
            targets.push(member_id);
        }
    }
    Ok(targets)
}

fn chat_group_wake_prompt(group_id: &str, message_id: &str, message_content: &str) -> String {
    format!(
        "[chat_group:{group_id} message:{message_id}] You were explicitly selected in a chat group message. Treat this as a request to decide whether you have a substantive reply for the group. Read the latest group messages with chat_group_read_messages before responding when context is needed.\n\nIf you have a new, relevant point or the message asks you a direct question, publish one concise, self-contained reply with chat_group_send_message using this group_id before finishing. The final answer in this private role conversation is not visible in the group. Keep the public reply focused on the role's contribution (normally no more than 600 Chinese characters or 350 words), and address the message rather than narrating your tool use or private reasoning.\n\nIf the message is stale, duplicated, only a procedural status update, or you cannot add a relevant point, do not send a group message. Finish this private turn with a short skip reason. Never publish messages about waiting, going silent, having already replied, sequence numbers, wake-up mechanics, or what you plan to do next. Do not create another group or wake additional roles unless the group message explicitly asks for that.\n\nGroup message:\n{message_content}"
    )
}

async fn dispatch_chat_group_wake(
    runtime: Arc<OpenAgentRuntime>,
    memory: ConversationMemory,
    member: ChatGroupMember,
    group_id: String,
    message_id: String,
    message_content: String,
) {
    let conversation_id = member.conversation_id.clone();
    let prompt = chat_group_wake_prompt(&group_id, &message_id, &message_content);
    let facade = OpenAgentFacade::new(runtime.clone());

    for attempt in 0..=GROUP_WAKE_RETRY_LIMIT {
        let active = runtime
            .state()
            .conversation_run_locks
            .active_conversations()
            .await
            .iter()
            .any(|active_id| active_id == &conversation_id);

        if active {
            let cancellation = runtime
                .state()
                .cancel_flags
                .lock()
                .await
                .get(&conversation_id)
                .cloned();
            let Some(cancellation) = cancellation else {
                tracing::warn!(member_id = %member.id, "active chat group member has no runtime queue");
                return;
            };
            cancellation.enqueue_user_message(prompt.clone()).await;

            // The active turn consumes queued mentions at a model boundary.
            // Once it releases the run guard, take back only this message if
            // it was still pending at the terminal boundary.
            let guard = runtime
                .state()
                .conversation_run_locks
                .acquire(&conversation_id)
                .await;
            let queued = cancellation.take_queued_user_message(&prompt).await;
            drop(guard);
            if let Some(queued) = queued {
                if let Err(error) =
                    submit_chat_group_wake(&facade, &memory, &member, queued, &conversation_id)
                        .await
                {
                    tracing::warn!(%error, member_id = %member.id, "chat group mention wake failed");
                }
            }
            return;
        }

        match submit_chat_group_wake(&facade, &memory, &member, prompt.clone(), &conversation_id)
            .await
        {
            Ok(()) => return,
            Err(error) if is_active_run_conflict(&error) && attempt < GROUP_WAKE_RETRY_LIMIT => {
                tokio::time::sleep(GROUP_WAKE_RETRY_DELAY).await;
            }
            Err(error) => {
                tracing::warn!(%error, member_id = %member.id, "chat group mention wake failed");
                return;
            }
        }
    }
}

async fn submit_chat_group_wake(
    facade: &OpenAgentFacade,
    memory: &ConversationMemory,
    member: &ChatGroupMember,
    prompt: String,
    conversation_id: &str,
) -> Result<(), String> {
    let parent_checkpoint_id = branch_parent_checkpoint(memory, member)
        .await
        .map_err(|error| error.to_string())?;
    let request = AgentInputRequest {
        conv_id: conversation_id.to_string(),
        text: prompt,
        parent_checkpoint_id,
        branch_id: member.branch_id.clone(),
        attachments: Vec::new(),
        contexts: Vec::new(),
        model_binding: None,
        user_message_id: None,
        assistant_message_id: None,
    };
    facade.submit_agent_input(request).await.map(|_| ())
}

async fn sync_group_members(
    memory: &ConversationMemory,
    group_id: &str,
    workspace: &str,
) -> Result<Vec<ChatGroupMember>, ToolCallError> {
    let mut members = memory
        .list_chat_group_members(group_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let known_conversations = members
        .iter()
        .map(|member| member.conversation_id.clone())
        .collect::<HashSet<_>>();
    for conversation_id in memory
        .list_chat_group_conversation_senders(group_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
    {
        if known_conversations.contains(&conversation_id) {
            continue;
        }
        let Some(conversation) = memory
            .get_conversation(conversation_id.clone())
            .await
            .map_err(|error| ToolCallError(error.to_string()))?
        else {
            continue;
        };
        if conversation.workspace != workspace {
            continue;
        }
        let (role_id, role_name) = match conversation.role_id.clone() {
            Some(role_id) => {
                let Some(role) = memory
                    .get_agent_role(&role_id)
                    .await
                    .map_err(|error| ToolCallError(error.to_string()))?
                else {
                    continue;
                };
                (Some(role_id), role.name)
            }
            None => (None, DEFAULT_ROLE_NAME.to_string()),
        };
        let member = memory
            .add_chat_group_member(
                group_id.to_string(),
                conversation_id.clone(),
                role_id,
                role_name,
            )
            .await
            .map_err(|error| ToolCallError(error.to_string()))?;
        members.push(member);
    }
    Ok(members)
}

async fn materialize_pending_group_roles(
    memory: &ConversationMemory,
    group_id: &str,
    workspace: &str,
    requested: &[String],
    members: &mut Vec<ChatGroupMember>,
    runtime_handle: &SharedRuntimeHandle,
    title_hint: &str,
) -> Result<(), ToolCallError> {
    let roles = memory
        .list_chat_group_roles(group_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let wake_all = requested
        .iter()
        .any(|target| target.trim().eq_ignore_ascii_case("all"));
    for role in roles {
        if members.iter().any(|member| {
            member.role_id.as_deref() == Some(role.role_id.as_str())
                || member.role_name.eq_ignore_ascii_case(&role.role_name)
        }) {
            continue;
        }
        let requested_role = wake_all
            || requested.iter().any(|target| {
                let target = target.trim();
                target == role.role_id || target.eq_ignore_ascii_case(&role.role_name)
            });
        if !requested_role {
            continue;
        }
        let (conversation_id, branch_id, role_id, role_name) = create_group_role_conversation(
            memory,
            workspace,
            &role.role_name,
            title_hint,
            runtime_handle,
        )
        .await?;
        let member = ensure_group_member_with_role(
            memory,
            group_id,
            &conversation_id,
            &branch_id,
            role_id,
            role_name,
        )
        .await?;
        if let Some(runtime) = runtime_handle.get() {
            let _ = runtime
                .state()
                .events
                .emit("chat-group-member-changed", &member);
        }
        members.push(member);
    }
    Ok(())
}

async fn ensure_group_member(
    memory: &ConversationMemory,
    group_id: &str,
    workspace: &str,
    conversation_id: &str,
) -> Result<Option<ChatGroupMember>, ToolCallError> {
    let Some(conversation) = memory
        .get_conversation(conversation_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
    else {
        return Ok(None);
    };
    if conversation.workspace != workspace {
        return Ok(None);
    }
    let (role_id, role_name) = match conversation.role_id {
        Some(role_id) => {
            let Some(role) = memory
                .get_agent_role(&role_id)
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
            else {
                return Ok(None);
            };
            (Some(role_id), role.name)
        }
        None => (None, DEFAULT_ROLE_NAME.to_string()),
    };
    memory
        .add_chat_group_member(
            group_id.to_string(),
            conversation_id.to_string(),
            role_id,
            role_name,
        )
        .await
        .map(Some)
        .map_err(|error| ToolCallError(error.to_string()))
}

async fn ensure_group_member_with_role(
    memory: &ConversationMemory,
    group_id: &str,
    conversation_id: &str,
    branch_id: &str,
    role_id: String,
    role_name: String,
) -> Result<ChatGroupMember, ToolCallError> {
    let member = memory
        .add_chat_group_member(
            group_id.to_string(),
            conversation_id.to_string(),
            Some(role_id),
            role_name,
        )
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    memory
        .set_chat_group_member_branch(member.id, branch_id.to_string())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
        .ok_or_else(|| ToolCallError("Chat group member disappeared while binding branch".into()))
}

async fn ensure_group_member_branch(
    memory: &ConversationMemory,
    member: &ChatGroupMember,
) -> Result<ChatGroupMember, ToolCallError> {
    if member.branch_id.is_some() {
        return Ok(member.clone());
    }
    let branches = memory
        .get_branches(member.conversation_id.clone())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let active_tip = memory
        .get_active_branch_tip(member.conversation_id.clone())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let parent_branch = active_tip.as_ref().and_then(|tip| {
        branches
            .iter()
            .find(|branch| branch.head_checkpoint_id.as_deref() == Some(tip.as_str()))
    });
    let branch_id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    memory
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: member.conversation_id.clone(),
            parent_branch_id: parent_branch.map(|branch| branch.id.clone()),
            forked_from_checkpoint_id: active_tip,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    memory
        .set_chat_group_member_branch(member.id.clone(), branch_id)
        .await
        .map_err(|error| ToolCallError(error.to_string()))?
        .ok_or_else(|| ToolCallError("Chat group member disappeared while binding branch".into()))
}

async fn branch_parent_checkpoint(
    memory: &ConversationMemory,
    member: &ChatGroupMember,
) -> Result<Option<String>, ToolCallError> {
    let Some(branch_id) = member.branch_id.as_deref() else {
        return Ok(None);
    };
    let branches = memory
        .get_branches(member.conversation_id.clone())
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    Ok(branches
        .into_iter()
        .find(|branch| branch.id == branch_id)
        .and_then(|branch| {
            branch
                .head_checkpoint_id
                .or(branch.forked_from_checkpoint_id)
        }))
}

async fn create_group_role_conversation(
    memory: &ConversationMemory,
    workspace: &str,
    role_name: &str,
    title_hint: &str,
    runtime_handle: &SharedRuntimeHandle,
) -> Result<(String, String, String, String), ToolCallError> {
    let role = memory
        .use_agent_role(
            role_name.to_string(),
            None,
            None,
            crate::sub_agent::visible_role_scopes(),
            None,
        )
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let conversation_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    memory
        .create_conversation(ConversationMeta {
            id: conversation_id.clone(),
            title: format!("{} · {}", role.name, title_hint),
            workspace: workspace.to_string(),
            created_at: now,
            updated_at: now,
            pinned: false,
            is_last_active: false,
            parent_conv_id: ACTIVE_CONV_ID.try_with(Clone::clone).ok(),
            compacted_from_conv_id: None,
            flow_kind: None,
            flow_status: None,
            role_id: Some(role.id.clone()),
        })
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    memory
        .create_branch(BranchMeta {
            id: branch_id.clone(),
            conv_id: conversation_id.clone(),
            parent_branch_id: None,
            forked_from_checkpoint_id: None,
            forked_from_message_id: None,
            head_checkpoint_id: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|error| ToolCallError(error.to_string()))?;
    let parent_conv_id = ACTIVE_CONV_ID.try_with(Clone::clone).ok();
    if let Some(runtime) = runtime_handle.get() {
        let _cancellation = register_child_cancellation(
            &runtime.state().cancel_flags,
            parent_conv_id.as_deref(),
            &conversation_id,
        )
        .await;
        let _ = runtime.state().events.emit(
            "subagent-started",
            serde_json::json!({
                "parent_conv_id": parent_conv_id,
                "sub_conv_id": conversation_id.clone(),
                "title": format!("{} · {}", role.name, title_hint),
                "task": title_hint,
                "role_id": role.id.clone(),
                "role_name": role.name.clone(),
                "started": false,
                "workspace": workspace,
            }),
        );
    }
    Ok((conversation_id, branch_id, role.id, role.name))
}

#[derive(Clone)]
pub struct ChatGroupCreateTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub runtime_handle: SharedRuntimeHandle,
}

#[derive(Clone)]
pub struct ChatSendMessageTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub runtime_handle: SharedRuntimeHandle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSendMessageArgs {
    pub conversation_id: String,
    pub content: String,
}

impl Tool for ChatSendMessageTool {
    const NAME: &'static str = "chat_send_message";
    type Error = ToolCallError;
    type Args = ChatSendMessageArgs;
    type Output = ChatMessageSendResult;

    fn description(&self) -> String {
        "Send a private one-to-one message to an existing conversation. The message is persisted in that conversation and does not enter any chat group.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "conversation_id": {"type": "string", "description": "Target conversation id."},
                "content": {"type": "string", "description": "Message delivered privately to the target conversation."}
            },
            "required": ["conversation_id", "content"]
        })
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: ChatSendMessageArgs,
    ) -> Result<ChatMessageSendResult, ToolCallError> {
        ensure_enabled(&self.config).await?;
        let conversation_id = args.conversation_id.trim().to_string();
        let content = args.content.trim().to_string();
        if conversation_id.is_empty() {
            return Err(ToolCallError("conversation_id is empty".into()));
        }
        if content.is_empty() {
            return Err(ToolCallError("content is empty".into()));
        }
        if ACTIVE_CONV_ID
            .try_with(|active| active == &conversation_id)
            .unwrap_or(false)
        {
            return Err(ToolCallError(
                "A conversation cannot send a private message to itself".into(),
            ));
        }
        let memory = store(&self.conversation_memory).await?;
        let workspace = current_workspace(&self.workspace).await;
        let target_workspace = memory
            .conversation_workspace(conversation_id.clone())
            .await
            .map_err(|error| ToolCallError(error.to_string()))?
            .ok_or_else(|| ToolCallError("Conversation not found".into()))?;
        if target_workspace != workspace {
            return Err(ToolCallError(
                "Conversation is outside the current workspace".into(),
            ));
        }
        let runtime = self
            .runtime_handle
            .get()
            .ok_or_else(|| ToolCallError("OpenAgent runtime not initialized".into()))?;
        let request = AgentInputRequest {
            conv_id: conversation_id.clone(),
            text: content,
            parent_checkpoint_id: None,
            branch_id: None,
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: None,
            user_message_id: None,
            assistant_message_id: None,
        };
        let delivery_conversation_id = conversation_id.clone();
        tokio::spawn(async move {
            if let Err(error) = OpenAgentFacade::new(runtime)
                .submit_agent_input(request)
                .await
            {
                tracing::warn!(%error, conversation_id = %delivery_conversation_id, "private chat message delivery failed");
            }
        });
        Ok(ChatMessageSendResult {
            conversation_id,
            accepted: true,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGroupCreateArgs {
    pub title: String,
}

impl Tool for ChatGroupCreateTool {
    const NAME: &'static str = "chat_group_create";
    type Error = ToolCallError;
    type Args = ChatGroupCreateArgs;
    type Output = ChatGroup;

    fn description(&self) -> String {
        "Create a durable collaboration group. Group messages are recorded but do not wake roles unless they are explicitly mentioned.".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","additionalProperties":false,"properties":{"title":{"type":"string","description":"Human-readable group title."}},"required":["title"]})
    }
    async fn call(
        &self,
        _context: &mut ToolContext,
        args: ChatGroupCreateArgs,
    ) -> Result<ChatGroup, ToolCallError> {
        ensure_enabled(&self.config).await?;
        let title = args.title.trim().to_string();
        if title.is_empty() {
            return Err(ToolCallError("title is empty".into()));
        }
        let workspace = self.workspace.lock().await.clone().unwrap_or_default();
        let group = store(&self.conversation_memory)
            .await?
            .create_chat_group(workspace, title)
            .await
            .map_err(|e| ToolCallError(e.to_string()))?;
        if let Some(runtime) = self.runtime_handle.get() {
            let _ = runtime.state().events.emit("chat-group-updated", &group);
        }
        Ok(group)
    }
}

#[derive(Clone)]
pub struct ChatGroupAddMemberTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub runtime_handle: SharedRuntimeHandle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGroupAddMemberArgs {
    pub group_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub role_id: Option<String>,
    #[serde(default)]
    pub role_name: Option<String>,
}

impl Tool for ChatGroupAddMemberTool {
    const NAME: &'static str = "chat_group_add_member";
    type Error = ToolCallError;
    type Args = ChatGroupAddMemberArgs;
    type Output = ChatGroupMember;

    fn description(&self) -> String {
        "Add an existing dispatched role conversation to a collaboration group.".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","additionalProperties":false,"properties":{"group_id":{"type":"string"},"conversation_id":{"type":"string"},"role_id":{"type":"string"},"role_name":{"type":"string"}},"required":["group_id","conversation_id"]})
    }
    async fn call(
        &self,
        _context: &mut ToolContext,
        args: ChatGroupAddMemberArgs,
    ) -> Result<ChatGroupMember, ToolCallError> {
        ensure_enabled(&self.config).await?;
        let memory = store(&self.conversation_memory).await?;
        let workspace = current_workspace(&self.workspace).await;
        require_group(&memory, &args.group_id, &workspace).await?;
        let conversation_workspace = memory
            .conversation_workspace(args.conversation_id.clone())
            .await
            .map_err(|error| ToolCallError(error.to_string()))?
            .ok_or_else(|| ToolCallError("Conversation not found".into()))?;
        if conversation_workspace != workspace {
            return Err(ToolCallError(
                "Conversation is outside the current workspace".into(),
            ));
        }
        let role_id = match args.role_id.as_deref() {
            Some(role_id) if !role_id.trim().is_empty() => Some(role_id.to_string()),
            _ => memory
                .get_conversation(args.conversation_id.clone())
                .await
                .map_err(|error| ToolCallError(error.to_string()))?
                .and_then(|conversation| conversation.role_id),
        };
        let role_name = match args.role_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => match role_id.as_deref() {
                Some(role_id) => memory
                    .get_agent_role(role_id)
                    .await
                    .map_err(|error| ToolCallError(error.to_string()))?
                    .map(|role| role.name)
                    .unwrap_or_else(|| "role".into()),
                None => "role".into(),
            },
        };
        let member = memory
            .add_chat_group_member(args.group_id, args.conversation_id, role_id, role_name)
            .await
            .map_err(|e| ToolCallError(e.to_string()))?;
        if let Some(runtime) = self.runtime_handle.get() {
            let _ = runtime
                .state()
                .events
                .emit("chat-group-member-changed", &member);
        }
        Ok(member)
    }
}

#[derive(Clone)]
pub struct ChatGroupListMembersTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGroupListMembersArgs {
    pub group_id: String,
}

impl Tool for ChatGroupListMembersTool {
    const NAME: &'static str = "chat_group_list_members";
    type Error = ToolCallError;
    type Args = ChatGroupListMembersArgs;
    type Output = Vec<ChatGroupMember>;
    fn description(&self) -> String {
        "List the roles currently joined to a collaboration group.".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","additionalProperties":false,"properties":{"group_id":{"type":"string"}},"required":["group_id"]})
    }
    async fn call(
        &self,
        _context: &mut ToolContext,
        args: ChatGroupListMembersArgs,
    ) -> Result<Vec<ChatGroupMember>, ToolCallError> {
        ensure_enabled(&self.config).await?;
        let memory = store(&self.conversation_memory).await?;
        let workspace = current_workspace(&self.workspace).await;
        require_group(&memory, &args.group_id, &workspace).await?;
        sync_group_members(&memory, &args.group_id, &workspace).await
    }
}

#[derive(Clone)]
pub struct ChatGroupSendTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
    pub runtime_handle: SharedRuntimeHandle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGroupSendArgs {
    pub group_id: String,
    pub content: String,
    #[serde(default)]
    pub mentions: Vec<String>,
}

impl Tool for ChatGroupSendTool {
    const NAME: &'static str = "chat_group_send_message";
    type Error = ToolCallError;
    type Args = ChatGroupSendArgs;
    type Output = ChatGroupMessage;

    fn description(&self) -> String {
        "Record a message in a collaboration group. Agent messages wake only member ids in the mentions parameter; the special value 'all' wakes every other member. User-authored @role text remains a wake request. A role's final answer is not copied into the group automatically.".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","additionalProperties":false,"properties":{"group_id":{"type":"string"},"content":{"type":"string"},"mentions":{"type":"array","items":{"type":"string"},"description":"Member ids to wake in this order. Use the special value 'all' to wake every member. Agent message @role text is not resolved; user-authored @role text remains supported."}},"required":["group_id","content"]})
    }
    async fn call(
        &self,
        _context: &mut ToolContext,
        args: ChatGroupSendArgs,
    ) -> Result<ChatGroupMessage, ToolCallError> {
        ensure_enabled(&self.config).await?;
        let content = args.content.trim().to_string();
        if content.is_empty() {
            return Err(ToolCallError("content is empty".into()));
        }
        let sender_id = ACTIVE_CONV_ID.try_with(Clone::clone).ok();
        let memory = store(&self.conversation_memory).await?;
        let workspace = current_workspace(&self.workspace).await;
        require_group(&memory, &args.group_id, &workspace).await?;
        let user_message = sender_id.is_none();
        if user_message {
            // Preserve the composer contract: user-authored @role tokens are
            // still wake requests and are validated before child creation.
            validate_content_mentions(&memory, &content).await?;
        }
        let mut members = sync_group_members(&memory, &args.group_id, &workspace).await?;
        if let Some(sender_id) = sender_id.as_deref() {
            if let Some(member) =
                ensure_group_member(&memory, &args.group_id, &workspace, sender_id).await?
            {
                if !members
                    .iter()
                    .any(|item| item.conversation_id == member.conversation_id)
                {
                    members.push(member);
                }
            }
        }
        let requested_mentions = if user_message {
            let mut requested = args.mentions.clone();
            requested.extend(openagent_protocol::extract_mentions(&content));
            requested
        } else {
            args.mentions.clone()
        };
        materialize_pending_group_roles(
            &memory,
            &args.group_id,
            &workspace,
            &requested_mentions,
            &mut members,
            &self.runtime_handle,
            &content.chars().take(32).collect::<String>(),
        )
        .await?;
        let mut mentions = resolve_wake_targets(args.mentions, &members)?;
        if user_message {
            for name in openagent_protocol::extract_mentions(&content) {
                if let Some(member) = members
                    .iter()
                    .find(|member| member.role_name.eq_ignore_ascii_case(&name))
                {
                    if !mentions.contains(&member.id) {
                        mentions.push(member.id.clone());
                    }
                    continue;
                }
                let title_hint = content.chars().take(32).collect::<String>();
                let (conversation_id, branch_id, role_id, role_name) =
                    create_group_role_conversation(
                        &memory,
                        &workspace,
                        &name,
                        &title_hint,
                        &self.runtime_handle,
                    )
                    .await?;
                let member = ensure_group_member_with_role(
                    &memory,
                    &args.group_id,
                    &conversation_id,
                    &branch_id,
                    role_id,
                    role_name,
                )
                .await?;
                if !mentions.contains(&member.id) {
                    mentions.push(member.id.clone());
                }
                members.push(member);
            }
        }
        for member in &mut members {
            if mentions.iter().any(|id| id == &member.id) {
                let current = member.clone();
                *member = ensure_group_member_branch(&memory, &current).await?;
            }
        }
        if let Some(runtime) = self.runtime_handle.get() {
            for member in &members {
                let _ = runtime
                    .state()
                    .events
                    .emit("chat-group-member-changed", member);
            }
        }
        let sender_type = if sender_id.is_some() {
            "conversation"
        } else {
            "user"
        };
        let sender_conversation_id = sender_id.clone();
        let message = memory
            .append_chat_group_message(
                args.group_id.clone(),
                sender_type.into(),
                sender_id,
                content.clone(),
                mentions.clone(),
            )
            .await
            .map_err(|e| ToolCallError(e.to_string()))?;
        emit_message(&self.runtime_handle, &message);
        let runtime_handle = self.runtime_handle.clone();
        let memory_for_wake = ConversationMemory {
            db_path: memory.db_path.clone(),
        };
        let group_id = message.group_id.clone();
        let message_id = message.id.clone();
        let message_content = message.content.clone();
        tokio::spawn(async move {
            let Some(runtime) = runtime_handle.get() else {
                return;
            };
            for member_id in mentions {
                let Some(member) = members
                    .iter()
                    .find(|member| member.id == member_id)
                    .cloned()
                else {
                    continue;
                };
                if !should_wake_member(
                    &member,
                    std::slice::from_ref(&member_id),
                    sender_conversation_id.as_deref(),
                ) {
                    continue;
                }
                dispatch_chat_group_wake(
                    runtime.clone(),
                    ConversationMemory {
                        db_path: memory_for_wake.db_path.clone(),
                    },
                    member,
                    group_id.clone(),
                    message_id.clone(),
                    message_content.clone(),
                )
                .await;
            }
        });
        Ok(message)
    }
}

#[derive(Clone)]
pub struct ChatGroupReadTool {
    pub config: Arc<Mutex<Config>>,
    pub workspace: WorkspaceArc,
    pub conversation_memory: Arc<Mutex<Option<ConversationMemory>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGroupReadArgs {
    pub group_id: String,
    #[serde(default)]
    pub from_seq: Option<i64>,
    #[serde(default)]
    pub wait_secs: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ChatGroupReadOutput {
    pub messages: Vec<ChatGroupMessage>,
    pub next_seq: i64,
    pub temporary: bool,
}

impl Tool for ChatGroupReadTool {
    const NAME: &'static str = "chat_group_read_messages";
    type Error = ToolCallError;
    type Args = ChatGroupReadArgs;
    type Output = ChatGroupReadOutput;

    fn description(&self) -> String {
        "Read durable collaboration-group messages incrementally. Use from_seq from the previous result; wait_secs can hold the tool for new messages without waking roles.".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","additionalProperties":false,"properties":{"group_id":{"type":"string"},"from_seq":{"type":"integer"},"wait_secs":{"type":"integer","minimum":0,"maximum":60},"limit":{"type":"integer","minimum":1,"maximum":200}},"required":["group_id"]})
    }
    async fn call(
        &self,
        _context: &mut ToolContext,
        args: ChatGroupReadArgs,
    ) -> Result<ChatGroupReadOutput, ToolCallError> {
        ensure_enabled(&self.config).await?;
        let from_seq = args.from_seq.unwrap_or(0).max(0);
        let wait_secs = args
            .wait_secs
            .unwrap_or(DEFAULT_READ_WAIT_SECS)
            .min(MAX_READ_WAIT_SECS);
        let limit = args
            .limit
            .unwrap_or(DEFAULT_READ_LIMIT)
            .clamp(1, MAX_READ_LIMIT);
        let memory = store(&self.conversation_memory).await?;
        let workspace = current_workspace(&self.workspace).await;
        require_group(&memory, &args.group_id, &workspace).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
        loop {
            let messages = memory
                .read_chat_group_messages(args.group_id.clone(), from_seq, limit)
                .await
                .map_err(|e| ToolCallError(e.to_string()))?;
            if !messages.is_empty() || tokio::time::Instant::now() >= deadline {
                let next_seq = messages
                    .last()
                    .map(|message| message.seq)
                    .unwrap_or(from_seq);
                return Ok(ChatGroupReadOutput {
                    messages,
                    next_seq,
                    temporary: wait_secs > 0,
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_run_conflicts_are_retryable_but_other_errors_are_terminal() {
        assert!(is_active_run_conflict(
            "A chat run is already active for this conversation"
        ));
        assert!(!is_active_run_conflict("api key is not configured"));
    }

    fn test_member(conversation_id: &str, id: &str) -> ChatGroupMember {
        ChatGroupMember {
            id: id.into(),
            group_id: "group".into(),
            conversation_id: conversation_id.into(),
            branch_id: Some("branch".into()),
            role_id: Some("role".into()),
            role_name: "Role".into(),
            joined_at: 0,
        }
    }

    #[test]
    fn group_message_does_not_wake_the_sending_role() {
        let member = test_member("conversation-1", "member-1");
        assert!(!should_wake_member(
            &member,
            &["member-1".into()],
            Some("conversation-1"),
        ));
        assert!(should_wake_member(
            &member,
            &["member-1".into()],
            Some("conversation-2"),
        ));
        assert!(should_wake_member(&member, &["member-1".into()], None));
    }

    #[test]
    fn wake_targets_use_explicit_order_and_support_all() {
        let first = test_member("conversation-1", "member-1");
        let second = ChatGroupMember {
            id: "member-2".into(),
            conversation_id: "conversation-2".into(),
            role_name: "Second".into(),
            ..first.clone()
        };
        let members = vec![first, second];
        assert_eq!(
            resolve_wake_targets(vec!["member-2".into(), "member-1".into()], &members)
                .expect("explicit targets"),
            vec!["member-2", "member-1"]
        );
        assert_eq!(
            resolve_wake_targets(vec!["all".into()], &members).expect("all targets"),
            vec!["member-1", "member-2"]
        );
        assert_eq!(
            resolve_wake_targets(vec!["Role".into()], &members).expect("role name target"),
            vec!["member-1"]
        );
        assert_eq!(
            resolve_wake_targets(vec!["role".into()], &members).expect("role id target"),
            vec!["member-1"]
        );
        assert!(resolve_wake_targets(vec!["missing".into()], &members).is_err());
    }

    #[test]
    fn wake_prompt_requires_a_concise_reply_or_explicit_skip() {
        let prompt = chat_group_wake_prompt("group-1", "message-1", "@Role please review this");
        assert!(prompt.contains("explicitly selected"));
        assert!(prompt.contains("substantive reply"));
        assert!(prompt.contains("publish one concise, self-contained reply"));
        assert!(prompt.contains("chat_group_send_message"));
        assert!(prompt.contains("short skip reason"));
        assert!(prompt.contains("Never publish messages about waiting"));
        assert!(!prompt.contains("consider replying in the chat group"));
    }

    #[tokio::test]
    async fn group_messages_are_durable_and_cursor_ordered() {
        let root = tempfile::tempdir().expect("temporary store");
        let memory = ConversationMemory::try_new(root.path().to_path_buf()).expect("schema");
        let group = memory
            .create_chat_group("/workspace".into(), "Build room".into())
            .await
            .expect("group");
        let member = memory
            .add_chat_group_member(
                group.id.clone(),
                "conversation-1".into(),
                Some("role-1".into()),
                "Reviewer".into(),
            )
            .await
            .expect("member");
        assert_eq!(member.role_name, "Reviewer");
        let first = memory
            .append_chat_group_message(
                group.id.clone(),
                "user".into(),
                None,
                "hello".into(),
                vec![member.id.clone(), member.id.clone()],
            )
            .await
            .expect("message");
        let second = memory
            .append_chat_group_message(
                group.id.clone(),
                "user".into(),
                None,
                "follow up".into(),
                Vec::new(),
            )
            .await
            .expect("message");
        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        let messages = memory
            .read_chat_group_messages(group.id, 1, 10)
            .await
            .expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].seq, 2);
        assert_eq!(messages[0].content, "follow up");
    }

    #[tokio::test]
    async fn member_listing_reconciles_role_conversations_from_group_history() {
        let root = tempfile::tempdir().expect("temporary store");
        let memory = ConversationMemory::try_new(root.path().to_path_buf()).expect("schema");
        let role = memory
            .save_agent_role(
                None,
                "global".into(),
                "Reviewer".into(),
                "Reviews group messages".into(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("role");
        let conversation_id = "conversation-reviewer".to_string();
        memory
            .create_conversation(ConversationMeta {
                id: conversation_id.clone(),
                title: "Reviewer conversation".into(),
                workspace: "/workspace".into(),
                created_at: 1,
                updated_at: 2,
                pinned: false,
                is_last_active: false,
                parent_conv_id: None,
                compacted_from_conv_id: None,
                flow_kind: None,
                flow_status: None,
                role_id: Some(role.id.clone()),
            })
            .await
            .expect("conversation");
        let group = memory
            .create_chat_group("/workspace".into(), "Build room".into())
            .await
            .expect("group");
        memory
            .append_chat_group_message(
                group.id.clone(),
                "conversation".into(),
                Some(conversation_id.clone()),
                "@Reviewer please review this".into(),
                Vec::new(),
            )
            .await
            .expect("message");

        let members = sync_group_members(&memory, &group.id, "/workspace")
            .await
            .expect("members");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].conversation_id, conversation_id);
        assert_eq!(members[0].role_name, "Reviewer");
        assert_eq!(
            memory
                .find_conversation_for_role_name("/workspace".into(), "reviewer".into())
                .await
                .expect("lookup")
                .expect("role conversation")
                .id,
            "conversation-reviewer"
        );
    }

    #[tokio::test]
    async fn member_listing_reconciles_default_openagent_conversations_from_history() {
        let root = tempfile::tempdir().expect("temporary store");
        let memory = ConversationMemory::try_new(root.path().to_path_buf()).expect("schema");
        let conversation_id = "conversation-openagent".to_string();
        memory
            .create_conversation(ConversationMeta {
                id: conversation_id.clone(),
                title: "A conversation".into(),
                workspace: "/workspace".into(),
                created_at: 1,
                updated_at: 2,
                pinned: false,
                is_last_active: false,
                parent_conv_id: None,
                compacted_from_conv_id: None,
                flow_kind: None,
                flow_status: None,
                role_id: None,
            })
            .await
            .expect("conversation");
        let group = memory
            .create_chat_group("/workspace".into(), "Build room".into())
            .await
            .expect("group");
        memory
            .append_chat_group_message(
                group.id.clone(),
                "conversation".into(),
                Some(conversation_id.clone()),
                "hello from OpenAgent".into(),
                Vec::new(),
            )
            .await
            .expect("message");

        let members = sync_group_members(&memory, &group.id, "/workspace")
            .await
            .expect("members");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].conversation_id, conversation_id);
        assert_eq!(members[0].role_name, DEFAULT_ROLE_NAME);
        assert_eq!(members[0].role_id, None);
    }

    #[tokio::test]
    async fn disabled_plugin_rejects_group_tools() {
        let root = tempfile::tempdir().expect("temporary store");
        let memory = ConversationMemory::try_new(root.path().to_path_buf()).expect("schema");
        let config = Arc::new(Mutex::new(Config {
            chat_groups_enabled: false,
            ..Config::default()
        }));
        let tool = ChatGroupCreateTool {
            config,
            workspace: Arc::new(Mutex::new(Some("/workspace".into()))),
            conversation_memory: Arc::new(Mutex::new(Some(memory))),
            runtime_handle: SharedRuntimeHandle::default(),
        };
        let result = tool
            .call(
                &mut ToolContext::new(),
                ChatGroupCreateArgs {
                    title: "disabled".into(),
                },
            )
            .await;
        assert!(result
            .expect_err("disabled tool")
            .to_string()
            .contains("disabled"));
    }
}
