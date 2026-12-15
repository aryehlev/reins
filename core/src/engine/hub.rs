//! Live delivery of events: wake-ups for readers and per-subscription queues of ephemeral events.
//!
//! Durable events are always read from the store by cursor, so a slow or reconnecting reader never
//! loses one. The hub only tells readers that the log grew. Ephemeral events (`model.delta`,
//! `tool.progress`) exist only in the process that executes the call; the hub queues them per
//! subscription and, when a subscriber falls behind, merges consecutive ephemeral events of one call
//! into one (`coalesced` counts the adapter deltas it stands for; canonical text deltas are
//! concatenated, anything else keeps the latest delta). Publishing never blocks the run.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use serde_json::Value;
use tokio::sync::{watch, Notify};

/// The live state of one run in one engine.
pub(crate) struct Hub {
    /// The `seq` of the last durable event this engine committed.
    durable: watch::Sender<u64>,
    subscribers: Mutex<Vec<Weak<Queue>>>,
}

/// The ephemeral queue of one subscription.
#[derive(Default)]
pub(crate) struct Queue {
    items: Mutex<VecDeque<Value>>,
    pub(crate) notify: Notify,
}

impl Queue {
    pub(crate) fn pop(&self) -> Option<Value> {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    pub(crate) fn front_seq(&self) -> Option<u64> {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .front()
            .and_then(|event| event["seq"].as_u64())
    }

    fn push(&self, event: Value) {
        let mut items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = items.back_mut() {
            if let Some(merged) = coalesce(last, &event) {
                *last = merged;
                return;
            }
        }
        items.push_back(event);
    }
}

/// Merge `next` into `last` when both are ephemeral events of the same type and call and refer
/// to the same durable position.
pub(crate) fn coalesce(last: &Value, next: &Value) -> Option<Value> {
    let same = ["type", "call", "seq"]
        .iter()
        .all(|member| last.get(*member) == next.get(*member));
    if !same {
        return None;
    }
    let count = |event: &Value| event.get("coalesced").and_then(Value::as_u64).unwrap_or(1);
    let mut merged = next.clone();
    let text = |event: &Value| {
        event
            .get("delta")
            .and_then(|delta| delta.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let only_text = |event: &Value| {
        event
            .get("delta")
            .and_then(Value::as_object)
            .is_some_and(|delta| {
                delta.len() == 1 || delta.get("type").and_then(Value::as_str) == Some("text")
            })
    };
    if let (Some(first), Some(second)) = (text(last), text(next)) {
        if only_text(last) && only_text(next) {
            merged["delta"]["text"] = Value::from(first + &second);
        }
    }
    merged["coalesced"] = Value::from(count(last) + count(next));
    Some(merged)
}

impl Hub {
    pub(crate) fn new(seq: u64) -> Self {
        Self {
            durable: watch::channel(seq).0,
            subscribers: Mutex::new(Vec::new()),
        }
    }

    /// The log grew to `seq`.
    pub(crate) fn durable(&self, seq: u64) {
        self.durable.send_if_modified(|current| {
            let grew = seq > *current;
            if grew {
                *current = seq;
            }
            grew
        });
        for queue in self.live() {
            queue.notify.notify_one();
        }
    }

    /// Wake every reader, for example because the status changed without a new event.
    pub(crate) fn poke(&self) {
        self.durable.send_modify(|_| {});
        for queue in self.live() {
            queue.notify.notify_one();
        }
    }

    /// Publish an ephemeral event to every subscription.
    pub(crate) fn ephemeral(&self, event: &Value) {
        for queue in self.live() {
            queue.push(event.clone());
            queue.notify.notify_one();
        }
    }

    pub(crate) fn watch(&self) -> watch::Receiver<u64> {
        self.durable.subscribe()
    }

    pub(crate) fn register(&self) -> Arc<Queue> {
        let queue = Arc::new(Queue::default());
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subscribers.retain(|queue| queue.strong_count() > 0);
        subscribers.push(Arc::downgrade(&queue));
        queue
    }

    /// Whether no subscription but `leaving` (one that is being dropped) is registered.
    pub(crate) fn idle(&self, leaving: Option<&Arc<Queue>>) -> bool {
        self.live()
            .iter()
            .all(|queue| leaving.is_some_and(|leaving| Arc::ptr_eq(queue, leaving)))
    }

    fn live(&self) -> Vec<Arc<Queue>> {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn consecutive_deltas_of_one_call_are_merged() {
        let hub = Hub::new(3);
        let queue = hub.register();
        let delta = |text: &str| json!({"type": "model.delta", "run": "r", "seq": 3, "ephemeral": true, "call": "call_1", "name": "coder", "delta": {"text": text}});
        hub.ephemeral(&delta("a"));
        hub.ephemeral(&delta("b"));
        hub.ephemeral(&json!({"type": "tool.progress", "run": "r", "seq": 3, "ephemeral": true, "call": "call_2", "tool": "t", "delta": 1}));
        let merged = queue.pop().unwrap();
        assert_eq!(
            (
                merged["delta"]["text"].as_str(),
                merged["coalesced"].as_u64()
            ),
            (Some("ab"), Some(2))
        );
        assert_eq!(queue.pop().unwrap()["type"], "tool.progress");
        assert!(queue.pop().is_none());
    }
}
