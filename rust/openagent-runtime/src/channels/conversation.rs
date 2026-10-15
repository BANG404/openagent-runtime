use crate::checkpoint::{CheckpointData, CheckpointPhase, SerializableContent};
use crate::commands::{create_branch, list_agent_roles_for_workspace, RemoteWorkspaceAction};
use crate::conversation_memory::AgentRole;
use crate::state::OpenAgentRuntime;
use crate::tools::{AskUserArgs, AskUserField};
use crate::CreateConversationRequest;
use openagent_protocol::ChatModelBinding;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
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

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct ConversationLink {
    pub(super) conversation_id: String,
    pub(super) workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) branch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) model_binding: Option<ChatModelBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) role_id: Option<String>,
}

pub(super) struct ChannelHandleOutcome {
    pub(super) replies: Vec<String>,
    pub(super) link: Option<ConversationLink>,
}

#[derive(Clone, Debug)]
struct ChannelInterrupt {
    id: String,
    kind: ChannelInterruptKind,
    tool_name: String,
    arguments: Value,
    fields: Vec<AskUserField>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelInterruptKind {
    AskUser,
    ToolApproval,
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
        let mut state = self.state.lock().await;
        let existing_link = state.conversations.get(peer_key).cloned();
        let outcome = handle_channel_text(
            self.runtime.clone(),
            self.platform,
            identity,
            existing_link.clone(),
            text,
            max_chars,
        )
        .await?;
        if outcome.link != existing_link {
            match outcome.link.clone() {
                Some(link) => {
                    state.conversations.insert(peer_key.to_string(), link);
                }
                None => {
                    state.conversations.remove(peer_key);
                }
            }
            write_private_json(&self.state_path, &*state).await?;
        }
        Ok(outcome.replies)
    }
}

pub(super) async fn handle_channel_text(
    runtime: Arc<OpenAgentRuntime>,
    platform: &'static str,
    identity: &str,
    existing_link: Option<ConversationLink>,
    text: &str,
    max_chars: usize,
) -> Result<ChannelHandleOutcome, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(unchanged(Vec::new(), existing_link));
    }
    let language = runtime.state().config.lock().await.language.clone();
    let zh = language != "en";
    if text.eq_ignore_ascii_case("/whoami") {
        return Ok(unchanged(
            split_message(&format!("{platform} ID: {identity}"), max_chars),
            existing_link,
        ));
    }
    if text.eq_ignore_ascii_case("/help") {
        return Ok(unchanged(
            split_message(&help_text(platform, zh), max_chars),
            existing_link,
        ));
    }

    let facade = runtime.facade();
    let mut link = ensure_link(runtime.clone(), platform, identity, existing_link).await?;
    let pending = pending_interrupt(&runtime, &link).await?;
    let (command, argument) = parse_command(text);

    if command == Some("new") {
        link = create_conversation(
            &runtime,
            platform,
            identity,
            link.workspace.clone(),
            link.model_binding.clone(),
            link.role_id.clone(),
        )
        .await?;
        let message = if zh {
            "已开始新的 OpenAgent 会话。"
        } else {
            "Started a new OpenAgent conversation."
        };
        return Ok(changed(split_message(message, max_chars), link));
    }

    if let Some(interrupt) = pending.as_ref() {
        match command {
            Some("approve") => {
                if interrupt.kind != ChannelInterruptKind::ToolApproval {
                    return Ok(unchanged(
                        split_message(
                            if zh {
                                "当前中断需要回答问题，请使用 /answer。"
                            } else {
                                "The pending interrupt needs an answer. Use /answer."
                            },
                            max_chars,
                        ),
                        Some(link),
                    ));
                }
                return resume_and_render(
                    runtime,
                    link,
                    interrupt,
                    json!({"values":{"approved":true}}),
                    max_chars,
                    zh,
                )
                .await;
            }
            Some("deny") | Some("cancel") => {
                let response = if interrupt.kind == ChannelInterruptKind::ToolApproval {
                    json!({"values":{"approved":false}})
                } else {
                    json!({"cancelled":true})
                };
                return resume_and_render(runtime, link, interrupt, response, max_chars, zh).await;
            }
            Some("answer") => {
                if interrupt.kind != ChannelInterruptKind::AskUser {
                    return Ok(unchanged(
                        split_message(
                            if zh {
                                "当前中断是工具授权，请使用 /approve 或 /deny。"
                            } else {
                                "The pending interrupt is a tool approval. Use /approve or /deny."
                            },
                            max_chars,
                        ),
                        Some(link),
                    ));
                }
                let response = answer_response(&interrupt.fields, argument)?;
                return resume_and_render(runtime, link, interrupt, response, max_chars, zh).await;
            }
            Some("status") | Some("help") => {}
            Some(_) => {
                let message = if zh {
                    "请先处理当前中断，再切换模型、工作区或角色。"
                } else {
                    "Resolve the pending interrupt before changing model, workspace, or role."
                };
                return Ok(unchanged(
                    split_message(
                        &format!("{message}\n\n{}", format_interrupt(interrupt, zh)),
                        max_chars,
                    ),
                    Some(link),
                ));
            }
            None if interrupt.kind == ChannelInterruptKind::AskUser => {
                let response = answer_response(&interrupt.fields, text)?;
                return resume_and_render(runtime, link, interrupt, response, max_chars, zh).await;
            }
            None => {
                return Ok(unchanged(
                    split_message(&format_interrupt(interrupt, zh), max_chars),
                    Some(link),
                ));
            }
        }
    }

    match command {
        Some("model") => {
            let models = available_models(runtime.as_ref()).await;
            if argument.is_empty() || argument.eq_ignore_ascii_case("list") {
                return Ok(unchanged(
                    split_message(
                        &format_models(&models, link.model_binding.as_ref(), zh),
                        max_chars,
                    ),
                    Some(link),
                ));
            }
            link.model_binding = select_model(&models, argument)?;
            let selected = selected_model_label(&models, link.model_binding.as_ref(), zh);
            return Ok(changed(
                split_message(
                    &if zh {
                        format!("模型已切换为：{selected}")
                    } else {
                        format!("Model switched to: {selected}")
                    },
                    max_chars,
                ),
                link,
            ));
        }
        Some("workspace") => {
            let workspaces = available_workspaces(runtime.as_ref(), &link.workspace).await;
            if argument.is_empty() || argument.eq_ignore_ascii_case("list") {
                return Ok(unchanged(
                    split_message(
                        &format_workspaces(&workspaces, &link.workspace, zh),
                        max_chars,
                    ),
                    Some(link),
                ));
            }
            let workspace = select_workspace(&workspaces, argument)?;
            let roles = list_agent_roles_for_workspace(runtime.state(), workspace.clone()).await?;
            let role_id = link
                .role_id
                .filter(|id| roles.iter().any(|role| role.id == *id));
            link = create_conversation(
                &runtime,
                platform,
                identity,
                workspace.clone(),
                link.model_binding,
                role_id,
            )
            .await?;
            return Ok(changed(
                split_message(
                    &if zh {
                        format!("工作区已切换为：{workspace}\n已开始新会话。")
                    } else {
                        format!("Workspace switched to: {workspace}\nStarted a new conversation.")
                    },
                    max_chars,
                ),
                link,
            ));
        }
        Some("role") => {
            let roles =
                list_agent_roles_for_workspace(runtime.state(), link.workspace.clone()).await?;
            if argument.is_empty() || argument.eq_ignore_ascii_case("list") {
                return Ok(unchanged(
                    split_message(
                        &format_roles(&roles, link.role_id.as_deref(), zh),
                        max_chars,
                    ),
                    Some(link),
                ));
            }
            let role_id = select_role(&roles, argument)?;
            let label = role_id
                .as_deref()
                .and_then(|id| roles.iter().find(|role| role.id == id))
                .map(|role| role.name.clone())
                .unwrap_or_else(|| {
                    if zh {
                        "默认 OpenAgent"
                    } else {
                        "Default OpenAgent"
                    }
                    .into()
                });
            link = create_conversation(
                &runtime,
                platform,
                identity,
                link.workspace.clone(),
                link.model_binding,
                role_id,
            )
            .await?;
            return Ok(changed(
                split_message(
                    &if zh {
                        format!("角色已切换为：{label}\n已开始新会话。")
                    } else {
                        format!("Role switched to: {label}\nStarted a new conversation.")
                    },
                    max_chars,
                ),
                link,
            ));
        }
        Some("status") => {
            let models = available_models(runtime.as_ref()).await;
            let roles =
                list_agent_roles_for_workspace(runtime.state(), link.workspace.clone()).await?;
            let role = link
                .role_id
                .as_deref()
                .and_then(|id| roles.iter().find(|role| role.id == id))
                .map(|role| role.name.as_str())
                .unwrap_or(if zh {
                    "默认 OpenAgent"
                } else {
                    "Default OpenAgent"
                });
            let model = selected_model_label(&models, link.model_binding.as_ref(), zh);
            let status = if zh {
                format!(
                    "工作区：{}\n模型：{}\n角色：{}",
                    link.workspace, model, role
                )
            } else {
                format!(
                    "Workspace: {}\nModel: {}\nRole: {}",
                    link.workspace, model, role
                )
            };
            return Ok(unchanged(split_message(&status, max_chars), Some(link)));
        }
        Some("approve") | Some("deny") | Some("answer") | Some("cancel") => {
            return Ok(unchanged(
                split_message(
                    if zh {
                        "当前没有待处理的中断。"
                    } else {
                        "There is no pending interrupt."
                    },
                    max_chars,
                ),
                Some(link),
            ));
        }
        Some(_) => {}
        None => {}
    }

    let assistant_message_id = Uuid::new_v4().to_string();
    dispatch_workspace_action(
        runtime.clone(),
        &link.workspace,
        RemoteWorkspaceAction::Submit {
            conv_id: link.conversation_id.clone(),
            text: text.to_string(),
            parent_checkpoint_id: None,
            branch_id: link
                .branch_id
                .clone()
                .ok_or("Channel conversation has no branch")?,
            user_message_id: Uuid::new_v4().to_string(),
            assistant_message_id: assistant_message_id.clone(),
            attachments: Vec::new(),
            contexts: Vec::new(),
            model_binding: link.model_binding.clone(),
            await_outcome: true,
        },
    )
    .await?;
    let replies = render_run_result(
        &runtime,
        &facade,
        &link,
        &assistant_message_id,
        max_chars,
        zh,
    )
    .await?;
    Ok(unchanged(replies, Some(link)))
}

async fn ensure_link(
    runtime: Arc<OpenAgentRuntime>,
    platform: &str,
    identity: &str,
    existing: Option<ConversationLink>,
) -> Result<ConversationLink, String> {
    if let Some(link) = existing {
        let mut link = link;
        if link.model_binding.is_none() {
            link.model_binding = default_model_binding(runtime.as_ref()).await;
        }
        if link.branch_id.is_some()
            && runtime
                .facade()
                .conversation(link.conversation_id.clone())
                .await?
                .is_some()
        {
            return Ok(link);
        }
        return create_conversation(
            &runtime,
            platform,
            identity,
            link.workspace,
            link.model_binding,
            link.role_id,
        )
        .await;
    }
    let workspace = runtime
        .state()
        .current_workspace
        .lock()
        .await
        .clone()
        .filter(|workspace| !workspace.trim().is_empty())
        .ok_or("OpenAgent has no active workspace")?;
    let model_binding = default_model_binding(runtime.as_ref()).await;
    create_conversation(&runtime, platform, identity, workspace, model_binding, None).await
}

async fn create_conversation(
    runtime: &Arc<OpenAgentRuntime>,
    platform: &str,
    identity: &str,
    workspace: String,
    model_binding: Option<ChatModelBinding>,
    role_id: Option<String>,
) -> Result<ConversationLink, String> {
    if !Path::new(&workspace).is_dir() {
        return Err(format!("Workspace does not exist: {workspace}"));
    }
    let conversation_id = Uuid::new_v4().to_string();
    let branch_id = Uuid::new_v4().to_string();
    runtime
        .facade()
        .create_conversation(CreateConversationRequest {
            id: conversation_id.clone(),
            title: format!("{platform} · {identity}"),
            workspace: workspace.clone(),
            parent_conv_id: None,
            role_id: role_id.clone(),
        })
        .await?;
    create_branch(
        runtime.state(),
        branch_id.clone(),
        conversation_id.clone(),
        None,
        None,
        None,
    )
    .await?;
    Ok(ConversationLink {
        conversation_id,
        workspace,
        branch_id: Some(branch_id),
        model_binding,
        role_id,
    })
}

async fn resume_and_render(
    runtime: Arc<OpenAgentRuntime>,
    link: ConversationLink,
    interrupt: &ChannelInterrupt,
    response: Value,
    max_chars: usize,
    zh: bool,
) -> Result<ChannelHandleOutcome, String> {
    let assistant_message_id = Uuid::new_v4().to_string();
    dispatch_workspace_action(
        runtime.clone(),
        &link.workspace,
        RemoteWorkspaceAction::Resume {
            conv_id: link.conversation_id.clone(),
            interrupt_id: interrupt.id.clone(),
            response: serde_json::to_string(&response).map_err(|error| error.to_string())?,
            branch_id: link.branch_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
            model_binding: link.model_binding.clone(),
            await_outcome: true,
        },
    )
    .await?;
    let facade = runtime.facade();
    let replies = render_run_result(
        &runtime,
        &facade,
        &link,
        &assistant_message_id,
        max_chars,
        zh,
    )
    .await?;
    Ok(unchanged(replies, Some(link)))
}

async fn dispatch_workspace_action(
    runtime: Arc<OpenAgentRuntime>,
    workspace: &str,
    action: RemoteWorkspaceAction,
) -> Result<(), String> {
    let current_workspace = runtime.state().current_workspace.lock().await.clone();
    if current_workspace.as_deref() == Some(workspace) {
        crate::commands::handle_workspace_action(runtime, action)
            .await
            .map(|_| ())
    } else {
        crate::commands::send_remote_workspace_action(workspace, action)
            .await
            .map(|_| ())
    }
}

async fn render_run_result(
    runtime: &Arc<OpenAgentRuntime>,
    facade: &crate::commands::OpenAgentFacade,
    link: &ConversationLink,
    assistant_message_id: &str,
    max_chars: usize,
    zh: bool,
) -> Result<Vec<String>, String> {
    let checkpoints = facade
        .renderable_checkpoints(link.conversation_id.clone())
        .await?;
    let response = checkpoints
        .iter()
        .rev()
        .flat_map(|checkpoint| checkpoint.data.messages.iter().rev())
        .find(|item| item.id == assistant_message_id)
        .map(|item| render_message_text(&item.content))
        .filter(|response| !response.trim().is_empty());
    let interrupt = pending_interrupt(runtime, link).await?;
    let rendered = match (response, interrupt) {
        (Some(response), Some(interrupt)) => {
            format!("{response}\n\n{}", format_interrupt(&interrupt, zh))
        }
        (None, Some(interrupt)) => format_interrupt(&interrupt, zh),
        (Some(response), None) => response,
        (None, None) => return Err("OpenAgent completed without a text response".to_string()),
    };
    Ok(split_message(&rendered, max_chars))
}

async fn pending_interrupt(
    runtime: &Arc<OpenAgentRuntime>,
    link: &ConversationLink,
) -> Result<Option<ChannelInterrupt>, String> {
    let Some(branch_id) = link.branch_id.as_deref() else {
        return Ok(None);
    };
    let branches =
        crate::commands::get_branches(runtime.state(), link.conversation_id.clone()).await?;
    let Some(head_id) = branches
        .iter()
        .find(|branch| branch.id == branch_id)
        .and_then(|branch| branch.head_checkpoint_id.as_deref())
    else {
        return Ok(None);
    };
    let checkpoints = runtime
        .facade()
        .renderable_checkpoints(link.conversation_id.clone())
        .await?;
    let Some(snapshot) = checkpoints
        .iter()
        .find(|checkpoint| checkpoint.meta.checkpoint_id == head_id)
        .map(|checkpoint| &checkpoint.data)
    else {
        return Ok(None);
    };
    Ok(project_pending_interrupt(snapshot))
}

fn project_pending_interrupt(snapshot: &CheckpointData) -> Option<ChannelInterrupt> {
    if snapshot.phase != Some(CheckpointPhase::Interrupted) {
        return None;
    }
    let resolved = snapshot
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            SerializableContent::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    snapshot
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|content| match content {
            SerializableContent::ToolUse {
                id, name, input, ..
            } if !resolved.contains(id.as_str()) => {
                let (kind, fields) = if name == "ask_user" {
                    (
                        ChannelInterruptKind::AskUser,
                        serde_json::from_value::<AskUserArgs>(input.clone())
                            .map(|args| args.fields)
                            .unwrap_or_default(),
                    )
                } else {
                    (ChannelInterruptKind::ToolApproval, Vec::new())
                };
                Some(ChannelInterrupt {
                    id: id.clone(),
                    kind,
                    tool_name: name.clone(),
                    arguments: input.clone(),
                    fields,
                })
            }
            _ => None,
        })
}

fn format_interrupt(interrupt: &ChannelInterrupt, zh: bool) -> String {
    match interrupt.kind {
        ChannelInterruptKind::ToolApproval => {
            let arguments = serde_json::to_string_pretty(&interrupt.arguments)
                .unwrap_or_else(|_| interrupt.arguments.to_string());
            if zh {
                format!(
                    "需要工具授权\n工具：{}\n参数：{}\n\n回复 /approve 批准一次，或 /deny 拒绝。",
                    interrupt.tool_name, arguments
                )
            } else {
                format!(
                    "Tool approval required\nTool: {}\nArguments: {}\n\nReply /approve to allow once, or /deny to reject.",
                    interrupt.tool_name, arguments
                )
            }
        }
        ChannelInterruptKind::AskUser => {
            let mut lines = vec![if zh {
                "OpenAgent 需要你的回答：".to_string()
            } else {
                "OpenAgent needs your answer:".to_string()
            }];
            for (index, field) in interrupt.fields.iter().enumerate() {
                lines.push(format!("{}. {}", index + 1, format_field(field, zh)));
            }
            lines.push(if interrupt.fields.len() <= 1 {
                if zh {
                    "直接回复答案，或使用 /answer <答案>；使用 /cancel 取消。".to_string()
                } else {
                    "Reply with the answer, or use /answer <value>; use /cancel to cancel."
                        .to_string()
                }
            } else if zh {
                "使用 /answer 字段=值; 字段=值 回复；使用 /cancel 取消。".to_string()
            } else {
                "Use /answer field=value; field=value; use /cancel to cancel.".to_string()
            });
            lines.join("\n")
        }
    }
}

fn format_field(field: &AskUserField, zh: bool) -> String {
    match field {
        AskUserField::Text { name, label, .. }
        | AskUserField::Textarea { name, label, .. }
        | AskUserField::Date { name, label, .. } => format!("{label} [{name}]"),
        AskUserField::Select {
            name,
            label,
            options,
            ..
        } => format!("{label} [{name}] — {}", options.join(" / ")),
        AskUserField::Checkbox { name, label, .. } | AskUserField::Confirm { name, label, .. } => {
            format!("{label} [{name}] — {}", if zh { "是/否" } else { "yes/no" })
        }
        AskUserField::CheckboxGroup {
            name,
            label,
            options,
            ..
        } => format!("{label} [{name}] — {}", options.join(", ")),
    }
}

fn answer_response(fields: &[AskUserField], raw: &str) -> Result<Value, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Answer cannot be empty".to_string());
    }
    let mut values = Map::new();
    if fields.len() == 1 && !raw.contains('=') {
        let field = &fields[0];
        values.insert(
            field_name(field).to_string(),
            coerce_field_value(field, raw)?,
        );
    } else {
        let assignments = raw
            .split([';', '\n'])
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        for assignment in assignments {
            let (name, value) = assignment
                .split_once('=')
                .ok_or_else(|| format!("Expected field=value, got '{assignment}'"))?;
            let name = name.trim();
            let field = fields
                .iter()
                .find(|field| field_name(field).eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("Unknown answer field '{name}'"))?;
            values.insert(
                field_name(field).to_string(),
                coerce_field_value(field, value.trim())?,
            );
        }
        for field in fields {
            if !values.contains_key(field_name(field)) {
                if let Some(default) = field_default(field) {
                    values.insert(field_name(field).to_string(), default);
                } else if field_required(field) {
                    return Err(format!("Missing required field '{}'", field_name(field)));
                }
            }
        }
    }
    Ok(Value::Object(Map::from_iter([(
        "values".to_string(),
        Value::Object(values),
    )])))
}

fn field_name(field: &AskUserField) -> &str {
    match field {
        AskUserField::Text { name, .. }
        | AskUserField::Textarea { name, .. }
        | AskUserField::Select { name, .. }
        | AskUserField::Checkbox { name, .. }
        | AskUserField::CheckboxGroup { name, .. }
        | AskUserField::Date { name, .. }
        | AskUserField::Confirm { name, .. } => name,
    }
}

fn field_required(field: &AskUserField) -> bool {
    match field {
        AskUserField::Text { required, .. }
        | AskUserField::Textarea { required, .. }
        | AskUserField::Select { required, .. }
        | AskUserField::Date { required, .. } => required.unwrap_or(false),
        _ => false,
    }
}

fn field_default(field: &AskUserField) -> Option<Value> {
    match field {
        AskUserField::Text { default, .. }
        | AskUserField::Textarea { default, .. }
        | AskUserField::Select { default, .. }
        | AskUserField::Date { default, .. } => default.clone().map(Value::String),
        AskUserField::Checkbox { default, .. } | AskUserField::Confirm { default, .. } => {
            default.map(Value::Bool)
        }
        AskUserField::CheckboxGroup { default, .. } => default
            .clone()
            .map(|values| Value::Array(values.into_iter().map(Value::String).collect())),
    }
}

fn coerce_field_value(field: &AskUserField, raw: &str) -> Result<Value, String> {
    match field {
        AskUserField::Select { options, .. } => {
            Ok(Value::String(select_option(options, raw)?.to_string()))
        }
        AskUserField::CheckboxGroup { options, .. } => Ok(Value::Array(
            raw.split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| select_option(options, value).map(|value| Value::String(value.into())))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        AskUserField::Checkbox { .. } | AskUserField::Confirm { .. } => {
            parse_bool(raw).map(Value::Bool)
        }
        _ => Ok(Value::String(raw.to_string())),
    }
}

fn select_option<'a>(options: &'a [String], raw: &str) -> Result<&'a str, String> {
    if let Ok(index) = raw.parse::<usize>() {
        if let Some(value) = index.checked_sub(1).and_then(|index| options.get(index)) {
            return Ok(value);
        }
    }
    options
        .iter()
        .find(|option| option.eq_ignore_ascii_case(raw))
        .map(String::as_str)
        .ok_or_else(|| format!("Unknown option '{raw}'"))
}

fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "y" | "1" | "是" | "同意" => Ok(true),
        "false" | "no" | "n" | "0" | "否" | "拒绝" => Ok(false),
        _ => Err(format!("Expected yes/no, got '{raw}'")),
    }
}

#[derive(Clone)]
struct AvailableModel {
    binding: ChatModelBinding,
    provider_name: String,
    is_default: bool,
}

async fn available_models(runtime: &OpenAgentRuntime) -> Vec<AvailableModel> {
    let config = runtime.state().config.lock().await;
    let default = config.defaults.chat_model.clone();
    config
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .flat_map(|provider| {
            provider.models.iter().map(|model| AvailableModel {
                binding: ChatModelBinding {
                    provider_id: provider.id.clone(),
                    model: model.clone(),
                },
                provider_name: provider.name.clone(),
                is_default: default.provider_id == provider.id && default.model == *model,
            })
        })
        .collect()
}

fn select_model(models: &[AvailableModel], raw: &str) -> Result<Option<ChatModelBinding>, String> {
    if matches!(raw.to_ascii_lowercase().as_str(), "default" | "默认") {
        return models
            .iter()
            .find(|model| model.is_default)
            .map(|model| Some(model.binding.clone()))
            .ok_or_else(|| "No default chat model is configured".to_string());
    }
    if let Ok(index) = raw.parse::<usize>() {
        return models
            .get(
                index
                    .checked_sub(1)
                    .ok_or_else(|| format!("Unknown model index '{raw}'"))?,
            )
            .map(|model| Some(model.binding.clone()))
            .ok_or_else(|| format!("Unknown model index '{raw}'"));
    }
    let matches = models
        .iter()
        .filter(|model| {
            model.binding.model.eq_ignore_ascii_case(raw)
                || format!("{}/{}", model.provider_name, model.binding.model)
                    .eq_ignore_ascii_case(raw)
                || format!("{}/{}", model.binding.provider_id, model.binding.model)
                    .eq_ignore_ascii_case(raw)
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [model] => Ok(Some(model.binding.clone())),
        [] => Err(format!("Unknown model '{raw}'")),
        _ => Err(format!(
            "Model name '{raw}' is ambiguous; use provider/model"
        )),
    }
}

async fn default_model_binding(runtime: &OpenAgentRuntime) -> Option<ChatModelBinding> {
    let config = runtime.state().config.lock().await;
    let binding = &config.defaults.chat_model;
    config
        .providers
        .iter()
        .find(|provider| {
            provider.enabled
                && provider.id == binding.provider_id
                && provider.models.iter().any(|model| model == &binding.model)
        })
        .map(|_| ChatModelBinding {
            provider_id: binding.provider_id.clone(),
            model: binding.model.clone(),
        })
}

fn format_models(
    models: &[AvailableModel],
    selected: Option<&ChatModelBinding>,
    zh: bool,
) -> String {
    let mut lines = vec![if zh {
        "可用模型（使用 /model <序号> 切换，/model default 恢复全局默认）：".to_string()
    } else {
        "Available models (use /model <number>, or /model default):".to_string()
    }];
    for (index, model) in models.iter().enumerate() {
        let marker = if selected
            .map(|selected| selected == &model.binding)
            .unwrap_or(model.is_default)
        {
            " *"
        } else {
            ""
        };
        lines.push(format!(
            "{}. {}/{}{}",
            index + 1,
            model.provider_name,
            model.binding.model,
            marker
        ));
    }
    lines.join("\n")
}

fn selected_model_label(
    models: &[AvailableModel],
    selected: Option<&ChatModelBinding>,
    zh: bool,
) -> String {
    let selected = selected.or_else(|| {
        models
            .iter()
            .find(|model| model.is_default)
            .map(|model| &model.binding)
    });
    let Some(selected) = selected else {
        return if zh {
            "未配置默认模型"
        } else {
            "No default model"
        }
        .into();
    };
    models
        .iter()
        .find(|model| model.binding == *selected)
        .map(|model| {
            let suffix = if model.is_default {
                if zh {
                    "（默认）"
                } else {
                    " (default)"
                }
            } else {
                ""
            };
            format!("{}/{}{}", model.provider_name, model.binding.model, suffix)
        })
        .unwrap_or_else(|| format!("{}/{}", selected.provider_id, selected.model))
}

async fn available_workspaces(runtime: &OpenAgentRuntime, selected: &str) -> Vec<String> {
    let recent_workspaces = runtime
        .state()
        .config
        .lock()
        .await
        .recent_workspaces
        .clone();
    let current = runtime.state().current_workspace.lock().await.clone();
    let mut values = Vec::new();
    for path in std::iter::once(Some(selected.to_string()))
        .chain(std::iter::once(current))
        .chain(
            recent_workspaces
                .iter()
                .map(|workspace| Some(workspace.path.clone())),
        )
        .flatten()
    {
        if !path.trim().is_empty() && !values.iter().any(|value| value == &path) {
            values.push(path);
        }
    }
    values
}

fn select_workspace(workspaces: &[String], raw: &str) -> Result<String, String> {
    let selected = if let Ok(index) = raw.parse::<usize>() {
        index
            .checked_sub(1)
            .and_then(|index| workspaces.get(index))
            .cloned()
    } else {
        let matches = workspaces
            .iter()
            .filter(|workspace| {
                workspace.eq_ignore_ascii_case(raw)
                    || Path::new(workspace)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case(raw))
            })
            .cloned()
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [workspace] => Some(workspace.clone()),
            _ => None,
        }
    }
    .ok_or_else(|| format!("Unknown or ambiguous workspace '{raw}'"))?;
    if !Path::new(&selected).is_dir() {
        return Err(format!("Workspace does not exist: {selected}"));
    }
    Ok(selected)
}

fn format_workspaces(workspaces: &[String], selected: &str, zh: bool) -> String {
    let mut lines = vec![if zh {
        "可用工作区（使用 /workspace <序号> 切换）：".to_string()
    } else {
        "Available workspaces (use /workspace <number>):".to_string()
    }];
    for (index, workspace) in workspaces.iter().enumerate() {
        lines.push(format!(
            "{}. {}{}",
            index + 1,
            workspace,
            if workspace == selected { " *" } else { "" }
        ));
    }
    lines.join("\n")
}

fn select_role(roles: &[AgentRole], raw: &str) -> Result<Option<String>, String> {
    if matches!(raw.to_ascii_lowercase().as_str(), "default" | "默认") || raw == "0" {
        return Ok(None);
    }
    if let Ok(index) = raw.parse::<usize>() {
        return roles
            .get(
                index
                    .checked_sub(1)
                    .ok_or_else(|| format!("Unknown role index '{raw}'"))?,
            )
            .map(|role| Some(role.id.clone()))
            .ok_or_else(|| format!("Unknown role index '{raw}'"));
    }
    let matches = roles
        .iter()
        .filter(|role| role.id == raw || role.name.eq_ignore_ascii_case(raw))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [role] => Ok(Some(role.id.clone())),
        [] => Err(format!("Unknown role '{raw}'")),
        _ => Err(format!("Role name '{raw}' is ambiguous; use its ID")),
    }
}

fn format_roles(roles: &[AgentRole], selected: Option<&str>, zh: bool) -> String {
    let mut lines = vec![if zh {
        "可用角色（使用 /role <序号> 切换，/role default 使用默认角色）：".to_string()
    } else {
        "Available roles (use /role <number>, or /role default):".to_string()
    }];
    lines.push(format!(
        "0. {}{}",
        if zh {
            "默认 OpenAgent"
        } else {
            "Default OpenAgent"
        },
        if selected.is_none() { " *" } else { "" }
    ));
    for (index, role) in roles.iter().enumerate() {
        lines.push(format!(
            "{}. {}{}",
            index + 1,
            role.name,
            if selected == Some(role.id.as_str()) {
                " *"
            } else {
                ""
            }
        ));
    }
    lines.join("\n")
}

fn parse_command(text: &str) -> (Option<&str>, &str) {
    let Some(command) = text.strip_prefix('/') else {
        return (None, text);
    };
    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    let name = &command[..end];
    let argument = command[end..].trim();
    let normalized = match name.to_ascii_lowercase().as_str() {
        "new" => Some("new"),
        "model" => Some("model"),
        "workspace" => Some("workspace"),
        "role" => Some("role"),
        "status" => Some("status"),
        "answer" | "reply" => Some("answer"),
        "approve" => Some("approve"),
        "deny" => Some("deny"),
        "cancel" => Some("cancel"),
        "help" => Some("help"),
        _ => Some("other"),
    };
    (normalized, argument)
}

fn help_text(platform: &str, zh: bool) -> String {
    if zh {
        format!(
            "OpenAgent {platform} 指令：\n/new — 新会话\n/model — 查看或切换模型\n/workspace — 查看或切换工作区\n/role — 查看或切换角色\n/status — 查看当前选择\n/answer — 回复 ask_user\n/approve — 批准一次工具调用\n/deny — 拒绝工具调用\n/cancel — 取消 ask_user\n/whoami — 查看渠道身份\n/help — 查看指令"
        )
    } else {
        format!(
            "OpenAgent {platform} commands:\n/new — start a conversation\n/model — list or switch models\n/workspace — list or switch workspaces\n/role — list or switch roles\n/status — show current selections\n/answer — answer ask_user\n/approve — allow one tool call\n/deny — deny a tool call\n/cancel — cancel ask_user\n/whoami — show channel identity\n/help — show commands"
        )
    }
}

fn unchanged(replies: Vec<String>, link: Option<ConversationLink>) -> ChannelHandleOutcome {
    ChannelHandleOutcome { replies, link }
}

fn changed(replies: Vec<String>, link: ConversationLink) -> ChannelHandleOutcome {
    ChannelHandleOutcome {
        replies,
        link: Some(link),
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

pub(super) async fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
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
    use crate::checkpoint::{CheckpointMessage, CheckpointPhase};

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

    #[test]
    fn legacy_link_defaults_new_channel_preferences() {
        let link: ConversationLink = serde_json::from_value(json!({
            "conversation_id": "conversation",
            "workspace": "C:/workspace"
        }))
        .unwrap();
        assert!(link.branch_id.is_none());
        assert!(link.model_binding.is_none());
        assert!(link.role_id.is_none());
    }

    #[test]
    fn interrupted_checkpoint_projects_unresolved_ask_user() {
        let snapshot = CheckpointData {
            phase: Some(CheckpointPhase::Interrupted),
            messages: vec![CheckpointMessage {
                provider_state: None,
                id: "assistant".into(),
                role: "assistant".into(),
                content: vec![SerializableContent::ToolUse {
                    id: "ask-1".into(),
                    call_id: None,
                    name: "ask_user".into(),
                    input: json!({
                        "fields": [{
                            "type": "select",
                            "name": "color",
                            "label": "Color",
                            "options": ["red", "blue"]
                        }]
                    }),
                    signature: None,
                    additional_params: None,
                }],
                items: None,
                status: Default::default(),
                timestamp: 0,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
            file_change_ids: Vec::new(),
            flow: None,
        };

        let interrupt = project_pending_interrupt(&snapshot).unwrap();
        assert_eq!(interrupt.id, "ask-1");
        assert_eq!(interrupt.kind, ChannelInterruptKind::AskUser);
        assert_eq!(interrupt.fields.len(), 1);
        assert_eq!(
            answer_response(&interrupt.fields, "2").unwrap(),
            json!({"values":{"color":"blue"}})
        );
    }

    #[test]
    fn resolved_tool_call_is_not_projected_as_pending() {
        let snapshot = CheckpointData {
            phase: Some(CheckpointPhase::Interrupted),
            messages: vec![CheckpointMessage {
                provider_state: None,
                id: "assistant".into(),
                role: "assistant".into(),
                content: vec![
                    SerializableContent::ToolUse {
                        id: "tool-1".into(),
                        call_id: None,
                        name: "terminal_exec".into(),
                        input: json!({"command":"pwd"}),
                        signature: None,
                        additional_params: None,
                    },
                    SerializableContent::ToolResult {
                        tool_use_id: "tool-1".into(),
                        call_id: None,
                        content: Vec::new(),
                        meta: None,
                    },
                ],
                items: None,
                status: Default::default(),
                timestamp: 0,
                first_token_at: None,
                completed_at: None,
                tags: Vec::new(),
                plugin_tags: Vec::new(),
                plugin_user_visible: true,
                plugin_model_visible: true,
                metadata: None,
            }],
            file_change_ids: Vec::new(),
            flow: None,
        };
        assert!(project_pending_interrupt(&snapshot).is_none());
    }
}
