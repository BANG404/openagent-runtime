//! External messaging adapters that enter OpenAgent through the canonical facade.
//!
//! Runtime construction remains transport-free. Product hosts explicitly start
//! the supervisor and provide the durable state root used by adapters.

mod conversation;
mod discord;
mod feishu;
mod qq;
mod slack;
mod telegram;
mod wechat;

use crate::state::{AppState, OpenAgentRuntime};
use async_trait::async_trait;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Feishu,
    Telegram,
    Qq,
    Wechat,
    Discord,
    Slack,
}

impl ChannelKind {
    fn state_dir(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Telegram => "telegram",
            Self::Qq => "qq",
            Self::Wechat => "wechat",
            Self::Discord => "discord",
            Self::Slack => "slack",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelConnectionState {
    Disabled,
    Starting,
    AwaitingScan,
    Connected,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChannelStatus {
    pub channel: ChannelKind,
    pub enabled: bool,
    pub state: ChannelConnectionState,
    pub account_id: Option<String>,
    pub error: Option<String>,
}

impl ChannelStatus {
    fn disabled(channel: ChannelKind) -> Self {
        Self {
            channel,
            enabled: false,
            state: ChannelConnectionState::Disabled,
            account_id: None,
            error: None,
        }
    }

    fn starting(channel: ChannelKind) -> Self {
        Self {
            channel,
            enabled: true,
            state: ChannelConnectionState::Starting,
            account_id: None,
            error: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WechatChannelStatus {
    pub enabled: bool,
    pub state: ChannelConnectionState,
    pub qr_image_data_url: Option<String>,
    pub account_id: Option<String>,
    pub error: Option<String>,
}

impl Default for WechatChannelStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            state: ChannelConnectionState::Disabled,
            qr_image_data_url: None,
            account_id: None,
            error: None,
        }
    }
}

struct ChannelRegistryInner {
    supervisor_started: AtomicBool,
    wechat_restart_generation: AtomicU64,
    statuses: Mutex<BTreeMap<ChannelKind, ChannelStatus>>,
    wechat_status: Mutex<WechatChannelStatus>,
}

impl Default for ChannelRegistryInner {
    fn default() -> Self {
        let statuses = [
            ChannelKind::Feishu,
            ChannelKind::Telegram,
            ChannelKind::Qq,
            ChannelKind::Discord,
            ChannelKind::Slack,
        ]
        .into_iter()
        .map(|kind| (kind, ChannelStatus::disabled(kind)))
        .collect();
        Self {
            supervisor_started: AtomicBool::new(false),
            wechat_restart_generation: AtomicU64::new(0),
            statuses: Mutex::new(statuses),
            wechat_status: Mutex::new(WechatChannelStatus::default()),
        }
    }
}

#[derive(Clone, Default)]
pub struct ChannelRegistry {
    inner: Arc<ChannelRegistryInner>,
}

impl ChannelRegistry {
    pub(super) async fn set_status(&self, status: ChannelStatus) {
        self.inner
            .statuses
            .lock()
            .await
            .insert(status.channel, status);
    }

    pub(super) async fn set_connected(&self, channel: ChannelKind, account_id: Option<String>) {
        self.set_status(ChannelStatus {
            channel,
            enabled: true,
            state: ChannelConnectionState::Connected,
            account_id,
            error: None,
        })
        .await;
    }

    pub(super) async fn set_wechat_status(&self, status: WechatChannelStatus) {
        *self.inner.wechat_status.lock().await = status;
    }

    fn wechat_restart_generation(&self) -> u64 {
        self.inner.wechat_restart_generation.load(Ordering::Acquire)
    }
}

#[async_trait]
trait ChannelAdapter: Send {
    async fn run(self: Box<Self>, cancellation: CancellationToken) -> Result<(), String>;
}

/// Start product channel lifecycle once for this runtime.
pub fn start_channel_supervisor(
    runtime: Arc<OpenAgentRuntime>,
    durable_state_root: PathBuf,
) -> bool {
    let registry = runtime.state().channels.clone();
    if registry
        .inner
        .supervisor_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }

    let wechat_runtime = runtime.clone();
    let wechat_root = durable_state_root.clone();
    let wechat_registry = registry.clone();
    tokio::spawn(async move {
        supervise_wechat(wechat_runtime, wechat_root, wechat_registry).await;
    });
    for channel in [
        ChannelKind::Feishu,
        ChannelKind::Telegram,
        ChannelKind::Qq,
        ChannelKind::Discord,
        ChannelKind::Slack,
    ] {
        let runtime = runtime.clone();
        let root = durable_state_root.clone();
        let registry = registry.clone();
        tokio::spawn(async move { supervise_standard(channel, runtime, root, registry).await });
    }
    true
}

pub async fn get_channel_statuses(state: &AppState) -> Vec<ChannelStatus> {
    state
        .channels
        .inner
        .statuses
        .lock()
        .await
        .values()
        .cloned()
        .collect()
}

pub async fn get_wechat_channel_status(state: &AppState) -> WechatChannelStatus {
    state.channels.inner.wechat_status.lock().await.clone()
}

/// Forget cached login credentials and force a fresh QR-code login.
pub async fn reset_wechat_channel(state: &AppState) -> Result<(), String> {
    let root = crate::config::config_dir().join("channels").join("wechat");
    match tokio::fs::remove_file(root.join("credentials.json")).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to remove WeChat credentials: {error}")),
    }
    state
        .channels
        .inner
        .wechat_restart_generation
        .fetch_add(1, Ordering::AcqRel);
    Ok(())
}

async fn supervise_standard(
    channel: ChannelKind,
    runtime: Arc<OpenAgentRuntime>,
    durable_state_root: PathBuf,
    registry: ChannelRegistry,
) {
    let mut active: Option<(
        String,
        CancellationToken,
        tokio::task::JoinHandle<Result<(), String>>,
    )> = None;
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(750));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;
        let (enabled, fingerprint) = channel_config(&runtime, channel).await;
        if let Some((active_fingerprint, cancellation, task)) = active.as_mut() {
            if !enabled || *active_fingerprint != fingerprint {
                cancellation.cancel();
            }
            if task.is_finished() {
                let (_, _, finished) = active.take().expect("active task exists");
                let result = finished.await.unwrap_or_else(|error| {
                    Err(format!("{channel:?} adapter task failed: {error}"))
                });
                if enabled {
                    let error = result
                        .err()
                        .unwrap_or_else(|| format!("{channel:?} adapter stopped"));
                    registry
                        .set_status(ChannelStatus {
                            channel,
                            enabled: true,
                            state: ChannelConnectionState::Error,
                            account_id: None,
                            error: Some(error.clone()),
                        })
                        .await;
                    tracing::warn!(?channel, %error, "messaging channel adapter stopped");
                }
            }
        }

        if !enabled {
            if active.is_none() {
                registry.set_status(ChannelStatus::disabled(channel)).await;
            }
            continue;
        }

        if active.is_none() {
            registry.set_status(ChannelStatus::starting(channel)).await;
            let cancellation = CancellationToken::new();
            let adapter = build_adapter(
                channel,
                runtime.clone(),
                durable_state_root
                    .join("channels")
                    .join(channel.state_dir()),
                registry.clone(),
            );
            let child = cancellation.clone();
            let task = tokio::spawn(async move { adapter.run(child).await });
            active = Some((fingerprint, cancellation, task));
        }
    }
}

async fn channel_config(runtime: &OpenAgentRuntime, channel: ChannelKind) -> (bool, String) {
    let config = runtime.state().config.lock().await;
    match channel {
        ChannelKind::Feishu => (
            config.channels.feishu.enabled,
            serde_json::to_string(&config.channels.feishu).unwrap_or_default(),
        ),
        ChannelKind::Telegram => (
            config.channels.telegram.enabled,
            serde_json::to_string(&config.channels.telegram).unwrap_or_default(),
        ),
        ChannelKind::Qq => (
            config.channels.qq.enabled,
            serde_json::to_string(&config.channels.qq).unwrap_or_default(),
        ),
        ChannelKind::Discord => (
            config.channels.discord.enabled,
            serde_json::to_string(&config.channels.discord).unwrap_or_default(),
        ),
        ChannelKind::Slack => (
            config.channels.slack.enabled,
            serde_json::to_string(&config.channels.slack).unwrap_or_default(),
        ),
        ChannelKind::Wechat => unreachable!("WeChat has a dedicated supervisor"),
    }
}

fn build_adapter(
    channel: ChannelKind,
    runtime: Arc<OpenAgentRuntime>,
    state_root: PathBuf,
    registry: ChannelRegistry,
) -> Box<dyn ChannelAdapter> {
    match channel {
        ChannelKind::Feishu => Box::new(feishu::FeishuAdapter::new(runtime, state_root, registry)),
        ChannelKind::Telegram => Box::new(telegram::TelegramAdapter::new(
            runtime, state_root, registry,
        )),
        ChannelKind::Qq => Box::new(qq::QqAdapter::new(runtime, state_root, registry)),
        ChannelKind::Discord => {
            Box::new(discord::DiscordAdapter::new(runtime, state_root, registry))
        }
        ChannelKind::Slack => Box::new(slack::SlackAdapter::new(runtime, state_root, registry)),
        ChannelKind::Wechat => unreachable!("WeChat has a dedicated supervisor"),
    }
}

async fn supervise_wechat(
    runtime: Arc<OpenAgentRuntime>,
    durable_state_root: PathBuf,
    registry: ChannelRegistry,
) {
    let mut active: Option<(
        u64,
        CancellationToken,
        tokio::task::JoinHandle<Result<(), String>>,
    )> = None;
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(750));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;
        let enabled = runtime.state().config.lock().await.channels.wechat.enabled;
        let generation = registry.wechat_restart_generation();

        if let Some((active_generation, cancellation, task)) = active.as_mut() {
            if !enabled || *active_generation != generation {
                cancellation.cancel();
            }
            if task.is_finished() {
                let (_, _, finished) = active.take().expect("active task exists");
                let result = finished
                    .await
                    .unwrap_or_else(|error| Err(format!("WeChat adapter task failed: {error}")));
                if enabled {
                    let error = result
                        .err()
                        .unwrap_or_else(|| "WeChat adapter stopped".into());
                    registry
                        .set_wechat_status(WechatChannelStatus {
                            enabled: true,
                            state: ChannelConnectionState::Error,
                            qr_image_data_url: None,
                            account_id: None,
                            error: Some(error.clone()),
                        })
                        .await;
                    tracing::warn!(%error, "WeChat channel adapter stopped");
                }
            }
        }

        if !enabled {
            if active.is_none() {
                registry
                    .set_wechat_status(WechatChannelStatus::default())
                    .await;
            }
            continue;
        }

        if active.is_none() {
            registry
                .set_wechat_status(WechatChannelStatus {
                    enabled: true,
                    state: ChannelConnectionState::Starting,
                    qr_image_data_url: None,
                    account_id: None,
                    error: None,
                })
                .await;
            let cancellation = CancellationToken::new();
            let adapter = wechat::WechatAdapter::new(
                runtime.clone(),
                durable_state_root.join("channels").join("wechat"),
                registry.clone(),
            );
            let child = cancellation.clone();
            let task = tokio::spawn(async move { Box::new(adapter).run(child).await });
            active = Some((generation, cancellation, task));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_statuses_are_inert_and_contain_no_credentials() {
        let registry = ChannelRegistry::default();
        let statuses = registry.inner.statuses.try_lock().unwrap();
        assert_eq!(statuses.len(), 5);
        assert!(statuses.values().all(|status| {
            !status.enabled
                && status.state == ChannelConnectionState::Disabled
                && status.account_id.is_none()
                && status.error.is_none()
        }));
        assert_eq!(
            WechatChannelStatus::default().state,
            ChannelConnectionState::Disabled
        );
    }
}
