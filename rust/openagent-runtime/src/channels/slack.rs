use super::conversation::{is_allowed, ChannelConversationRouter};
use super::{ChannelAdapter, ChannelKind, ChannelRegistry};
use crate::state::OpenAgentRuntime;
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const MAX_MESSAGE_LENGTH: usize = 35_000;

pub(super) struct SlackAdapter {
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
    client: reqwest::Client,
}

impl SlackAdapter {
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
                .expect("Slack HTTP client configuration is valid"),
        }
    }

    fn authorization(token: &str) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|error| format!("Slack token is invalid: {error}"))?,
        );
        Ok(headers)
    }

    async fn auth_test(&self, bot_token: &str) -> Result<SlackAuth, String> {
        let response: SlackAuth = self
            .client
            .post("https://slack.com/api/auth.test")
            .headers(Self::authorization(bot_token)?)
            .send()
            .await
            .map_err(|error| format!("Slack authentication failed: {error}"))?
            .json()
            .await
            .map_err(|error| format!("Slack auth.test returned invalid JSON: {error}"))?;
        if !response.ok {
            return Err(format!(
                "Slack authentication failed: {}",
                response.error.as_deref().unwrap_or("unknown error")
            ));
        }
        Ok(response)
    }

    async fn socket_url(&self, app_token: &str) -> Result<String, String> {
        let response: SlackSocketOpen = self
            .client
            .post("https://slack.com/api/apps.connections.open")
            .headers(Self::authorization(app_token)?)
            .send()
            .await
            .map_err(|error| format!("Slack Socket Mode connection failed: {error}"))?
            .json()
            .await
            .map_err(|error| {
                format!("Slack apps.connections.open returned invalid JSON: {error}")
            })?;
        if !response.ok {
            return Err(format!(
                "Slack Socket Mode connection failed: {}",
                response.error.as_deref().unwrap_or("unknown error")
            ));
        }
        response
            .url
            .ok_or_else(|| "Slack apps.connections.open omitted its WebSocket URL".to_string())
    }

    async fn send_text(
        &self,
        token: &str,
        channel: &str,
        text: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let request = self
            .client
            .post("https://slack.com/api/chat.postMessage")
            .headers(Self::authorization(token)?)
            .json(&json!({ "channel": channel, "text": text }));
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err("Slack request cancelled".into()),
            response = request.send() => response.map_err(|error| format!("Slack send failed: {error}"))?,
        };
        let response: SlackApiResponse = response
            .json()
            .await
            .map_err(|error| format!("Slack chat.postMessage returned invalid JSON: {error}"))?;
        if !response.ok {
            return Err(format!(
                "Slack send failed: {}",
                response.error.as_deref().unwrap_or("unknown error")
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelAdapter for SlackAdapter {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String> {
        let config = self
            .runtime
            .state()
            .config
            .lock()
            .await
            .channels
            .slack
            .clone();
        let bot_token = config.bot_token.trim().to_string();
        let app_token = config.app_token.trim().to_string();
        if bot_token.is_empty() || app_token.is_empty() {
            return Err("Slack Bot Token and App Token are required".into());
        }
        tokio::fs::create_dir_all(&self.state_root)
            .await
            .map_err(|error| format!("Failed to prepare Slack state directory: {error}"))?;
        let auth = self.auth_test(&bot_token).await?;
        let socket_url = self.socket_url(&app_token).await?;
        let router = ChannelConversationRouter::load(
            self.runtime.clone(),
            "Slack",
            self.state_root.join("conversations.json"),
        )
        .await?;
        let (socket, _) = tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            result = tokio_tungstenite::connect_async(&socket_url) => result.map_err(|error| format!("Slack WebSocket connection failed: {error}"))?,
        };
        self.registry
            .set_connected(
                ChannelKind::Slack,
                auth.team.clone().or_else(|| auth.user_id.clone()),
            )
            .await;
        let (mut writer, mut reader) = socket.split();

        loop {
            tokio::select! {
                _ = cancellation.cancelled() => {
                    let _ = writer.send(Message::Close(None)).await;
                    return Ok(());
                }
                frame = reader.next() => {
                    let frame = frame.ok_or("Slack WebSocket closed")?
                        .map_err(|error| format!("Slack WebSocket read failed: {error}"))?;
                    match frame {
                        Message::Text(text) => {
                            let envelope: serde_json::Value = serde_json::from_str(&text)
                                .map_err(|error| format!("Slack Socket Mode event was invalid: {error}"))?;
                            if let Some(envelope_id) = envelope.get("envelope_id").and_then(|value| value.as_str()) {
                                writer
                                    .send(Message::Text(json!({ "envelope_id": envelope_id }).to_string().into()))
                                    .await
                                    .map_err(|error| format!("Slack event acknowledgement failed: {error}"))?;
                            }
                            match envelope.get("type").and_then(|value| value.as_str()) {
                                Some("disconnect") => return Err("Slack requested a Socket Mode reconnect".into()),
                                Some("events_api") => {}
                                _ => continue,
                            }
                            let Some(event) = envelope.get("payload").and_then(|value| value.get("event")) else {
                                continue;
                            };
                            let event: SlackMessageEvent = match serde_json::from_value(event.clone()) {
                                Ok(event) => event,
                                Err(_) => continue,
                            };
                            if event.kind != "message"
                                || event.bot_id.is_some()
                                || event.subtype.is_some()
                                || event.text.trim().is_empty()
                                || !is_allowed(&config.allowed_channel_ids, &event.channel)
                            {
                                continue;
                            }
                            let text = strip_bot_mention(&event.text, auth.user_id.as_deref());
                            if text.is_empty() {
                                continue;
                            }
                            let identity = event.user.as_deref().unwrap_or(&event.channel);
                            let peer_key = format!("channel:{}:user:{}", event.channel, identity);
                            match router.handle_text(&peer_key, &event.channel, text, MAX_MESSAGE_LENGTH).await {
                                Ok(chunks) => {
                                    for chunk in chunks {
                                        self.send_text(&bot_token, &event.channel, &chunk, &cancellation).await?;
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(channel = %event.channel, %error, "failed to handle Slack message");
                                    let _ = self.send_text(
                                        &bot_token,
                                        &event.channel,
                                        "OpenAgent could not process that message. Please try again.",
                                        &cancellation,
                                    ).await;
                                }
                            }
                        }
                        Message::Ping(payload) => writer
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|error| format!("Slack Pong failed: {error}"))?,
                        Message::Close(frame) => return Err(format!("Slack WebSocket closed: {frame:?}")),
                        _ => {}
                    }
                }
            }
        }
    }
}

fn strip_bot_mention<'a>(text: &'a str, bot_user_id: Option<&str>) -> &'a str {
    let trimmed = text.trim();
    let Some(bot_user_id) = bot_user_id else {
        return trimmed;
    };
    trimmed
        .strip_prefix(&format!("<@{bot_user_id}>"))
        .unwrap_or(trimmed)
        .trim()
}

#[derive(Debug, Deserialize)]
struct SlackAuth {
    ok: bool,
    error: Option<String>,
    user_id: Option<String>,
    team: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackSocketOpen {
    ok: bool,
    error: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackApiResponse {
    ok: bool,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SlackMessageEvent {
    #[serde(rename = "type")]
    kind: String,
    channel: String,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    subtype: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_only_the_current_bot_mention() {
        assert_eq!(strip_bot_mention(" <@B123> hello ", Some("B123")), "hello");
        assert_eq!(
            strip_bot_mention("<@OTHER> hello", Some("B123")),
            "<@OTHER> hello"
        );
    }
}
