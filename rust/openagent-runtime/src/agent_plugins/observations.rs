//! Explicit, package-scoped consent for independent public message projections.
use super::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConversationObservations {
    pub version: u32,
    pub consent_field: String,
}

pub(super) fn parse(
    manifest: &Value,
    configuration: Option<&configuration::PluginConfiguration>,
) -> Result<Option<ConversationObservations>, String> {
    parse_kind(
        manifest,
        configuration,
        "conversation_observations",
        "conversation-observations-v1",
    )
}

pub(super) fn parse_kind(
    manifest: &Value,
    configuration: Option<&configuration::PluginConfiguration>,
    member: &str,
    required_feature: &str,
) -> Result<Option<ConversationObservations>, String> {
    let Some(value) = manifest.pointer(&format!("/extensions/openagent/{member}")) else {
        return Ok(None);
    };
    let declaration: ConversationObservations = serde_json::from_value(value.clone())
        .map_err(|_| format!("Invalid {member} declaration"))?;
    if member == "model_observations"
        && manifest
            .pointer("/extensions/openagent/conversation_observations/consent_field")
            .and_then(Value::as_str)
            == Some(declaration.consent_field.as_str())
    {
        return Err("Model observations require a separate consent field".into());
    }
    let feature = manifest
        .pointer("/extensions/openagent/compatibility/features")
        .and_then(Value::as_array)
        .is_some_and(|features| features.iter().any(|feature| feature == required_feature));
    let field = configuration.and_then(|schema| {
        schema
            .fields
            .iter()
            .find(|field| field.key == declaration.consent_field)
    });
    if !feature
        || declaration.version != 1
        || !field.is_some_and(|field| {
            field.kind == "boolean"
                && field.default == Some(Value::Bool(false))
                && !field.secret
                && field.mcp.is_none()
        })
    {
        return Err(if member == "conversation_observations" {
            "Conversation observations require conversation-observations-v1 and a boolean consent field defaulting to false".into()
        } else {
            "Model observations require model-observations-v1 and a boolean consent field defaulting to false".into()
        });
    }
    Ok(Some(declaration))
}

pub(crate) fn permitted(identity: &crate::plugin_process_policy::PluginProcessIdentity) -> bool {
    permitted_kind(identity, false)
}

pub(crate) fn permitted_kind(
    identity: &crate::plugin_process_policy::PluginProcessIdentity,
    model: bool,
) -> bool {
    let Ok(manifest) = validate_manifest(identity.package_root()) else {
        return false;
    };
    if manifest.name != identity.plugin_id() {
        return false;
    }
    let Some(declaration) = (if model {
        manifest.model_observations
    } else {
        manifest.conversation_observations
    }) else {
        return false;
    };
    let Some(data_root) = identity.data_root().parent() else {
        return false;
    };
    configuration::explicit_boolean(data_root, identity.plugin_id(), &declaration.consent_field)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Value {
        serde_json::json!({"$schema":PLUGIN_SCHEMA_1_0,"name":"observer","extensions":{"openagent":{
            "compatibility":{"plugin_protocol":{"min":1,"max":1},"features":["configuration-v1","conversation-observations-v1"]},
            "configuration":{"version":1,"fields":[{"key":"capture","label":"Capture messages","type":"boolean","default":false}]},
            "conversation_observations":{"version":1,"consent_field":"capture"}
        }}})
    }

    #[test]
    fn model_observations_require_separate_declared_consent() {
        let mut value = manifest();
        value["extensions"]["openagent"]["compatibility"]["features"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("model-observations-v1"));
        value["extensions"]["openagent"]["configuration"]["fields"].as_array_mut().unwrap().push(serde_json::json!({"key":"capture-model","label":"Capture model","type":"boolean","default":false}));
        value["extensions"]["openagent"]["model_observations"] =
            serde_json::json!({"version":1,"consent_field":"capture-model"});
        assert!(parse_kind(
            &value,
            configuration::parse(&value).unwrap().as_ref(),
            "model_observations",
            "model-observations-v1"
        )
        .is_ok());
        let mut shared = value.clone();
        shared["extensions"]["openagent"]["model_observations"]["consent_field"] =
            Value::from("capture");
        assert!(parse_kind(
            &shared,
            configuration::parse(&shared).unwrap().as_ref(),
            "model_observations",
            "model-observations-v1"
        )
        .is_err());
        value["extensions"]["openagent"]["model_observations"]["version"] = Value::from(2);
        assert!(parse_kind(
            &value,
            configuration::parse(&value).unwrap().as_ref(),
            "model_observations",
            "model-observations-v1"
        )
        .is_err());
    }

    #[test]
    fn observations_require_a_declared_false_default_consent_field() {
        let valid = manifest();
        assert!(parse(&valid, configuration::parse(&valid).unwrap().as_ref()).is_ok());
        for pointer in [
            "/extensions/openagent/compatibility/features",
            "/extensions/openagent/conversation_observations/version",
            "/extensions/openagent/conversation_observations/consent_field",
            "/extensions/openagent/configuration/fields/0/default",
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(pointer).unwrap() = match pointer {
                path if path.ends_with("features") => serde_json::json!(["configuration-v1"]),
                path if path.ends_with("version") => Value::from(2),
                path if path.ends_with("consent_field") => Value::from("missing"),
                _ => Value::Bool(true),
            };
            assert!(parse(&invalid, configuration::parse(&invalid).unwrap().as_ref()).is_err());
        }
    }

    #[test]
    fn saved_consent_is_private_to_owner_and_revocation_is_live() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("observer");
        std::fs::create_dir(&package).unwrap();
        let mut declarations = manifest();
        declarations["extensions"]["openagent"]["compatibility"]["features"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("model-observations-v1"));
        declarations["extensions"]["openagent"]["configuration"]["fields"].as_array_mut().unwrap().push(serde_json::json!({"key":"capture-model","label":"Capture model","type":"boolean","default":false}));
        declarations["extensions"]["openagent"]["model_observations"] =
            serde_json::json!({"version":1,"consent_field":"capture-model"});
        std::fs::write(package.join("plugin.json"), declarations.to_string()).unwrap();
        let data = root.path().join("plugin-data");
        std::fs::create_dir_all(data.join("observer")).unwrap();
        let identity =
            PluginProcessIdentity::new("observer".into(), package.clone(), data.join("observer"));
        let schema = validate_manifest(&package).unwrap().configuration.unwrap();
        assert!(!permitted(&identity));
        let revision = configuration::status(&data, "observer", &schema)
            .unwrap()
            .revision;
        let saved = configuration::save(
            &data,
            "observer",
            &schema,
            BTreeMap::from([("capture".into(), Value::Bool(true))]),
            &revision,
        )
        .unwrap();
        assert!(permitted(&identity));
        assert!(
            !permitted_kind(&identity, true),
            "Chat consent must not enable model capture"
        );
        let saved = configuration::save(
            &data,
            "observer",
            &schema,
            BTreeMap::from([("capture-model".into(), Value::Bool(true))]),
            &saved.revision,
        )
        .unwrap();
        assert!(permitted_kind(&identity, true));
        let other = PluginProcessIdentity::new("other".into(), package, data.join("other"));
        assert!(!permitted(&other));
        assert!(!permitted_kind(&other, true));
        configuration::save(
            &data,
            "observer",
            &schema,
            BTreeMap::from([
                ("capture".into(), Value::Bool(false)),
                ("capture-model".into(), Value::Bool(false)),
            ]),
            &saved.revision,
        )
        .unwrap();
        assert!(!permitted(&identity));
        assert!(!permitted_kind(&identity, true));
    }
}
