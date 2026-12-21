//! Continuations of calls that need input: a random handle for what the companion tool needs to
//! call the tool again (the run, the tool, its arguments, the `requestState` and what was asked).
//!
//! They live in memory, at most [`McpOptions::continuations`](crate::McpOptions::continuations)
//! per server (the oldest go first) for at most
//! [`McpOptions::continuation_ms`](crate::McpOptions::continuation_ms), and each is used once.
//! A runtime that restarts forgets them: a companion call then fails with `continuation_unknown`
//! and the script calls the tool afresh.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_protocol::ident::RunId;
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::input::Asked;
use crate::server::ToolDef;

/// The prefix of a continuation handle; 32 lowercase hexadecimal digits follow.
pub(crate) const PREFIX: &str = "mc_";

/// What a continuation holds.
#[derive(Clone)]
pub(crate) struct Continuation {
    /// The run of the call: only the same run may continue it.
    pub run: RunId,
    /// The tool that asked.
    pub tool: Arc<ToolDef>,
    /// The arguments of the call, sent again.
    pub arguments: Map<String, Value>,
    /// The `requestState` to echo, exactly as the server sent it.
    pub state: Option<String>,
    /// The responses the adapter gave itself (roots, automatic declines).
    pub answered: Map<String, Value>,
    /// What the controller answers, by key.
    pub asked: BTreeMap<String, Asked>,
}

/// Why a continuation cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Never issued, evicted, or already used.
    Unknown,
    /// Older than the continuation lifetime.
    Expired,
    /// Issued to another run.
    OtherRun,
}

struct Entry {
    continuation: Arc<Continuation>,
    created: Instant,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    /// Handles in the order they were issued, for eviction.
    order: VecDeque<String>,
}

/// The continuations of one server.
#[derive(Default)]
pub(crate) struct Continuations {
    inner: Mutex<Inner>,
}

/// A new handle: [`PREFIX`] and 128 random bits in hexadecimal.
pub(crate) fn new_handle() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("no random bytes for a continuation: {error}"))?;
    let mut handle = String::with_capacity(PREFIX.len() + 32);
    handle.push_str(PREFIX);
    for byte in bytes {
        handle.push_str(&format!("{byte:02x}"));
    }
    Ok(handle)
}

/// Whether `text` has the shape of a handle.
pub(crate) fn is_handle(text: &str) -> bool {
    text.strip_prefix(PREFIX).is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

impl Continuations {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Keep `continuation` under `handle`, created `now`. Expired continuations are dropped, and
    /// at most `bound` are kept, so the oldest go first.
    pub fn insert(
        &self,
        handle: String,
        continuation: Continuation,
        now: Instant,
        bound: usize,
        lifetime: Duration,
    ) {
        let mut inner = self.lock();
        let Inner { entries, order } = &mut *inner;
        entries.insert(
            handle.clone(),
            Entry {
                continuation: Arc::new(continuation),
                created: now,
            },
        );
        order.push_back(handle);
        // Handles are issued in order: the expired ones, and those beyond the bound, are first.
        while let Some(front) = order.front() {
            let expired = entries
                .get(front)
                .is_none_or(|entry| now.saturating_duration_since(entry.created) >= lifetime);
            if !expired && entries.len() <= bound.max(1) {
                break;
            }
            if let Some(oldest) = order.pop_front() {
                entries.remove(&oldest);
            }
        }
        // Handles taken from the middle stay in `order` until they reach its front; keep it
        // from growing past twice the bound.
        if order.len() > 2 * bound.max(1) {
            order.retain(|handle| entries.contains_key(handle));
        }
    }

    /// The continuation `handle` for a call of `run` at `now`, without using it up. An expired
    /// one is removed.
    pub fn peek(
        &self,
        handle: &str,
        run: &RunId,
        now: Instant,
        lifetime: Duration,
    ) -> Result<Arc<Continuation>, Refusal> {
        let mut inner = self.lock();
        let Some(entry) = inner.entries.get(handle) else {
            return Err(Refusal::Unknown);
        };
        if now.saturating_duration_since(entry.created) >= lifetime {
            inner.entries.remove(handle);
            return Err(Refusal::Expired);
        }
        if &entry.continuation.run != run {
            return Err(Refusal::OtherRun);
        }
        Ok(entry.continuation.clone())
    }

    /// Use up the continuation `handle`: `true` when it was still there (a concurrent call may
    /// have taken it first).
    pub fn take(&self, handle: &str) -> bool {
        self.lock().entries.remove(handle).is_some()
    }

    /// How many continuations are kept.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::common::ToolSpec;
    use serde_json::json;

    use super::*;

    fn continuation(run: &str) -> Continuation {
        let spec: ToolSpec = serde_json::from_value(json!({
            "name": "mcp.fx.t", "description": "t", "input_schema": {"type": "object"},
            "effects": [], "idempotent": false
        }))
        .unwrap();
        Continuation {
            run: RunId::new(run).unwrap(),
            tool: Arc::new(ToolDef {
                mcp_name: "t".to_owned(),
                spec,
                output_schema: None,
                annotations: None,
                definition: json!({}),
                headers: Vec::new(),
            }),
            arguments: Map::new(),
            state: Some("s".to_owned()),
            answered: Map::new(),
            asked: BTreeMap::new(),
        }
    }

    #[test]
    fn handles_are_random_and_well_formed() {
        let a = new_handle().unwrap();
        let b = new_handle().unwrap();
        assert_ne!(a, b);
        assert!(is_handle(&a), "{a}");
        assert!(!is_handle("mc_123"));
        assert!(!is_handle(&format!("mc_{}", "A".repeat(32))));
        assert!(!is_handle(&format!("xx_{}", "a".repeat(32))));
    }

    #[test]
    fn a_continuation_is_single_use_run_bound_and_expires() {
        let store = Continuations::default();
        let start = Instant::now();
        let life = Duration::from_millis(1000);
        let run = RunId::new("run_a").unwrap();
        let other = RunId::new("run_b").unwrap();
        store.insert("h1".to_owned(), continuation("run_a"), start, 8, life);
        assert_eq!(
            store.peek("h1", &other, start, life).err(),
            Some(Refusal::OtherRun)
        );
        assert!(store.peek("h1", &run, start, life).is_ok());
        assert!(store.take("h1"));
        assert!(!store.take("h1"));
        assert_eq!(
            store.peek("h1", &run, start, life).err(),
            Some(Refusal::Unknown)
        );
        store.insert("h2".to_owned(), continuation("run_a"), start, 8, life);
        let later = start + Duration::from_millis(999);
        assert!(store.peek("h2", &run, later, life).is_ok());
        let expired = start + life;
        assert_eq!(
            store.peek("h2", &run, expired, life).err(),
            Some(Refusal::Expired)
        );
        assert_eq!(store.len(), 0, "an expired continuation is removed");
    }

    #[test]
    fn the_oldest_continuations_are_evicted_first() {
        let store = Continuations::default();
        let now = Instant::now();
        let life = Duration::from_secs(60);
        let run = RunId::new("run_a").unwrap();
        for index in 0..5 {
            store.insert(format!("h{index}"), continuation("run_a"), now, 3, life);
        }
        assert_eq!(store.len(), 3);
        for gone in ["h0", "h1"] {
            assert_eq!(
                store.peek(gone, &run, now, life).err(),
                Some(Refusal::Unknown)
            );
        }
        for kept in ["h2", "h3", "h4"] {
            assert!(store.peek(kept, &run, now, life).is_ok());
        }
        // A taken handle does not count against the bound.
        assert!(store.take("h3"));
        store.insert("h5".to_owned(), continuation("run_a"), now, 3, life);
        assert!(store.peek("h2", &run, now, life).is_ok());
        assert_eq!(store.len(), 3);
        // Expired ones go when the next is kept.
        store.insert("h6".to_owned(), continuation("run_a"), now + life, 3, life);
        assert_eq!(store.len(), 1);
    }
}
