use super::{ChannelAdapter, ChannelConnectionState, ChannelRegistry, WechatChannelStatus};
use crate::checkpoint::SerializableContent;
use crate::state::OpenAgentRuntime;
use crate::{AgentInputRequest, CreateConversationRequest};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use qrcode::render::svg;
use qrcode::QrCode;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
const CHANNEL_VERSION: &str = "1.0.0";
const MAX_QR_ATTEMPTS: usize = 3;
const MAX_MESSAGE_LENGTH: usize = 2_000;
const MAX_RECENT_MESSAGE_IDS: usize = 128;

pub(super) struct WechatAdapter {
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
    client: reqwest::Client,
    uin: String,
}

impl WechatAdapter {
    pub(super) fn new(
        runtime: Arc<OpenAgentRuntime>,
        state_root: PathBuf,
        registry: ChannelRegistry,
    ) -> Self {
        let random_uin = u32::from_be_bytes(*Uuid::new_v4().as_bytes().first_chunk().unwrap());
        Self {
            runtime,
            state_root,
            registry,
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .expect("WeChat HTTP client configuration is valid"),
            uin: BASE64.encode(random_uin.to_string()),
        }
    }

    fn credentials_path(&self) -> PathBuf {
        self.state_root.join("credentials.json")
    }

    fn session_path(&self) -> PathBuf {
        self.state_root.join("session.json")
    }

    async fn authenticate(&self, cancellation: &CancellationToken) -> Result<Credentials, String> {
        if let Some(credentials) = read_json_optional(&self.credentials_path()).await? {
            return Ok(credentials);
        }

        for _ in 0..MAX_QR_ATTEMPTS {
            let qr: QrCodeResponse = self
                .get_json(
                    DEFAULT_BASE_URL,
                    "/ilink/bot/get_bot_qrcode?bot_type=3",
                    HeaderMap::new(),
                    cancellation,
                )
                .await
                .map_err(|error| error.message)?;
            let qr_image_data_url = qr_data_url(&qr.qrcode_img_content)?;
            self.registry
                .set_wechat_status(WechatChannelStatus {
                    enabled: true,
                    state: ChannelConnectionState::AwaitingScan,
                    qr_image_data_url: Some(qr_image_data_url),
                    account_id: None,
                    error: None,
                })
                .await;

            loop {
                tokio::select! {
                    _ = cancellation.cancelled() => return Err("WeChat login cancelled".into()),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                let mut headers = HeaderMap::new();
                headers.insert("iLink-App-ClientVersion", HeaderValue::from_static("1"));
                let status: QrStatusResponse = self
                    .get_json(
                        DEFAULT_BASE_URL,
                        &format!(
                            "/ilink/bot/get_qrcode_status?qrcode={}",
                            percent_encoding::utf8_percent_encode(
                                &qr.qrcode,
                                percent_encoding::NON_ALPHANUMERIC
                            )
                        ),
                        headers,
                        cancellation,
                    )
                    .await
                    .map_err(|error| error.message)?;
                match status.status.as_str() {
                    "confirmed" => {
                        let credentials = Credentials {
                            token: status
                                .bot_token
                                .ok_or("WeChat confirmed login without a bot token")?,
                            base_url: normalize_base_url(
                                status.baseurl.as_deref().unwrap_or(DEFAULT_BASE_URL),
                            ),
                            account_id: status
                                .ilink_bot_id
                                .ok_or("WeChat confirmed login without a bot account ID")?,
                            user_id: status
                                .ilink_user_id
                                .ok_or("WeChat confirmed login without a user ID")?,
                        };
                        write_private_json(&self.credentials_path(), &credentials).await?;
                        return Ok(credentials);
                    }
                    "expired" => break,
                    "wait" | "scaned" => {}
                    other => return Err(format!("Unsupported WeChat QR status: {other}")),
                }
            }
        }
        Err("WeChat QR login expired three times; request a new QR code".into())
    }

    async fn poll(
        &self,
        credentials: &Credentials,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let mut session: WechatSession = read_json_optional(&self.session_path())
            .await?
            .unwrap_or_default();
        self.registry
            .set_wechat_status(WechatChannelStatus {
                enabled: true,
                state: ChannelConnectionState::Connected,
                qr_image_data_url: None,
                account_id: Some(credentials.account_id.clone()),
                error: None,
            })
            .await;

        loop {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            let response: GetUpdatesResponse = match self
                .post_json(
                    &credentials.base_url,
                    "/ilink/bot/getupdates",
                    &json!({
                        "get_updates_buf": session.cursor,
                        "base_info": base_info(),
                    }),
                    credentials,
                    Duration::from_secs(45),
                    cancellation,
                )
                .await
            {
                Ok(response) => response,
                Err(error) if error.code == Some(-14) => {
                    remove_if_exists(&self.credentials_path()).await?;
                    return Err("WeChat login expired; scan a new QR code".into());
                }
                Err(error) => return Err(error.message),
            };

            for message in response.messages {
                if session.recent_message_ids.contains(&message.message_id) {
                    continue;
                }
                if let Err(error) = self
                    .handle_message(credentials, &mut session, &message, cancellation)
                    .await
                {
                    tracing::warn!(
                        message_id = message.message_id,
                        %error,
                        "failed to handle WeChat message"
                    );
                    if message.message_type == 1 {
                        let _ = self
                            .send_text(
                                credentials,
                                &message.from_user_id,
                                &message.context_token,
                                "OpenAgent 暂时无法处理这条消息，请稍后重试。",
                                cancellation,
                            )
                            .await;
                    }
                }
                session.recent_message_ids.push(message.message_id);
                if session.recent_message_ids.len() > MAX_RECENT_MESSAGE_IDS {
                    let overflow = session.recent_message_ids.len() - MAX_RECENT_MESSAGE_IDS;
                    session.recent_message_ids.drain(..overflow);
                }
            }
            session.cursor = response.cursor;
            write_private_json(&self.session_path(), &session).await?;
        }
    }

    async fn handle_message(
        &self,
        credentials: &Credentials,
        session: &mut WechatSession,
        message: &WechatMessage,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        if message.message_type != 1 || message.from_user_id.trim().is_empty() {
            return Ok(());
        }
        let text = extract_text(&message.item_list).trim().to_string();
        if text.is_empty() {
            return Ok(());
        }

        let allowed = self
            .runtime
            .state()
            .config
            .lock()
            .await
            .channels
            .wechat
            .allowed_user_ids
            .iter()
            .any(|user_id| user_id.trim() == message.from_user_id);
        let allow_all = self
            .runtime
            .state()
            .config
            .lock()
            .await
            .channels
            .wechat
            .allowed_user_ids
            .iter()
            .all(|user_id| user_id.trim().is_empty());
        if !allow_all && !allowed {
            tracing::debug!(user_id = %message.from_user_id, "ignored unauthorized WeChat user");
            return Ok(());
        }

        if text == "/whoami" {
            return self
                .send_text(
                    credentials,
                    &message.from_user_id,
                    &message.context_token,
                    &format!("WeChat User ID: {}", message.from_user_id),
                    cancellation,
                )
                .await
                .map_err(|error| error.message);
        }
        if text == "/help" {
            return self
                .send_text(
                    credentials,
                    &message.from_user_id,
                    &message.context_token,
                    "OpenAgent 微信命令：\n/new 开始新会话\n/whoami 查看用户 ID\n/help 查看帮助",
                    cancellation,
                )
                .await
                .map_err(|error| error.message);
        }

        let workspace = self
            .runtime
            .state()
            .current_workspace
            .lock()
            .await
            .clone()
            .filter(|workspace| !workspace.trim().is_empty())
            .ok_or("OpenAgent 当前没有活动工作区")?;
        let facade = self.runtime.facade();

        if text == "/new" {
            let link = create_conversation(&facade, &message.from_user_id, &workspace).await?;
            session
                .conversations
                .insert(message.from_user_id.clone(), link);
            write_private_json(&self.session_path(), session).await?;
            return self
                .send_text(
                    credentials,
                    &message.from_user_id,
                    &message.context_token,
                    "已开始新的 OpenAgent 会话。",
                    cancellation,
                )
                .await
                .map_err(|error| error.message);
        }

        let link = match session.conversations.get(&message.from_user_id) {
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
                let link = create_conversation(&facade, &message.from_user_id, &workspace).await?;
                session
                    .conversations
                    .insert(message.from_user_id.clone(), link.clone());
                write_private_json(&self.session_path(), session).await?;
                link
            }
        };

        let assistant_message_id = Uuid::new_v4().to_string();
        facade
            .submit_agent_input(AgentInputRequest {
                conv_id: link.conversation_id.clone(),
                text,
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

        for chunk in split_message(&response, MAX_MESSAGE_LENGTH) {
            self.send_text(
                credentials,
                &message.from_user_id,
                &message.context_token,
                &chunk,
                cancellation,
            )
            .await
            .map_err(|error| error.message)?;
        }
        Ok(())
    }

    async fn send_text(
        &self,
        credentials: &Credentials,
        user_id: &str,
        context_token: &str,
        text: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), ApiError> {
        let message = json!({
            "from_user_id": "",
            "to_user_id": user_id,
            "client_id": Uuid::new_v4().to_string(),
            "message_type": 2,
            "message_state": 2,
            "context_token": context_token,
            "item_list": [{ "type": 1, "text_item": { "text": text } }],
        });
        let _: serde_json::Value = self
            .post_json(
                &credentials.base_url,
                "/ilink/bot/sendmessage",
                &json!({ "msg": message, "base_info": base_info() }),
                credentials,
                Duration::from_secs(15),
                cancellation,
            )
            .await?;
        Ok(())
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        base_url: &str,
        path: &str,
        headers: HeaderMap,
        cancellation: &CancellationToken,
    ) -> Result<T, ApiError> {
        let request = self
            .client
            .get(format!("{}{path}", normalize_base_url(base_url)))
            .headers(headers);
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(ApiError::cancelled()),
            response = request.send() => response.map_err(ApiError::transport)?,
        };
        parse_response(response).await
    }

    async fn post_json<T: DeserializeOwned>(
        &self,
        base_url: &str,
        path: &str,
        body: &serde_json::Value,
        credentials: &Credentials,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<T, ApiError> {
        let request = self
            .client
            .post(format!("{}{path}", normalize_base_url(base_url)))
            .timeout(timeout)
            .headers(auth_headers(credentials, &self.uin)?)
            .json(body);
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(ApiError::cancelled()),
            response = request.send() => response.map_err(ApiError::transport)?,
        };
        parse_response(response).await
    }
}

#[async_trait]
impl ChannelAdapter for WechatAdapter {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String> {
        tokio::fs::create_dir_all(&self.state_root)
            .await
            .map_err(|error| format!("Failed to prepare WeChat state directory: {error}"))?;
        let credentials = self.authenticate(&cancellation).await?;
        tracing::info!(account_id = %credentials.account_id, "WeChat channel connected");
        self.poll(&credentials, &cancellation).await
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Credentials {
    token: String,
    #[serde(rename = "baseUrl")]
    base_url: String,
    #[serde(rename = "accountId")]
    account_id: String,
    #[serde(rename = "userId")]
    user_id: String,
}

#[derive(Debug, Deserialize)]
struct QrCodeResponse {
    qrcode: String,
    qrcode_img_content: String,
}

#[derive(Debug, Deserialize)]
struct QrStatusResponse {
    status: String,
    bot_token: Option<String>,
    ilink_bot_id: Option<String>,
    ilink_user_id: Option<String>,
    baseurl: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GetUpdatesResponse {
    #[serde(default, rename = "msgs")]
    messages: Vec<WechatMessage>,
    #[serde(default, rename = "get_updates_buf")]
    cursor: String,
}

#[derive(Debug, Deserialize)]
struct WechatMessage {
    message_id: i64,
    #[serde(default)]
    from_user_id: String,
    #[serde(default)]
    message_type: i32,
    #[serde(default)]
    context_token: String,
    #[serde(default)]
    item_list: Vec<MessageItem>,
}

#[derive(Debug, Deserialize)]
struct MessageItem {
    #[serde(rename = "type")]
    kind: i32,
    text_item: Option<TextItem>,
    voice_item: Option<TextItem>,
}

#[derive(Debug, Deserialize)]
struct TextItem {
    #[serde(default)]
    text: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct WechatSession {
    #[serde(default)]
    cursor: String,
    #[serde(default)]
    conversations: HashMap<String, ConversationLink>,
    #[serde(default)]
    recent_message_ids: Vec<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ConversationLink {
    conversation_id: String,
    workspace: String,
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope {
    ret: Option<i64>,
    errcode: Option<i64>,
    errmsg: Option<String>,
}

#[derive(Debug)]
struct ApiError {
    message: String,
    code: Option<i64>,
}

impl ApiError {
    fn cancelled() -> Self {
        Self {
            message: "WeChat request cancelled".into(),
            code: None,
        }
    }

    fn transport(error: reqwest::Error) -> Self {
        Self {
            message: format!("WeChat request failed: {error}"),
            code: None,
        }
    }
}

async fn parse_response<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, ApiError> {
    let status = response.status();
    let bytes = response.bytes().await.map_err(ApiError::transport)?;
    let raw: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| ApiError {
        message: format!("WeChat returned invalid JSON ({status}): {error}"),
        code: None,
    })?;
    let envelope = serde_json::from_value::<ApiEnvelope>(raw.clone()).unwrap_or(ApiEnvelope {
        ret: None,
        errcode: None,
        errmsg: None,
    });
    let code = envelope.errcode.or(envelope.ret.filter(|ret| *ret != 0));
    if !status.is_success() || code.is_some() {
        return Err(ApiError {
            message: envelope
                .errmsg
                .unwrap_or_else(|| format!("WeChat request failed with HTTP {status}")),
            code,
        });
    }
    serde_json::from_value(raw).map_err(|error| ApiError {
        message: format!("WeChat response did not match the expected shape: {error}"),
        code: None,
    })
}

fn auth_headers(credentials: &Credentials, uin: &str) -> Result<HeaderMap, ApiError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        "AuthorizationType",
        HeaderValue::from_static("ilink_bot_token"),
    );
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", credentials.token)).map_err(|error| {
            ApiError {
                message: format!("Stored WeChat token is invalid: {error}"),
                code: None,
            }
        })?,
    );
    headers.insert(
        "X-WECHAT-UIN",
        HeaderValue::from_str(uin).map_err(|error| ApiError {
            message: format!("Generated WeChat UIN is invalid: {error}"),
            code: None,
        })?,
    );
    Ok(headers)
}

fn base_info() -> serde_json::Value {
    json!({ "channel_version": CHANNEL_VERSION })
}

fn normalize_base_url(base_url: &str) -> String {
    base_url.trim_end_matches('/').to_string()
}

fn qr_data_url(content: &str) -> Result<String, String> {
    let code = QrCode::new(content.as_bytes()).map_err(|error| error.to_string())?;
    let svg = code
        .render::<svg::Color>()
        .min_dimensions(240, 240)
        .dark_color(svg::Color("#111827"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Ok(format!(
        "data:image/svg+xml;base64,{}",
        BASE64.encode(svg.as_bytes())
    ))
}

fn extract_text(items: &[MessageItem]) -> String {
    items
        .iter()
        .filter_map(|item| match item.kind {
            1 => item.text_item.as_ref().map(|text| text.text.as_str()),
            3 => item.voice_item.as_ref().map(|text| text.text.as_str()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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

fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if current.chars().count() == max_chars {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

async fn create_conversation(
    facade: &crate::commands::OpenAgentFacade,
    user_id: &str,
    workspace: &str,
) -> Result<ConversationLink, String> {
    let conversation_id = Uuid::new_v4().to_string();
    facade
        .create_conversation(CreateConversationRequest {
            id: conversation_id.clone(),
            title: format!("WeChat · {user_id}"),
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

async fn read_json_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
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

async fn remove_if_exists(path: &Path) -> Result<(), String> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Failed to remove {}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_unicode_by_characters_without_breaking_codepoints() {
        let chunks = split_message("你好吗abc", 3);
        assert_eq!(chunks, vec!["你好吗", "abc"]);
    }

    #[test]
    fn extracts_text_and_voice_transcript_only() {
        let items = vec![
            MessageItem {
                kind: 1,
                text_item: Some(TextItem {
                    text: "hello".into(),
                }),
                voice_item: None,
            },
            MessageItem {
                kind: 2,
                text_item: None,
                voice_item: None,
            },
            MessageItem {
                kind: 3,
                text_item: None,
                voice_item: Some(TextItem {
                    text: "world".into(),
                }),
            },
        ];
        assert_eq!(extract_text(&items), "hello\nworld");
    }

    #[test]
    fn creates_a_local_svg_qr_data_url() {
        let data_url = qr_data_url("https://example.com/login").unwrap();
        assert!(data_url.starts_with("data:image/svg+xml;base64,"));
    }
}
