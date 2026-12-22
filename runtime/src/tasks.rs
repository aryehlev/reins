//! Tasks that go on when the future that started them is dropped, and end with the runtime.

use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// The tasks of one kind that are at work. Whoever started one may be gone (the client of a
/// host operation, for instance), so they are kept here for the shutdown to end them.
#[derive(Default)]
pub(crate) struct Tasks(Mutex<JoinSet<()>>);

impl Tasks {
    fn lock(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start `task`, and forget the tasks that ended.
    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.lock();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
    }

    /// Start `work` as a task of its own, which goes on when the receiver of what it returns is
    /// dropped. The receiver gets an error when the task panicked or was ended.
    pub(crate) fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> oneshot::Receiver<T> {
        let (sender, outcome) = oneshot::channel();
        self.spawn(async move {
            let _ = sender.send(work.await);
        });
        outcome
    }

    /// Abort the tasks without waiting for them.
    pub(crate) fn abort(&self) {
        self.lock().abort_all();
    }

    /// Give the tasks until `deadline` to finish, then abort those that are left, and wait until
    /// the last one is gone. Nothing may start a task here any more.
    pub(crate) async fn end(&self, deadline: Instant) {
        let mut tasks = std::mem::take(&mut *self.lock());
        end(&mut tasks, deadline).await;
    }
}

/// [`Tasks::end`] for the tasks of a set.
pub(crate) async fn end(tasks: &mut JoinSet<()>, deadline: Instant) {
    let finished = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout_at(deadline, finished).await.is_err() {
        tasks.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn tasks_that_ended_are_forgotten() {
        let tasks = Tasks::default();
        for number in 0..100 {
            assert_eq!(tasks.run(async move { number }).await, Ok(number));
        }
        assert_eq!(
            tasks.lock().len(),
            1,
            "the last one, until the next is started"
        );
    }

    #[tokio::test]
    async fn a_task_goes_on_without_its_waiter_until_the_deadline() {
        let tasks = Tasks::default();
        let (go, gone) = oneshot::channel::<()>();
        let (sender, outcome) = oneshot::channel();
        drop(tasks.run(async move {
            let _ = gone.await;
            let _ = sender.send(1);
        }));
        let stuck = tasks.run(std::future::pending::<()>());
        go.send(()).unwrap();
        tasks.end(Instant::now() + Duration::from_millis(100)).await;
        assert_eq!(outcome.await, Ok(1));
        assert!(stuck.await.is_err());
    }

    #[tokio::test]
    async fn a_task_that_panics_has_no_outcome() {
        let tasks = Tasks::default();
        let outcome: oneshot::Receiver<()> = tasks.run(async { panic!("a test panic") });
        assert!(outcome.await.is_err());
    }
}
