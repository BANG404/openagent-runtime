use openagent_protocol::PLUGIN_PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn current_version() -> u32 {
    PLUGIN_PROTOCOL_VERSION
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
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

/// Missing declarations retain the pre-versioning protocol-1 contract.
pub(crate) fn declared_range(manifest: &Value) -> Result<Option<PluginProtocolRange>, String> {
    let Some(value) = manifest.pointer("/extensions/openagent/compatibility") else {
        return Ok(None);
    };
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Compatibility {
        plugin_protocol: PluginProtocolRange,
        #[serde(default)]
        features: Vec<String>,
    }
    let parsed: Compatibility = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid extensions.openagent.compatibility: {error}"))?;
    for feature in &parsed.features {
        if !matches!(
            feature.as_str(),
            "configuration-v1"
                | "plugin-oauth-v1"
                | "theme-v1"
                | "theme-fonts-v1"
                | "integration-v1"
                | "conversation-observations-v1"
                | "model-observations-v1"
                | "context-sessions-v1"
        ) {
            return Err(format!(
                "Plugin requires unsupported Runtime feature '{feature}'"
            ));
        }
    }
    let range = parsed.plugin_protocol;
    if range.min == 0 || range.min > range.max {
        return Err("plugin_protocol requires 1 <= min <= max".into());
    }
    Ok(Some(range))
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
        assert!(check(declared_range(&json!({})).unwrap()).is_ok());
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
            assert!(declared_range(&json!({"extensions":{"openagent":{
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
                declared_range(&json!({"extensions":{"openagent":{
                    "compatibility":{"plugin_protocol":{"min":1,"max":1},"features":[feature]}
                }}}))
                .is_ok(),
                accepted
            );
        }
    }
}
