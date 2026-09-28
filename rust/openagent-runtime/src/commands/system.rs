use super::*;

pub(super) trait Translate {
    fn translate_key(&self, key: &str) -> String;
}

impl Translate for crate::state::OpenAgentRuntime {
    fn translate_key(&self, key: &str) -> String {
        self.translate(key, key)
    }
}

pub(super) fn t(translator: &(impl Translate + ?Sized), key: &str) -> String {
    translator.translate_key(key)
}

pub(super) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(super) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(super) const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
const MAX_TEXT_PREVIEW_CHARS: usize = 1_200;

#[derive(Serialize)]
pub struct AttachmentPreview {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

pub(super) fn safe_attachment_name(input: &str) -> String {
    let name = Path::new(input)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("attachment")
        .trim();
    let safe = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    if safe.is_empty() {
        "attachment".to_string()
    } else {
        safe
    }
}

pub async fn save_pasted_attachment(
    name: String,
    content_base64: String,
) -> Result<String, String> {
    let max_encoded_len = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;
    if content_base64.len() > max_encoded_len {
        return Err("Attachment exceeds 20 MB".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(content_base64)
        .map_err(|e| format!("Invalid pasted attachment data: {e}"))?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("Attachment exceeds 20 MB".to_string());
    }

    let root = attachment_materialization_dir();
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|e| format!("Cannot create attachment directory: {e}"))?;

    let file_name = format!("{}-{}", uuid::Uuid::new_v4(), safe_attachment_name(&name));
    let path = root.join(file_name);
    tokio::fs::write(&path, bytes)
        .await
        .map_err(|e| format!("Cannot save pasted attachment: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

#[derive(Serialize)]
pub struct McpAppFile {
    #[serde(rename = "fileId")]
    pub file_id: String,
    #[serde(rename = "fileName")]
    pub file_name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

/// Store a file selected by an MCP App in the content-addressed attachment
/// store. The path came from an explicit native file picker selection; it is
/// still bounded and reduced to a basename before crossing the plugin boundary.
pub async fn mcp_app_import_file(state: &AppState, path: String) -> Result<McpAppFile, String> {
    let path = PathBuf::from(&path);
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("Cannot inspect selected file: {error}"))?;
    if !metadata.is_file() || metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
        return Err("Selected file is unavailable or exceeds 20 MB".to_string());
    }
    let name = safe_attachment_name(
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("attachment"),
    );
    let mime_type = mime_guess::from_path(&name)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| format!("Cannot read selected file: {error}"))?;
    mcp_app_store_bytes(state, name, mime_type, bytes).await
}

pub async fn mcp_app_upload_file(
    state: &AppState,
    name: String,
    mime_type: String,
    content_base64: String,
) -> Result<McpAppFile, String> {
    let max_encoded_len = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;
    if content_base64.len() > max_encoded_len {
        return Err("MCP App upload exceeds 20 MB".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(content_base64)
        .map_err(|error| format!("Invalid MCP App upload data: {error}"))?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("MCP App upload exceeds 20 MB".to_string());
    }
    let name = safe_attachment_name(&name);
    let mime_type = if mime_type.trim().is_empty() {
        mime_guess::from_path(&name)
            .first_or_octet_stream()
            .essence_str()
            .to_string()
    } else {
        mime_type
    };
    mcp_app_store_bytes(state, name, mime_type, bytes).await
}

async fn mcp_app_store_bytes(
    state: &AppState,
    name: String,
    mime_type: String,
    bytes: Vec<u8>,
) -> Result<McpAppFile, String> {
    let store = {
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .map(|memory| ConversationMemory {
                db_path: memory.db_path.clone(),
            })
            .ok_or_else(|| "Attachment storage is unavailable".to_string())?
    };
    let file_id = store
        .store_attachment_blob(bytes, &mime_type)
        .await
        .map_err(|error| format!("Cannot store MCP App file: {error}"))?;
    Ok(McpAppFile {
        file_id,
        file_name: name,
        mime_type,
    })
}

#[derive(Serialize)]
pub struct McpAppDownload {
    #[serde(rename = "fileId")]
    pub file_id: String,
    #[serde(rename = "downloadUrl")]
    pub download_url: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

pub async fn mcp_app_get_file_download_url(
    state: &AppState,
    file_id: String,
) -> Result<McpAppDownload, String> {
    if !file_id.starts_with("sha256:") {
        return Err("Invalid MCP App file ID".to_string());
    }
    let store = {
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .map(|memory| ConversationMemory {
                db_path: memory.db_path.clone(),
            })
            .ok_or_else(|| "Attachment storage is unavailable".to_string())?
    };
    let Some((bytes, mime_type)) = store
        .get_attachment_blob_with_mime(file_id.clone())
        .await
        .map_err(|error| format!("Cannot read MCP App file: {error}"))?
    else {
        return Err("MCP App file was not found".to_string());
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(McpAppDownload {
        file_id,
        download_url: format!("data:{mime_type};base64,{encoded}"),
        mime_type,
    })
}

pub async fn materialize_attachment_blob(
    state: &AppState,
    blob_id: String,
    name: String,
) -> Result<String, String> {
    if !blob_id.starts_with("sha256:") {
        return Err("Invalid attachment blob ID".to_string());
    }
    let bytes = load_attachment_blob_with_recovery(state, &blob_id, &name).await?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("Attachment exceeds 20 MB".to_string());
    }

    let root = attachment_materialization_dir();
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|error| format!("Cannot create attachment directory: {error}"))?;
    let digest = blob_id.trim_start_matches("sha256:");
    let stable_prefix: String = digest.chars().take(16).collect();
    let path = root.join(format!(
        "restored-{stable_prefix}-{}",
        safe_attachment_name(&name)
    ));
    if tokio::fs::metadata(&path).await.is_err() {
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|error| format!("Cannot restore attachment: {error}"))?;
    }
    Ok(path.to_string_lossy().into_owned())
}

pub async fn repair_attachment_blob(
    state: &AppState,
    blob_id: String,
    name: String,
    path: String,
) -> Result<(), String> {
    if !blob_id.starts_with("sha256:") {
        return Err("Invalid attachment blob ID".to_string());
    }
    let path = PathBuf::from(path);
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("Cannot read attachment: {error}"))?;
    if !metadata.is_file() || metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
        return Err("Attachment is unavailable or exceeds 20 MB".to_string());
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| format!("Cannot read attachment: {error}"))?;
    repair_attachment_blob_bytes(&state, blob_id, name, bytes).await
}

pub async fn repair_attachment_blob_content(
    state: &AppState,
    blob_id: String,
    name: String,
    content_base64: String,
) -> Result<(), String> {
    let max_encoded_len = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;
    if content_base64.len() > max_encoded_len {
        return Err("Attachment exceeds 20 MB".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(content_base64)
        .map_err(|error| format!("Invalid attachment data: {error}"))?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("Attachment exceeds 20 MB".to_string());
    }
    repair_attachment_blob_bytes(&state, blob_id, name, bytes).await
}

async fn repair_attachment_blob_bytes(
    state: &AppState,
    blob_id: String,
    name: String,
    bytes: Vec<u8>,
) -> Result<(), String> {
    if !blob_id.starts_with("sha256:") {
        return Err("Invalid attachment blob ID".to_string());
    }
    let candidate_id = format!("sha256:{:x}", sha2::Sha256::digest(&bytes));
    if candidate_id != blob_id {
        return Err("The selected file does not match the original attachment".to_string());
    }
    let store = {
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .map(|store| ConversationMemory {
                db_path: store.db_path.clone(),
            })
            .ok_or_else(|| "Attachment storage is unavailable".to_string())?
    };
    store
        .store_attachment_blob(bytes, attachment_mime_type(&name))
        .await
        .map_err(|error| format!("Cannot repair attachment storage: {error}"))?;
    Ok(())
}

pub async fn read_attachment_preview(
    state: &AppState,
    locator: String,
    name: String,
) -> Result<AttachmentPreview, String> {
    let extension = Path::new(&name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = if locator.starts_with("sha256:") {
        load_attachment_blob_with_recovery(state, &locator, &name).await?
    } else {
        let path = PathBuf::from(&locator);
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|error| format!("Cannot read attachment preview: {error}"))?;
        if !metadata.is_file() || metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err("Attachment preview is unavailable".to_string());
        }
        tokio::fs::read(path)
            .await
            .map_err(|error| format!("Cannot read attachment preview: {error}"))?
    };

    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("Attachment preview is unavailable".to_string());
    }

    Ok(attachment_preview_from_bytes(&extension, bytes))
}

fn attachment_preview_from_bytes(extension: &str, bytes: Vec<u8>) -> AttachmentPreview {
    let image_mime = match extension {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    };
    if let Some(mime_type) = image_mime {
        return AttachmentPreview {
            kind: "image",
            data_url: Some(format!(
                "data:{mime_type};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )),
            text: None,
        };
    }

    let is_text = matches!(
        extension,
        "txt"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "md"
            | "markdown"
            | "rtf"
            | "html"
            | "htm"
            | "css"
            | "csv"
            | "xml"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "py"
    );
    if is_text {
        let text = String::from_utf8_lossy(&bytes)
            .chars()
            .take(MAX_TEXT_PREVIEW_CHARS)
            .collect();
        return AttachmentPreview {
            kind: "text",
            data_url: None,
            text: Some(text),
        };
    }

    AttachmentPreview {
        kind: "file",
        data_url: None,
        text: None,
    }
}

fn attachment_mime_type(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "md" | "markdown" => "text/markdown",
        "rtf" => "application/rtf",
        "js" | "jsx" => "text/javascript",
        "ts" | "tsx" => "text/typescript",
        "py" => "text/x-python",
        _ => "application/octet-stream",
    }
}

async fn load_attachment_blob_with_recovery(
    state: &AppState,
    blob_id: &str,
    name: &str,
) -> Result<Vec<u8>, String> {
    let store = {
        let memory = state.conversation_memory.lock().await;
        memory
            .as_ref()
            .map(|store| ConversationMemory {
                db_path: store.db_path.clone(),
            })
            .ok_or_else(|| "Attachment storage is unavailable".to_string())?
    };
    if let Some(bytes) = store
        .get_attachment_blob(blob_id.to_string())
        .await
        .map_err(|error| error.to_string())?
    {
        return Ok(bytes);
    }

    let root = attachment_materialization_dir();
    let mut entries = tokio::fs::read_dir(&root)
        .await
        .map_err(|_| "Attachment data is unavailable".to_string())?;
    let safe_name = safe_attachment_name(name);
    let mut preferred = Vec::new();
    let mut remaining = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| format!("Cannot scan attachment recovery directory: {error}"))?
    {
        let path = entry.path();
        if !entry
            .file_type()
            .await
            .map(|file_type| file_type.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name == safe_name || file_name.ends_with(&format!("-{safe_name}")) {
            preferred.push(path);
        } else {
            remaining.push(path);
        }
    }

    for path in preferred.into_iter().chain(remaining).take(1_024) {
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.len() <= MAX_ATTACHMENT_BYTES as u64 => metadata,
            _ => continue,
        };
        if !metadata.is_file() {
            continue;
        }
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        let candidate_id = format!("sha256:{:x}", sha2::Sha256::digest(&bytes));
        if candidate_id != blob_id {
            continue;
        }
        store
            .store_attachment_blob(bytes.clone(), attachment_mime_type(name))
            .await
            .map_err(|error| format!("Cannot repair attachment storage: {error}"))?;
        return Ok(bytes);
    }

    Err("Attachment data is unavailable".to_string())
}

fn attachment_materialization_dir() -> PathBuf {
    config::config_dir().join("pasted-attachments")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_attachments_do_not_expose_preview_bytes() {
        let preview = attachment_preview_from_bytes("pdf", b"%PDF-private".to_vec());

        assert_eq!(preview.kind, "file");
        assert!(preview.data_url.is_none());
        assert!(preview.text.is_none());
    }

    #[test]
    fn lightweight_text_attachments_keep_a_bounded_plain_text_preview() {
        let preview = attachment_preview_from_bytes("md", "a".repeat(1_500).into_bytes());

        assert_eq!(preview.kind, "text");
        assert!(preview.data_url.is_none());
        assert_eq!(
            preview.text.as_deref().map(str::len),
            Some(MAX_TEXT_PREVIEW_CHARS)
        );
    }
}
