use super::conversation::{is_allowed, ChannelConversationRouter};
use super::{ChannelAdapter, ChannelKind, ChannelRegistry};
use crate::state::OpenAgentRuntime;
use async_trait::async_trait;
use qq_bot_rs::prelude::{
    Bot, C2cMessage, ChannelMessage, Client, Credentials, EventHandler, GroupMessage, Intents,
    OutgoingChannelMessage, OutgoingMessage,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const MAX_MESSAGE_LENGTH: usize = 2_000;

pub(super) struct QqAdapter {
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
}

impl QqAdapter {
    pub(super) fn new(
        runtime: Arc<OpenAgentRuntime>,
        state_root: PathBuf,
        registry: ChannelRegistry,
    ) -> Self {
        Self {
            runtime,
            state_root,
            registry,
        }
    }
}

struct QqHandler {
    router: ChannelConversationRouter,
    allowlist: Arc<Vec<String>>,
    registry: ChannelRegistry,
}

impl QqHandler {
    async fn route(
        &self,
        peer_key: &str,
        identity: &str,
        text: &str,
    ) -> Result<Vec<String>, String> {
        if !is_allowed(&self.allowlist, identity) {
            tracing::debug!(identity, "ignored unauthorized QQ user");
            return Ok(Vec::new());
        }
        self.router
            .handle_text(peer_key, identity, text, MAX_MESSAGE_LENGTH)
            .await
    }
}

#[async_trait]
impl EventHandler for QqHandler {
    async fn on_ready(&self, _bot: &Bot, ready: qq_bot_rs::types::gateway::ReadyData) {
        self.registry
            .set_connected(ChannelKind::Qq, Some(ready.user.username))
            .await;
    }

    async fn on_at_message_create(&self, bot: &Bot, message: ChannelMessage) {
        let identity = message.author.id.clone();
        let peer_key = format!("channel:{}:user:{}", message.channel_id, identity);
        match self.route(&peer_key, &identity, &message.content).await {
            Ok(chunks) => {
                for chunk in chunks {
                    let reply = OutgoingChannelMessage::text(chunk).reply_to(&message.id);
                    if let Err(error) = bot.post_channel_message(&message.channel_id, &reply).await
                    {
                        tracing::warn!(%error, "failed to send QQ channel reply");
                        break;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(message_id = %message.id, %error, "failed to handle QQ channel message");
                let reply = OutgoingChannelMessage::text(
                    "OpenAgent could not process that message. Please try again.",
                )
                .reply_to(&message.id);
                let _ = bot.post_channel_message(&message.channel_id, &reply).await;
            }
        }
    }

    async fn on_group_at_message_create(&self, bot: &Bot, message: GroupMessage) {
        let identity = message.author.member_openid.clone();
        let peer_key = format!("group:{}:user:{}", message.group_openid, identity);
        match self.route(&peer_key, &identity, &message.content).await {
            Ok(chunks) => {
                for chunk in chunks {
                    let reply = OutgoingMessage::text(chunk).reply_to(&message.id);
                    if let Err(error) = bot.post_group_message(&message.group_openid, &reply).await
                    {
                        tracing::warn!(%error, "failed to send QQ group reply");
                        break;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(message_id = %message.id, %error, "failed to handle QQ group message");
                let reply = OutgoingMessage::text(
                    "OpenAgent could not process that message. Please try again.",
                )
                .reply_to(&message.id);
                let _ = bot.post_group_message(&message.group_openid, &reply).await;
            }
        }
    }

    async fn on_c2c_message_create(&self, bot: &Bot, message: C2cMessage) {
        let identity = message.author.user_openid.clone();
        let peer_key = format!("c2c:{identity}");
        match self.route(&peer_key, &identity, &message.content).await {
            Ok(chunks) => {
                for chunk in chunks {
                    let reply = OutgoingMessage::text(chunk).reply_to(&message.id);
                    if let Err(error) = bot.post_c2c_message(&identity, &reply).await {
                        tracing::warn!(%error, "failed to send QQ direct reply");
                        break;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(message_id = %message.id, %error, "failed to handle QQ direct message");
                let reply = OutgoingMessage::text(
                    "OpenAgent could not process that message. Please try again.",
                )
                .reply_to(&message.id);
                let _ = bot.post_c2c_message(&identity, &reply).await;
            }
        }
    }
}

#[async_trait]
impl ChannelAdapter for QqAdapter {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String> {
        let config = self.runtime.state().config.lock().await.channels.qq.clone();
        if config.app_id.trim().is_empty() || config.client_secret.trim().is_empty() {
            return Err("QQ App ID and Client Secret are required".into());
        }
        tokio::fs::create_dir_all(&self.state_root)
            .await
            .map_err(|error| format!("Failed to prepare QQ state directory: {error}"))?;
        let router = ChannelConversationRouter::load(
            self.runtime.clone(),
            "QQ",
            self.state_root.join("conversations.json"),
        )
        .await?;
        let handler = QqHandler {
            router,
            allowlist: Arc::new(config.allowed_user_ids),
            registry: self.registry.clone(),
        };
        let client = Client::builder()
            .credentials(Credentials::new(config.app_id, config.client_secret))
            .intents(Intents::default_public())
            .handler(handler)
            .build()
            .map_err(|error| format!("Failed to configure QQ adapter: {error}"))?;
        tokio::select! {
            _ = cancellation.cancelled() => Ok(()),
            result = client.run() => result.map_err(|error| format!("QQ gateway stopped: {error}")),
        }
    }
}
