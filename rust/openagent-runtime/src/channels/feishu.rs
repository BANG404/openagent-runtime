use super::conversation::{is_allowed, ChannelConversationRouter};
use super::{ChannelAdapter, ChannelKind, ChannelRegistry};
use crate::state::OpenAgentRuntime;
use async_trait::async_trait;
use lark_channel::lark_openapi::{
    OpenApiClient, ReqwestOpenApiTransport, TokioTungsteniteWebSocketTransport, WebSocketEventAck,
};
use lark_channel::{
    ChannelConfig, ChannelEvent, Domain, EventLoop, EventLoopOptions, MessageId, MessageSender,
    MessageSenderType, OpenApiWebSocketEventConnector,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_MESSAGE_LENGTH: usize = 20_000;

pub(super) struct FeishuAdapter {
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
}

impl FeishuAdapter {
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

#[async_trait]
impl ChannelAdapter for FeishuAdapter {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String> {
        let config = self
            .runtime
            .state()
            .config
            .lock()
            .await
            .channels
            .feishu
            .clone();
        if config.app_id.trim().is_empty() || config.app_secret.trim().is_empty() {
            return Err("Feishu App ID and App Secret are required".into());
        }
        tokio::fs::create_dir_all(&self.state_root)
            .await
            .map_err(|error| format!("Failed to prepare Feishu state directory: {error}"))?;
        let mut channel_config = ChannelConfig::new(config.app_id.clone(), config.app_secret);
        channel_config.domain = if config.domain == "lark" {
            Domain::Lark
        } else {
            Domain::Feishu
        };
        let openapi = OpenApiClient::new(channel_config, ReqwestOpenApiTransport::new());
        openapi
            .tenant_access_token()
            .await
            .map_err(|error| format!("Feishu authentication failed: {error}"))?;
        let sender = MessageSender::new(openapi.clone());
        let connector =
            OpenApiWebSocketEventConnector::new(openapi, TokioTungsteniteWebSocketTransport::new());
        let router = ChannelConversationRouter::load(
            self.runtime.clone(),
            if config.domain == "lark" {
                "Lark"
            } else {
                "Feishu"
            },
            self.state_root.join("conversations.json"),
        )
        .await?;
        self.registry
            .set_connected(ChannelKind::Feishu, Some(config.app_id))
            .await;
        let allowlist = Arc::new(config.allowed_chat_ids);
        let mut event_loop = EventLoop::with_options(
            connector,
            EventLoopOptions::new()
                .with_max_reconnects(usize::MAX)
                .with_reconnect_delay(Duration::from_secs(2))
                .with_server_reconnect_config(true),
        );

        tokio::select! {
            _ = cancellation.cancelled() => Ok(()),
            result = event_loop.run(move |event| {
                let sender = sender.clone();
                let router = router.clone();
                let allowlist = allowlist.clone();
                async move {
                    let ChannelEvent::Message(message) = event.event else {
                        return Ok(WebSocketEventAck::ok());
                    };
                    if message.sender.sender_type == MessageSenderType::Bot
                        || message.text.trim().is_empty()
                        || !is_allowed(&allowlist, &message.chat_id)
                    {
                        return Ok(WebSocketEventAck::ok());
                    }
                    let peer_key = format!("chat:{}:sender:{}", message.chat_id, message.sender.open_id);
                    match router
                        .handle_text(&peer_key, &message.chat_id, &message.text, MAX_MESSAGE_LENGTH)
                        .await
                    {
                        Ok(chunks) => {
                            for chunk in chunks {
                                sender
                                    .text_reply(MessageId(message.message_id.clone()), chunk)
                                    .send()
                                    .await?;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(message_id = %message.message_id, %error, "failed to handle Feishu message");
                            let _ = sender
                                .text_reply(
                                    MessageId(message.message_id),
                                    "OpenAgent could not process that message. Please try again.",
                                )
                                .send()
                                .await;
                        }
                    }
                    Ok(WebSocketEventAck::ok())
                }
            }) => result.map(|_| ()).map_err(|error| format!("Feishu WebSocket stopped: {error}")),
        }
    }
}
