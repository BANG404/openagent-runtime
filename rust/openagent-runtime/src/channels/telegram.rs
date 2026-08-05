use super::conversation::{is_allowed, ChannelConversationRouter};
use super::{ChannelAdapter, ChannelKind, ChannelRegistry};
use crate::state::OpenAgentRuntime;
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_MESSAGE_LENGTH: usize = 4_096;

pub(super) struct TelegramAdapter {
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
    client: reqwest::Client,
}

impl TelegramAdapter {
    pub(super) fn new(
        runtime: Arc<OpenAgentRuntime>,
        state_root: PathBuf,
        registry: ChannelRegistry,
    ) -> Self {
        Self {
            runtime,
            state_root,
            registry,
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .expect("Telegram HTTP client configuration is valid"),
        }
    }

    async fn request<T: DeserializeOwned>(
        &self,
        token: &str,
        method: &str,
        body: &impl Serialize,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<T, String> {
        let request = self
            .client
            .post(format!("https://api.telegram.org/bot{token}/{method}"))
            .timeout(timeout)
            .json(body);
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err("Telegram request cancelled".into()),
            response = request.send() => response.map_err(|error| format!("Telegram request failed: {error}"))?,
        };
        let status = response.status();
        let envelope: TelegramEnvelope<T> = response
            .json()
            .await
            .map_err(|error| format!("Telegram returned invalid JSON ({status}): {error}"))?;
        if !status.is_success() || !envelope.ok {
            return Err(envelope
                .description
                .unwrap_or_else(|| format!("Telegram request failed with HTTP {status}")));
        }
        envelope
            .result
            .ok_or_else(|| "Telegram response omitted its result".to_string())
    }

    async fn send_text(
        &self,
        token: &str,
        chat_id: i64,
        text: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let _: serde_json::Value = self
            .request(
                token,
                "sendMessage",
                &serde_json::json!({ "chat_id": chat_id, "text": text }),
                Duration::from_secs(20),
                cancellation,
            )
            .await?;
        Ok(())
    }
}

#[async_trait]
impl ChannelAdapter for TelegramAdapter {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String> {
        let config = self
            .runtime
            .state()
            .config
            .lock()
            .await
            .channels
            .telegram
            .clone();
        let token = config.bot_token.trim().to_string();
        if token.is_empty() {
            return Err("Telegram bot token is required".into());
        }
        tokio::fs::create_dir_all(&self.state_root)
            .await
            .map_err(|error| format!("Failed to prepare Telegram state directory: {error}"))?;
        let me: TelegramUser = self
            .request(
                &token,
                "getMe",
                &serde_json::json!({}),
                Duration::from_secs(20),
                &cancellation,
            )
            .await?;
        self.registry
            .set_connected(
                ChannelKind::Telegram,
                Some(me.username.unwrap_or_else(|| me.id.to_string())),
            )
            .await;
        let router = ChannelConversationRouter::load(
            self.runtime.clone(),
            "Telegram",
            self.state_root.join("conversations.json"),
        )
        .await?;
        let offset_path = self.state_root.join("offset.json");
        let mut offset = match tokio::fs::read(&offset_path).await {
            Ok(bytes) => serde_json::from_slice::<i64>(&bytes)
                .map_err(|error| format!("Invalid {}: {error}", offset_path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(format!("Failed to read {}: {error}", offset_path.display())),
        };

        loop {
            let updates: Vec<TelegramUpdate> = self
                .request(
                    &token,
                    "getUpdates",
                    &serde_json::json!({
                        "offset": offset,
                        "timeout": 30,
                        "allowed_updates": ["message"]
                    }),
                    Duration::from_secs(40),
                    &cancellation,
                )
                .await?;
            for update in updates {
                offset = offset.max(update.update_id + 1);
                let Some(message) = update.message else {
                    continue;
                };
                let Some(text) = message.text.as_deref() else {
                    continue;
                };
                let chat_id = message.chat.id;
                let identity = chat_id.to_string();
                if !is_allowed(&config.allowed_chat_ids, &identity) {
                    tracing::debug!(chat_id, "ignored unauthorized Telegram chat");
                    continue;
                }
                let peer_key = format!("chat:{chat_id}");
                match router
                    .handle_text(&peer_key, &identity, text, MAX_MESSAGE_LENGTH)
                    .await
                {
                    Ok(chunks) => {
                        for chunk in chunks {
                            self.send_text(&token, chat_id, &chunk, &cancellation)
                                .await?;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(chat_id, %error, "failed to handle Telegram message");
                        let _ = self
                            .send_text(
                                &token,
                                chat_id,
                                "OpenAgent could not process that message. Please try again.",
                                &cancellation,
                            )
                            .await;
                    }
                }
            }
            tokio::fs::write(
                &offset_path,
                serde_json::to_vec(&offset).map_err(|error| error.to_string())?,
            )
            .await
            .map_err(|error| format!("Failed to write {}: {error}", offset_path.display()))?;
        }
    }
}

#[derive(Debug, Deserialize)]
struct TelegramEnvelope<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TelegramUser {
    id: i64,
    username: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TelegramUpdate {
    update_id: i64,
    message: Option<TelegramMessage>,
}

#[derive(Debug, Deserialize)]
struct TelegramMessage {
    chat: TelegramChat,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TelegramChat {
    id: i64,
}
