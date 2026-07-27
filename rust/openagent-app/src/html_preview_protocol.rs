use crate::state::HtmlPreviewRoots;
use http::{header, Request, Response, StatusCode};
use std::path::{Component, Path, PathBuf};

pub const SCHEME: &str = "openagent-html";

fn response(status: StatusCode, content_type: &str, body: Vec<u8>) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .expect("valid HTML preview protocol response")
}

fn request_target(uri_path: &str) -> Option<(String, PathBuf)> {
    let decoded = percent_encoding::percent_decode_str(uri_path.trim_start_matches('/'))
        .decode_utf8()
        .ok()?;
    let (preview_id, relative) = decoded.split_once('/')?;
    if preview_id.is_empty() || relative.is_empty() {
        return None;
    }

    let relative = Path::new(relative);
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some((preview_id.to_string(), relative.to_path_buf()))
}

pub async fn serve(request: Request<Vec<u8>>, roots: HtmlPreviewRoots) -> Response<Vec<u8>> {
    let Some((preview_id, relative)) = request_target(request.uri().path()) else {
        return response(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            Vec::new(),
        );
    };
    let root = roots
        .read()
        .ok()
        .and_then(|roots| roots.get(&preview_id).cloned());
    let Some(root) = root else {
        return response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            Vec::new(),
        );
    };

    let candidate = root.join(relative);
    let resolved = match tokio::fs::canonicalize(&candidate).await {
        Ok(path) if path.starts_with(&root) => path,
        Ok(_) => {
            return response(
                StatusCode::FORBIDDEN,
                "text/plain; charset=utf-8",
                Vec::new(),
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return response(
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                Vec::new(),
            )
        }
        Err(_) => {
            return response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain; charset=utf-8",
                Vec::new(),
            )
        }
    };
    if !tokio::fs::metadata(&resolved)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            Vec::new(),
        );
    }

    let mime = mime_guess::from_path(&resolved).first_or_octet_stream();
    if request.method() == http::Method::HEAD {
        return response(StatusCode::OK, mime.essence_str(), Vec::new());
    }
    match tokio::fs::read(&resolved).await {
        Ok(bytes) => response(StatusCode::OK, mime.essence_str(), bytes),
        Err(_) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            Vec::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{request_target, serve};
    use crate::state::HtmlPreviewRoots;
    use http::{Request, StatusCode};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    #[test]
    fn parses_nested_percent_encoded_asset_paths() {
        assert_eq!(
            request_target("/preview-1/render-frames/frame%2001.png"),
            Some((
                "preview-1".to_string(),
                PathBuf::from("render-frames/frame 01.png")
            ))
        );
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        assert_eq!(request_target("/preview-1/../secret.txt"), None);
        assert_eq!(request_target("/preview-1/%2E%2E/secret.txt"), None);
        assert_eq!(request_target("/preview-1/%2Fetc/passwd"), None);
        #[cfg(windows)]
        assert_eq!(request_target("/preview-1/C%3A/secret.txt"), None);
    }

    #[tokio::test]
    async fn serves_an_authorized_nested_file_with_its_mime_type() {
        let root = std::env::temp_dir().join(format!(
            "openagent-html-preview-protocol-{}",
            uuid::Uuid::new_v4()
        ));
        let nested = root.join("render-frames");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        tokio::fs::write(nested.join("frame 01.png"), b"preview-bytes")
            .await
            .unwrap();
        let canonical_root = tokio::fs::canonicalize(&root).await.unwrap();
        let roots: HtmlPreviewRoots = Arc::new(RwLock::new(HashMap::from([(
            "preview-1".to_string(),
            canonical_root,
        )])));
        let request = Request::builder()
            .uri("http://openagent-html.localhost/preview-1/render-frames/frame%2001.png")
            .body(Vec::new())
            .unwrap();

        let response = serve(request, roots).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[http::header::CONTENT_TYPE], "image/png");
        assert_eq!(response.body(), b"preview-bytes");
        tokio::fs::remove_dir_all(&root).await.unwrap();
    }
}
