//! Containment of panics.
//!
//! A panic must never leave a run `running` with nothing executing it. Extensions (controllers,
//! tools, model providers, host policies, context builders) run on tasks of their own (see
//! `driver::isolated`); everything else the driver does, which includes calls into workspaces, the
//! store and observers, runs under [`CatchUnwind`], and the driver fails the run with `internal`
//! when a step panics.

use std::any::Any;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::task::{Context, Poll};

/// The message of a panic payload.
pub(crate) fn panic_message(payload: Box<dyn Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".to_owned())
}

/// Run `f` and swallow a panic in it: for observers and taps, which must not stop a run. The
/// event they were given is durable whatever they do.
pub(crate) fn contained(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

/// A future that turns a panic while polling the inner future into `Err(message)`.
///
/// The inner future is dropped as soon as it panics, so whatever it held across an `.await` (the
/// lock of a run, for instance) is released before the caller goes on.
pub(crate) struct CatchUnwind<F: Future> {
    inner: Option<Pin<Box<F>>>,
}

impl<F: Future> CatchUnwind<F> {
    pub(crate) fn new(future: F) -> Self {
        Self {
            inner: Some(Box::pin(future)),
        }
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, String>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(Err("the future was polled after it completed".to_owned()));
        };
        match catch_unwind(AssertUnwindSafe(|| inner.as_mut().poll(context))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(value)) => {
                self.inner = None;
                Poll::Ready(Ok(value))
            }
            Err(payload) => {
                self.inner = None;
                Poll::Ready(Err(panic_message(payload)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_becomes_an_error_and_releases_what_the_future_held() {
        let lock = std::sync::Arc::new(tokio::sync::Mutex::new(0));
        let held = lock.clone();
        let outcome = CatchUnwind::new(async move {
            let _guard = held.lock().await;
            tokio::task::yield_now().await;
            if *_guard == 0 {
                panic!("boom");
            }
            1
        })
        .await;
        assert_eq!(outcome, Err("boom".to_owned()));
        assert!(
            lock.try_lock().is_ok(),
            "the guard was dropped with the future"
        );
        assert_eq!(CatchUnwind::new(async { 7 }).await, Ok(7));
        contained(|| panic!("ignored"));
    }
}
