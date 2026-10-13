//! Connection ownership outlives registry publication, but never revocation.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Readiness {
    Connecting,
    Ready,
    Closed,
}

#[derive(Clone)]
pub(super) struct ConnectionLease(Arc<ConnectionLifetime>);

struct ConnectionLifetime {
    revoked: AtomicBool,
    shutdown: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    cleanup: StdioCleanup,
    readiness: tokio::sync::watch::Receiver<Readiness>,
}

impl ConnectionLease {
    pub(super) fn new(
        shutdown: oneshot::Sender<()>,
        cleanup: StdioCleanup,
    ) -> (Self, tokio::sync::watch::Sender<Readiness>) {
        let (ready_tx, readiness) = tokio::sync::watch::channel(Readiness::Connecting);
        (
            Self(Arc::new(ConnectionLifetime {
                revoked: AtomicBool::new(false),
                shutdown: std::sync::Mutex::new(Some(shutdown)),
                task: Mutex::new(None),
                cleanup,
                readiness,
            })),
            ready_tx,
        )
    }

    pub(super) fn active(&self) -> bool {
        !self.0.revoked.load(Ordering::Acquire)
    }

    pub(super) fn closed(&self) -> bool {
        !self.active() || *self.0.readiness.borrow() == Readiness::Closed
    }

    pub(super) fn available(&self) -> bool {
        self.active() && *self.0.readiness.borrow() == Readiness::Ready
    }

    pub(super) fn attach(&self, task: tokio::task::JoinHandle<()>) {
        *self
            .0
            .task
            .try_lock()
            .expect("new MCP task lock is uncontended") = Some(task);
    }

    pub(super) async fn ready(&self) -> Result<(), String> {
        if !self.active() {
            return Err("MCP connection was revoked".into());
        }
        let mut readiness = self.0.readiness.clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if !self.active() {
                    return Err("MCP connection was revoked".into());
                }
                match *readiness.borrow_and_update() {
                    Readiness::Ready => return Ok(()),
                    Readiness::Closed => return Err("MCP connection is unavailable".into()),
                    Readiness::Connecting => {}
                }
                readiness
                    .changed()
                    .await
                    .map_err(|_| "MCP connection is unavailable".to_string())?;
            }
        })
        .await
        .map_err(|_| "MCP connection initialization timed out".to_string())?
    }

    pub(super) fn revoke(&self) {
        self.0.revoked.store(true, Ordering::Release);
        if let Some(shutdown) = self
            .0
            .shutdown
            .lock()
            .expect("MCP shutdown lock poisoned")
            .take()
        {
            let _ = shutdown.send(());
        }
    }

    pub(super) async fn shutdown(&self) -> Result<(), String> {
        self.revoke();
        self.disconnect().await
    }

    pub(super) async fn disconnect(&self) -> Result<(), String> {
        if let Some(shutdown) = self
            .0
            .shutdown
            .lock()
            .expect("MCP shutdown lock poisoned")
            .take()
        {
            let _ = shutdown.send(());
        }
        let task = self.0.task.lock().await.take();
        reap(task, self.0.cleanup.clone()).await
    }

    pub(super) fn downgrade(&self, server_id: String) -> RetiredConnection {
        RetiredConnection {
            server_id,
            lifetime: Arc::downgrade(&self.0),
        }
    }

    #[cfg(test)]
    pub(super) fn observe(&self) -> tokio::sync::watch::Receiver<Readiness> {
        self.0.readiness.clone()
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        let (_ready_tx, readiness) = tokio::sync::watch::channel(Readiness::Ready);
        Self(Arc::new(ConnectionLifetime {
            revoked: AtomicBool::new(false),
            shutdown: std::sync::Mutex::new(None),
            task: Mutex::new(None),
            cleanup: StdioCleanup::default(),
            readiness,
        }))
    }
}

impl Drop for ConnectionLifetime {
    fn drop(&mut self) {
        if let Some(shutdown) = self
            .shutdown
            .get_mut()
            .expect("MCP shutdown lock poisoned")
            .take()
        {
            let _ = shutdown.send(());
        }
        let task = self.task.get_mut().take();
        let cleanup = self.cleanup.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(reap(task, cleanup));
        } else if let Some(task) = task {
            task.abort();
        }
    }
}

async fn reap(
    task: Option<tokio::task::JoinHandle<()>>,
    cleanup: StdioCleanup,
) -> Result<(), String> {
    if let Some(mut task) = task {
        if tokio::time::timeout(Duration::from_secs(10), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
    cleanup.wait().await
}

/// Weak ownership lets package mutation revoke and reap every old generation.
/// This registry never extends a retired process's lifetime.
pub(crate) struct RetiredConnection {
    pub(crate) server_id: String,
    lifetime: std::sync::Weak<ConnectionLifetime>,
}

impl RetiredConnection {
    pub(crate) fn alive(&self) -> bool {
        self.lifetime.strong_count() > 0
    }
    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        match self.lifetime.upgrade() {
            Some(lifetime) => ConnectionLease(lifetime).shutdown().await,
            None => Ok(()),
        }
    }
}

// Sending Closed on every exit also covers cancelled/aborted handshakes.
pub(super) struct ReadinessGuard(pub(super) tokio::sync::watch::Sender<Readiness>);
impl Drop for ReadinessGuard {
    fn drop(&mut self) {
        self.0.send_replace(Readiness::Closed);
    }
}
