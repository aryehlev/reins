//! Observers served by the host or a worker (protocol section 7.9, revision 1.4).
//!
//! The engine hands every committed event of a run, redacted, to the run's observers, and it
//! does so synchronously ([`Observer::observe`]). A [`RemoteObserver`] only puts the event in a
//! bounded queue there; a task of its own per (observer, run) takes batches from the queue and
//! sends each as an `invoke` of `observer:<name>`, one at a time:
//!
//! * a batch holds at most `observers.batch_events` events and `observers.batch_bytes` bytes of
//!   them (an event larger than that alone travels in a batch of its own);
//! * the queue holds at most `observers.queue_events` events and `observers.queue_bytes` bytes;
//!   when it is full the oldest events are dropped, and the next batch counts them in
//!   `dropped`. A batch that was sent but not answered (the deadline `observers.deadline_ms`
//!   passed, the connection ended, a lease expired) is counted the same way: it is never sent
//!   again, so delivery is at most once;
//! * the reply's value is ignored; an error reply is logged, with its code only.
//!
//! When the run is no longer active here the queue is still delivered for at most
//! `observers.flush_ms`, then whatever is left is discarded. An observer the host withdrew
//! (section 8.15) receives nothing more. Nothing an observer does reaches the run: no store
//! write, no error, and a slow observer only loses events.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use reins_core::observer::Observer;
use reins_protocol::adapter::InvokeRequest;
use reins_protocol::common::{AdapterCapability, AdapterKind};
use reins_protocol::events::Event;
use reins_protocol::ident::{Name, RunId};
use serde_json::{Map, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::log::Log;
use crate::remote::{extension_base, Channel, Presence, Request, Resend};
use crate::settings::ObserverSettings;

/// An observer served on another connection, for one run.
pub(crate) struct RemoteObserver {
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

struct Shared {
    name: Name,
    run: RunId,
    channel: Arc<dyn Channel>,
    settings: ObserverSettings,
    provided: Option<Presence>,
    log: Log,
    queue: Mutex<Queue>,
    notify: Notify,
}

#[derive(Default)]
struct Queue {
    /// The events waiting, each with its size, oldest first.
    events: VecDeque<(Value, u64)>,
    /// The bytes of `events`.
    bytes: u64,
    /// Events lost since the last batch was sent.
    dropped: u64,
    /// The run is no longer active here: deliver until this instant, then stop.
    flush_until: Option<Instant>,
    /// Nothing more is delivered.
    stopped: bool,
    /// The most events the queue ever held (for tests).
    most: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The next batch and the events dropped before it; `None` when the task should stop.
    async fn next(&self) -> Option<(Vec<Value>, u64)> {
        loop {
            {
                let mut queue = self.lock();
                if queue.stopped {
                    return None;
                }
                if !queue.events.is_empty() {
                    return Some(self.batch(&mut queue));
                }
                if queue.flush_until.is_some() {
                    queue.stopped = true;
                    return None;
                }
            }
            self.notify.notified().await;
        }
    }

    /// Take a batch from the front of `queue`.
    fn batch(&self, queue: &mut Queue) -> (Vec<Value>, u64) {
        let most_events = usize::try_from(self.settings.batch_events).unwrap_or(usize::MAX);
        let mut events = Vec::new();
        let mut bytes = 0u64;
        while let Some((_, size)) = queue.events.front() {
            if events.len() >= most_events
                || (!events.is_empty() && bytes + size > self.settings.batch_bytes)
            {
                break;
            }
            let (event, size) = queue.events.pop_front().expect("it was just seen");
            queue.bytes -= size;
            bytes += size;
            events.push(event);
        }
        (events, std::mem::take(&mut queue.dropped))
    }

    /// Send one batch and wait for its reply, at most `observers.deadline_ms`.
    async fn send(&self, events: Vec<Value>, dropped: u64) {
        let count = events.len() as u64;
        let id = self.channel.extension_id(extension_base(
            format!("{}/observer/{}", self.run, serial()),
            "observer",
        ));
        let mut args = Map::new();
        args.insert("events".to_owned(), Value::Array(events));
        if dropped > 0 {
            args.insert("dropped".to_owned(), Value::from(dropped));
        }
        let Ok(call_id) = id.parse() else {
            self.lose(count);
            return;
        };
        let request = InvokeRequest::new(
            call_id,
            AdapterCapability::new(AdapterKind::Observer, self.name.clone()),
            self.run.clone(),
            args,
            self.settings.deadline_ms,
        );
        let Ok(message) = serde_json::to_value(&request) else {
            self.lose(count);
            return;
        };
        let call = self.channel.call(Request {
            id,
            decide: false,
            message,
            deltas: None,
            // Never sent again: an observer `invoke` is not leased again after an expiry, and
            // a lost batch is counted in `dropped` (section 7.9).
            resend: Resend::No,
            cancel: None,
            artifacts: None,
        });
        match tokio::time::timeout(Duration::from_millis(self.settings.deadline_ms), call).await {
            Ok(Ok(reply)) => {
                if let Some(code) = reply
                    .get("error")
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                {
                    self.log.say(format_args!(
                        "the observer {} of {} answered a batch of the run {} with the error {code}",
                        self.name,
                        self.channel.label(),
                        self.run
                    ));
                }
            }
            Ok(Err(error)) => {
                self.log.say(format_args!(
                    "a batch of the run {} for the observer {} of {} was lost: {}",
                    self.run,
                    self.name,
                    self.channel.label(),
                    error.code
                ));
                self.lose(count);
            }
            Err(_) => {
                self.log.say(format_args!(
                    "the observer {} of {} did not answer a batch of the run {} within {} ms",
                    self.name,
                    self.channel.label(),
                    self.run,
                    self.settings.deadline_ms
                ));
                self.lose(count);
            }
        }
    }

    /// `count` events were sent but not delivered for sure: the next batch counts them.
    fn lose(&self, count: u64) {
        let mut queue = self.lock();
        queue.dropped = queue.dropped.saturating_add(count);
    }

    /// Deliver nothing more, and forget what waits.
    fn stop(&self) {
        let mut queue = self.lock();
        queue.stopped = true;
        queue.events.clear();
        queue.bytes = 0;
        drop(queue);
        self.notify.notify_one();
    }
}

/// A unique part of the `id` of a batch.
fn serial() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SERIAL: AtomicU64 = AtomicU64::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

async fn deliver(shared: Arc<Shared>) {
    while let Some((events, dropped)) = shared.next().await {
        if !Presence::holds(shared.provided.as_ref()) {
            shared.stop();
            return;
        }
        shared.send(events, dropped).await;
    }
}

impl RemoteObserver {
    /// The observer `name` served on `channel`, for the run `run`, with its delivery task.
    /// `provided`: on the host connection, whether the host still provides it.
    pub(crate) fn start(
        channel: Arc<dyn Channel>,
        name: Name,
        run: RunId,
        settings: ObserverSettings,
        provided: Option<Presence>,
        log: Log,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            name,
            run,
            channel,
            settings,
            provided,
            log,
            queue: Mutex::new(Queue::default()),
            notify: Notify::new(),
        });
        let task = tokio::spawn(deliver(shared.clone()));
        Arc::new(Self {
            shared,
            task: Mutex::new(Some(task)),
        })
    }

    /// The run is no longer active here: deliver what waits for at most `observers.flush_ms`,
    /// then stop and discard the rest. Returns when the delivery task ended.
    #[cfg(test)]
    pub(crate) async fn finish(&self) {
        self.finish_until(Instant::now() + self.flush()).await;
    }

    /// `observers.flush_ms`.
    fn flush(&self) -> Duration {
        Duration::from_millis(self.shared.settings.flush_ms)
    }

    /// The run is no longer active here: deliver what waits until `until`, then stop and
    /// discard the rest. Returns when the delivery task ended, at `until` at the latest.
    async fn finish_until(&self, until: Instant) {
        {
            let mut queue = self.shared.lock();
            queue.flush_until = Some(until);
        }
        self.shared.notify.notify_one();
        let task = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut task) = task {
            if tokio::time::timeout_at(until, &mut task).await.is_err() {
                // Time is up: the batch in flight is dropped, which closes its request.
                task.abort();
                let _ = task.await;
            }
        }
        self.shared.stop();
    }

    /// The name it is served under.
    pub(crate) fn name(&self) -> &Name {
        &self.shared.name
    }

    /// Stop at once (the runtime is shutting down).
    pub(crate) fn abort(&self) {
        self.shared.stop();
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }

    /// The most events its queue ever held.
    #[cfg(test)]
    fn most_held(&self) -> usize {
        self.shared.lock().most
    }
}

/// The run is no longer active here: deliver what the queues of `observers` hold for at most
/// `observers.flush_ms` in all, then stop them. Every queue is given the same deadline, computed
/// once, so that the run's observers together never hold its end longer than one
/// `observers.flush_ms` (their delivery tasks run side by side meanwhile).
pub(crate) async fn finish_all(observers: &[Arc<RemoteObserver>]) {
    let Some(flush) = observers.iter().map(|observer| observer.flush()).max() else {
        return;
    };
    let until = Instant::now() + flush;
    for observer in observers {
        observer.finish_until(until).await;
    }
}

impl Observer for RemoteObserver {
    fn observe(&self, event: &Event) {
        let Ok(value) = serde_json::to_value(event) else {
            return;
        };
        let size = serde_json::to_vec(&value).map_or(u64::MAX, |bytes| bytes.len() as u64);
        let mut queue = self.shared.lock();
        if queue.stopped
            || queue
                .flush_until
                .is_some_and(|until| Instant::now() >= until)
        {
            return;
        }
        queue.events.push_back((value, size));
        queue.bytes = queue.bytes.saturating_add(size);
        let most_events = usize::try_from(self.shared.settings.queue_events).unwrap_or(usize::MAX);
        // The oldest go first when the queue is full.
        while queue.events.len() > most_events || queue.bytes > self.shared.settings.queue_bytes {
            let Some((_, size)) = queue.events.pop_front() else {
                break;
            };
            queue.bytes -= size;
            queue.dropped = queue.dropped.saturating_add(1);
        }
        queue.most = queue.most.max(queue.events.len());
        drop(queue);
        self.shared.notify.notify_one();
    }
}

impl Drop for RemoteObserver {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use reins_protocol::ident::EffectId;
    use reins_protocol::ErrorObject;
    use serde_json::json;
    use tokio::sync::Semaphore;

    fn event(run: &str, seq: u64) -> Event {
        serde_json::from_value(json!({
            "type": "run.started", "run": run, "seq": seq, "controller": "c"
        }))
        .unwrap()
    }

    /// A channel that records each batch and answers once a permit is given.
    struct Gate {
        batches: Mutex<Vec<Value>>,
        permits: Semaphore,
        reply: Value,
    }

    #[async_trait]
    impl Channel for Gate {
        fn label(&self) -> String {
            "the test host".to_owned()
        }

        fn invoke_id(&self, _run: &RunId, call: &str) -> String {
            call.to_owned()
        }

        fn policy_id(&self, effect: &EffectId) -> String {
            format!("{effect}/policy")
        }

        async fn call(&self, request: Request) -> Result<Value, ErrorObject> {
            self.batches
                .lock()
                .unwrap()
                .push(request.message["args"].clone());
            self.permits.acquire().await.unwrap().forget();
            let mut reply = self.reply.clone();
            reply["id"] = request.message["id"].clone();
            Ok(reply)
        }
    }

    fn settings() -> ObserverSettings {
        ObserverSettings {
            queue_events: 16,
            batch_events: 4,
            ..ObserverSettings::default()
        }
    }

    fn gate(reply: Value) -> Arc<Gate> {
        Arc::new(Gate {
            batches: Mutex::new(Vec::new()),
            permits: Semaphore::new(0),
            reply,
        })
    }

    async fn until(check: impl Fn() -> bool) {
        for _ in 0..500 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition did not hold in time");
    }

    /// An observer that never answers its first batch: after 2000 events the queue held at most
    /// `queue_events`, and the next batch reports the drops; batches are bounded and in order.
    #[tokio::test]
    async fn observer_batches_are_bounded_and_report_drops() {
        let channel = gate(json!({"v": 1, "result": {"value": {}}}));
        let observer = RemoteObserver::start(
            channel.clone(),
            "audit".parse().unwrap(),
            "run_1".parse().unwrap(),
            settings(),
            None,
            Log::off(),
        );
        observer.observe(&event("run_1", 0));
        until(|| channel.batches.lock().unwrap().len() == 1).await;
        for seq in 1..2000 {
            observer.observe(&event("run_1", seq));
        }
        assert!(observer.most_held() <= 16, "{}", observer.most_held());
        channel.permits.add_permits(100);
        until(|| {
            let batches = channel.batches.lock().unwrap();
            batches
                .iter()
                .flat_map(|batch| batch["events"].as_array().unwrap().iter())
                .any(|event| event["seq"] == 1999)
        })
        .await;
        let batches = channel.batches.lock().unwrap().clone();
        assert_eq!(batches[0]["events"].as_array().unwrap().len(), 1);
        assert!(batches[0].get("dropped").is_none());
        assert_eq!(batches[1]["dropped"], json!(1999 - 16));
        let seqs: Vec<u64> = batches
            .iter()
            .flat_map(|batch| batch["events"].as_array().unwrap().iter())
            .map(|event| event["seq"].as_u64().unwrap())
            .collect();
        assert!(batches
            .iter()
            .all(|batch| batch["events"].as_array().unwrap().len() <= 4));
        assert_eq!(seqs, [0].into_iter().chain(1984..2000).collect::<Vec<_>>());
        observer.finish().await;
    }

    /// A byte bound cuts batches too, and an event larger than it travels alone.
    #[tokio::test]
    async fn batches_are_cut_by_bytes() {
        let channel = gate(json!({"v": 1, "result": {"value": {}}}));
        let size = serde_json::to_vec(&event("run_1", 0)).unwrap().len() as u64;
        let observer = RemoteObserver::start(
            channel.clone(),
            "audit".parse().unwrap(),
            "run_1".parse().unwrap(),
            ObserverSettings {
                batch_events: 100,
                batch_bytes: size * 2 + 1,
                ..ObserverSettings::default()
            },
            None,
            Log::off(),
        );
        observer.observe(&event("run_1", 0));
        until(|| channel.batches.lock().unwrap().len() == 1).await;
        for seq in 1..6 {
            observer.observe(&event("run_1", seq));
        }
        channel.permits.add_permits(100);
        until(|| channel.batches.lock().unwrap().len() == 4).await;
        let lengths: Vec<usize> = channel
            .batches
            .lock()
            .unwrap()
            .iter()
            .map(|batch| batch["events"].as_array().unwrap().len())
            .collect();
        assert_eq!(lengths, [1, 2, 2, 1]);
        observer.finish().await;
    }

    /// At the end of the run the queue is delivered for at most `flush_ms`, then dropped; an
    /// event observed after that is not queued.
    #[tokio::test]
    async fn the_queue_is_flushed_for_at_most_flush_ms() {
        let channel = gate(json!({"v": 1, "result": {"value": {}}}));
        let observer = RemoteObserver::start(
            channel.clone(),
            "audit".parse().unwrap(),
            "run_1".parse().unwrap(),
            ObserverSettings {
                flush_ms: 200,
                ..settings()
            },
            None,
            Log::off(),
        );
        observer.observe(&event("run_1", 0));
        observer.observe(&event("run_1", 1));
        let started = std::time::Instant::now();
        // The first batch is never answered: the flush gives up after 200 ms.
        observer.finish().await;
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert!(started.elapsed() < Duration::from_secs(5));
        observer.observe(&event("run_1", 2));
        assert!(observer.shared.lock().events.is_empty());

        // Answered at once, the whole queue is delivered before `finish` returns.
        let channel = gate(json!({"v": 1, "result": {"value": {}}}));
        channel.permits.add_permits(100);
        let observer = RemoteObserver::start(
            channel.clone(),
            "audit".parse().unwrap(),
            "run_1".parse().unwrap(),
            settings(),
            None,
            Log::off(),
        );
        for seq in 0..10 {
            observer.observe(&event("run_1", seq));
        }
        observer.finish().await;
        let delivered: usize = channel
            .batches
            .lock()
            .unwrap()
            .iter()
            .map(|batch| batch["events"].as_array().unwrap().len())
            .sum();
        assert_eq!(delivered, 10);
    }

    /// The observers of one run share one flush deadline: four observers that never answer hold
    /// the end of the run for one `flush_ms`, not four (S8P4-ROBUST-02).
    #[tokio::test]
    async fn the_observers_of_a_run_are_flushed_until_the_same_instant() {
        let observers: Vec<Arc<RemoteObserver>> = (0..4)
            .map(|index| {
                let observer = RemoteObserver::start(
                    gate(json!({"v": 1, "result": {"value": {}}})),
                    format!("audit{index}").parse().unwrap(),
                    "run_1".parse().unwrap(),
                    ObserverSettings {
                        flush_ms: 1000,
                        ..settings()
                    },
                    None,
                    Log::off(),
                );
                observer.observe(&event("run_1", 0));
                observer.observe(&event("run_1", 1));
                observer
            })
            .collect();
        let started = std::time::Instant::now();
        finish_all(&observers).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(2500), "{elapsed:?}");
        for observer in &observers {
            assert!(observer.shared.lock().stopped);
            assert!(observer.shared.lock().events.is_empty());
        }
        // No observer: nothing to wait for.
        finish_all(&[]).await;
    }

    /// An error reply is only logged: the next batch is sent, and counts nothing as dropped.
    #[tokio::test]
    async fn error_replies_lose_nothing() {
        let channel = gate(json!({"v": 1, "error": {"code": "internal", "message": "no"}}));
        channel.permits.add_permits(100);
        let observer = RemoteObserver::start(
            channel.clone(),
            "audit".parse().unwrap(),
            "run_1".parse().unwrap(),
            settings(),
            None,
            Log::off(),
        );
        observer.observe(&event("run_1", 0));
        until(|| channel.batches.lock().unwrap().len() == 1).await;
        observer.observe(&event("run_1", 1));
        until(|| channel.batches.lock().unwrap().len() == 2).await;
        assert!(channel.batches.lock().unwrap()[1].get("dropped").is_none());
        observer.finish().await;
    }

    /// A withdrawn observer receives nothing more.
    #[tokio::test]
    async fn a_withdrawn_observer_receives_nothing() {
        let channel = gate(json!({"v": 1, "result": {"value": {}}}));
        channel.permits.add_permits(100);
        let observer = RemoteObserver::start(
            channel.clone(),
            "audit".parse().unwrap(),
            "run_1".parse().unwrap(),
            settings(),
            Some(Presence::new(|| false)),
            Log::off(),
        );
        observer.observe(&event("run_1", 0));
        until(|| observer.shared.lock().stopped).await;
        assert!(channel.batches.lock().unwrap().is_empty());
        observer.finish().await;
    }
}
