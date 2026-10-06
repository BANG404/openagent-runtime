//! Session-scoped leases for declared plugin MCP tools; transport and grants
//! remain unchanged. Revocation also reaches previously composed proxies.
use crate::config::McpToolMode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct PluginMcpMounts(Arc<Mutex<BTreeMap<String, MountGate>>>);
#[derive(Clone, Default)]
pub struct MountGate(Arc<Mutex<Option<Lease>>>);
struct Lease {
    mode: McpToolMode,
    expires: Instant,
    mounted: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountRequest {
    pub server: String,
    pub mode: McpToolMode,
    pub ttl_secs: u64,
}
#[derive(Serialize)]
pub struct MountStatus {
    pub server: String,
    pub mounted: bool,
    pub requested_mode: Option<McpToolMode>,
    pub remaining_ms: Option<u64>,
}
impl MountGate {
    pub fn active(&self) -> bool {
        self.0
            .lock()
            .expect("MCP mount lock poisoned")
            .as_ref()
            .is_none_or(|lease| lease.mounted && Instant::now() < lease.expires)
    }
    pub fn mode(&self) -> Option<McpToolMode> {
        self.0
            .lock()
            .expect("MCP mount lock poisoned")
            .as_ref()
            .map(|lease| lease.mode)
    }
    pub fn mount(&self, mode: McpToolMode, ttl_secs: u64) -> Result<(), String> {
        if !(1..=86400).contains(&ttl_secs) {
            return Err("MCP mount ttl_secs must be 1..86400".into());
        }
        *self.0.lock().expect("MCP mount lock poisoned") = Some(Lease {
            mode,
            expires: Instant::now() + Duration::from_secs(ttl_secs),
            mounted: true,
        });
        Ok(())
    }
    pub fn unmount(&self) {
        *self.0.lock().expect("MCP mount lock poisoned") = Some(Lease {
            mode: McpToolMode::Relay,
            expires: Instant::now(),
            mounted: false,
        });
    }
    pub fn status(&self, server: String) -> MountStatus {
        let lease = self.0.lock().expect("MCP mount lock poisoned");
        MountStatus {
            server,
            mounted: lease
                .as_ref()
                .is_none_or(|lease| lease.mounted && Instant::now() < lease.expires),
            requested_mode: lease.as_ref().map(|lease| lease.mode),
            remaining_ms: lease.as_ref().map(|lease| {
                lease
                    .expires
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64
            }),
        }
    }
}
impl PluginMcpMounts {
    pub fn gate(&self, server_id: &str) -> MountGate {
        self.0
            .lock()
            .expect("MCP registry lock poisoned")
            .entry(server_id.into())
            .or_default()
            .clone()
    }
    pub fn retain(&self, server_ids: &[String]) {
        self.0
            .lock()
            .expect("MCP registry lock poisoned")
            .retain(|id, gate| {
                if server_ids.contains(id) {
                    true
                } else {
                    gate.unmount();
                    false
                }
            });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leases_share_revocation_and_have_bounded_lifetime() {
        let mounts = PluginMcpMounts::default();
        let gate = mounts.gate("plugin:a:tools");
        assert!(gate.active());
        assert!(gate.mount(McpToolMode::Direct, 0).is_err());
        gate.mount(McpToolMode::Relay, 1).unwrap();
        assert_eq!(
            mounts.gate("plugin:a:tools").mode(),
            Some(McpToolMode::Relay)
        );
        gate.0.lock().unwrap().as_mut().unwrap().expires = Instant::now();
        assert!(!gate.active());
        gate.mount(McpToolMode::Direct, 60).unwrap();
        mounts.retain(&[]);
        assert!(!gate.active());
        assert!(mounts.gate("plugin:a:tools").active());
    }
}
