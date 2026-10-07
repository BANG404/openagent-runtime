//! Wire-shape normalization for OpenAI-compatible provider responses.
//!
//! Rig's Responses decoder is strict about shapes that OpenAI-compatible
//! providers do emit. Three of them matter here because rig either *silently
//! skips* a frame it cannot decode or keeps a tool call the provider had not
//! finished describing. The terminal `response.completed` frame is where
//! provider token usage — including cached-input counts — lives, so a skipped
//! terminal frame turns into "the provider reported no usage", which removes
//! the transcript's cache-utilization footer.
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
//! 3. MiniMax completes a `function_call` output item *before* it streams that
//!    item's arguments, so `response.output_item.done` arrives with
//!    `"arguments": ""` and only the later
//!    `response.function_call_arguments.delta` carries the payload. Rig stores
//!    the tool call it saw on `output_item.done` and surfaces the delta for
//!    rendering only, so every function call would run with empty arguments —
//!    the tool layer then reports a missing required field. The authoritative
//!    payload is the terminal frame's `response.output` item, so an unfinished
//!    `output_item.done` event is held back until that terminal frame arrives
//!    and is then replayed with the provider's arguments restored.
//!
//! Non-streaming Responses bodies share the `top_p` and null-array repairs;
//! typed Rig extractors use that completion path rather than SSE.
//! Streaming normalization rewrites only the payload of `data:` lines of a Responses
//! event stream, keeps the original frame order, and leaves every other byte —
//! framing, comments, and payloads that already decode — untouched.
//!
//! Holding a frame back works on whole SSE events rather than individual
//! lines: an SSE parser concatenates every `data:` field of one event, so
//! replaying a lone `data:` line would corrupt the frame it lands next to. A
//! held-back event keeps its own field lines and terminating blank line, and is
//! re-emitted as a complete event in front of the terminal one.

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

/// Output-item chunk whose arguments this module may have to restore.
const FUNCTION_CALL_DONE_MARKER: &str = "\"response.output_item.done\"";

/// Frames that carry the finished response output and its token usage.
const TERMINAL_TYPES: [&str; 3] = [
    "response.completed",
    "response.failed",
    "response.incomplete",
];

/// A `function_call` output item the provider completed before streaming its
/// arguments.
struct PendingFunctionCall {
    item_id: Option<String>,
    output_index: Option<u64>,
    /// The complete `data:` line whose arguments have to be restored.
    line: Vec<u8>,
}

/// An SSE byte stream whose Responses `data:` payloads are normalized in place.
pub(crate) struct ResponsesSseStream {
    inner: BoxedStream,
    pending: Vec<u8>,
    /// Field lines of the event currently being read, terminated by a blank
    /// line before they are forwarded.
    event: Vec<u8>,
    /// Complete events held back until a terminal frame resolves them.
    deferred: Vec<Vec<u8>>,
}

impl ResponsesSseStream {
    pub(crate) fn new(inner: BoxedStream) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            event: Vec::new(),
            deferred: Vec::new(),
        }
    }

    /// Normalize every complete event buffered so far into `output`.
    fn drain_lines(&mut self, output: &mut Vec<u8>) {
        while let Some(offset) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=offset).collect();
            if is_blank_line(&line) {
                // The blank line belongs to the event it terminates.
                self.event.extend_from_slice(&line);
                let event = std::mem::take(&mut self.event);
                self.forward_event(event, output);
                continue;
            }
            let normalized = normalize_sse_line(&line);
            self.event.extend_from_slice(&normalized);
        }
    }

    /// Forward one complete event, holding back an unfinished function call.
    ///
    /// A held-back event is replayed as a complete event of its own — still in
    /// its original position relative to the other events — as soon as a
    /// terminal frame reveals its arguments.
    fn forward_event(&mut self, event: Vec<u8>, output: &mut Vec<u8>) {
        if unfinished_function_call(&event).is_some() {
            self.deferred.push(event);
            return;
        }

        if is_terminal_frame(&event) {
            for held in std::mem::take(&mut self.deferred) {
                output.extend_from_slice(&resolve_function_call(&held, &event));
            }
        }
        output.extend_from_slice(&event);
    }

    /// Append held-back events unchanged, e.g. when the stream ends without a
    /// terminal frame.
    fn flush_deferred(&mut self, output: &mut Vec<u8>) {
        for held in std::mem::take(&mut self.deferred) {
            output.extend_from_slice(&held);
        }
    }
}

impl Stream for ResponsesSseStream {
    type Item = Result<Bytes, HttpError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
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
                    let mut output = Vec::new();
                    let event = std::mem::take(&mut this.event);
                    if !event.is_empty() {
                        this.forward_event(event, &mut output);
                    }
                    this.flush_deferred(&mut output);
                    let tail = std::mem::take(&mut this.pending);
                    output.extend_from_slice(&tail);
                    return Poll::Ready((!output.is_empty()).then(|| Ok(Bytes::from(output))));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Normalize one raw SSE line, preserving its newline terminator.
fn normalize_sse_line(line: &[u8]) -> Vec<u8> {
    let Some((body, terminator)) = split_data_line(line) else {
        return line.to_vec();
    };
    if !INSPECTED_KEYS.iter().any(|key| body.contains(key)) {
        return line.to_vec();
    }
    let Some(normalized) = normalize_responses_payload(body) else {
        return line.to_vec();
    };
    render_data_line(&normalized, terminator)
}

/// Split a `data:` line into its JSON body and its newline terminator.
fn split_data_line(line: &[u8]) -> Option<(&str, &str)> {
    let text = std::str::from_utf8(line).ok()?;
    let payload = text.strip_prefix("data:")?;
    let (payload, terminator) = match payload.strip_suffix('\n') {
        Some(rest) => match rest.strip_suffix('\r') {
            Some(rest) => (rest, "\r\n"),
            None => (rest, "\n"),
        },
        None => (payload, ""),
    };
    // SSE allows a single optional space after the field colon.
    Some((payload.strip_prefix(' ').unwrap_or(payload), terminator))
}

/// Rebuild a `data:` line from a JSON body and its original terminator.
fn render_data_line(body: &str, terminator: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(body.len() + 8);
    output.extend_from_slice(b"data: ");
    output.extend_from_slice(body.as_bytes());
    output.extend_from_slice(terminator.as_bytes());
    output
}

/// Whether the line ends the event it belongs to.
fn is_blank_line(line: &[u8]) -> bool {
    matches!(line, b"\n" | b"\r\n")
}

/// Whether the event is one of the frames that carry the finished response.
///
/// The streaming delta of a message can quote the marker, so the frame's own
/// `type` decides.
fn is_terminal_frame(event: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(event) else {
        return false;
    };
    if !TERMINAL_TYPES.iter().any(|kind| text.contains(kind)) {
        return false;
    }
    event
        .split_inclusive(|byte| *byte == b'\n')
        .filter_map(|line| split_data_line(line))
        .filter_map(|(body, _)| serde_json::from_str::<Value>(body).ok())
        .any(|value| terminal_type(&value).is_some())
}

/// The terminal chunk type a decoded frame declares, if any.
fn terminal_type(value: &Value) -> Option<&str> {
    value
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| TERMINAL_TYPES.contains(kind))
}

/// Find a `function_call` `output_item.done` frame the provider completed
/// before streaming that call's arguments.
///
/// Returns `None` for every other event, including a function call that already
/// carries usable arguments.
fn unfinished_function_call(event: &[u8]) -> Option<PendingFunctionCall> {
    for line in event.split_inclusive(|byte| *byte == b'\n') {
        let Some((body, _)) = split_data_line(line) else {
            continue;
        };
        // Cheap gate first: this runs for every streamed event.
        if !body.contains(FUNCTION_CALL_DONE_MARKER) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            continue;
        };
        let Some(item) = value.get("item") else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        match item.get("arguments") {
            Some(Value::String(arguments)) if arguments.is_empty() => {}
            Some(Value::Null) | None => {}
            _ => continue,
        }
        return Some(PendingFunctionCall {
            item_id: item
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            output_index: value.get("output_index").and_then(Value::as_u64),
            line: line.to_vec(),
        });
    }
    None
}

/// Replay a held-back event with the arguments the terminal frame reports.
///
/// Falls back to the event as written when the terminal frame carries no usable
/// arguments for it.
fn resolve_function_call(held: &[u8], terminal: &[u8]) -> Vec<u8> {
    let Some(pending) = unfinished_function_call(held) else {
        return held.to_vec();
    };
    let Some(arguments) = completed_function_call_arguments(terminal, &pending) else {
        return held.to_vec();
    };
    rewrite_function_call_arguments(held, &pending, &arguments).unwrap_or_else(|| held.to_vec())
}

/// The arguments the terminal frame reports for a held-back function call.
fn completed_function_call_arguments(
    terminal: &[u8],
    call: &PendingFunctionCall,
) -> Option<String> {
    let value = terminal
        .split_inclusive(|byte| *byte == b'\n')
        .filter_map(|line| split_data_line(line))
        .filter_map(|(body, _)| serde_json::from_str::<Value>(body).ok())
        .find(|value| terminal_type(value).is_some())?;
    let output = value.get("response")?.get("output")?.as_array()?;
    let is_function_call =
        |item: &&Value| item.get("type").and_then(Value::as_str) == Some("function_call");
    let item = call
        .item_id
        .as_deref()
        .and_then(|id| {
            output.iter().find(|item| {
                is_function_call(item) && item.get("id").and_then(Value::as_str) == Some(id)
            })
        })
        .or_else(|| {
            output
                .get(call.output_index? as usize)
                .filter(is_function_call)
        })?;
    match item.get("arguments")? {
        Value::String(arguments) if !arguments.is_empty() => Some(arguments.clone()),
        Value::String(_) | Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Restore a held-back event's `item.arguments` with the provider's payload.
fn rewrite_function_call_arguments(
    event: &[u8],
    pending: &PendingFunctionCall,
    arguments: &str,
) -> Option<Vec<u8>> {
    let (body, terminator) = split_data_line(&pending.line)?;
    let mut value: Value = serde_json::from_str(body).ok()?;
    *value.get_mut("item")?.get_mut("arguments")? = Value::String(arguments.to_owned());
    let rewritten = render_data_line(&value.to_string(), terminator);

    let mut output = Vec::with_capacity(event.len());
    for line in event.split_inclusive(|byte| *byte == b'\n') {
        if line == pending.line.as_slice() {
            output.extend_from_slice(&rewritten);
        } else {
            output.extend_from_slice(line);
        }
    }
    Some(output)
}

/// Normalize one Responses `data:` payload.
///
/// Returns `None` when the payload needs no change, including when it is not a
/// JSON object carrying a `response` (incremental deltas, provider errors, and
/// anything already well-formed).
pub(crate) fn normalize_responses_payload(payload: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(payload).ok()?;
    let response = value.get_mut("response")?.as_object_mut()?;
    if !normalize_response_object(response) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// Apply the same response-field repairs to a successful non-streaming body.
/// Errors, unrelated JSON objects, and already-decodable payloads are unchanged.
pub(crate) fn normalize_responses_body(payload: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(payload).ok()?;
    if value.get("object").and_then(Value::as_str) != Some("response") {
        return None;
    }
    if !normalize_response_object(value.as_object_mut()?) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

fn normalize_response_object(response: &mut serde_json::Map<String, Value>) -> bool {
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
    changed
}

/// MiniMax's function-call frame order, captured from a live stream: the
/// provider completes the `function_call` output item with empty arguments and
/// only then streams them, before stating them again on the terminal frame.
/// The terminal frame also carries the `top_p` echo and the `null` tool array
/// this module already repairs.
///
/// Shared with the OpenAI-compatible client test in
/// [`crate::commands::providers`], which serves it over HTTP.
#[cfg(test)]
pub(crate) fn minimax_function_call_stream() -> String {
    r#"event: response.output_item.added
data: {"type":"response.output_item.added","sequence_number":2,"item":{"id":"resp_1_msg","type":"message","status":"in_progress","role":"assistant","content":[]},"output_index":0}

event: response.output_item.done
data: {"type":"response.output_item.done","sequence_number":3,"item":{"id":"resp_1_msg","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Checking.","annotations":[]}]},"output_index":0}

event: response.output_item.added
data: {"type":"response.output_item.added","sequence_number":4,"item":{"id":"resp_1_fc_0","type":"function_call","status":"in_progress","call_id":"call_01a097","name":"get_weather","arguments":""},"output_index":1}

event: response.function_call_arguments.done
data: {"type":"response.function_call_arguments.done","sequence_number":5,"output_index":1,"item_id":"resp_1_fc_0","name":"get_weather","arguments":""}

event: response.output_item.done
data: {"type":"response.output_item.done","sequence_number":6,"item":{"name":"get_weather","arguments":"","id":"resp_1_fc_0","type":"function_call","status":"completed","call_id":"call_01a097"},"output_index":1}

event: response.function_call_arguments.delta
data: {"type":"response.function_call_arguments.delta","sequence_number":7,"output_index":1,"item_id":"resp_1_fc_0","delta":"{\"city\":\"Paris\"}"}

event: response.completed
data: {"type":"response.completed","sequence_number":8,"response":{"id":"resp_1","object":"response","status":"completed","model":"MiniMax-M3","output":[{"id":"resp_1_msg","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Checking.","annotations":null}]},{"id":"resp_1_fc_0","type":"function_call","status":"completed","call_id":"call_01a097","name":"get_weather","arguments":"{\"city\":\"Paris\"}"}],"usage":{"input_tokens":422,"output_tokens":35,"total_tokens":457,"input_tokens_details":{"cached_tokens":384}},"tools":null,"top_p":0.95}}

"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use rig::providers::openai::responses_api::streaming::StreamingCompletionChunk;
    use rig::providers::openai::responses_api::Output;
    use serde_json::json;

    /// MiniMax's `response.completed` frame, trimmed to the fields that matter.
    fn minimax_completed_frame() -> String {
        r#"data: {"type":"response.completed","sequence_number":8,"response":{"id":"resp_1","object":"response","created_at":1789235850,"model":"MiniMax-M3","status":"completed","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":null}]}],"usage":{"input_tokens":7173,"input_tokens_details":{"cached_tokens":7168},"output_tokens":2,"total_tokens":7175},"error":null,"incomplete_details":null,"instructions":"be brief","max_output_tokens":null,"parallel_tool_calls":true,"tools":[{"type":"function","name":"ping","description":"ping","parameters":{"type":"object"}}],"top_p":0.95,"truncation":"disabled"}}

"#
        .to_string()
    }

    fn decode(payload: &str) -> Result<StreamingCompletionChunk, serde_json::Error> {
        serde_json::from_str(payload.trim_start_matches("data: ").trim_end())
    }

    /// Push a canned event stream through the wrapper in small chunks.
    async fn collect_stream(body: &str, chunk_size: usize) -> String {
        let bytes = Bytes::from(body.to_string());
        let chunks: Vec<Result<Bytes, HttpError>> = bytes
            .chunks(chunk_size)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let inner: BoxedStream = Box::pin(futures::stream::iter(chunks));
        let mut stream = ResponsesSseStream::new(inner);

        let mut output = Vec::new();
        while let Some(chunk) = stream.next().await {
            output.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(output).unwrap()
    }

    fn data_lines(body: &str) -> Vec<&str> {
        body.lines()
            .filter(|line| line.starts_with("data: "))
            .collect()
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
    fn non_streaming_normalization_preserves_unrelated_and_valid_bodies() {
        for payload in [
            r#"{"error":{"message":"provider error"},"top_p":0.95}"#,
            r#"{"object":"list","tools":null,"top_p":0.95}"#,
            r#"{"object":"response","top_p":null,"output":[],"tools":[]}"#,
            "not json",
        ] {
            assert!(normalize_responses_body(payload).is_none());
        }
        let body = normalize_responses_body(
            r#"{"object":"response","tools":null,"output":null,"top_p":0.95}"#,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["tools"], serde_json::json!([]));
        assert_eq!(value["output"], serde_json::json!([]));
        assert!(value.get("top_p").is_none());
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
        let output = collect_stream(&frame, 17).await;
        assert_eq!(output.lines().count(), frame.lines().count());
        assert!(!output.contains("\"top_p\""));
        assert!(decode(output.split_inclusive('\n').next().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn arguments_completed_before_the_delta_are_restored_from_the_terminal_frame() {
        let body = minimax_function_call_stream();
        let output = collect_stream(&body, 7).await;

        let frames: Vec<Value> = data_lines(&output)
            .into_iter()
            .map(|line| serde_json::from_str(line.trim_start_matches("data: ")).unwrap())
            .collect();
        let kinds: Vec<&str> = frames
            .iter()
            .map(|frame| frame["type"].as_str().unwrap())
            .collect();
        // The unfinished function call is replayed right before the terminal
        // frame — still after the argument delta the provider streamed — so rig
        // stores the call with the provider's payload.
        assert_eq!(
            kinds,
            [
                "response.output_item.added",
                "response.output_item.done",
                "response.output_item.added",
                "response.function_call_arguments.done",
                "response.function_call_arguments.delta",
                "response.output_item.done",
                "response.completed",
            ]
        );

        let replayed = &frames[5];
        assert_eq!(replayed["output_index"], json!(1));
        assert_eq!(replayed["item"]["name"], json!("get_weather"));
        assert_eq!(replayed["item"]["call_id"], json!("call_01a097"));
        assert_eq!(replayed["item"]["arguments"], json!("{\"city\":\"Paris\"}"));
        // Rig decodes the frame's arguments with `stringified_json`.
        let Output::FunctionCall(call) =
            serde_json::from_value::<Output>(replayed["item"].clone()).unwrap()
        else {
            panic!("expected the replayed frame to carry a function call");
        };
        assert_eq!(call.arguments, json!({"city": "Paris"}));

        // Every frame the provider sent survives exactly once, except the
        // function call this module restores and the terminal frame it already
        // normalizes.
        let untouched = |line: &&str| {
            let value: Value = serde_json::from_str(line.trim_start_matches("data: ")).unwrap();
            match value["type"].as_str() {
                Some("response.completed" | "response.failed" | "response.incomplete") => false,
                Some("response.output_item.done") => value["item"]["type"] != "function_call",
                _ => true,
            }
        };
        let mut unmatched: Vec<&str> = data_lines(&body).into_iter().filter(untouched).collect();
        for line in data_lines(&output).into_iter().filter(untouched) {
            let Some(index) = unmatched.iter().position(|sent| *sent == line) else {
                panic!("frame lost or duplicated: {line}");
            };
            unmatched.remove(index);
        }
        assert!(unmatched.is_empty(), "frames lost: {unmatched:?}");

        // An SSE parser joins the `data:` fields of one event, so a replayed
        // frame must stay an event of its own.
        assert_eq!(data_fields_per_event(&output), vec![1; 7]);
    }

    #[test]
    fn completed_function_calls_that_carry_arguments_pass_through() {
        let body = r#"event: response.output_item.done
data: {"type":"response.output_item.done","sequence_number":4,"item":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}","id":"resp_1_fc_0","type":"function_call","status":"completed","call_id":"call_01a097"},"output_index":1}

"#;
        assert!(unfinished_function_call(body.as_bytes()).is_none());
        let line = body
            .split_inclusive('\n')
            .find(|line| line.starts_with("data: "))
            .unwrap();
        assert_eq!(normalize_sse_line(line.as_bytes()), line.as_bytes());
    }

    #[tokio::test]
    async fn unfinished_function_calls_replay_unchanged_without_a_terminal_frame() {
        let body = r#"event: response.output_item.done
data: {"type":"response.output_item.done","sequence_number":6,"item":{"name":"get_weather","arguments":"","id":"resp_1_fc_0","type":"function_call","status":"completed","call_id":"call_01a097"},"output_index":1}

"#;
        assert_eq!(collect_stream(body, 5).await, body);
    }

    /// The `data:` field count of every event in a stream, as an SSE parser
    /// would group them.
    fn data_fields_per_event(body: &str) -> Vec<usize> {
        let mut counts = Vec::new();
        let mut current = 0;
        for line in body.split_inclusive('\n') {
            if line == "\n" {
                counts.push(current);
                current = 0;
            } else if line.starts_with("data: ") {
                current += 1;
            }
        }
        if current > 0 {
            counts.push(current);
        }
        counts
    }
}
