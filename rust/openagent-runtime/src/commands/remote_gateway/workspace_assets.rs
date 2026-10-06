//! workspace assets responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn open_remote_workspace_path(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<WorkspacePathRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    resolve_remote_workspace_path(&workspace, &request.path, "Open path", false).await?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::OpenPath {
            conv_id,
            path: request.path,
        },
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn read_remote_workspace_text_snippet(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<WorkspaceTextSnippetRequest>,
) -> Result<Json<RemoteWorkspaceTextSnippet>, GatewayError> {
    const MAX_PREVIEW_LINES: usize = 200;
    const MAX_TEXT_FILE_BYTES: u64 = 10 * 1024 * 1024;

    authorize_write(&state, &headers).await?;
    if request.start_line == 0
        || request.end_line < request.start_line
        || request.end_line - request.start_line >= MAX_PREVIEW_LINES
    {
        return Err(GatewayError::bad_request(format!(
            "Invalid line range: {}-{}",
            request.start_line, request.end_line
        )));
    }
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let resolved =
        resolve_remote_workspace_path(&workspace, &request.path, "File preview", true).await?;
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    if metadata.len() > MAX_TEXT_FILE_BYTES {
        return Err(GatewayError::bad_request(format!(
            "File is too large: {} bytes (max {MAX_TEXT_FILE_BYTES})",
            metadata.len()
        )));
    }
    let content = tokio::fs::read_to_string(&resolved)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let lines = content
        .lines()
        .skip(request.start_line - 1)
        .take(request.end_line - request.start_line + 1)
        .map(ToOwned::to_owned)
        .collect();
    Ok(Json(RemoteWorkspaceTextSnippet {
        start_line: request.start_line,
        lines,
    }))
}

pub(super) async fn resolve_remote_workspace_media(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(conv_id): AxumPath<String>,
    Json(request): Json<WorkspaceMediaRequest>,
) -> Result<Json<RemoteWorkspaceMediaSource>, GatewayError> {
    authorize_write(&state, &headers).await?;
    if !matches!(request.kind.as_str(), "image" | "video") {
        return Err(GatewayError::bad_request(format!(
            "Unsupported media kind: {}",
            request.kind
        )));
    }
    let (workspace, _, _) = conversation_route(&state, &conv_id).await?;
    let resolved = resolve_remote_workspace_path(&workspace, &request.path, "Media", true).await?;
    let mime_type = remote_workspace_media_mime(&resolved, &request.kind)
        .ok_or_else(|| GatewayError::bad_request("Unsupported media file extension"))?;
    let token = register_remote_asset_grant(&state, resolved).await;
    Ok(Json(RemoteWorkspaceMediaSource {
        url: format!("/api/media-assets/{token}"),
        mime_type: mime_type.to_string(),
    }))
}

pub(super) async fn remote_media_asset(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
) -> Result<Response, GatewayError> {
    authorize_read(&state, &headers).await?;
    let grant = remote_asset_grant(&state, &token).await?;
    serve_remote_asset(grant.file, &headers).await
}

pub(super) async fn register_remote_asset_grant(state: &GatewayState, file: PathBuf) -> String {
    const ASSET_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
    const MAX_ASSET_GRANTS: usize = 512;

    let token = new_secret(32);
    let now = Instant::now();
    let mut grants = state.asset_grants.lock().await;
    grants.retain(|_, grant| grant.expires_at > now);
    if grants.len() >= MAX_ASSET_GRANTS {
        if let Some(oldest) = grants
            .iter()
            .min_by_key(|(_, grant)| grant.expires_at)
            .map(|(token, _)| token.clone())
        {
            grants.remove(&oldest);
        }
    }
    grants.insert(
        token.clone(),
        RemoteAssetGrant {
            file,
            expires_at: now + ASSET_LIFETIME,
        },
    );
    token
}

pub(super) async fn remote_asset_grant(
    state: &GatewayState,
    token: &str,
) -> Result<RemoteAssetGrant, GatewayError> {
    let now = Instant::now();
    let mut grants = state.asset_grants.lock().await;
    grants.retain(|_, grant| grant.expires_at > now);
    grants
        .get(token)
        .cloned()
        .ok_or_else(|| GatewayError::forbidden("Asset grant is invalid or expired"))
}

pub(super) async fn serve_remote_asset(
    path: PathBuf,
    headers: &HeaderMap,
) -> Result<Response, GatewayError> {
    let metadata = tokio::fs::metadata(&path).await.map_err(|_| GatewayError {
        status: StatusCode::NOT_FOUND,
        message: "Asset not found".to_string(),
    })?;
    if !metadata.is_file() {
        return Err(GatewayError {
            status: StatusCode::NOT_FOUND,
            message: "Asset not found".to_string(),
        });
    }
    let size = metadata.len();
    let requested_range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(|value| parse_remote_byte_range(value, size))
        .transpose()?;
    let (start, end, status) = requested_range
        .map(|(start, end)| (start, end, StatusCode::PARTIAL_CONTENT))
        .unwrap_or_else(|| (0, size.saturating_sub(1), StatusCode::OK));
    let length = if size == 0 { 0 } else { end - start + 1 };
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| GatewayError::unavailable(error.to_string()))?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|error| GatewayError::unavailable(error.to_string()))?;
    }
    let stream = ReaderStream::new(file.take(length));
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    let response_headers = response.headers_mut();
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.essence_str())
            .map_err(|_| GatewayError::bad_request("Invalid asset content type"))?,
    );
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response_headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .map_err(|_| GatewayError::bad_request("Invalid asset length"))?,
    );
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{size}"))
                .map_err(|_| GatewayError::bad_request("Invalid asset range"))?,
        );
    }
    Ok(response)
}

pub(super) fn parse_remote_byte_range(value: &str, size: u64) -> Result<(u64, u64), GatewayError> {
    let range = value
        .strip_prefix("bytes=")
        .and_then(|value| (!value.contains(',')).then_some(value))
        .ok_or_else(|| GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Unsupported byte range".to_string(),
        })?;
    let (start, end) = range.split_once('-').ok_or_else(|| GatewayError {
        status: StatusCode::RANGE_NOT_SATISFIABLE,
        message: "Invalid byte range".to_string(),
    })?;
    if size == 0 {
        return Err(GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Empty assets do not contain byte ranges".to_string(),
        });
    }
    let (start, end) = if start.is_empty() {
        let suffix = end
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| GatewayError {
                status: StatusCode::RANGE_NOT_SATISFIABLE,
                message: "Invalid byte range".to_string(),
            })?;
        (size.saturating_sub(suffix.min(size)), size - 1)
    } else {
        let start = start.parse::<u64>().map_err(|_| GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Invalid byte range".to_string(),
        })?;
        let end = if end.is_empty() {
            size - 1
        } else {
            end.parse::<u64>().map_err(|_| GatewayError {
                status: StatusCode::RANGE_NOT_SATISFIABLE,
                message: "Invalid byte range".to_string(),
            })?
        };
        (start, end.min(size - 1))
    };
    if start >= size || start > end {
        return Err(GatewayError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            message: "Byte range is outside the asset".to_string(),
        });
    }
    Ok((start, end))
}

pub(super) async fn resolve_remote_workspace_path(
    workspace: &str,
    path: &str,
    purpose: &str,
    require_file: bool,
) -> Result<PathBuf, GatewayError> {
    let root = tokio::fs::canonicalize(workspace)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    let candidate = crate::wsl::resolve_input_path(&root, path);
    let resolved = tokio::fs::canonicalize(&candidate).await.map_err(|_| {
        GatewayError::bad_request(format!("Path not found: {}", candidate.display()))
    })?;
    if !resolved.starts_with(&root) {
        return Err(GatewayError::forbidden(format!(
            "{purpose} path escapes the workspace root"
        )));
    }
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|error| GatewayError::bad_request(error.to_string()))?;
    if require_file && !metadata.is_file() {
        return Err(GatewayError::bad_request("Path is not a file"));
    }
    Ok(resolved)
}

pub(super) fn remote_workspace_media_mime(path: &Path, kind: &str) -> Option<&'static str> {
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
