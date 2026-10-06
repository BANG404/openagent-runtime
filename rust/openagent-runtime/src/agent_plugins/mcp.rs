//! mcp ownership for installed Agent Plugins.

use super::*;

pub(super) fn parse_mcp_servers(
    root: &Path,
    data_root: &Path,
    plugin_name: &str,
    declared_capabilities: &[String],
    mcp_file: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<McpServerConfig> {
    let (path, portable_schema) = if root.join("mcp.json").is_file() {
        (root.join("mcp.json"), true)
    } else if let Some(relative) = mcp_file {
        if !component_path(relative) || !relative.starts_with("./") {
            warnings.push("Disabled MCP: configured mcpServers path must start with './' and stay inside the package".to_string());
            return Vec::new();
        }
        (root.join(relative), false)
    } else if root.join(".mcp.json").is_file() {
        (root.join(".mcp.json"), false)
    } else {
        return Vec::new();
    };
    let path = match contained_existing(root, &path) {
        Ok(path) if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) => path,
        Ok(_) => {
            warnings.push("Disabled MCP because mcp.json is not a regular file".to_string());
            return Vec::new();
        }
        Err(error) => {
            warnings.push(format!("Disabled MCP: {error}"));
            return Vec::new();
        }
    };
    let document: Value = match std::fs::read(&path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
    {
        Ok(value) => value,
        Err(error) => {
            warnings.push(format!("Disabled MCP: invalid mcp.json ({error})"));
            return Vec::new();
        }
    };
    let Some(document) = document.as_object() else {
        warnings.push("Disabled MCP: mcp.json must contain an object".to_string());
        return Vec::new();
    };
    if portable_schema
        && (document
            .keys()
            .any(|key| !matches!(key.as_str(), "$schema" | "mcpServers"))
            || document.get("$schema").and_then(Value::as_str) != Some(MCP_SCHEMA_1_0))
    {
        warnings.push("Disabled MCP: invalid or unsupported top-level mcp.json".to_string());
        return Vec::new();
    }
    if !portable_schema && document.keys().any(|key| key != "mcpServers") {
        warnings
            .push("Disabled MCP: legacy MCP config contains unknown top-level fields".to_string());
        return Vec::new();
    }
    let Some(entries) = document.get("mcpServers").and_then(Value::as_object) else {
        warnings.push("Disabled MCP: missing object field 'mcpServers'".to_string());
        return Vec::new();
    };
    // The identity is stamped here, where the trusted loader has already
    // canonicalized the package and containment-checked it, so a launch site
    // never has to derive the package location from package content. The data
    // root the rest of this file injects as PLUGIN_DATA is the identity's own,
    // so the contract and the writable grant can never disagree.
    let process_identity =
        match plugin_process_identity(plugin_name, root, data_root, declared_capabilities) {
            Ok(identity) => identity,
            Err(error) => {
                warnings.push(format!("Disabled MCP: {error}"));
                return Vec::new();
            }
        };
    let plugin_data = process_identity.data_root().to_path_buf();

    let mut result = Vec::new();
    for (server_name, value) in entries {
        let parsed = (|| -> Result<McpServerConfig, String> {
            let entry = value
                .as_object()
                .ok_or_else(|| "server entry must be an object".to_string())?;
            let transport = entry
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "server entry is missing string field 'type'".to_string())?;
            match transport {
                "stdio" => {
                    if entry.keys().any(|key| {
                        !matches!(key.as_str(), "type" | "command" | "args" | "env" | "cwd")
                    }) {
                        return Err("stdio entry contains an unknown field".to_string());
                    }
                    let command =
                        entry
                            .get("command")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                "stdio entry is missing string field 'command'".to_string()
                            })?;
                    if command.is_empty() || command.chars().any(char::is_whitespace) {
                        return Err("stdio command must be one executable token".to_string());
                    }
                    let command = if let Some(relative) = command.strip_prefix("./") {
                        let resolved = contained_existing(root, &root.join(relative))?;
                        if !std::fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file()) {
                            return Err(
                                "plugin-relative command must resolve to a file".to_string()
                            );
                        }
                        plugin_process_path(&resolved)
                    } else {
                        if Path::new(command).components().count() != 1 {
                            return Err("command must be bare or begin with './'".to_string());
                        }
                        command.to_string()
                    };
                    let mut env = string_map(entry.get("env"), "env")?;
                    if env.keys().any(|key| {
                        key.eq_ignore_ascii_case("PLUGIN_ROOT")
                            || key.eq_ignore_ascii_case("PLUGIN_DATA")
                    }) {
                        return Err("env must not override PLUGIN_ROOT or PLUGIN_DATA".to_string());
                    }
                    for value in env.values_mut() {
                        *value = expand_plugin_variables(value, root, &plugin_data);
                    }
                    env.insert("PLUGIN_ROOT".to_string(), plugin_process_path(root));
                    env.insert("PLUGIN_DATA".to_string(), plugin_process_path(&plugin_data));
                    let args = string_array(entry.get("args"), "args")?
                        .into_iter()
                        .map(|value| expand_plugin_variables(&value, root, &plugin_data))
                        .collect();
                    let cwd = path_from_portable_cwd(
                        entry.get("cwd").and_then(Value::as_str),
                        root,
                        &plugin_data,
                    )?;
                    Ok(McpServerConfig {
                        id: format!("plugin:{plugin_name}:{server_name}"),
                        name: format!("{plugin_name} / {server_name}"),
                        enabled: true,
                        transport: McpTransport::Stdio,
                        url: String::new(),
                        bearer_token: String::new(),
                        headers: HashMap::new(),
                        oauth_resource: String::new(),
                        oauth_authorization_server: String::new(),
                        oauth_client_id: String::new(),
                        oauth_scope: String::new(),
                        command,
                        args,
                        env,
                        cwd: plugin_process_path(&cwd),
                        disabled_tools: Vec::new(),
                        plugin_owned: true,
                        tool_mode: Some(McpToolMode::Direct),
                        plugin_process: Some(process_identity.clone()),
                        catalog: None,
                    })
                }
                "streamable-http" | "http" => {
                    if entry.keys().any(|key| {
                        !matches!(
                            key.as_str(),
                            "type"
                                | "url"
                                | "headers"
                                | "oauth_resource"
                                | "oauth_authorization_server"
                                | "oauth_client_id"
                                | "oauth_scope"
                        )
                    }) {
                        return Err("streamable-http entry contains an unknown field".to_string());
                    }
                    let url = entry.get("url").and_then(Value::as_str).ok_or_else(|| {
                        "streamable-http entry is missing string field 'url'".to_string()
                    })?;
                    validate_remote_url(url)?;
                    let headers = string_map(entry.get("headers"), "headers")?;
                    let mut names = BTreeSet::new();
                    for (name, value) in &headers {
                        if !names.insert(name.to_ascii_lowercase())
                            || HeaderName::from_str(name).is_err()
                            || HeaderValue::from_str(value).is_err()
                        {
                            return Err("headers contain an invalid or duplicate field".to_string());
                        }
                    }
                    Ok(McpServerConfig {
                        id: format!("plugin:{plugin_name}:{server_name}"),
                        name: format!("{plugin_name} / {server_name}"),
                        enabled: true,
                        transport: McpTransport::Http,
                        url: url.to_string(),
                        bearer_token: String::new(),
                        headers,
                        oauth_resource: entry
                            .get("oauth_resource")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        oauth_authorization_server: entry
                            .get("oauth_authorization_server")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        oauth_client_id: entry
                            .get("oauth_client_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        oauth_scope: entry
                            .get("oauth_scope")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        command: String::new(),
                        args: Vec::new(),
                        env: HashMap::new(),
                        cwd: String::new(),
                        disabled_tools: Vec::new(),
                        plugin_owned: true,
                        tool_mode: Some(McpToolMode::Direct),
                        // An HTTP entry starts no process, so it carries no identity.
                        plugin_process: None,
                        catalog: None,
                    })
                }
                "sse" => Err("legacy SSE transport is not supported".to_string()),
                _ => Err(format!("unsupported transport '{transport}'")),
            }
        })();
        match parsed {
            Ok(server) => result.push(server),
            Err(error) => warnings.push(format!("Skipped MCP server '{server_name}': {error}")),
        }
    }
    result
}
