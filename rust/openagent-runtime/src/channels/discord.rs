use super::conversation::{is_allowed, ChannelConversationRouter};
use super::{ChannelAdapter, ChannelKind, ChannelRegistry};
use crate::state::OpenAgentRuntime;
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const MAX_MESSAGE_LENGTH: usize = 2_000;
const GUILD_MESSAGES: u64 = 1 << 9;
const DIRECT_MESSAGES: u64 = 1 << 12;
const MESSAGE_CONTENT: u64 = 1 << 15;

pub(super) struct DiscordAdapter {
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
    client: reqwest::Client,
}

impl DiscordAdapter {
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
                .expect("Discord HTTP client configuration is valid"),
        }
    }

    fn headers(token: &str) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bot {token}"))
                .map_err(|error| format!("Discord bot token is invalid: {error}"))?,
        );
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static("OpenAgent (messaging adapter, 1)"),
        );
        Ok(headers)
    }

    async fn current_user(&self, token: &str) -> Result<DiscordUser, String> {
        let response = self
            .client
            .get("https://discord.com/api/v10/users/@me")
            .headers(Self::headers(token)?)
            .send()
            .await
            .map_err(|error| format!("Discord authentication failed: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("Discord authentication failed with HTTP {status}"));
        }
        response
            .json()
            .await
            .map_err(|error| format!("Discord returned an invalid user response: {error}"))
    }

    async fn send_text(
        &self,
        token: &str,
        channel_id: &str,
        text: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let request = self
            .client
            .post(format!(
                "https://discord.com/api/v10/channels/{channel_id}/messages"
            ))
            .headers(Self::headers(token)?)
            .json(&json!({ "content": text }));
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err("Discord request cancelled".into()),
            response = request.send() => response.map_err(|error| format!("Discord send failed: {error}"))?,
        };
        if !response.status().is_success() {
            return Err(format!(
                "Discord send failed with HTTP {}",
                response.status()
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelAdapter for DiscordAdapter {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String> {
        let config = self
            .runtime
            .state()
            .config
            .lock()
            .await
            .channels
            .discord
            .clone();
        let token = config.bot_token.trim().to_string();
        if token.is_empty() {
            return Err("Discord bot token is required".into());
        }
        tokio::fs::create_dir_all(&self.state_root)
            .await
            .map_err(|error| format!("Failed to prepare Discord state directory: {error}"))?;
        let me = self.current_user(&token).await?;
        let router = ChannelConversationRouter::load(
            self.runtime.clone(),
            "Discord",
            self.state_root.join("conversations.json"),
        )
        .await?;
        let (socket, _) = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = tokio_tungstenite::connect_async(GATEWAY_URL) => result.map_err(|error| format!("Discord gateway connection failed: {error}"))?,
        };
        let (mut writer, mut reader) = socket.split();
        let hello = reader
            .next()
            .await
            .ok_or("Discord gateway closed before Hello")?
            .map_err(|error| format!("Discord gateway Hello failed: {error}"))?;
        let hello: GatewayEnvelope = serde_json::from_str(
            hello
                .to_text()
                .map_err(|error| format!("Discord gateway Hello was not text: {error}"))?,
        )
        .map_err(|error| format!("Discord gateway Hello was invalid: {error}"))?;
        let heartbeat_ms = hello
            .d
            .get("heartbeat_interval")
            .and_then(|value| value.as_u64())
            .ok_or("Discord gateway Hello omitted heartbeat_interval")?;
        writer
            .send(Message::Text(
                json!({
                    "op": 2,
                    "d": {
                        "token": token,
                        "intents": GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT,
                        "properties": { "os": std::env::consts::OS, "browser": "openagent", "device": "openagent" }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .map_err(|error| format!("Discord Identify failed: {error}"))?;
        let mut heartbeat = tokio::time::interval(Duration::from_millis(heartbeat_ms));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sequence: Option<u64> = None;

        loop {
            tokio::select! {
                _ = cancellation.cancelled() => {
                    let _ = writer.send(Message::Close(None)).await;
                    return Ok(());
                }
                _ = heartbeat.tick() => {
                    writer
                        .send(Message::Text(json!({ "op": 1, "d": sequence }).to_string().into()))
                        .await
                        .map_err(|error| format!("Discord heartbeat failed: {error}"))?;
                }
                frame = reader.next() => {
                    let frame = frame.ok_or("Discord gateway closed")?
                        .map_err(|error| format!("Discord gateway read failed: {error}"))?;
                    match frame {
                        Message::Text(text) => {
                            let envelope: GatewayEnvelope = serde_json::from_str(&text)
                                .map_err(|error| format!("Discord gateway event was invalid: {error}"))?;
                            if let Some(next_sequence) = envelope.s {
                                sequence = Some(next_sequence);
                            }
                            match envelope.op {
                                0 if envelope.t.as_deref() == Some("READY") => {
                                    self.registry
                                        .set_connected(ChannelKind::Discord, Some(format!("{} ({})", me.username, me.id)))
                                        .await;
                                }
                                0 if envelope.t.as_deref() == Some("MESSAGE_CREATE") => {
                                    let message: DiscordMessage = serde_json::from_value(envelope.d)
                                        .map_err(|error| format!("Discord MESSAGE_CREATE was invalid: {error}"))?;
                                    if message.author.bot || message.author.id == me.id || message.content.trim().is_empty() {
                                        continue;
                                    }
                                    if !is_allowed(&config.allowed_channel_ids, &message.channel_id) {
                                        tracing::debug!(channel_id = %message.channel_id, "ignored unauthorized Discord channel");
                                        continue;
                                    }
                                    let peer_key = format!("channel:{}:user:{}", message.channel_id, message.author.id);
                                    match router.handle_text(&peer_key, &message.channel_id, &message.content, MAX_MESSAGE_LENGTH).await {
                                        Ok(chunks) => {
                                            for chunk in chunks {
                                                self.send_text(&token, &message.channel_id, &chunk, &cancellation).await?;
                                            }
                                        }
                                        Err(error) => {
                                            tracing::warn!(message_id = %message.id, %error, "failed to handle Discord message");
                                            let _ = self.send_text(
                                                &token,
                                                &message.channel_id,
                                                "OpenAgent could not process that message. Please try again.",
                                                &cancellation,
                                            ).await;
                                        }
                                    }
                                }
                                1 => {
                                    writer
                                        .send(Message::Text(json!({ "op": 1, "d": sequence }).to_string().into()))
                                        .await
                                        .map_err(|error| format!("Discord requested heartbeat failed: {error}"))?;
                                }
                                7 | 9 => return Err("Discord gateway requested reconnect".into()),
                                _ => {}
                            }
                        }
                        Message::Ping(payload) => writer
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|error| format!("Discord Pong failed: {error}"))?,
                        Message::Close(frame) => return Err(format!("Discord gateway closed: {frame:?}")),
                        _ => {}
                    }
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct DiscordUser {
    id: String,
    username: String,
    #[serde(default)]
    bot: bool,
}

#[derive(Debug, Deserialize)]
struct DiscordMessage {
    id: String,
    channel_id: String,
    content: String,
    author: DiscordUser,
}

#[derive(Debug, Deserialize)]
struct GatewayEnvelope {
    op: u64,
    #[serde(default)]
    d: serde_json::Value,
    s: Option<u64>,
    t: Option<String>,
}
