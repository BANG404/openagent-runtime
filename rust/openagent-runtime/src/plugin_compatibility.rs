use openagent_protocol::PLUGIN_PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn current_version() -> u32 {
    PLUGIN_PROTOCOL_VERSION
}

/// Versioned optional capabilities implemented by this Runtime. Contract 1
/// alone does not imply that an older Runtime implements these operations.
pub const FEATURES: &[&str] = &[
    "configuration-v1",
    "plugin-oauth-v1",
    "theme-v1",
    "theme-fonts-v1",
    "integration-v1",
    "conversation-observations-v1",
    "model-observations-v1",
    "context-sessions-v1",
];

pub fn runtime_contract() -> Value {
    serde_json::json!({"plugin_protocol": current_version(), "features": FEATURES})
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginCompatibility {
    pub plugin_protocol: PluginProtocolRange,
    #[serde(default)]
    pub features: Vec<String>,
}

impl Default for PluginCompatibility {
    fn default() -> Self {
        Self {
            plugin_protocol: PluginProtocolRange { min: 1, max: 1 },
            features: Vec::new(),
        }
    }
}

impl PluginCompatibility {
    pub fn check(&self) -> Result<(), String> {
        check(Some(self.plugin_protocol))?;
        for feature in &self.features {
            if !FEATURES.contains(&feature.as_str()) {
                return Err(format!(
                    "Plugin requires unsupported Runtime feature '{feature}'"
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn declared_compatibility(manifest: &Value) -> Result<PluginCompatibility, String> {
    let Some(value) = manifest.pointer("/extensions/openagent/compatibility") else {
        return Ok(PluginCompatibility::default());
    };
    let parsed: PluginCompatibility = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid extensions.openagent.compatibility: {error}"))?;
    if parsed.plugin_protocol.min == 0 || parsed.plugin_protocol.min > parsed.plugin_protocol.max {
        return Err("plugin_protocol requires 1 <= min <= max".into());
    }
    Ok(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginProtocolRange {
    pub min: u32,
    pub max: u32,
}

impl PluginProtocolRange {
    pub fn accepts(self, version: u32) -> bool {
        self.min > 0 && self.min <= self.max && (self.min..=self.max).contains(&version)
    }
}

pub(crate) fn check(range: Option<PluginProtocolRange>) -> Result<(), String> {
    let range = range.unwrap_or(PluginProtocolRange { min: 1, max: 1 });
    if range.accepts(PLUGIN_PROTOCOL_VERSION) {
        Ok(())
    } else {
        Err(format!(
            "Plugin requires protocol {}..{}, but this Runtime supports {}; install a compatible plugin or Runtime",
            range.min, range.max, PLUGIN_PROTOCOL_VERSION
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_and_declared_protocol_ranges() {
        assert!(declared_compatibility(&json!({})).unwrap().check().is_ok());
        assert!(PluginProtocolRange { min: 1, max: 2 }.accepts(2));
        assert!(!PluginProtocolRange { min: 1, max: 1 }.accepts(2));
        assert!(check(Some(PluginProtocolRange { min: 2, max: 3 })).is_err());
    }

    #[test]
    fn malformed_ranges_are_manifest_errors() {
        for range in [
            json!({"min": 0, "max": 1}),
            json!({"min": 2, "max": 1}),
            json!({"min": "1", "max": 1}),
            json!({"min": 1}),
            json!({"min": 1, "max": 1, "typo": true}),
        ] {
            assert!(declared_compatibility(&json!({"extensions":{"openagent":{
                "compatibility":{"plugin_protocol":range}
            }}}))
            .is_err());
        }
    }

    #[test]
    fn context_session_feature_requires_the_supported_version() {
        for (feature, accepted) in [
            ("context-sessions-v1", true),
            ("context-sessions-v2", false),
        ] {
            assert_eq!(
                declared_compatibility(&json!({"extensions":{"openagent":{
                    "compatibility":{"plugin_protocol":{"min":1,"max":1},"features":[feature]}
                }}}))
                .unwrap()
                .check()
                .is_ok(),
                accepted
            );
        }
    }
}
