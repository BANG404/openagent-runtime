//! Wire-shape normalization for OpenAI-compatible provider responses.
//!
//! Rig's Responses decoder is strict about shapes that OpenAI-compatible
//! providers do emit. Two of them matter here because rig *silently skips* a
//! frame it cannot decode, and the terminal `response.completed` frame is where
//! provider token usage — including cached-input counts — lives. A skipped
//! terminal frame therefore turns into "the provider reported no usage", which
//! removes the transcript's cache-utilization footer.
//!
//! 1. Rig flattens `additional_parameters` inside its Responses
//!    `CompletionResponse`, and that struct models `top_p` as `Option<f64>`.
//!    This build enables `serde_json/arbitrary_precision` (through `starlark`,
//!    via the pinned Codex helpers), under which a number inside a flattened
//!    struct decodes as a map, so any provider that echoes `top_p` in its
//!    response frames — MiniMax does — fails with
//!    `invalid type: map, expected f64`. Dropping the echoed value keeps the
//!    frame decodable; the request-side parameter is unaffected and rig's
//!    request path never read the echo.
//! 2. Providers may echo `null` for array-valued fields that rig models as a
//!    plain `Vec`: MiniMax returns `"tools": null` when the request carried no
//!    tools. Rig's `#[serde(default)]` tolerates a missing key, not an explicit
//!    `null`.
//!
//! Normalization rewrites only the payload of `data:` lines of a Responses
//! event stream and leaves every other byte — framing, comments, and payloads
//! that already decode — untouched.

use bytes::Bytes;
use futures::Stream;
use rig::http_client::{sse::BoxedStream, Error as HttpError};
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Fields whose presence means a `data:` payload may need normalization.
///
/// This keeps the hot path cheap: incremental text deltas, which dominate a
/// stream, never reach the JSON parser.
const INSPECTED_KEYS: [&str; 3] = ["\"top_p\"", "\"tools\"", "\"output\""];

/// Array-valued fields rig decodes as a plain `Vec`.
const ARRAY_FIELDS: [&str; 2] = ["output", "tools"];

/// An SSE byte stream whose Responses `data:` payloads are normalized in place.
pub(crate) struct ResponsesSseStream {
    inner: BoxedStream,
    pending: Vec<u8>,
}

impl ResponsesSseStream {
    pub(crate) fn new(inner: BoxedStream) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    /// Normalize every complete line buffered so far into `output`.
    fn drain_lines(&mut self, output: &mut Vec<u8>) {
        while let Some(offset) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=offset).collect();
            output.extend_from_slice(&normalize_sse_line(&line));
        }
    }
}

impl Stream for ResponsesSseStream {
    type Item = Result<Bytes, HttpError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.pending.extend_from_slice(&chunk);
                    let mut output = Vec::new();
                    this.drain_lines(&mut output);
                    if output.is_empty() {
                        continue;
                    }
                    return Poll::Ready(Some(Ok(Bytes::from(output))));
                }
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => {
                    // A trailing partial line cannot be a complete event, but
                    // pass it through unchanged so the stream stays lossless.
                    let tail = std::mem::take(&mut this.pending);
                    return Poll::Ready((!tail.is_empty()).then(|| Ok(Bytes::from(tail))));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Normalize one raw SSE line, preserving its newline terminator.
fn normalize_sse_line(line: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(line) else {
        return line.to_vec();
    };
    let Some(payload) = text.strip_prefix("data:") else {
        return line.to_vec();
    };
    if !INSPECTED_KEYS.iter().any(|key| payload.contains(key)) {
        return line.to_vec();
    }

    let (payload, terminator) = match payload.strip_suffix('\n') {
        Some(rest) => match rest.strip_suffix('\r') {
            Some(rest) => (rest, "\r\n"),
            None => (rest, "\n"),
        },
        None => (payload, ""),
    };
    // SSE allows a single optional space after the field colon.
    let body = payload.strip_prefix(' ').unwrap_or(payload);
    let Some(normalized) = normalize_responses_payload(body) else {
        return line.to_vec();
    };

    let mut output = Vec::with_capacity(normalized.len() + 8);
    output.extend_from_slice(b"data: ");
    output.extend_from_slice(normalized.as_bytes());
    output.extend_from_slice(terminator.as_bytes());
    output
}

/// Normalize one Responses `data:` payload.
///
/// Returns `None` when the payload needs no change, including when it is not a
/// JSON object carrying a `response` (incremental deltas, provider errors, and
/// anything already well-formed).
pub(crate) fn normalize_responses_payload(payload: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(payload).ok()?;
    let response = value.get_mut("response")?.as_object_mut()?;
    let mut changed = false;

    // The response echo of `top_p` cannot decode under
    // `serde_json/arbitrary_precision`; see the module comment.
    if response.get("top_p").is_some_and(|value| !value.is_null()) {
        response.remove("top_p");
        changed = true;
    }
    for field in ARRAY_FIELDS {
        if response.get(field).is_some_and(Value::is_null) {
            response.insert(field.to_string(), Value::Array(Vec::new()));
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_string(&value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use rig::providers::openai::responses_api::streaming::StreamingCompletionChunk;

    /// MiniMax's `response.completed` frame, trimmed to the fields that matter.
    fn minimax_completed_frame() -> String {
        r#"data: {"type":"response.completed","sequence_number":8,"response":{"id":"resp_1","object":"response","created_at":1789235850,"model":"MiniMax-M3","status":"completed","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":null}]}],"usage":{"input_tokens":7173,"input_tokens_details":{"cached_tokens":7168},"output_tokens":2,"total_tokens":7175},"error":null,"incomplete_details":null,"instructions":"be brief","max_output_tokens":null,"parallel_tool_calls":true,"tools":[{"type":"function","name":"ping","description":"ping","parameters":{"type":"object"}}],"top_p":0.95,"truncation":"disabled"}}

"#
        .to_string()
    }

    fn decode(payload: &str) -> Result<StreamingCompletionChunk, serde_json::Error> {
        serde_json::from_str(payload.trim_start_matches("data: ").trim_end())
    }

    #[test]
    fn normalized_response_frame_decodes_with_rig() {
        let frame = minimax_completed_frame();
        // The build enables `serde_json/arbitrary_precision` through the pinned
        // Codex helpers, which is exactly what breaks rig's flattened `top_p`.
        assert!(
            decode(&frame).is_err(),
            "fixture should reproduce rig's arbitrary_precision decode failure"
        );

        let normalized = normalize_sse_line(frame.as_bytes());
        let normalized = String::from_utf8(normalized).unwrap();
        assert!(
            decode(&normalized).is_ok(),
            "normalized frame must decode: {normalized}"
        );
    }

    #[test]
    fn null_array_fields_become_empty_arrays() {
        let payload = r#"{"type":"response.created","response":{"id":"resp_1","tools":null,"output":null,"top_p":null}}"#;
        let normalized = normalize_responses_payload(payload).expect("normalized");
        let value: Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(value["response"]["tools"], Value::Array(Vec::new()));
        assert_eq!(value["response"]["output"], Value::Array(Vec::new()));
    }

    #[test]
    fn unrelated_lines_and_payloads_pass_through_byte_for_byte() {
        for line in [
            "event: response.output_text.delta\n",
            "\n",
            ": keep-alive\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"tools\":[]}}\n",
            "data: not json\n",
        ] {
            assert_eq!(normalize_sse_line(line.as_bytes()), line.as_bytes());
        }
    }

    #[tokio::test]
    async fn stream_normalizes_across_chunk_boundaries() {
        let frame = minimax_completed_frame();
        let bytes = Bytes::from(frame.clone());
        let chunks: Vec<Result<Bytes, HttpError>> = bytes
            .chunks(17)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let inner: BoxedStream = Box::pin(futures::stream::iter(chunks));
        let mut stream = ResponsesSseStream::new(inner);

        let mut output = Vec::new();
        while let Some(chunk) = stream.next().await {
            output.extend_from_slice(&chunk.unwrap());
        }
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.lines().count(), frame.lines().count());
        assert!(!output.contains("\"top_p\""));
        assert!(decode(output.split_inclusive('\n').next().unwrap()).is_ok());
    }
}
