//! Opaque checkpoint projection for package-owned Agent Plugin state.
//!
//! A plugin may attach any JSON object to an Agent turn so its UI can recover
//! progress from a checkpoint.  The Runtime only authenticates the owning
//! package id and carries the value through serialization.  It does not know
//! the package's status vocabulary, reducer, item schema, or completion rule.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct PluginFlowState {
    /// The authenticated package identity copied from the projection object.
    pub plugin_id: String,
    /// The complete package-owned projection, including `plugin_id`.
    pub state: Value,
}

impl PluginFlowState {
    fn from_value(state: Value) -> Result<Self, String> {
        let object = state
            .as_object()
            .ok_or_else(|| "plugin flow state must be a JSON object".to_string())?;
        let plugin_id = object
            .get("plugin_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "plugin flow state requires a non-empty plugin_id".to_string())?
            .to_string();
        Ok(Self { plugin_id, state })
    }

    pub fn state(&self) -> &Value {
        &self.state
    }
}

#[derive(Debug, Clone, PartialEq)]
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
    pub fn plugin_id(&self) -> Option<&str> {
        match self {
            Self::Plugin(state) => Some(&state.plugin_id),
            Self::Legacy { .. } => None,
        }
    }
}

impl Serialize for FlowState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = match self {
            Self::Plugin(state) => serde_json::json!({
                "kind": "plugin",
                "state": state.state,
            }),
            Self::Legacy { kind, state } => serde_json::json!({
                "kind": kind,
                "state": state,
            }),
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
            PluginFlowState::from_value(state)
                .map(Self::Plugin)
                .map_err(serde::de::Error::custom)
        } else {
            Ok(Self::Legacy { kind, state })
        }
    }
}

/// Build an opaque package projection after checking that it carries the
/// authenticated package identity.  The package owns every other field.
pub fn plugin_projection(plugin_id: impl Into<String>, state: Value) -> Result<FlowState, String> {
    let plugin_id = plugin_id.into();
    let parsed = PluginFlowState::from_value(state)?;
    if parsed.plugin_id != plugin_id {
        return Err("plugin flow state belongs to another plugin".to_string());
    }
    Ok(FlowState::Plugin(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_projection_round_trips_without_host_domain_fields() {
        let state = serde_json::json!({
            "plugin_id": "demo",
            "opaque_status": "queued-by-package",
            "custom": { "nodes": ["a", "b"] }
        });
        let flow = plugin_projection("demo", state.clone()).unwrap();
        let value = serde_json::to_value(&flow).unwrap();
        assert_eq!(value["kind"], "plugin");
        assert_eq!(value["state"], state);
        assert_eq!(serde_json::from_value::<FlowState>(value).unwrap(), flow);
    }

    #[test]
    fn projection_rejects_a_cross_package_identity() {
        let error = plugin_projection(
            "demo",
            serde_json::json!({ "plugin_id": "other", "state": "opaque" }),
        )
        .unwrap_err();
        assert!(error.contains("another plugin"));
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
