//! Explicit support submissions. Payloads never enter diagnostic telemetry.
use super::*;

const MAX_REPORT_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_ENDPOINT: &str = "https://openagentlogs.ibat.ac.cn/v1/support/reports";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemReportReceipt {
    pub report_id: String,
}

pub async fn submit_problem_report(
    state: &AppState,
    description: String,
    conv_id: Option<String>,
) -> Result<ProblemReportReceipt, String> {
    let description = description.trim();
    if description.is_empty() || description.chars().count() > 20_000 {
        return Err("report_description_invalid".into());
    }
    let trace = match conv_id {
        Some(id) => Some(
            serde_json::from_str::<serde_json::Value>(
                &super::export_conversation_trace(state, id)
                    .await
                    .map_err(|_| "report_trace_unavailable")?,
            )
            .map_err(|_| "report_trace_unavailable")?,
        ),
        None => None,
    };
    let body = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 1,
        "description": description,
        "runtimeVersion": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "conversationTrace": trace,
    }))
    .map_err(|_| "report_payload_invalid")?;
    if body.len() > MAX_REPORT_BYTES {
        return Err("report_too_large".into());
    }
    let token = crate::tracing_setup::log_ingest_token().ok_or("report_service_unavailable")?;
    let endpoint = std::env::var("OPENAGENT_SUPPORT_ENDPOINT")
        .unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string());
    upload_report(endpoint, token, body).await
}

async fn upload_report(
    endpoint: String,
    token: String,
    body: Vec<u8>,
) -> Result<ProblemReportReceipt, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "report_upload_failed")?;
    let response = client
        .post(endpoint)
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| "report_upload_failed")?;
    if response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return Err("report_too_large".into());
    }
    if response.status() != reqwest::StatusCode::CREATED {
        return Err("report_upload_failed".into());
    }
    let receipt: ProblemReportReceipt =
        response.json().await.map_err(|_| "report_upload_failed")?;
    if uuid::Uuid::parse_str(&receipt.report_id).is_err() {
        return Err("report_upload_failed".into());
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn report_upload_requires_durable_receipt_and_preserves_payload() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/support/reports",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; 8192];
            let count = stream.read(&mut bytes).await.unwrap();
            let request = String::from_utf8(bytes[..count].to_vec()).unwrap();
            assert!(request.contains("Bearer fixture-token"));
            assert!(request.contains("complete-fixture-trace"));
            let body = r#"{"reportId":"c7a69c13-4a18-4b38-936a-f8a26eeb3c8d"}"#;
            stream.write_all(format!("HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let receipt = upload_report(
            endpoint,
            "fixture-token".into(),
            br#"{"conversationTrace":"complete-fixture-trace"}"#.to_vec(),
        )
        .await
        .unwrap();
        assert_eq!(receipt.report_id, "c7a69c13-4a18-4b38-936a-f8a26eeb3c8d");
        server.await.unwrap();
    }
}
