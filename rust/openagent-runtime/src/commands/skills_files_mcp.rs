use super::*;

pub async fn list_skills(state: &AppState) -> Result<Vec<SkillMetadata>, String> {
    let workspace = state.current_workspace.lock().await.clone();
    Ok(skills::load_all_skills_with_plugins(
        workspace.as_deref(),
        state.agent_plugin_roots.as_ref(),
    )
    .await)
}

fn agent_plugin_roots(state: &AppState) -> Result<&crate::agent_plugins::AgentPluginRoots, String> {
    state
        .agent_plugin_roots
        .as_ref()
        .ok_or_else(|| "Agent Plugins are not configured for this runtime".to_string())
}

pub async fn list_agent_plugins(
    state: &AppState,
) -> Result<Vec<crate::agent_plugins::AgentPluginSummary>, String> {
    let roots = agent_plugin_roots(state)?;
    Ok(
        crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
            .await
            .into_iter()
            .map(|plugin| plugin.summary)
            .collect(),
    )
}

pub async fn install_agent_plugin(
    state: &AppState,
    source_path: String,
) -> Result<crate::agent_plugins::AgentPluginSummary, String> {
    let roots = agent_plugin_roots(state)?.clone();
    let summary = crate::agent_plugins::install_plugin(
        PathBuf::from(source_path),
        roots.packages,
        roots.data,
    )
    .await?;
    refresh_mcp_servers(state).await?;
    let _ = state.events.emit("skills-updated", ());
    Ok(summary)
}

pub async fn uninstall_agent_plugin(state: &AppState, id: String) -> Result<(), String> {
    let roots = agent_plugin_roots(state)?.clone();
    crate::agent_plugins::uninstall_plugin(id, roots.packages).await?;
    refresh_mcp_servers(state).await?;
    let _ = state.events.emit("skills-updated", ());
    Ok(())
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
        category: None,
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

#[derive(Serialize)]
pub struct HtmlPreviewFile {
    pub content: String,
    pub preview_id: String,
}

pub async fn read_html_preview_file(
    path: String,
    state: &AppState,
) -> Result<HtmlPreviewFile, String> {
    let resolved = resolve_workspace_existing_file(&path, &state, "HTML preview").await?;

    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "html" | "htm") {
        return Err(format!(
            "HTML preview only supports .html or .htm files: {}",
            resolved.display()
        ));
    }

    let content = tokio::fs::read_to_string(&resolved).await.map_err(|e| {
        format!(
            "Failed to read HTML preview file {}: {e}",
            resolved.display()
        )
    })?;
    let asset_root = resolved.parent().ok_or_else(|| {
        format!(
            "HTML preview has no parent directory: {}",
            resolved.display()
        )
    })?;
    let preview_id = {
        let mut roots = state
            .html_preview_roots
            .write()
            .map_err(|_| "HTML preview asset registry is unavailable".to_string())?;
        if let Some((preview_id, _)) = roots.iter().find(|(_, root)| *root == asset_root) {
            preview_id.clone()
        } else {
            let preview_id = uuid::Uuid::new_v4().to_string();
            roots.insert(preview_id.clone(), asset_root.to_path_buf());
            preview_id
        }
    };

    Ok(HtmlPreviewFile {
        content,
        preview_id,
    })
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

async fn reload_mcp_tool_servers(state: &AppState, config: &Config) {
    let mut connection_handles = state.mcp_join_handles.lock().await;
    let old_handles: Vec<_> = connection_handles.drain(..).collect();
    for handle in old_handles {
        handle.shutdown().await;
    }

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
        config.web_search.is_configured(),
        state.cancel_flags.clone(),
        state.agent_plugin_roots.clone(),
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
        config.web_search.is_configured(),
        state.cancel_flags.clone(),
        state.agent_plugin_roots.clone(),
    );

    *state.tool_server.lock().await = new_server.clone();
    *state.recall_tool_server.lock().await = new_recall_server.clone();
    let servers = effective_mcp_servers(state, config).await;
    *connection_handles = mcp::connect_mcp_servers(&servers, &[new_server, new_recall_server]);
}

pub async fn effective_mcp_servers(state: &AppState, config: &Config) -> Vec<McpServerConfig> {
    let mut servers = config.mcp.servers.clone();
    if let Some(roots) = state.agent_plugin_roots.as_ref() {
        let plugins =
            crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data).await;
        servers.extend(plugins.into_iter().flat_map(|plugin| plugin.mcp_servers));
    }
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
    reload_mcp_tool_servers(&state, &config).await;
    Ok(())
}

pub async fn test_mcp_server(server: McpServerConfig) -> Result<mcp::McpProbeResult, String> {
    mcp::probe_mcp_server(&server).await
}

pub async fn refresh_mcp_servers(state: &AppState) -> Result<(), String> {
    let config = state.config.lock().await.clone();
    reload_mcp_tool_servers(&state, &config).await;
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
    use super::workspace_media_mime;
    use std::path::Path;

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
