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

/// Point a reserved product capability entry at the executable its installed
/// package ships.
///
/// The entry keeps the product's client topology — the client subcommand and the
/// endpoint this run's daemon listens on — and never a program: a package
/// supplies its own launcher, so the stored `command` is replaced by the one the
/// package declares and can no longer be redirected by configuration. The
/// package's writable directory is exported to the child as `PLUGIN_DATA` for
/// the same reason the daemon launch carries it: a launcher that has to fetch the
/// program it runs must not write into the immutable package it was loaded from.
fn apply_reserved_plugin_executable(
    roots: Option<&crate::agent_plugins::AgentPluginRoots>,
    installed: &[crate::agent_plugins::LoadedAgentPlugin],
    enabled_plugins: &std::collections::BTreeMap<String, bool>,
    server: &mut McpServerConfig,
) -> Result<(), String> {
    let roots = roots
        .ok_or_else(|| "no Agent Plugin package root is configured for this runtime".to_string())?;
    let executable = crate::agent_plugins::resolve_plugin_executable(
        installed,
        enabled_plugins,
        crate::agent_plugins::CUA_DRIVER_ID,
        &roots.data,
    )?;
    let plugin = installed
        .iter()
        .find(|plugin| plugin.summary.id == crate::agent_plugins::CUA_DRIVER_ID)
        .ok_or_else(|| "reserved MCP package is not installed".to_string())?;
    server.plugin_owned = true;
    // The reserved daemon client uses the installed package's mounting policy.
    server.tool_mode = Some(plugin.summary.mcp_tool_mode);
    server.plugin_process = Some(
        crate::plugin_process_policy::PluginProcessIdentity::new(
            plugin.summary.id.clone(),
            executable.root.clone().into(),
            executable.data_root.clone().into(),
        )
        .with_declared_capabilities(plugin.summary.capabilities.iter().cloned()),
    );
    server.command = executable.program;
    server.args = executable
        .args
        .into_iter()
        .chain(std::mem::take(&mut server.args))
        .collect();
    server
        .env
        .insert("PLUGIN_DATA".to_string(), executable.data_root);
    Ok(())
}

fn apply_plugin_mcp_override(config: &Config, plugin_id: &str, server: &mut McpServerConfig) {
    if let Some(mode) = config.agent_plugins_mcp_tool_modes.get(plugin_id) {
        server.tool_mode = Some(*mode);
    }
}

pub async fn effective_mcp_servers(state: &AppState, config: &Config) -> Vec<McpServerConfig> {
    let mut servers = config.mcp.servers.clone();
    servers.retain(|server| {
        !server.plugin_owned
            || server
                .id
                .strip_prefix("plugin:")
                .and_then(|id| id.split(':').next())
                .is_none_or(|id| crate::config::agent_plugin_enabled(config, id))
    });
    let reserved_enabled =
        crate::config::agent_plugin_enabled(config, crate::agent_plugins::CUA_DRIVER_ID);
    if !reserved_enabled {
        servers.retain(|server| server.id != crate::agent_plugins::CUA_DRIVER_ID);
    }
    let installed = match &state.agent_plugin_roots {
        Some(roots) => {
            crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await
        }
        // Without a package root there is no installed package, so a reserved
        // entry resolves to nothing rather than to whatever its stored command
        // happens to name on this machine's `PATH`.
        None => Vec::new(),
    };
    if reserved_enabled {
        for server in servers
            .iter_mut()
            .filter(|server| server.id == crate::agent_plugins::CUA_DRIVER_ID)
        {
            if let Err(reason) = apply_reserved_plugin_executable(
                state.agent_plugin_roots.as_ref(),
                &installed,
                &crate::agent_plugins::enabled_plugin_map(config),
                server,
            ) {
                server.enabled = false;
                tracing::error!(
                    "[MCP] '{}' will not start, so its tools are unavailable: {reason}",
                    crate::agent_plugins::CUA_DRIVER_ID
                );
            }
        }
    }
    for server in servers
        .iter_mut()
        .filter(|server| server.id == crate::agent_plugins::CUA_DRIVER_ID)
    {
        apply_plugin_mcp_override(config, crate::agent_plugins::CUA_DRIVER_ID, server);
    }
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
    mut server: McpServerConfig,
) -> Result<mcp::McpProbeOutcome, String> {
    // Probe through the same resolution and confinement the connection will use,
    // so a passing test cannot be followed by a plugin server that never starts.
    // A manual probe carries whatever the settings UI holds, which for a reserved
    // capability is the client topology rather than a package executable, so the
    // stored command is replaced here exactly as it is at mount time and an
    // unresolvable package reports why instead of probing a `PATH` lookup.
    if server.id == crate::agent_plugins::CUA_DRIVER_ID {
        let installed = match &state.agent_plugin_roots {
            Some(roots) => {
                crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await
            }
            None => Vec::new(),
        };
        let config = state.config.lock().await.clone();
        let enabled_plugins = crate::agent_plugins::enabled_plugin_map(&config);
        apply_reserved_plugin_executable(
            state.agent_plugin_roots.as_ref(),
            &installed,
            &enabled_plugins,
            &mut server,
        )?;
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
    use super::{
        apply_plugin_mcp_override, apply_reserved_plugin_executable, workspace_media_mime,
    };
    use crate::agent_plugins::{
        AgentPluginRoots, LoadedAgentPlugin, CUA_DRIVER_ID, PLUGIN_SCHEMA_1_0,
    };
    use crate::config::{Config, McpServerConfig, McpToolMode};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// The reserved entry as it is persisted: the product's client topology and a
    /// bare command token that only ever worked because a host prepended its own
    /// driver directory to `PATH`.
    fn persisted_reserved_entry() -> McpServerConfig {
        serde_json::from_value(serde_json::json!({
            "id": CUA_DRIVER_ID,
            "name": "Cua Driver",
            "transport": "stdio",
            "command": CUA_DRIVER_ID,
            "args": ["mcp", "--embedded", "--socket", "\\\\.\\pipe\\openagent-cua"],
            "plugin_owned": true,
        }))
        .expect("the persisted reserved entry deserializes")
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    async fn installed_driver_package(roots: &AgentPluginRoots) -> Vec<LoadedAgentPlugin> {
        let root = roots.packages.join(CUA_DRIVER_ID);
        write(
            &root.join("plugin.json"),
            &format!(
                r#"{{"$schema":"{PLUGIN_SCHEMA_1_0}","name":"{CUA_DRIVER_ID}","extensions":{{"openagent":{{"daemon":{{"command":"bin/cua-driver.mjs","args":["serve","--embedded"],"capabilities":["desktop-control"],"transport":"socket"}}}}}}}}"#
            ),
        );
        write(&root.join("bin/cua-driver.mjs"), "export {};\n");
        crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await
    }

    #[test]
    fn mounting_override_wins_without_mutating_plugin_ownership_or_authorization() {
        let mut config = Config::default();
        let mut server = persisted_reserved_entry();
        server.tool_mode = Some(McpToolMode::Direct);
        apply_plugin_mcp_override(&config, CUA_DRIVER_ID, &mut server);
        assert_eq!(server.tool_mode, Some(McpToolMode::Direct));
        config
            .agent_plugins_mcp_tool_modes
            .insert(CUA_DRIVER_ID.into(), McpToolMode::Relay);
        apply_plugin_mcp_override(&config, CUA_DRIVER_ID, &mut server);
        assert_eq!(server.tool_mode, Some(McpToolMode::Relay));
        assert!(server.plugin_owned);
        assert_eq!(server.id, CUA_DRIVER_ID);
        assert_eq!(server.command, CUA_DRIVER_ID);
        assert!(config.agent_plugins_enabled.is_empty());
        assert!(config.agent_plugins_host_access.is_empty());
        config
            .agent_plugins_mcp_tool_modes
            .insert("fixture".into(), McpToolMode::Direct);
        apply_plugin_mcp_override(&config, "fixture", &mut server);
        assert_eq!(server.tool_mode, Some(McpToolMode::Direct));
    }

    #[tokio::test]
    async fn a_reserved_entry_runs_the_executable_its_package_ships() {
        let temp = tempfile::tempdir().unwrap();
        let roots = AgentPluginRoots::under(temp.path());
        let installed = installed_driver_package(&roots).await;
        let enabled = BTreeMap::from([(CUA_DRIVER_ID.to_string(), true)]);
        let mut server = persisted_reserved_entry();

        apply_reserved_plugin_executable(Some(&roots), &installed, &enabled, &mut server)
            .expect("the installed package supplies the client executable");

        let identity = server
            .plugin_process
            .as_ref()
            .expect("reserved clients need a trusted identity just like package MCP entries");
        assert_eq!(identity.plugin_id(), CUA_DRIVER_ID);
        assert_eq!(
            std::fs::canonicalize(identity.package_root()).unwrap(),
            std::fs::canonicalize(roots.packages.join(CUA_DRIVER_ID)).unwrap()
        );
        assert_eq!(
            std::fs::canonicalize(identity.data_root()).unwrap(),
            std::fs::canonicalize(roots.data.join(CUA_DRIVER_ID)).unwrap()
        );
        assert!(serde_json::to_value(&server)
            .unwrap()
            .get("plugin_process")
            .is_none());

        assert_eq!(
            server.command, "node",
            "the stored bare command never starts: the package names the program, so a stale or \
             hostile `command` cannot be reached through this machine's `PATH`"
        );
        assert_eq!(server.args.len(), 5);
        assert!(server.args[0].ends_with("cua-driver.mjs"));
        assert!(Path::new(&server.args[0]).is_absolute());
        assert_eq!(
            server.args[1..],
            [
                "mcp".to_string(),
                "--embedded".to_string(),
                "--socket".to_string(),
                "\\\\.\\pipe\\openagent-cua".to_string(),
            ],
            "the client topology the entry persists survives after the launcher"
        );
        assert_eq!(
            std::fs::canonicalize(server.env.get("PLUGIN_DATA").unwrap()).unwrap(),
            std::fs::canonicalize(roots.data.join(CUA_DRIVER_ID)).unwrap(),
            "a launcher that has to fetch its program caches it outside the package"
        );
    }

    #[tokio::test]
    async fn a_reserved_entry_without_its_package_reports_the_reason() {
        let temp = tempfile::tempdir().unwrap();
        let roots = AgentPluginRoots::under(temp.path());
        let enabled = BTreeMap::new();

        let mut server = persisted_reserved_entry();
        let missing =
            apply_reserved_plugin_executable(Some(&roots), &[], &enabled, &mut server).unwrap_err();
        assert!(missing.contains(CUA_DRIVER_ID), "{missing}");
        assert!(missing.contains("not installed"), "{missing}");

        let mut server = persisted_reserved_entry();
        let unrooted =
            apply_reserved_plugin_executable(None, &[], &enabled, &mut server).unwrap_err();
        assert!(unrooted.contains("package root"), "{unrooted}");

        let installed = installed_driver_package(&roots).await;
        let mut server = persisted_reserved_entry();
        apply_reserved_plugin_executable(Some(&roots), &installed, &enabled, &mut server)
            .expect("a package with no enablement entry of its own is enabled");

        let off = BTreeMap::from([(CUA_DRIVER_ID.to_string(), false)]);
        let mut server = persisted_reserved_entry();
        let refused = apply_reserved_plugin_executable(Some(&roots), &installed, &off, &mut server)
            .unwrap_err();
        assert!(refused.contains("not installed or enabled"), "{refused}");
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
