use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::{watch, Mutex};

/// Cancellation and transport-disconnect state for one active Agent turn.
///
/// This state belongs to the runtime rather than any UI transport. A model
/// request wakes immediately when cancellation or a debug disconnect arrives,
/// even when the provider has not yielded another stream item.
pub struct ChatCancellation {
    cancelled: AtomicBool,
    cancellation_generation: AtomicU64,
    sender: watch::Sender<bool>,
    pause_control: AtomicBool,
    pause_sender: watch::Sender<bool>,
    memory_retrieval_skipped: AtomicBool,
    memory_retrieval_sender: watch::Sender<bool>,
    queued_message_pending: AtomicBool,
    queued_messages: Mutex<VecDeque<String>>,
    disconnect_generation: AtomicU64,
    disconnect_sender: watch::Sender<u64>,
    active_model_requests: AtomicUsize,
    run_id: std::sync::RwLock<Option<String>>,
    /// Serializes durable steering acceptance with the final safe boundary.
    pub(crate) input_gate: Mutex<bool>,
}

pub struct ActiveModelRequestGuard {
    cancellation: Arc<ChatCancellation>,
}

impl Drop for ActiveModelRequestGuard {
    fn drop(&mut self) {
        self.cancellation
            .active_model_requests
            .fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for ChatCancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatCancellation {
    pub fn set_run_id(&self, id: Option<String>) {
        *self
            .run_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id;
    }

    pub fn run_id(&self) -> Option<String> {
        self.run_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        let (pause_sender, _) = watch::channel(false);
        let (memory_retrieval_sender, _) = watch::channel(false);
        let (disconnect_sender, _) = watch::channel(0);
        Self {
            cancelled: AtomicBool::new(false),
            cancellation_generation: AtomicU64::new(0),
            sender,
            pause_control: AtomicBool::new(false),
            pause_sender,
            memory_retrieval_skipped: AtomicBool::new(false),
            memory_retrieval_sender,
            queued_message_pending: AtomicBool::new(false),
            queued_messages: Mutex::new(VecDeque::new()),
            disconnect_generation: AtomicU64::new(0),
            disconnect_sender,
            active_model_requests: AtomicUsize::new(0),
            run_id: std::sync::RwLock::new(None),
            input_gate: Mutex::new(true),
        }
    }

    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
        self.sender.send_replace(false);
        self.resume_stream();
        self.memory_retrieval_skipped.store(false, Ordering::SeqCst);
        self.memory_retrieval_sender.send_replace(false);
    }

    pub fn cancel(&self) {
        self.cancellation_generation.fetch_add(1, Ordering::SeqCst);
        self.resume_stream();
        self.cancelled.store(true, Ordering::SeqCst);
        self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// A pending one-shot wake must stay cancelled across a later user turn's
    /// reset, even when its watch receiver only observes the latest value.
    pub(crate) fn cancellation_generation(&self) -> u64 {
        self.cancellation_generation.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.sender.subscribe()
    }

    pub fn pause_stream(&self) {
        self.pause_control.store(true, Ordering::SeqCst);
        self.pause_sender.send_replace(true);
    }

    pub fn resume_stream(&self) {
        self.pause_control.store(false, Ordering::SeqCst);
        self.pause_sender.send_replace(false);
    }

    pub fn is_stream_paused(&self) -> bool {
        self.pause_control.load(Ordering::SeqCst)
    }

    pub fn subscribe_stream_pause(&self) -> watch::Receiver<bool> {
        self.pause_sender.subscribe()
    }

    pub fn skip_memory_retrieval(&self) {
        self.memory_retrieval_skipped.store(true, Ordering::SeqCst);
        self.memory_retrieval_sender.send_replace(true);
    }

    pub fn is_memory_retrieval_skipped(&self) -> bool {
        self.memory_retrieval_skipped.load(Ordering::SeqCst)
    }

    pub fn subscribe_memory_retrieval_skip(&self) -> watch::Receiver<bool> {
        self.memory_retrieval_sender.subscribe()
    }

    pub fn set_queued_message_pending(&self, pending: bool) {
        self.queued_message_pending.store(pending, Ordering::SeqCst);
    }

    pub fn has_queued_message_pending(&self) -> bool {
        self.queued_message_pending.load(Ordering::SeqCst)
    }

    pub async fn enqueue_user_message(&self, message: String) -> bool {
        let mut queue = self.queued_messages.lock().await;
        if self.is_cancelled() {
            return false;
        }
        queue.push_back(message);
        self.set_queued_message_pending(true);
        true
    }

    pub async fn clear_queued_user_messages(&self) {
        let mut queue = self.queued_messages.lock().await;
        queue.clear();
        self.set_queued_message_pending(false);
    }

    pub async fn take_user_message(&self) -> Option<String> {
        let mut queue = self.queued_messages.lock().await;
        let message = queue.pop_front();
        let empty = queue.is_empty();
        drop(queue);
        if empty {
            self.set_queued_message_pending(false);
        }
        message
    }

    pub async fn take_user_messages(&self) -> Vec<String> {
        let mut queue = self.queued_messages.lock().await;
        let messages = queue.drain(..).collect::<Vec<_>>();
        drop(queue);
        self.set_queued_message_pending(false);
        messages
    }

    pub async fn take_queued_user_message(&self, expected: &str) -> Option<String> {
        let mut queue = self.queued_messages.lock().await;
        let index = queue.iter().position(|message| message == expected)?;
        let message = queue.remove(index);
        self.set_queued_message_pending(!queue.is_empty());
        message
    }

    pub async fn has_queued_user_messages(&self) -> bool {
        !self.queued_messages.lock().await.is_empty()
    }

    pub fn begin_model_request(self: &Arc<Self>) -> ActiveModelRequestGuard {
        self.active_model_requests.fetch_add(1, Ordering::SeqCst);
        ActiveModelRequestGuard {
            cancellation: self.clone(),
        }
    }

    pub fn is_model_request_active(&self) -> bool {
        self.active_model_requests.load(Ordering::SeqCst) > 0
    }

    pub fn disconnect_model_request(&self) {
        let generation = self
            .disconnect_generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        self.disconnect_sender.send_replace(generation);
    }

    pub fn subscribe_disconnect(&self) -> watch::Receiver<u64> {
        self.disconnect_sender.subscribe()
    }
}

/// Register a child conversation before its run starts. Holding the shared
/// map lock while inspecting the parent closes the race with recursive parent
/// cancellation: either the parent cancellation sees the child, or the child
/// inherits the parent's already-cancelled state.
pub(crate) async fn register_child_cancellation(
    cancel_flags: &Arc<Mutex<HashMap<String, Arc<ChatCancellation>>>>,
    parent_conv_id: Option<&str>,
    child_conv_id: &str,
) -> Arc<ChatCancellation> {
    let cancellation = Arc::new(ChatCancellation::new());
    let mut flags = cancel_flags.lock().await;
    if parent_conv_id
        .and_then(|parent_id| flags.get(parent_id))
        .is_some_and(|parent| parent.is_cancelled())
    {
        cancellation.cancel();
    }
    flags.insert(child_conv_id.to_string(), cancellation.clone());
    cancellation
}

#[cfg(test)]
mod tests {
    use super::{register_child_cancellation, ChatCancellation};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn child_cancellation_inherits_an_already_cancelled_parent() {
        let parent = Arc::new(ChatCancellation::new());
        parent.cancel();
        let flags = Arc::new(Mutex::new(HashMap::from([("parent".to_string(), parent)])));

        let child = register_child_cancellation(&flags, Some("parent"), "child").await;

        assert!(child.is_cancelled());
        assert!(Arc::ptr_eq(
            &child,
            flags.lock().await.get("child").expect("registered child")
        ));
    }

    #[tokio::test]
    async fn child_cancellation_remains_active_when_parent_is_active() {
        let flags = Arc::new(Mutex::new(HashMap::from([(
            "parent".to_string(),
            Arc::new(ChatCancellation::new()),
        )])));

        let child = register_child_cancellation(&flags, Some("parent"), "child").await;

        assert!(!child.is_cancelled());
    }

    #[tokio::test]
    async fn debug_disconnect_wakes_model_request_without_cancelling_chat() {
        let cancellation = Arc::new(ChatCancellation::new());
        let mut disconnect_rx = cancellation.subscribe_disconnect();

        assert!(!cancellation.is_model_request_active());
        let guard = cancellation.begin_model_request();
        assert!(cancellation.is_model_request_active());

        cancellation.disconnect_model_request();
        disconnect_rx.changed().await.unwrap();
        assert_eq!(*disconnect_rx.borrow(), 1);
        assert!(!cancellation.is_cancelled());

        drop(guard);
        assert!(!cancellation.is_model_request_active());
    }

    #[test]
    fn reset_preserves_frontend_queue_state_for_the_next_turn() {
        let cancellation = ChatCancellation::new();
        cancellation.set_queued_message_pending(true);
        cancellation.cancel();

        cancellation.reset();

        assert!(!cancellation.is_cancelled());
        assert!(cancellation.has_queued_message_pending());
    }

    #[tokio::test]
    async fn queued_user_messages_are_fifo_and_clear_pending_after_drain() {
        let cancellation = ChatCancellation::new();
        cancellation.enqueue_user_message("first".into()).await;
        cancellation.enqueue_user_message("second".into()).await;

        assert_eq!(
            cancellation.take_user_message().await.as_deref(),
            Some("first")
        );
        assert!(cancellation.has_queued_message_pending());
        assert_eq!(
            cancellation.take_user_message().await.as_deref(),
            Some("second")
        );
        assert!(!cancellation.has_queued_message_pending());
    }

    #[tokio::test]
    async fn queued_user_message_handoff_preserves_other_messages() {
        let cancellation = ChatCancellation::new();
        cancellation.enqueue_user_message("first".into()).await;
        cancellation.enqueue_user_message("second".into()).await;

        assert_eq!(
            cancellation
                .take_queued_user_message("second")
                .await
                .as_deref(),
            Some("second")
        );
        assert!(cancellation.has_queued_message_pending());
        assert_eq!(
            cancellation.take_user_message().await.as_deref(),
            Some("first")
        );
        assert!(!cancellation.has_queued_message_pending());
    }

    #[tokio::test]
    async fn draining_user_messages_returns_all_pending_messages_in_order() {
        let cancellation = ChatCancellation::new();
        cancellation.enqueue_user_message("first".into()).await;
        cancellation.enqueue_user_message("second".into()).await;

        assert_eq!(
            cancellation.take_user_messages().await,
            vec!["first".to_string(), "second".to_string()]
        );
        assert!(!cancellation.has_queued_message_pending());
    }

    #[tokio::test]
    async fn cancelled_cancellation_rejects_queued_user_messages() {
        let cancellation = ChatCancellation::new();
        cancellation.cancel();

        assert!(!cancellation.enqueue_user_message("dropped".into()).await);
        assert!(!cancellation.has_queued_user_messages().await);
    }

    #[tokio::test]
    async fn memory_retrieval_can_be_skipped_without_cancelling_the_turn() {
        let cancellation = ChatCancellation::new();
        let mut skip_rx = cancellation.subscribe_memory_retrieval_skip();

        cancellation.skip_memory_retrieval();
        skip_rx.wait_for(|skipped| *skipped).await.unwrap();

        assert!(cancellation.is_memory_retrieval_skipped());
        assert!(!cancellation.is_cancelled());

        cancellation.reset();
        assert!(!cancellation.is_memory_retrieval_skipped());
    }

    #[tokio::test]
    async fn stream_pause_wakes_on_resume() {
        let cancellation = ChatCancellation::new();
        let mut pause_rx = cancellation.subscribe_stream_pause();

        cancellation.pause_stream();
        pause_rx.wait_for(|paused| *paused).await.unwrap();
        assert!(cancellation.is_stream_paused());

        cancellation.resume_stream();
        pause_rx.wait_for(|paused| !*paused).await.unwrap();
        assert!(!cancellation.is_stream_paused());
    }

    #[test]
    fn cancellation_releases_a_paused_stream() {
        let cancellation = ChatCancellation::new();
        cancellation.pause_stream();

        cancellation.cancel();

        assert!(cancellation.is_cancelled());
        assert!(!cancellation.is_stream_paused());
    }
}
