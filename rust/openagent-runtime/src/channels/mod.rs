//! External messaging adapters that enter OpenAgent through the canonical facade.
//!
//! Runtime construction remains transport-free. Product hosts explicitly start
//! the supervisor and provide the durable state root used by adapters.

mod wechat;

use crate::state::{AppState, OpenAgentRuntime};
use async_trait::async_trait;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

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

#[derive(Default)]
struct ChannelRegistryInner {
    supervisor_started: AtomicBool,
    restart_generation: AtomicU64,
    wechat_status: Mutex<WechatChannelStatus>,
}

#[derive(Clone, Default)]
pub struct ChannelRegistry {
    inner: Arc<ChannelRegistryInner>,
}

impl ChannelRegistry {
    async fn set_wechat_status(&self, status: WechatChannelStatus) {
        *self.inner.wechat_status.lock().await = status;
    }

    fn restart_generation(&self) -> u64 {
        self.inner.restart_generation.load(Ordering::Acquire)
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

    tokio::spawn(async move {
        supervise_wechat(runtime, durable_state_root, registry).await;
    });
    true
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
        .restart_generation
        .fetch_add(1, Ordering::AcqRel);
    Ok(())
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
        let generation = registry.restart_generation();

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
    fn default_status_is_inert_and_contains_no_login_material() {
        assert_eq!(
            WechatChannelStatus::default(),
            WechatChannelStatus {
                enabled: false,
                state: ChannelConnectionState::Disabled,
                qr_image_data_url: None,
                account_id: None,
                error: None,
            }
        );
    }
}
