//! attachments responsibilities for the authenticated gateway.

use super::*;

pub(super) async fn upload_attachment(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<UploadAttachmentRequest>,
) -> Result<Json<RemoteAttachment>, GatewayError> {
    authorize_write(&state, &headers).await?;
    store_remote_attachment(request).await
}

pub(super) async fn store_remote_attachment(
    request: UploadAttachmentRequest,
) -> Result<Json<RemoteAttachment>, GatewayError> {
    let name = request.name.trim();
    if name.is_empty() || name.len() > 255 {
        return Err(GatewayError::bad_request(
            "Attachment name must contain 1 to 255 bytes",
        ));
    }
    let path = save_pasted_attachment(name.to_string(), request.content_base64)
        .await
        .map_err(GatewayError::bad_request)?;
    let mime_type = mime_guess::from_path(name)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    let kind = if mime_type.starts_with("image/") && mime_type != "image/svg+xml" {
        "image"
    } else {
        "document"
    };
    Ok(Json(RemoteAttachment {
        path,
        name: name.to_string(),
        kind: kind.to_string(),
        mime_type,
    }))
}

pub(super) async fn remote_attachment_preview(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(blob_id): AxumPath<String>,
    Query(query): Query<AttachmentPreviewQuery>,
) -> Result<Json<AttachmentPreview>, GatewayError> {
    authorize_read(&state, &headers).await?;
    if query.name.trim().is_empty() || query.name.len() > 255 {
        return Err(GatewayError::bad_request(
            "Invalid attachment preview request",
        ));
    }
    if !blob_id.starts_with("sha256:") {
        validate_remote_attachment_paths(std::slice::from_ref(&blob_id)).await?;
    }
    read_attachment_preview(state.runtime.state(), blob_id, query.name)
        .await
        .map(Json)
        .map_err(GatewayError::bad_request)
}

pub(super) async fn repair_remote_attachment(
    AxumState(state): AxumState<GatewayState>,
    headers: HeaderMap,
    AxumPath(blob_id): AxumPath<String>,
    Json(request): Json<RepairAttachmentRequest>,
) -> Result<StatusCode, GatewayError> {
    authorize_write(&state, &headers).await?;
    let name = request.name.trim();
    if !blob_id.starts_with("sha256:") || name.is_empty() || name.len() > 255 {
        return Err(GatewayError::bad_request(
            "Invalid attachment repair request",
        ));
    }
    repair_attachment_blob_content(
        state.runtime.state(),
        blob_id,
        name.to_string(),
        request.content_base64,
    )
    .await
    .map_err(GatewayError::bad_request)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn validate_remote_attachment_paths(paths: &[String]) -> Result<(), GatewayError> {
    if paths.is_empty() {
        return Ok(());
    }
    let root = config::config_dir().join("pasted-attachments");
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| GatewayError::bad_request("Remote attachment storage is unavailable"))?;
    for path in paths {
        let path = path
            .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
            .unwrap_or(path);
        let resolved = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| GatewayError::bad_request("Remote attachment is unavailable"))?;
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|_| GatewayError::bad_request("Remote attachment is unavailable"))?;
        if !resolved.starts_with(&root) || !metadata.is_file() || metadata.len() > 20 * 1024 * 1024
        {
            return Err(GatewayError::forbidden(
                "Remote attachment path is not allowed",
            ));
        }
    }
    Ok(())
}

pub(super) async fn validate_remote_attachment_inputs(
    attachments: &[RemoteAttachmentInput],
) -> Result<(), GatewayError> {
    let mut paths = Vec::new();
    for attachment in attachments {
        if attachment.name.trim().is_empty() || attachment.name.len() > 255 {
            return Err(GatewayError::bad_request("Invalid attachment name"));
        }
        let locator = attachment
            .locator
            .strip_prefix(crate::checkpoint::TEXT_REFERENCE_PREFIX)
            .unwrap_or(&attachment.locator);
        if locator.starts_with("sha256:") {
            let digest = locator.trim_start_matches("sha256:");
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(GatewayError::bad_request("Invalid attachment blob ID"));
            }
        } else {
            paths.push(attachment.locator.clone());
        }
    }
    validate_remote_attachment_paths(&paths).await
}
