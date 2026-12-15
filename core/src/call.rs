//! What every adapter call receives besides its arguments: a cancellation token and a sink for
//! progress.
//!
//! A call ends in one of three ways: the adapter returns, its deadline passes, or the run is
//! cancelled. In the last two cases the engine closes the call (specification section 10.7):
//! it cancels the [`CancelToken`], closes the [`DeltaSink`] and stops polling the adapter's
//! future. Whatever the adapter still produces is *late* and is discarded.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::watch;

/// A cancellation flag that can be awaited.
///
/// A token made with [`child`](CancelToken::child) is also cancelled when its parent is: the
/// engine hands every call a child of its run's token, so cancelling the run reaches each call
/// at once, while a call closed by its deadline is cancelled alone. A model or tool call whose
/// token is cancelled has one second (real time) to wind down before its task is aborted;
/// whatever it returns is discarded.
#[derive(Clone)]
pub struct CancelToken {
    sender: Arc<watch::Sender<bool>>,
    parent: Option<Arc<CancelToken>>,
}

impl CancelToken {
    /// A token that is not cancelled.
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self {
            sender: Arc::new(sender),
            parent: None,
        }
    }

    /// A new token that is cancelled when this one is, and can also be cancelled on its own.
    pub fn child(&self) -> Self {
        let (sender, _) = watch::channel(false);
        Self {
            sender: Arc::new(sender),
            parent: Some(Arc::new(self.clone())),
        }
    }

    /// Cancel. Idempotent. A parent is not affected.
    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    /// Whether this token or one of its ancestors was cancelled.
    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.is_cancelled())
    }

    /// Completes when the token is cancelled.
    pub async fn cancelled(&self) {
        let own = async {
            let mut receiver = self.sender.subscribe();
            if receiver.wait_for(|cancelled| *cancelled).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        match &self.parent {
            None => own.await,
            Some(parent) => {
                let parent = Box::pin(parent.cancelled());
                tokio::select! {
                    _ = own => {}
                    _ = parent => {}
                }
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

type DeltaFn = dyn Fn(Value) + Send + Sync;

/// Where an adapter sends stream items while it runs.
///
/// Deltas are progress for the host only: the engine turns them into ephemeral events
/// (`model.delta`, `tool.progress`), may merge or drop them for slow consumers, and never gives
/// them to the controller. Once the call is closed the sink discards everything.
#[derive(Clone)]
pub struct DeltaSink {
    target: Option<Arc<DeltaFn>>,
    open: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
    token: Option<CancelToken>,
}

impl DeltaSink {
    /// A sink that hands every delta to `target` until it is closed.
    pub fn new(target: impl Fn(Value) + Send + Sync + 'static) -> Self {
        Self {
            target: Some(Arc::new(target)),
            open: Arc::new(AtomicBool::new(true)),
            sent: Arc::new(AtomicU64::new(0)),
            token: None,
        }
    }

    /// The same sink, also closed once `token` is cancelled: a call closed by cancellation
    /// discards its deltas from that moment on.
    #[must_use]
    pub fn closed_by(mut self, token: CancelToken) -> Self {
        self.token = Some(token);
        self
    }

    /// A sink that discards everything.
    pub fn discard() -> Self {
        Self {
            target: None,
            open: Arc::new(AtomicBool::new(true)),
            sent: Arc::new(AtomicU64::new(0)),
            token: None,
        }
    }

    /// Send one delta. Returns false when the call was closed and the delta was discarded.
    pub fn send(&self, delta: Value) -> bool {
        if !self.is_open() {
            return false;
        }
        self.sent.fetch_add(1, Ordering::Relaxed);
        if let Some(target) = &self.target {
            target(delta);
        }
        true
    }

    /// Close the sink: later deltas are late and are discarded.
    pub fn close(&self) {
        self.open.store(false, Ordering::Release);
    }

    /// Whether the sink still accepts deltas.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
            && !self.token.as_ref().is_some_and(CancelToken::is_cancelled)
    }

    /// How many deltas were accepted.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for DeltaSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeltaSink")
            .field("open", &self.is_open())
            .field("sent", &self.sent())
            .finish()
    }
}

/// The progress sink of a tool call. Tools send `tool.progress` deltas through it.
pub type ProgressSink = DeltaSink;

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_child_token_follows_its_parent() {
        let parent = super::CancelToken::new();
        let child = parent.child();
        child.cancel();
        assert!(
            child.is_cancelled() && !parent.is_cancelled(),
            "a child does not cancel its parent"
        );
        let other = parent.child();
        parent.cancel();
        assert!(other.is_cancelled());
        other.cancelled().await;
    }

    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn cancel_tokens_wake_waiters() {
        let token = CancelToken::new();
        let waiter = tokio::spawn({
            let token = token.clone();
            async move { token.cancelled().await }
        });
        assert!(!token.is_cancelled());
        token.cancel();
        waiter.await.unwrap();
        assert!(token.is_cancelled());
        token.cancelled().await;
    }

    #[test]
    fn a_closed_sink_discards() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = DeltaSink::new({
            let seen = seen.clone();
            move |delta| seen.lock().unwrap().push(delta)
        });
        assert!(sink.send(json!({"text": "a"})));
        sink.close();
        assert!(!sink.send(json!({"text": "b"})));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(sink.sent(), 1);
        assert!(DeltaSink::discard().send(json!(1)));
    }
}
