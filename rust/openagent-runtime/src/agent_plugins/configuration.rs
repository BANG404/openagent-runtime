//! Versioned package declarations and private per-plugin settings. Public
//! responses contain ordinary values and secret presence, never secret bytes.
use super::*;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginConfiguration {
    pub version: u32,
    pub fields: Vec<PluginConfigurationField>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginConfigurationField {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<PluginMcpBinding>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginMcpBinding {
    pub server: String,
    pub property: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginConfigurationStatus {
    pub schema: PluginConfiguration,
    pub values: BTreeMap<String, Value>,
    pub secrets_set: Vec<String>,
    pub missing_required: Vec<String>,
    pub invalid_fields: Vec<String>,
    pub revision: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredConfiguration {
    version: u32,
    revision: String,
    values: BTreeMap<String, Value>,
}

pub fn valid_plugin_id(id: &str) -> bool {
    is_plugin_name(id)
}
pub fn installed_schema(roots: &AgentPluginRoots, id: &str) -> Result<PluginConfiguration, String> {
    if !is_plugin_name(id) {
        return Err("Invalid plugin identity".into());
    }
    let packages =
        std::fs::canonicalize(&roots.packages).map_err(|_| "Installed plugins unavailable")?;
    let root =
        std::fs::canonicalize(packages.join(id)).map_err(|_| "Installed plugin unavailable")?;
    if root.parent() != Some(packages.as_path()) {
        return Err("Installed plugin escapes package root".into());
    }
    let manifest = validate_manifest(&root)?;
    if manifest.name != id {
        return Err("Installed plugin identity mismatch".into());
    }
    Ok(manifest.configuration.unwrap_or(PluginConfiguration {
        version: 1,
        fields: Vec::new(),
    }))
}

pub(super) fn parse(value: &Value) -> Result<Option<PluginConfiguration>, String> {
    let Some(declaration) = value.pointer("/extensions/openagent/configuration") else {
        return Ok(None);
    };
    if !value
        .pointer("/extensions/openagent/compatibility/features")
        .and_then(Value::as_array)
        .is_some_and(|features| {
            features
                .iter()
                .any(|feature| feature.as_str() == Some("configuration-v1"))
        })
    {
        return Err(
            "Plugin configuration requires compatibility.features: configuration-v1".into(),
        );
    }
    let schema: PluginConfiguration = serde_json::from_value(declaration.clone())
        .map_err(|_| "Invalid extensions.openagent.configuration declaration")?;
    if schema.version != 1 || schema.fields.len() > 64 {
        return Err("Unsupported configuration version or field count".into());
    }
    let mut keys = BTreeSet::new();
    let mut envs = BTreeSet::new();
    let mut bindings = BTreeSet::new();
    for field in &schema.fields {
        if !is_message_tag(&field.key)
            || field.key.contains('.')
            || field.label.is_empty()
            || field.label.len() > 256
            || field.description.len() > 2048
            || !keys.insert(&field.key)
            || !matches!(
                field.kind.as_str(),
                "string" | "boolean" | "integer" | "enum"
            )
            || (field.secret && (field.kind != "string" || field.default.is_some()))
            || field
                .minimum
                .zip(field.maximum)
                .is_some_and(|(min, max)| min > max)
            || field
                .minimum
                .into_iter()
                .chain(field.maximum)
                .any(|number| number.unsigned_abs() > 9_007_199_254_740_991)
            || (field.kind == "enum" && (field.options.is_empty() || field.options.len() > 64))
            || field
                .options
                .iter()
                .any(|option| option.is_empty() || option.len() > 1024)
        {
            return Err(format!("Invalid configuration field '{}'", field.key));
        }
        let env = environment_key(field);
        if !envs.insert(env.clone()) || !valid_environment_key(&env) {
            return Err(format!(
                "Invalid configuration environment binding for '{}'",
                field.key
            ));
        }
        if let Some(binding) = &field.mcp {
            if field.env.is_some()
                || field.kind != "string"
                || binding.server.is_empty()
                || !matches!(
                    binding.property.as_str(),
                    "oauth_client_id" | "oauth_scope" | "bearer_token"
                )
                || (binding.property == "bearer_token" && !field.secret)
                || (binding.property != "bearer_token" && field.secret)
                || !bindings.insert((binding.server.clone(), binding.property.clone()))
            {
                return Err(format!("Invalid MCP binding for '{}'", field.key));
            }
        }
        if let Some(value) = &field.default {
            validate_value(field, value)?;
        }
    }
    Ok(Some(schema))
}

fn environment_key(field: &PluginConfigurationField) -> String {
    field.env.clone().unwrap_or_else(|| {
        format!(
            "PLUGIN_CONFIG_{}",
            field.key.replace('-', "_").to_ascii_uppercase()
        )
    })
}
fn valid_environment_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key.as_bytes()[0].is_ascii_uppercase()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        && !key.starts_with("OPENAGENT_")
        && (!key.starts_with("PLUGIN_") || key.starts_with("PLUGIN_CONFIG_"))
        && !matches!(
            key,
            "PATH"
                | "HOME"
                | "USERPROFILE"
                | "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "NODE_OPTIONS"
                | "NODE_PATH"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "COMSPEC"
                | "SYSTEMROOT"
                | "BASH_ENV"
                | "ENV"
                | "SHELLOPTS"
                | "BASHOPTS"
        )
        && !key.starts_with("DYLD_")
}
fn validate_value(field: &PluginConfigurationField, value: &Value) -> Result<(), String> {
    let valid = match field.kind.as_str() {
        "string" => value
            .as_str()
            .is_some_and(|text| text.len() <= 16384 && !text.contains('\0')),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some_and(|number| {
            number.unsigned_abs() <= 9_007_199_254_740_991
                && field.minimum.is_none_or(|min| number >= min)
                && field.maximum.is_none_or(|max| number <= max)
        }),
        "enum" => value
            .as_str()
            .is_some_and(|text| field.options.iter().any(|option| option == text)),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "Invalid value for configuration field '{}'",
            field.key
        ))
    }
}
fn path(data_root: &Path, plugin_id: &str) -> Result<PathBuf, String> {
    if !is_plugin_name(plugin_id) {
        return Err("Invalid plugin identity".into());
    }
    Ok(data_root
        .parent()
        .ok_or("Plugin settings root unavailable")?
        .join("plugin-settings")
        .join(format!("{plugin_id}.json")))
}
fn load(data_root: &Path, plugin_id: &str) -> Result<StoredConfiguration, String> {
    let Some(bytes) = crate::secret_store::read(&path(data_root, plugin_id)?)? else {
        return Ok(StoredConfiguration {
            version: 1,
            revision: "unconfigured".into(),
            values: BTreeMap::new(),
        });
    };
    if bytes.len() > 1024 * 1024 {
        return Err("Plugin configuration exceeds storage limit".into());
    }
    let stored: StoredConfiguration =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid plugin configuration store")?;
    if stored.version != 1 {
        return Err("Unsupported plugin configuration store version".into());
    }
    Ok(stored)
}
pub(super) fn explicit_boolean(
    data_root: &Path,
    plugin_id: &str,
    key: &str,
) -> Result<bool, String> {
    Ok(load(data_root, plugin_id)?.values.get(key) == Some(&Value::Bool(true)))
}

fn effective(
    schema: &PluginConfiguration,
    stored: &StoredConfiguration,
) -> Result<BTreeMap<String, Value>, String> {
    let mut values = BTreeMap::new();
    for field in &schema.fields {
        if let Some(value) = stored.values.get(&field.key).or(field.default.as_ref()) {
            validate_value(field, value)?;
            values.insert(field.key.clone(), value.clone());
        }
    }
    Ok(values)
}
pub fn status(
    data_root: &Path,
    plugin_id: &str,
    schema: &PluginConfiguration,
) -> Result<PluginConfigurationStatus, String> {
    let stored = load(data_root, plugin_id)?;
    let revision = stored.revision.clone();
    let invalid_fields = schema
        .fields
        .iter()
        .filter(|field| {
            stored
                .values
                .get(&field.key)
                .is_some_and(|value| validate_value(field, value).is_err())
        })
        .map(|field| field.key.clone())
        .collect();
    // A package update may narrow a field. Keep its bytes for recovery while
    // returning a repairable settings form; launches still reject invalid data.
    let mut values: BTreeMap<String, Value> = schema
        .fields
        .iter()
        .filter_map(|field| {
            stored
                .values
                .get(&field.key)
                .or(field.default.as_ref())
                .filter(|value| validate_value(field, value).is_ok())
                .map(|value| (field.key.clone(), value.clone()))
        })
        .collect();
    let missing_required = schema
        .fields
        .iter()
        .filter(|field| {
            field.required
                && values
                    .get(&field.key)
                    .is_none_or(|value| value.as_str().is_some_and(|text| text.trim().is_empty()))
        })
        .map(|field| field.key.clone())
        .collect();
    let secrets_set = schema
        .fields
        .iter()
        .filter(|field| {
            field.secret
                && values
                    .get(&field.key)
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
        })
        .map(|field| field.key.clone())
        .collect();
    for field in schema.fields.iter().filter(|field| field.secret) {
        values.remove(&field.key);
    }
    Ok(PluginConfigurationStatus {
        schema: schema.clone(),
        values,
        secrets_set,
        missing_required,
        invalid_fields,
        revision,
    })
}
pub fn save(
    data_root: &Path,
    plugin_id: &str,
    schema: &PluginConfiguration,
    patch: BTreeMap<String, Value>,
    expected_revision: &str,
) -> Result<PluginConfigurationStatus, String> {
    let settings_path = path(data_root, plugin_id)?;
    crate::secret_store::reject_link(&settings_path)?;
    let directory = settings_path
        .parent()
        .ok_or("Plugin settings root unavailable")?;
    std::fs::create_dir_all(directory).map_err(|_| "Cannot create plugin settings directory")?;
    crate::secret_store::reject_link(&directory.join(format!("{plugin_id}.lock")))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(format!("{plugin_id}.lock")))
        .map_err(|_| "Cannot lock plugin settings")?;
    lock.lock_exclusive()
        .map_err(|_| "Cannot acquire plugin settings lock")?;
    if status(data_root, plugin_id, schema)?.revision != expected_revision {
        return Err("Plugin configuration changed; reload before saving".into());
    }
    let mut stored = load(data_root, plugin_id)?;
    for (key, value) in patch {
        let field = schema
            .fields
            .iter()
            .find(|field| field.key == key)
            .ok_or("Unknown plugin configuration field")?;
        if value.is_null() {
            stored.values.remove(&key);
        } else {
            validate_value(field, &value)?;
            stored.values.insert(key, value);
        }
    }
    effective(schema, &stored)?;
    stored.revision = uuid::Uuid::new_v4().to_string();
    let bytes = serde_json::to_vec(&stored).map_err(|_| "Cannot encode plugin settings")?;
    crate::secret_store::write(&settings_path, &bytes)?;
    status(data_root, plugin_id, schema)
}
pub(super) fn environment(
    data_root: &Path,
    plugin_id: &str,
    schema: &PluginConfiguration,
) -> Result<Vec<(String, String)>, String> {
    let values = effective(schema, &load(data_root, plugin_id)?)?;
    Ok(schema
        .fields
        .iter()
        .filter(|field| field.mcp.is_none())
        .filter_map(|field| {
            values.get(&field.key).map(|value| {
                (
                    environment_key(field),
                    value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string()),
                )
            })
        })
        .collect())
}
pub(super) fn apply_mcp(
    data_root: &Path,
    plugin_id: &str,
    schema: &PluginConfiguration,
    servers: &mut [McpServerConfig],
) -> Result<(), String> {
    let values = effective(schema, &load(data_root, plugin_id)?)?;
    let environment = environment(data_root, plugin_id, schema)?;
    for server in servers
        .iter_mut()
        .filter(|server| server.transport == McpTransport::Stdio)
    {
        server.env.extend(environment.iter().cloned());
    }
    for field in &schema.fields {
        if let Some(binding) = &field.mcp {
            let id = format!("plugin:{plugin_id}:{}", binding.server);
            let server = servers
                .iter_mut()
                .find(|server| server.id == id && server.transport == McpTransport::Http)
                .ok_or("Configuration binding names an unavailable HTTP MCP server")?;
            if let Some(value) = values.get(&field.key).and_then(Value::as_str) {
                match binding.property.as_str() {
                    "oauth_client_id" => server.oauth_client_id = value.into(),
                    "oauth_scope" => server.oauth_scope = value.into(),
                    "bearer_token" => server.bearer_token = value.into(),
                    _ => return Err("Invalid configuration MCP property".into()),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn schema() -> PluginConfiguration {
        parse(&serde_json::json!({"extensions":{"openagent":{"compatibility":{"plugin_protocol":{"min":1,"max":1},"features":["configuration-v1"]},"configuration":{"version":1,"fields":[
            {"key":"token","label":"Token","type":"string","secret":true,"required":true},
            {"key":"port","label":"Port","type":"integer","default":8787,"minimum":1,"maximum":65535},
            {"key":"active","label":"Active","type":"boolean","default":false},
            {"key":"region","label":"Region","type":"enum","options":["us","eu"],"default":"us"}
        ]}}}})).unwrap().unwrap()
    }
    #[test]
    fn configuration_validation_redaction_conflicts_and_persistence() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("plugin-data");
        let schema = schema();
        let initial = status(&data, "sample", &schema).unwrap();
        assert_eq!(initial.missing_required, vec!["token"]);
        assert_eq!(initial.values["port"], 8787);
        let saved = save(
            &data,
            "sample",
            &schema,
            BTreeMap::from([("token".into(), Value::from("fixture-secret"))]),
            &initial.revision,
        )
        .unwrap();
        assert_eq!(saved.secrets_set, vec!["token"]);
        assert!(saved.missing_required.is_empty());
        assert!(!serde_json::to_string(&saved)
            .unwrap()
            .contains("fixture-secret"));
        assert!(save(&data, "sample", &schema, BTreeMap::new(), &initial.revision).is_err());
        assert!(save(
            &data,
            "sample",
            &schema,
            BTreeMap::from([("port".into(), Value::from(0))]),
            &saved.revision
        )
        .is_err());
        assert_eq!(
            environment(&data, "sample", &schema)
                .unwrap()
                .iter()
                .find(|(key, _)| key == "PLUGIN_CONFIG_TOKEN")
                .unwrap()
                .1,
            "fixture-secret"
        );
        assert!(status(&data, "other", &schema)
            .unwrap()
            .secrets_set
            .is_empty());
        let cleared = save(
            &data,
            "sample",
            &schema,
            BTreeMap::from([("token".into(), Value::Null)]),
            &saved.revision,
        )
        .unwrap();
        assert!(cleared.secrets_set.is_empty());
        assert!(status(&data, "../escape", &schema).is_err());
    }
    #[test]
    fn invalid_declarations_are_rejected() {
        for field in [
            serde_json::json!({"key":"x","label":"X","type":"string","secret":true,"default":"bad"}),
            serde_json::json!({"key":"x","label":"X","type":"string","env":"NODE_OPTIONS"}),
            serde_json::json!({"key":"x","label":"X","type":"enum","options":[]}),
        ] {
            assert!(parse(&serde_json::json!({"extensions":{"openagent":{"compatibility":{"plugin_protocol":{"min":1,"max":1},"features":["configuration-v1"]},"configuration":{"version":1,"fields":[field]}}}})).is_err());
        }
    }
    #[test]
    fn configuration_update_is_repairable_without_losing_secrets() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("plugin-data");
        let mut schema = schema();
        let saved = save(
            &data,
            "sample",
            &schema,
            BTreeMap::from([
                ("port".into(), Value::from(8787)),
                ("token".into(), Value::from("private-token")),
            ]),
            "unconfigured",
        )
        .unwrap();
        schema
            .fields
            .iter_mut()
            .find(|field| field.key == "port")
            .unwrap()
            .maximum = Some(100);
        let invalid = status(&data, "sample", &schema).unwrap();
        assert_eq!(invalid.invalid_fields, vec!["port"]);
        assert!(!invalid.values.contains_key("token"));
        assert!(environment(&data, "sample", &schema).is_err());
        let repaired = save(
            &data,
            "sample",
            &schema,
            BTreeMap::from([("port".into(), Value::from(80))]),
            &saved.revision,
        )
        .unwrap();
        assert!(repaired.invalid_fields.is_empty());
        assert_eq!(repaired.secrets_set, vec!["token"]);
    }
    #[test]
    fn configuration_mcp_binding_stays_inside_owner() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("plugin-data");
        let schema = parse(&serde_json::json!({"extensions":{"openagent":{
            "compatibility":{"plugin_protocol":{"min":1,"max":1},"features":["configuration-v1"]},
            "configuration":{"version":1,"fields":[
                {"key":"client-id","label":"Client","type":"string","mcp":{"server":"primary","property":"oauth_client_id"}},
                {"key":"token","label":"Token","type":"string","secret":true,"env":"SERVICE_TOKEN"}
            ]}}}})).unwrap().unwrap();
        save(
            &data,
            "sample",
            &schema,
            BTreeMap::from([
                ("client-id".into(), Value::from("fixture-client")),
                ("token".into(), Value::from("fixture-secret")),
            ]),
            "unconfigured",
        )
        .unwrap();
        let mut servers: Vec<McpServerConfig> = serde_json::from_value(serde_json::json!([
            {"id":"plugin:sample:primary","name":"Primary","transport":"http"},
            {"id":"plugin:sample:setup","name":"Setup","transport":"stdio"}]))
        .unwrap();
        apply_mcp(&data, "sample", &schema, &mut servers).unwrap();
        assert_eq!(servers[0].oauth_client_id, "fixture-client");
        assert_eq!(servers[1].env["SERVICE_TOKEN"], "fixture-secret");
        assert!(!servers[1].env.contains_key("PLUGIN_CONFIG_CLIENT_ID"));
        assert!(apply_mcp(&data, "other", &schema, &mut servers).is_err());
    }
}
