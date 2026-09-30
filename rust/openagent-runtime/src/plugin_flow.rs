//! Generic checkpoint projection for package-owned Agent Plugin flows.
//!
//! Goal and Graph are implemented by their packages. The Runtime only persists
//! the package's display projection and carries unknown legacy flow payloads as
//! opaque data so upgrading the host does not destroy older checkpoints.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Blocked,
    Cancelled,
}

impl RunStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "blocked" => Some(Self::Blocked),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PluginFlowState {
    pub plugin_id: String,
    pub flow_id: String,
    pub title: String,
    pub status: String,
    #[serde(default)]
    pub items: Vec<PluginFlowItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PluginFlowItem {
    pub id: String,
    pub label: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowState {
    Plugin(PluginFlowState),
    /// A flow written by an older host. Its schema is owned by the old package
    /// and must not be interpreted by the generic Runtime.
    Legacy {
        kind: String,
        state: Value,
    },
}

impl FlowState {
    pub fn status(&self) -> RunStatus {
        RunStatus::parse(&self.status_string()).unwrap_or(RunStatus::Running)
    }

    pub fn status_string(&self) -> String {
        match self {
            Self::Plugin(plugin) => plugin.status.clone(),
            Self::Legacy { state, .. } => state
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running")
                .to_string(),
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.status().is_terminal()
    }
}

impl Serialize for FlowState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = match self {
            Self::Plugin(state) => serde_json::json!({ "kind": "plugin", "state": state }),
            Self::Legacy { kind, state } => serde_json::json!({ "kind": kind, "state": state }),
        };
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FlowState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("flow must be an object"))?;
        let kind = object
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| serde::de::Error::custom("flow.kind must be a string"))?
            .to_string();
        let state = object.get("state").cloned().unwrap_or(Value::Null);
        if kind == "plugin" {
            serde_json::from_value(state)
                .map(Self::Plugin)
                .map_err(serde::de::Error::custom)
        } else {
            Ok(Self::Legacy { kind, state })
        }
    }
}

/// Build a package-owned display state without giving the host a domain model.
pub fn plugin_state(
    plugin_id: impl Into<String>,
    flow_id: impl Into<String>,
    title: impl Into<String>,
    status: impl Into<String>,
) -> FlowState {
    FlowState::Plugin(PluginFlowState {
        plugin_id: plugin_id.into(),
        flow_id: flow_id.into(),
        title: title.into(),
        status: status.into(),
        items: Vec::new(),
        summary: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_projection_round_trips_without_host_domain_fields() {
        let state = plugin_state("goal", "plugin:goal:goal", "Ship it", "running");
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(value["kind"], "plugin");
        assert_eq!(value["state"]["plugin_id"], "goal");
        assert_eq!(serde_json::from_value::<FlowState>(value).unwrap(), state);
    }

    #[test]
    fn old_flow_payloads_are_kept_opaque() {
        let value = serde_json::json!({
            "kind": "graph",
            "state": { "nodes": [{ "id": "a" }], "status": "running" }
        });
        let flow: FlowState = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(flow, FlowState::Legacy { ref kind, .. } if kind == "graph"));
        assert_eq!(serde_json::to_value(flow).unwrap(), value);
    }
}
