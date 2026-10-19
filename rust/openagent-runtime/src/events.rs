use serde::Serialize;
use serde_json::Value;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use tokio::sync::broadcast;

/// A transport-neutral event emitted by the OpenAgent execution engine.
///
/// Event names and payloads deliberately preserve the current wire contract.
/// Tauri, SSE, WebSocket, stdio, and embedded Rust consumers project this same
/// value through their own transport instead of runtime code selecting one.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RuntimeEvent {
    pub name: String,
    pub payload: Value,
}

impl RuntimeEvent {
    pub fn new(name: impl Into<String>, payload: Value) -> Self {
        Self {
            name: name.into(),
            payload,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSinkError {
    message: String,
}

impl EventSinkError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for EventSinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for EventSinkError {}

/// Host-provided destination for runtime events.
///
/// Implementations must not mutate conversation state. Durable state remains
/// owned by the runtime; transports receive projections only.
pub trait EventSink: Send + Sync + 'static {
    fn emit(&self, event: RuntimeEvent) -> Result<(), EventSinkError>;
}

/// Cloneable event producer used throughout the runtime.
#[derive(Clone)]
pub struct RuntimeEventEmitter {
    sink: Arc<dyn EventSink>,
}

impl RuntimeEventEmitter {
    pub fn new(sink: Arc<dyn EventSink>) -> Self {
        Self { sink }
    }

    pub fn emit<T: Serialize>(&self, name: &str, payload: T) -> Result<(), EventSinkError> {
        let payload = serde_json::to_value(payload)
            .map_err(|error| EventSinkError::new(format!("failed to serialize {name}: {error}")))?;
        #[cfg(debug_assertions)]
        validate_public_event(name, &payload)?;
        self.sink.emit(RuntimeEvent::new(name, payload))
    }
}

/// Debug/test producers are checked against the same public envelopes used by
/// generated clients. Release streaming avoids cloning and decoding each chunk.
#[cfg(debug_assertions)]
fn validate_public_event(name: &str, payload: &Value) -> Result<(), EventSinkError> {
    type WireEvent =
        openagent_protocol::OpenAgentWireEvent<Value, Value, Value, Value, Value, Value, Value>;
    let wire_name = match name {
        "chat-input-consumed" => "chat.input_consumed",
        "chat-input-queue-changed" => "chat.input_queue_changed",
        "agent-plugin-install-progress" => "plugin.install_progress",
        "chat-run-started" => "chat.run_started",
        "chat-response-started" => "chat.response_started",
        "chat-model-usage" => "chat.model_usage",
        "chat-memory-retrieval" => "chat.memory_retrieval",
        "chat-chunk" => "chat.chunk",
        "chat-thinking-chunk" => "chat.thinking_chunk",
        "chat-tool-call" => "chat.tool_call",
        "chat-tool-result" => "chat.tool_result",
        "chat-file-change" => "chat.file_change",
        "chat-checkpoint" => "chat.checkpoint",
        "chat-retry" => "chat.retry",
        "context-compaction-progress" => "chat.compaction_progress",
        "chat-done" => "chat.done",
        "chat-follow-up-suggestions" => "chat.follow_up_suggestions",
        "new-conversation-suggestions-updated" => "conversation.new_suggestions",
        "chat-interrupted" => "chat.interrupted",
        "chat-cancelled" => "chat.cancelled",
        _ => return Ok(()),
    };
    serde_json::from_value::<WireEvent>(serde_json::json!({"name": wire_name, "payload": payload}))
        .map(|_| ())
        .map_err(|error| EventSinkError::new(format!("invalid public event {name}: {error}")))
}

/// In-process event transport for embedders and transport adapters.
///
/// A lagging receiver can lose transient projections, but it never affects the
/// canonical conversation snapshot or checkpoints. Consumers that reconnect
/// recover from durable state before resuming live events.
#[derive(Clone)]
pub struct RuntimeEventBus {
    sender: broadcast::Sender<RuntimeEvent>,
}

pub type RuntimeEventReceiver = broadcast::Receiver<RuntimeEvent>;

impl RuntimeEventBus {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "runtime event capacity must be positive");
        let (sender, _) = broadcast::channel(capacity);
        Self { sender }
    }

    pub fn emitter(&self) -> RuntimeEventEmitter {
        RuntimeEventEmitter::new(Arc::new(self.clone()))
    }

    pub fn subscribe(&self) -> RuntimeEventReceiver {
        self.sender.subscribe()
    }
}

impl Default for RuntimeEventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl EventSink for RuntimeEventBus {
    fn emit(&self, event: RuntimeEvent) -> Result<(), EventSinkError> {
        // Having no live subscriber is valid for an embedded runtime. Durable
        // state remains available when a client later attaches and restores.
        let _ = self.sender.send(event);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn broadcasts_structured_events_without_transport_knowledge() {
        let bus = RuntimeEventBus::new(8);
        let mut first = bus.subscribe();
        let mut second = bus.subscribe();

        bus.emitter()
            .emit(
                "chat-chunk",
                json!({ "conv_id": "conversation-1", "text": "hello" }),
            )
            .unwrap();

        let expected = RuntimeEvent::new(
            "chat-chunk",
            json!({ "conv_id": "conversation-1", "text": "hello" }),
        );
        assert_eq!(first.recv().await.unwrap(), expected);
        assert_eq!(second.recv().await.unwrap(), expected);
    }

    #[test]
    fn emitting_without_a_subscriber_is_not_a_runtime_failure() {
        let bus = RuntimeEventBus::new(1);
        bus.emitter()
            .emit("chat-done", json!({ "conv_id": "conversation-1" }))
            .unwrap();
    }

    #[test]
    #[cfg(debug_assertions)]
    fn rejects_producer_drift_in_public_fields_and_stages() {
        let emitter = RuntimeEventBus::new(1).emitter();
        assert!(emitter
            .emit("chat-chunk", json!({"text": "missing identity"}))
            .is_err());
        assert!(emitter
            .emit(
                "chat-memory-retrieval",
                json!({"conv_id": "one", "stage": "invented"})
            )
            .is_err());
        // Package-owned extension events retain their own schemas.
        emitter
            .emit("package-custom-event", json!({"extension": true}))
            .unwrap();
    }
}
