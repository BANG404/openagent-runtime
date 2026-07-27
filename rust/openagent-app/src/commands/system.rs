use super::*;
use tauri_plugin_i18n::PluginI18nExt;

pub(super) trait Translate {
    fn translate_key(&self, key: &str) -> String;
}

impl Translate for AppHandle {
    fn translate_key(&self, key: &str) -> String {
        self.i18n().translate(key).unwrap_or(key).to_string()
    }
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

#[tauri::command]
pub async fn save_pasted_attachment(
    app: AppHandle,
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

    let root = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Cannot resolve attachment directory: {e}"))?
        .join("pasted-attachments");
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

#[tauri::command]
pub async fn materialize_attachment_blob(
    app: AppHandle,
    state: State<'_, AppState>,
    blob_id: String,
    name: String,
) -> Result<String, String> {
    if !blob_id.starts_with("sha256:") {
        return Err("Invalid attachment blob ID".to_string());
    }
    let bytes = load_attachment_blob_with_recovery(&app, &state, &blob_id, &name).await?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("Attachment exceeds 20 MB".to_string());
    }

    let root = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Cannot resolve attachment directory: {error}"))?
        .join("pasted-attachments");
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

#[tauri::command]
pub async fn repair_attachment_blob(
    state: State<'_, AppState>,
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

#[tauri::command]
pub async fn repair_attachment_blob_content(
    state: State<'_, AppState>,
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

#[tauri::command]
pub async fn read_attachment_preview(
    app: AppHandle,
    state: State<'_, AppState>,
    locator: String,
    name: String,
) -> Result<AttachmentPreview, String> {
    let extension = Path::new(&name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = if locator.starts_with("sha256:") {
        load_attachment_blob_with_recovery(&app, &state, &locator, &name).await?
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

    let image_mime = match extension.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    };
    if let Some(mime_type) = image_mime {
        return Ok(AttachmentPreview {
            kind: "image",
            data_url: Some(format!(
                "data:{mime_type};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )),
            text: None,
        });
    }

    if extension == "pdf" {
        return Ok(AttachmentPreview {
            kind: "pdf",
            data_url: Some(format!(
                "data:application/pdf;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )),
            text: None,
        });
    }

    let is_text = matches!(
        extension.as_str(),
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
        return Ok(AttachmentPreview {
            kind: "text",
            data_url: None,
            text: Some(text),
        });
    }

    Ok(AttachmentPreview {
        kind: "file",
        data_url: None,
        text: None,
    })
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
    app: &AppHandle,
    state: &State<'_, AppState>,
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

    let root = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Cannot resolve attachment directory: {error}"))?
        .join("pasted-attachments");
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

#[tauri::command]
pub fn restart_app(app: AppHandle) {
    app.restart();
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub fn reveal_main_window(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "Main window is unavailable".to_string())?;
    window.show().map_err(|error| error.to_string())?;
    state
        .startup_window_revealed
        .store(true, std::sync::atomic::Ordering::Release);
    window.set_focus().map_err(|error| error.to_string())
}
