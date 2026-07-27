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
        self.sink.emit(RuntimeEvent::new(name, payload))
    }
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
}
