use super::*;

pub async fn list_skills(state: &AppState) -> Result<Vec<SkillMetadata>, String> {
    let workspace = state.current_workspace.lock().await.clone();
    let config = state.config.lock().await.clone();
    let enabled_plugins = crate::agent_plugins::enabled_plugin_map(&config);
    Ok(skills::load_all_skills_with_plugins(
        workspace.as_deref(),
        state.agent_plugin_roots.as_ref(),
        Some(&enabled_plugins),
    )
    .await)
}

pub async fn get_skill_content(path: String) -> Result<String, String> {
    let skill_md = std::path::Path::new(&path).join("SKILL.md");
    tokio::fs::read_to_string(&skill_md)
        .await
        .map_err(|e| e.to_string())
}

pub async fn save_skill_content(path: String, content: String) -> Result<(), String> {
    let skill_md = std::path::Path::new(&path).join("SKILL.md");
    skills::write_skill_content(&skill_md, &content).await
}

pub async fn create_skill(
    state: &AppState,
    scope: String,
    name: String,
    description: String,
) -> Result<SkillMetadata, String> {
    let workspace = state.current_workspace.lock().await.clone();
    let root = match scope.as_str() {
        "local" => {
            let wp = workspace.ok_or_else(|| "No workspace set".to_string())?;
            skills::local_skills_dir(&wp)
        }
        _ => skills::global_skills_dir(),
    };
    let dir_name = skills::name_to_dir(&name);
    let skill_dir = root.join(&dir_name);
    if tokio::fs::try_exists(&skill_dir)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(format!(
            "A skill with directory '{}' already exists in this scope",
            dir_name
        ));
    }
    tokio::fs::create_dir_all(&skill_dir)
        .await
        .map_err(|e| format!("Failed to create skill directory: {e}"))?;
    let initial_content = format!(
        "---\nname: {}\ndescription: {}\n---\n\n在此编写技能的详细指令、规范或参考信息...\n",
        name, description
    );
    tokio::fs::write(skill_dir.join("SKILL.md"), &initial_content)
        .await
        .map_err(|e| format!("Failed to write SKILL.md: {e}"))?;
    Ok(SkillMetadata {
        name,
        description,
        dir_name,
        path: skill_dir.to_string_lossy().to_string(),
        scope,
    })
}

pub async fn delete_skill(path: String) -> Result<(), String> {
    tokio::fs::remove_dir_all(&path)
        .await
        .map_err(|e| e.to_string())
}

pub async fn get_skills_dir(scope: String, state: &AppState) -> Result<String, String> {
    let workspace = state.current_workspace.lock().await.clone();
    let dir = match scope.as_str() {
        "local" => {
            let wp = workspace.ok_or_else(|| "No workspace set".to_string())?;
            skills::local_skills_dir(&wp)
        }
        _ => skills::global_skills_dir(),
    };
    if !tokio::fs::try_exists(&dir)
        .await
        .map_err(|e| e.to_string())?
    {
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("Failed to create skills directory: {e}"))?;
    }
    Ok(dir.to_string_lossy().to_string())
}

pub async fn resolve_open_path(path: String, state: &AppState) -> Result<String, String> {
    use std::path::{Path, PathBuf};

    let resolved: PathBuf = match state.current_workspace.lock().await.clone() {
        Some(ws) => crate::wsl::resolve_input_path(Path::new(&ws), &path),
        None => PathBuf::from(&path),
    };

    if !tokio::fs::try_exists(&resolved)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(format!("File not found: {}", resolved.display()));
    }

    Ok(resolved.to_string_lossy().into_owned())
}

pub async fn read_text_file(path: String) -> Result<String, String> {
    let path = PathBuf::from(path);
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|e| format!("Failed to inspect file {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("Not a file: {}", path.display()));
    }
    const MAX_TEXT_FILE_BYTES: u64 = 10 * 1024 * 1024;
    if metadata.len() > MAX_TEXT_FILE_BYTES {
        return Err(format!(
            "File is too large: {} bytes (max {MAX_TEXT_FILE_BYTES})",
            metadata.len()
        ));
    }
    tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("Failed to read file {}: {e}", path.display()))
}

#[derive(Serialize)]
pub struct WorkspaceTextSnippet {
    pub start_line: usize,
    pub lines: Vec<String>,
}

async fn resolve_workspace_existing_file(
    path: &str,
    state: &AppState,
    purpose: &str,
) -> Result<PathBuf, String> {
    let workspace = state
        .current_workspace
        .lock()
        .await
        .clone()
        .ok_or_else(|| "No workspace set".to_string())?;
    let workspace_root = tokio::fs::canonicalize(&workspace)
        .await
        .map_err(|e| format!("Failed to resolve workspace {workspace}: {e}"))?;
    let candidate = crate::wsl::resolve_input_path(&workspace_root, path);
    let resolved = tokio::fs::canonicalize(&candidate)
        .await
        .map_err(|e| format!("File not found: {} ({e})", candidate.display()))?;
    if !resolved.starts_with(&workspace_root) {
        return Err(format!(
            "{purpose} path escapes the workspace root: {}",
            resolved.display()
        ));
    }

    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| format!("Failed to inspect file {}: {e}", resolved.display()))?;
    if !metadata.is_file() {
        return Err(format!("Not a file: {}", resolved.display()));
    }
    Ok(resolved)
}

/// Read a bounded, line-oriented preview for an AGUI file reference.
/// Unlike the settings-oriented `read_text_file`, this command always confines
/// agent-supplied paths to the active workspace.
pub async fn read_workspace_text_snippet(
    path: String,
    start_line: usize,
    end_line: usize,
    state: &AppState,
) -> Result<WorkspaceTextSnippet, String> {
    const MAX_PREVIEW_LINES: usize = 200;
    const MAX_TEXT_FILE_BYTES: u64 = 10 * 1024 * 1024;

    if start_line == 0 || end_line < start_line || end_line - start_line >= MAX_PREVIEW_LINES {
        return Err(format!("Invalid line range: {start_line}-{end_line}"));
    }

    let resolved = resolve_workspace_existing_file(&path, &state, "File preview").await?;
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| format!("Failed to inspect file {}: {e}", resolved.display()))?;
    if metadata.len() > MAX_TEXT_FILE_BYTES {
        return Err(format!(
            "File is too large: {} bytes (max {MAX_TEXT_FILE_BYTES})",
            metadata.len()
        ));
    }

    let content = tokio::fs::read_to_string(&resolved)
        .await
        .map_err(|e| format!("Failed to read file {}: {e}", resolved.display()))?;
    let lines = content
        .lines()
        .skip(start_line - 1)
        .take(end_line - start_line + 1)
        .map(ToOwned::to_owned)
        .collect();
    Ok(WorkspaceTextSnippet { start_line, lines })
}

#[derive(Serialize)]
pub struct WorkspaceMediaSource {
    pub path: String,
    pub mime_type: String,
}

fn workspace_media_mime(path: &Path, kind: &str) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match (kind, extension.as_str()) {
        ("image", "jpg" | "jpeg") => Some("image/jpeg"),
        ("image", "png") => Some("image/png"),
        ("image", "gif") => Some("image/gif"),
        ("image", "webp") => Some("image/webp"),
        ("image", "svg") => Some("image/svg+xml"),
        ("image", "bmp") => Some("image/bmp"),
        ("image", "avif") => Some("image/avif"),
        ("video", "mp4" | "m4v") => Some("video/mp4"),
        ("video", "webm") => Some("video/webm"),
        ("video", "ogv" | "ogg") => Some("video/ogg"),
        ("video", "mov") => Some("video/quicktime"),
        _ => None,
    }
}

/// Resolve one AGUI media file against the active workspace and grant the exact
/// canonical file. Transport hosts may authorize the returned path with their
/// own asset protocol. Direct web URLs never reach this function.
pub async fn resolve_workspace_media_source(
    path: String,
    kind: String,
    state: &AppState,
) -> Result<WorkspaceMediaSource, String> {
    if !matches!(kind.as_str(), "image" | "video") {
        return Err(format!("Unsupported media kind: {kind}"));
    }

    let resolved = resolve_workspace_existing_file(&path, &state, "Media").await?;
    let mime_type = workspace_media_mime(&resolved, &kind)
        .ok_or_else(|| format!("Unsupported {kind} file extension: {}", resolved.display()))?;

    Ok(WorkspaceMediaSource {
        path: resolved.to_string_lossy().into_owned(),
        mime_type: mime_type.to_string(),
    })
}

/// Write a file to the OS Downloads directory, returning the absolute path.
/// Used by the frontend's Toast-backed download flow (Mermaid PNG/SVG, table
/// exports). When `encoding == "base64"` the content is decoded; otherwise
/// it's written as UTF-8. Filenames collide-safe via " (n)" suffix.
pub async fn save_download_file(
    filename: String,
    content: String,
    encoding: Option<String>,
) -> Result<String, String> {
    use base64::Engine;
    use std::path::PathBuf;

    let dir: PathBuf = dirs::download_dir()
        .or_else(dirs::home_dir)
        .ok_or_else(|| "Could not resolve Downloads directory".to_string())?;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;

    let safe_name = filename
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let (stem, ext) = match safe_name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (safe_name.clone(), String::new()),
    };

    let mut target = dir.join(&safe_name);
    let mut n = 1;
    while tokio::fs::try_exists(&target)
        .await
        .map_err(|e| e.to_string())?
    {
        target = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }

    let bytes: Vec<u8> = if encoding.as_deref() == Some("base64") {
        base64::engine::general_purpose::STANDARD
            .decode(content.as_bytes())
            .map_err(|e| format!("Base64 decode failed: {e}"))?
    } else {
        content.into_bytes()
    };

    tokio::fs::write(&target, &bytes)
        .await
        .map_err(|e| e.to_string())?;
    Ok(target.to_string_lossy().to_string())
}

// ─── MCP Commands ─────────────────────────────────────────────────────────────

pub async fn get_mcp_servers(state: &AppState) -> Result<Vec<McpServerConfig>, String> {
    Ok(state.config.lock().await.mcp.servers.clone())
}

async fn reload_mcp_tool_servers(
    state: &AppState,
    _config: &Config,
    source: &'static str,
    changed_fields: &[String],
    forced_revocations: &[String],
) -> bool {
    let refresh_id = uuid::Uuid::new_v4().to_string();
    let started = std::time::Instant::now();
    let active_conversations = state.conversation_run_locks.active_conversations().await;
    tracing::info!(
        %refresh_id, source, ?changed_fields, ?active_conversations,
        active_run_count = active_conversations.len(),
        "MCP refresh requested"
    );
    let _refresh = state.mcp_refresh_lock.lock().await;
    let registry_wait_ms = started.elapsed().as_millis() as u64;
    // A queued save may carry an older snapshot. Resolve against the canonical
    // configuration after acquiring the refresh serializer.
    let config = state.config.lock().await.clone();
    let old_handles = state.mcp_join_handles.lock().await.clone();
    let old_ids = old_handles
        .iter()
        .map(|handle| handle.connection_id().to_string())
        .collect::<Vec<_>>();

    let new_server = mcp::build_base_tool_server(
        state.config.clone(),
        state.current_workspace.clone(),
        state.interrupt_channels.clone(),
        state.runtime_handle.clone(),
        state.terminal_sessions.clone(),
        state.terminal_approval_grants.clone(),
        state.process_sandbox.clone(),
        state.conversation_memory.clone(),
        state.embedding_model.clone(),
        false,
        state.cancel_flags.clone(),
    );
    let new_recall_server = mcp::build_base_tool_server(
        state.config.clone(),
        state.current_workspace.clone(),
        state.interrupt_channels.clone(),
        state.runtime_handle.clone(),
        state.terminal_sessions.clone(),
        state.terminal_approval_grants.clone(),
        state.process_sandbox.clone(),
        state.conversation_memory.clone(),
        state.embedding_model.clone(),
        true,
        state.cancel_flags.clone(),
    );

    *state.tool_server.lock().await = new_server.clone();
    *state.recall_tool_server.lock().await = new_recall_server.clone();
    let servers = effective_mcp_servers(state, &config).await;
    let launch = state.plugin_process_launch().await;
    let mut retired = state.retired_mcp_connections.lock().await;
    // Permission changes revoke all retained generations even when a current
    // generation already uses the new policy.
    if changed_fields.iter().any(|field| {
        matches!(
            field.as_str(),
            "permission_profile" | "agent_plugins_host_access"
        )
    }) {
        let ids = retired
            .iter()
            .map(|connection| connection.server_id.clone())
            .collect::<Vec<_>>();
        if let Err(error) = mcp::revoke_retired_connections(&mut retired, &ids).await {
            tracing::error!(%refresh_id, source, %error, "MCP retired permission revocation failed");
        }
    }
    let next = mcp::reconcile_connections(
        old_handles,
        &servers,
        Some(&launch),
        source == "desktop_explicit_refresh",
        forced_revocations,
        &mut retired,
    )
    .await
    .into_iter()
    .map(|connection| connection.with_runtime_registry(state))
    .collect::<Vec<_>>();
    let new_ids = next
        .iter()
        .map(|handle| handle.connection_id().to_string())
        .collect::<Vec<_>>();
    let changed = old_ids != new_ids;
    for handle in &next {
        tracing::info!(
            %refresh_id, source, server_id = handle.server_id(),
            connection_id = handle.connection_id(),
            reused = old_ids.contains(&handle.connection_id().to_string()),
            "MCP refresh publishing connection"
        );
    }
    let new_connection_count = next.len();
    *state.mcp_join_handles.lock().await = next;
    tracing::info!(
        %refresh_id, source, registry_wait_ms,
        elapsed_ms = started.elapsed().as_millis() as u64,
        new_connection_count, changed,
        "MCP refresh connections published"
    );
    changed
}

fn apply_plugin_mcp_override(config: &Config, plugin_id: &str, server: &mut McpServerConfig) {
    if let Some(mode) = config.agent_plugins_mcp_tool_modes.get(plugin_id) {
        server.tool_mode = Some(*mode);
    }
}

pub async fn effective_mcp_servers(state: &AppState, config: &Config) -> Vec<McpServerConfig> {
    let mut servers: Vec<_> = config
        .mcp
        .servers
        .iter()
        .filter(|server| !server.plugin_owned)
        .cloned()
        .collect();
    let installed = match &state.agent_plugin_roots {
        Some(roots) => {
            crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await
        }
        None => Vec::new(),
    };
    let bridge = state
        .plugin_bridge
        .ensure_started(state.runtime_handle.get());
    for mut plugin in installed {
        if !crate::config::agent_plugin_enabled(config, &plugin.summary.id) {
            continue;
        }
        if bridge.is_some() {
            state.plugin_bridge.register_plugin(&plugin.summary.id);
        }
        for server in &mut plugin.mcp_servers {
            apply_plugin_mcp_override(config, &plugin.summary.id, server);
            if let Some(bridge) = bridge.as_ref() {
                let mut environment = server
                    .env
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<Vec<_>>();
                crate::plugin_bridge::append_environment(
                    &mut environment,
                    &plugin.summary.id,
                    Some(bridge),
                );
                server.env = environment.into_iter().collect();
            }
        }
        servers.extend(plugin.mcp_servers);
    }
    state.plugin_mcp_mounts.retain(
        &servers
            .iter()
            .filter(|server| server.enabled)
            .map(|server| server.id.clone())
            .collect::<Vec<_>>(),
    );
    servers
}

pub async fn save_mcp_servers(
    state: &AppState,
    servers: Vec<McpServerConfig>,
) -> Result<(), String> {
    let (config, ()) = super::settings::update_config(state, move |config| {
        config.mcp.servers = servers;
        Ok(())
    })
    .await?;
    if reload_mcp_tool_servers(state, &config, "mcp_settings_save", &["mcp".into()], &[]).await {
        super::memory_drafts_agents::spawn_mcp_catalog_refresh(
            state.runtime_handle.clone(),
            state.model_backends.clone(),
        );
    }
    Ok(())
}

pub async fn test_mcp_server(
    state: &AppState,
    server: McpServerConfig,
) -> Result<mcp::McpProbeOutcome, String> {
    if server.plugin_owned {
        return Err("Package MCP servers must be tested through their installed plugin".into());
    }
    let launch = state.plugin_process_launch().await;
    Ok(mcp::probe_mcp_server_outcome(&server, Some(&launch)).await)
}

pub async fn begin_mcp_oauth(
    server: McpServerConfig,
) -> Result<crate::mcp_oauth::OAuthAuthorizationStart, String> {
    if server.transport != crate::config::McpTransport::Http || server.url.trim().is_empty() {
        return Err("OAuth authorization requires an HTTP MCP server URL".to_string());
    }
    crate::mcp_oauth::begin_loopback_authorization(
        &server.id,
        &server.url,
        (!server.oauth_resource.trim().is_empty()).then_some(server.oauth_resource.as_str()),
        (!server.oauth_authorization_server.trim().is_empty())
            .then_some(server.oauth_authorization_server.as_str()),
        (!server.oauth_client_id.trim().is_empty()).then_some(server.oauth_client_id.as_str()),
        (!server.oauth_scope.trim().is_empty()).then_some(server.oauth_scope.as_str()),
    )
    .await
}

pub async fn get_mcp_oauth_status(
    server_id: String,
) -> Result<crate::mcp_oauth::OAuthAuthorizationStatus, String> {
    crate::mcp_oauth::authorization_status(&crate::config::config_dir(), &server_id).await
}

pub async fn call_mcp_ui_tool(
    state: &AppState,
    server_id: String,
    tool_name: String,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::call_ui_tool(&connections, &server_id, &tool_name, arguments).await
}

pub async fn call_agent_plugin_tool(
    state: &AppState,
    plugin_id: String,
    tool_name: String,
    mut arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let config = state.config.lock().await.clone();
    if !crate::config::agent_plugin_enabled(&config, &plugin_id) {
        return Err(format!("Agent Plugin '{plugin_id}' is disabled"));
    }
    if let Some(object) = arguments.as_object_mut() {
        let workspace = state.current_workspace.lock().await.clone();
        let context = object
            .entry("_openagent".to_string())
            .or_insert_with(|| serde_json::json!({}));
        if let Some(context) = context.as_object_mut() {
            context.insert(
                "locale".into(),
                serde_json::Value::String(crate::plugin_i18n::application_locale(&config.language)),
            );
            context
                .entry("workspace".to_string())
                .or_insert_with(|| serde_json::Value::String(workspace.unwrap_or_default()));
        }
    }
    let server_id =
        mcp::server_for_plugin_tool(&state.mcp_join_handles, &plugin_id, &tool_name).await?;
    mcp::call_tool_for_server(&state.mcp_join_handles, &server_id, &tool_name, arguments).await
}

pub async fn read_mcp_ui_resource(
    state: &AppState,
    server_id: String,
    uri: String,
) -> Result<mcp::McpUiResource, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::read_ui_resource_for_server(&connections, &server_id, &uri).await
}

pub async fn list_mcp_prompts(
    state: &AppState,
    server_id: String,
) -> Result<serde_json::Value, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::list_prompts_for_server(&connections, &server_id).await
}

pub async fn get_mcp_prompt(
    state: &AppState,
    server_id: String,
    name: String,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::get_prompt_for_server(&connections, &server_id, &name, arguments).await
}

pub async fn list_mcp_resources(
    state: &AppState,
    server_id: String,
) -> Result<serde_json::Value, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::list_resources_for_server(&connections, &server_id).await
}

pub async fn list_mcp_resource_templates(
    state: &AppState,
    server_id: String,
) -> Result<serde_json::Value, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::list_resource_templates_for_server(&connections, &server_id).await
}

pub async fn read_mcp_resource(
    state: &AppState,
    server_id: String,
    uri: String,
) -> Result<serde_json::Value, String> {
    let connections = mcp::connection_snapshot(&state.mcp_join_handles).await;
    mcp::read_resource_for_server(&connections, &server_id, &uri).await
}

fn mcp_app_state_key(conversation_id: Option<&str>, server_id: &str, resource_uri: &str) -> String {
    mcp::app_state_key(conversation_id, server_id, resource_uri)
}

pub async fn get_mcp_app_state(
    state: &AppState,
    conversation_id: Option<String>,
    server_id: String,
    resource_uri: String,
) -> Result<serde_json::Value, String> {
    let key = mcp_app_state_key(conversation_id.as_deref(), &server_id, &resource_uri);
    if let Some(memory) = state.conversation_memory.lock().await.as_ref() {
        if let Some(value) = memory
            .get_mcp_app_widget_state(key.clone())
            .await
            .map_err(|error| format!("Failed to read MCP App state: {error}"))?
        {
            return Ok(value);
        }
    }
    let states = state.mcp_app_states.lock().await;
    Ok(states
        .get(&key)
        .and_then(|state| state.widget_state.clone())
        .unwrap_or(serde_json::Value::Null))
}

pub async fn set_mcp_app_state(
    state: &AppState,
    conversation_id: Option<String>,
    server_id: String,
    resource_uri: String,
    widget_state: serde_json::Value,
) -> Result<(), String> {
    let key = mcp_app_state_key(conversation_id.as_deref(), &server_id, &resource_uri);
    if let Some(memory) = state.conversation_memory.lock().await.as_ref() {
        memory
            .set_mcp_app_widget_state(key.clone(), conversation_id.clone(), widget_state.clone())
            .await
            .map_err(|error| format!("Failed to persist MCP App state: {error}"))?;
    }
    state.mcp_app_states.lock().await.insert(
        key,
        mcp::McpAppState {
            widget_state: Some(widget_state),
        },
    );
    Ok(())
}

pub async fn update_mcp_app_model_context(
    state: &AppState,
    conversation_id: String,
    content: Option<serde_json::Value>,
    structured_content: Option<serde_json::Value>,
) -> Result<(), String> {
    if conversation_id.trim().is_empty() {
        return Err("MCP App model context requires a conversation".to_string());
    }
    let mut context = serde_json::Map::new();
    if let Some(content) = content {
        context.insert("content".to_string(), content);
    }
    if let Some(structured_content) = structured_content {
        context.insert("structuredContent".to_string(), structured_content);
    }
    if context.is_empty() {
        return Err("MCP App model context cannot be empty".to_string());
    }
    state.mcp_app_model_context.lock().await.insert(
        conversation_id.clone(),
        serde_json::Value::Object(context.clone()),
    );
    if let Some(memory) = state.conversation_memory.lock().await.as_ref() {
        memory
            .set_mcp_app_model_context(conversation_id, serde_json::Value::Object(context))
            .await
            .map_err(|error| format!("Failed to persist MCP App model context: {error}"))?;
    }
    Ok(())
}

pub async fn refresh_mcp_servers(state: &AppState, source: &'static str) -> Result<(), String> {
    refresh_mcp_servers_with_context(state, source, &[]).await
}

pub(super) async fn refresh_mcp_servers_with_context(
    state: &AppState,
    source: &'static str,
    changed_fields: &[String],
) -> Result<(), String> {
    let config = state.config.lock().await.clone();
    if reload_mcp_tool_servers(state, &config, source, changed_fields, &[]).await {
        super::memory_drafts_agents::spawn_mcp_catalog_refresh(
            state.runtime_handle.clone(),
            state.model_backends.clone(),
        );
    }
    Ok(())
}

pub(super) async fn revoke_mcp_server(state: &AppState, server_id: &str) -> Result<(), String> {
    let config = state.config.lock().await.clone();
    reload_mcp_tool_servers(
        state,
        &config,
        "plugin_oauth_revoke",
        &[],
        &[server_id.to_string()],
    )
    .await;
    Ok(())
}

// ─── System Locale ────────────────────────────────────────────────────────────

pub fn get_system_locale() -> String {
    sys_locale::get_locale().unwrap_or_else(|| "zh-CN".to_string())
}

// ─── Workspace file listing (for @file mentions in the input) ────────────────

pub(super) const MENTION_MAX_RESULTS: usize = 50;
pub(super) const MENTION_MAX_WALK_ENTRIES: usize = 20_000;
pub async fn list_workspace_files(
    state: &AppState,
    query: Option<String>,
) -> Result<Vec<String>, String> {
    let workspace = state.current_workspace.lock().await.clone();
    let Some(root) = workspace else {
        return Ok(Vec::new());
    };
    list_workspace_files_from_root(std::path::PathBuf::from(root), query).await
}

pub(super) async fn list_workspace_files_from_root(
    root_path: std::path::PathBuf,
    query: Option<String>,
) -> Result<Vec<String>, String> {
    if !root_path.is_dir() {
        return Ok(Vec::new());
    }

    let q = query.unwrap_or_default().trim().to_lowercase();

    tokio::task::spawn_blocking(move || {
        let mut results: Vec<(i32, String)> = Vec::new();
        let walker = ignore::WalkBuilder::new(&root_path)
            .hidden(false)
            .ignore(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .parents(true)
            .require_git(false)
            .follow_links(false)
            .build();
        let mut visited = 0usize;

        for entry in walker {
            visited += 1;
            if visited > MENTION_MAX_WALK_ENTRIES {
                break;
            }
            let Ok(entry) = entry else { continue };

            if entry
                .file_type()
                .is_some_and(|file_type| file_type.is_dir())
            {
                continue;
            }
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_file())
            {
                continue;
            }

            let rel = match entry.path().strip_prefix(&root_path) {
                Ok(p) => p.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };
            if rel.is_empty() {
                continue;
            }

            let score = if q.is_empty() {
                0
            } else {
                let rel_lc = rel.to_lowercase();
                let name_lc = entry.file_name().to_string_lossy().to_lowercase();
                if name_lc == q {
                    100
                } else if name_lc.starts_with(&q) {
                    80
                } else if name_lc.contains(&q) {
                    60
                } else if rel_lc.contains(&q) {
                    30
                } else {
                    continue;
                }
            };

            results.push((score, rel));
        }

        // Higher score first, then shorter paths, then lexicographic.
        results.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        results.truncate(MENTION_MAX_RESULTS);
        Ok(results.into_iter().map(|(_, p)| p).collect())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::{apply_plugin_mcp_override, workspace_media_mime};
    use crate::config::{Config, McpServerConfig, McpToolMode};
    use std::path::Path;

    #[tokio::test]
    async fn package_mcp_uses_manifest_and_keeps_user_servers_independent() {
        for plugin_id in ["desktop-fixture", "cua-driver"] {
            let temp = tempfile::tempdir().unwrap();
            let roots = crate::agent_plugins::AgentPluginRoots::under(temp.path());
            let package = roots.packages.join(plugin_id);
            std::fs::create_dir_all(package.join("bin")).unwrap();
            std::fs::write(package.join("plugin.json"), serde_json::json!({
            "$schema":crate::agent_plugins::PLUGIN_SCHEMA_1_0,
            "name":plugin_id, "extensions":{"openagent":{"capabilities":["desktop-control"]}}
        }).to_string()).unwrap();
            std::fs::write(package.join("bin/mcp.mjs"), "export {};\n").unwrap();
            std::fs::write(package.join("mcp.json"), serde_json::json!({
            "$schema":crate::agent_plugins::MCP_SCHEMA_1_0,
            "mcpServers":{"desktop":{"type":"stdio","command":"node","args":["${PLUGIN_ROOT}/bin/mcp.mjs"]}}
        }).to_string()).unwrap();
            let mut config = Config::default();
            let user: McpServerConfig = serde_json::from_value(serde_json::json!({
                "id":plugin_id,"name":"User desktop","enabled":true,"command":"user-command"
            }))
            .unwrap();
            let mut stale = user.clone();
            stale.id = "old-projection".into();
            stale.plugin_owned = true;
            config.mcp.servers = vec![user.clone(), stale];
            let runtime = crate::OpenAgentRuntime::builder(config.clone())
                .agent_plugin_roots(roots)
                .build()
                .unwrap()
                .runtime;
            let servers = super::effective_mcp_servers(runtime.state(), &config).await;
            assert_eq!(servers.len(), 2);
            assert_eq!(servers[0].command, user.command);
            assert_eq!(servers[1].id, format!("plugin:{plugin_id}:desktop"));
            assert!(servers[1].plugin_owned);
            assert!(servers[1].plugin_process.is_some());
            config.agent_plugins_enabled.insert(plugin_id.into(), false);
            let disabled = super::effective_mcp_servers(runtime.state(), &config).await;
            assert_eq!(disabled.len(), 1);
            assert_eq!(disabled[0].id, user.id);
            assert_eq!(
                config.mcp.servers.len(),
                2,
                "stored projections remain recoverable"
            );
        }
    }

    #[test]
    fn mounting_override_wins_without_mutating_plugin_ownership_or_authorization() {
        let mut config = Config::default();
        let mut server = serde_json::from_value::<McpServerConfig>(serde_json::json!({"id":"plugin:fixture:tools", "name":"Fixture", "command":"node", "plugin_owned":true})).unwrap();
        server.tool_mode = Some(McpToolMode::Direct);
        apply_plugin_mcp_override(&config, "fixture", &mut server);
        assert_eq!(server.tool_mode, Some(McpToolMode::Direct));
        config
            .agent_plugins_mcp_tool_modes
            .insert("fixture".into(), McpToolMode::Relay);
        apply_plugin_mcp_override(&config, "fixture", &mut server);
        assert_eq!(server.tool_mode, Some(McpToolMode::Relay));
        assert!(server.plugin_owned);
        assert_eq!(server.id, "plugin:fixture:tools");
        assert_eq!(server.command, "node");
        assert!(config.agent_plugins_enabled.is_empty());
        assert!(config.agent_plugins_host_access.is_empty());
        config
            .agent_plugins_mcp_tool_modes
            .insert("fixture".into(), McpToolMode::Direct);
        apply_plugin_mcp_override(&config, "fixture", &mut server);
        assert_eq!(server.tool_mode, Some(McpToolMode::Direct));
    }

    #[test]
    fn identifies_supported_image_and_video_media() {
        assert_eq!(
            workspace_media_mime(Path::new("assets/preview.PNG"), "image"),
            Some("image/png")
        );
        assert_eq!(
            workspace_media_mime(Path::new("assets/demo.webm"), "video"),
            Some("video/webm")
        );
        assert_eq!(
            workspace_media_mime(Path::new("assets/demo.m4v"), "video"),
            Some("video/mp4")
        );
    }

    #[test]
    fn rejects_kind_mismatches_and_unsupported_files() {
        assert_eq!(
            workspace_media_mime(Path::new("assets/demo.mp4"), "image"),
            None
        );
        assert_eq!(
            workspace_media_mime(Path::new("assets/readme.txt"), "video"),
            None
        );
        assert_eq!(
            workspace_media_mime(Path::new("assets/preview.png"), "audio"),
            None
        );
    }
}
