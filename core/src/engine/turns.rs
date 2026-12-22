//! Turns: at most one start or activation of a run at a time in an engine.
//!
//! Between the check that a run does not exist (or is not active) and the moment it is listed as
//! active, its extensions and its workspace are opened under its ID. Two such openings at once
//! would share them: a host that sends `start` again, because the first answer is slow, would have
//! the copy of the first attempt cleared and its workers stopped by the failure of the second. So
//! the second waits for the first, then finds the run and is told `run_exists`, or finds none,
//! because the first failed, and starts it. Between engines the claim of the run's identifier does
//! the same for `start` ([`WorkspaceProvider::claim`](crate::workspace::WorkspaceProvider::claim)),
//! and the lease for activations.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use reins_protocol::ident::RunId;

use super::lock;

/// The turns of the runs being opened.
#[derive(Default)]
pub(super) struct Turns {
    runs: Mutex<HashMap<RunId, Arc<tokio::sync::Mutex<()>>>>,
}

/// The turn of one run, given to the next one waiting when dropped.
pub(super) struct Turn<'a> {
    turns: &'a Turns,
    run: RunId,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Turns {
    /// Wait for the turn of `run`.
    pub(super) async fn take(&self, run: &RunId) -> Turn<'_> {
        let turn = lock(&self.runs).entry(run.clone()).or_default().clone();
        // Made first, so that a wait that is given up forgets the run as well.
        let mut taken = Turn {
            turns: self,
            run: run.clone(),
            held: None,
        };
        taken.held = Some(turn.lock_owned().await);
        taken
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        drop(self.held.take());
        let mut runs = lock(&self.turns.runs);
        // Only the map knows it: nobody holds it or waits for it, and nobody can start to while
        // the map is locked.
        if runs
            .get(&self.run)
            .is_some_and(|turn| Arc::strong_count(turn) == 1)
        {
            runs.remove(&self.run);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_holder_per_run_and_nothing_left() {
        let turns = Arc::new(Turns::default());
        let inside: Arc<[AtomicUsize; 2]> = Arc::default();
        let tasks: Vec<_> = (0..64)
            .map(|index| {
                let (turns, inside) = (turns.clone(), inside.clone());
                tokio::spawn(async move {
                    let run: RunId = format!("run_{}", index % 2).parse().unwrap();
                    let turn = turns.take(&run).await;
                    let count = &inside[index % 2];
                    assert_eq!(count.fetch_add(1, Ordering::SeqCst), 0);
                    tokio::time::sleep(Duration::from_micros(50)).await;
                    count.fetch_sub(1, Ordering::SeqCst);
                    drop(turn);
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert!(lock(&turns.runs).is_empty());

        // A wait that is given up leaves nothing either, and does not take the turn along.
        let run: RunId = "run_0".parse().unwrap();
        let held = turns.take(&run).await;
        let waiting = tokio::time::timeout(Duration::from_millis(5), turns.take(&run)).await;
        assert!(waiting.is_err());
        // Another run's turn is free meanwhile.
        drop(turns.take(&"run_1".parse().unwrap()).await);
        drop(held);
        assert!(lock(&turns.runs).is_empty());
    }
}
