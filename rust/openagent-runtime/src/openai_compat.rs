//! Repair prematurely completed tool calls from OpenAI-compatible Responses.
//!
//! Some gateways complete a function-call item before streaming its arguments.
//! Rig 0.44 retains the empty completed call, so defer that whole SSE event and
//! restore its arguments from the terminal response output. All other events,
//! metadata, usage and non-streaming bodies pass through to Rig unchanged.

use bytes::Bytes;
use futures::Stream;
use rig::http_client::{BoxedStream, Error as HttpError};
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};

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

    /// Forward every complete event buffered so far into `output`.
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
            self.event.extend_from_slice(&line);
        }
    }

    /// Forward one complete event, holding back an unfinished function call.
    ///
    /// A held-back event is replayed as a complete event before the terminal
    /// frame that reveals its arguments.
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

/// MiniMax's function-call frame order, captured from a live stream: the
/// provider completes the `function_call` output item with empty arguments and
/// only then streams them, before stating them again on the terminal frame.
/// The terminal metadata is decoded directly by Rig.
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
    use serde_json::json;

    /// MiniMax's `response.completed` frame, trimmed to the fields that matter.
    fn minimax_completed_frame() -> String {
        r#"data: {"type":"response.completed","sequence_number":8,"response":{"id":"resp_1","object":"response","created_at":1789235850,"model":"MiniMax-M3","status":"completed","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":null}]}],"usage":{"input_tokens":7173,"input_tokens_details":{"cached_tokens":7168},"output_tokens":2,"total_tokens":7175},"error":null,"incomplete_details":null,"instructions":"be brief","max_output_tokens":null,"parallel_tool_calls":true,"tools":[{"type":"function","name":"ping","description":"ping","parameters":{"type":"object"}}],"top_p":0.95,"truncation":"disabled"}}

"#
        .to_string()
    }

    fn decode(payload: &str) -> Result<Value, serde_json::Error> {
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

    #[tokio::test]
    async fn stream_preserves_metadata_across_chunk_boundaries() {
        let frame = minimax_completed_frame();
        let output = collect_stream(&frame, 17).await;
        assert_eq!(output.lines().count(), frame.lines().count());
        assert_eq!(output, frame);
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
        let arguments: Value =
            serde_json::from_str(replayed["item"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments, json!({"city": "Paris"}));

        // Every frame survives exactly once; only the incomplete function
        // call's arguments change.
        let untouched = |line: &&str| {
            let value: Value = serde_json::from_str(line.trim_start_matches("data: ")).unwrap();
            match value["type"].as_str() {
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

    #[tokio::test]
    async fn completed_function_calls_that_carry_arguments_pass_through() {
        let body = r#"data: {"type":"response.output_item.done","item":{"type":"function_call","arguments":"{}"}}

"#;
        assert_eq!(collect_stream(body, 3).await, body);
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
