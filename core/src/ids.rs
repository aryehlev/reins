//! Identifiers the engine creates.
//!
//! Identifiers are opaque (specification section 2.4); nothing parses them. Two kinds exist:
//!
//! * **global** identifiers, unique in a store: run IDs and subscription IDs. They come from an
//!   [`IdSource`], which a test replaces with [`SeqIds`] for reproducible output;
//! * **run-scoped** identifiers: call IDs, pending request IDs, signal IDs and workspace IDs.
//!   They are numbered by counters that are part of the durable run record, so a run that is
//!   resumed in another process continues the numbering instead of reusing an identifier. They
//!   are spelled `call_1`, `req_1`, `sig_1`, `ws_1`, as in the specification's examples
//!   ([`scoped`]); the pure reducer creates them, so they do not come from an [`IdSource`].
//!
//! The `id` of a decide request is not chosen here: it is always `<run>/<revision>`, the
//! convention of section 2.4, because it doubles as the stable effect ID.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use reins_protocol::ident::{Id, RunId, SubscriptionId};

/// What a run-scoped identifier names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopedKind {
    /// One attempt to invoke an adapter (`call`).
    Call,
    /// A pending approval or input request (`req`).
    Request,
    /// A signal (`sig`).
    Signal,
    /// A workspace handle (`ws`).
    Workspace,
}

impl ScopedKind {
    /// The default prefix: `call`, `req`, `sig` or `ws`.
    pub const fn prefix(self) -> &'static str {
        match self {
            ScopedKind::Call => "call",
            ScopedKind::Request => "req",
            ScopedKind::Signal => "sig",
            ScopedKind::Workspace => "ws",
        }
    }
}

/// Where identifiers come from.
pub trait IdSource: Send + Sync {
    /// A new run ID, unique in the store.
    fn run(&self) -> RunId;

    /// A new subscription ID, unique in this engine.
    fn subscription(&self) -> SubscriptionId;
}

/// The `number`-th run-scoped identifier of a kind (numbers start at 1): `call_3`, `req_1`, ...
pub fn scoped(kind: ScopedKind, number: u64) -> Id {
    id(format!("{}_{number}", kind.prefix()))
}

/// An identifier the engine composed from valid parts.
///
/// # Panics
///
/// When `text` is not a valid identifier, which is a bug in the engine.
pub(crate) fn id(text: impl Into<String>) -> Id {
    let text = text.into();
    Id::new(text.clone())
        .unwrap_or_else(|_| panic!("the engine composed an invalid identifier: {text:?}"))
}

/// A name the engine uses, from a literal.
///
/// # Panics
///
/// When `text` is not a valid name, which is a bug in the engine.
pub(crate) fn name(text: &str) -> reins_protocol::ident::Name {
    reins_protocol::ident::Name::new(text)
        .unwrap_or_else(|_| panic!("the engine used an invalid name: {text:?}"))
}

/// Sequential identifiers: `run_1`, `run_2`, ..., `sub_1`, ... Deterministic, for tests. Two
/// engines that share a store must not both create runs from separate `SeqIds`.
#[derive(Debug, Default)]
pub struct SeqIds {
    runs: AtomicU64,
    subscriptions: AtomicU64,
}

impl SeqIds {
    /// Counters at zero.
    pub fn new() -> Self {
        Self::default()
    }
}

impl IdSource for SeqIds {
    fn run(&self) -> RunId {
        let number = self.runs.fetch_add(1, Ordering::Relaxed) + 1;
        Id::new(format!("run_{number}")).expect("valid identifier")
    }

    fn subscription(&self) -> SubscriptionId {
        let number = self.subscriptions.fetch_add(1, Ordering::Relaxed) + 1;
        Id::new(format!("sub_{number}")).expect("valid identifier")
    }
}

/// Random identifiers: `run_` followed by 16 hexadecimal digits. The default.
///
/// The randomness comes from the standard library's randomly keyed hasher, mixed with the time
/// and a counter, which is enough to keep run IDs of independent processes apart. Run IDs are
/// not secrets (section 12, rule 7).
#[derive(Debug, Default)]
pub struct RandomIds {
    counter: AtomicU64,
}

impl RandomIds {
    /// A new source.
    pub fn new() -> Self {
        Self::default()
    }

    fn token(&self) -> String {
        format!(
            "{:016x}",
            random_u64(self.counter.fetch_add(1, Ordering::Relaxed))
        )
    }
}

impl IdSource for RandomIds {
    fn run(&self) -> RunId {
        Id::new(format!("run_{}", self.token())).expect("valid identifier")
    }

    fn subscription(&self) -> SubscriptionId {
        Id::new(format!("sub_{}", self.token())).expect("valid identifier")
    }
}

/// 64 random-looking bits, different on every call in this process and across processes.
pub(crate) fn random_u64(salt: u64) -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(salt);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_and_scoped_identifiers() {
        let ids = SeqIds::new();
        assert_eq!(ids.run(), "run_1");
        assert_eq!(ids.run(), "run_2");
        assert_eq!(ids.subscription(), "sub_1");
        assert_eq!(scoped(ScopedKind::Call, 2), "call_2");
        assert_eq!(scoped(ScopedKind::Request, 1), "req_1");
        assert_eq!(scoped(ScopedKind::Signal, 3), "sig_3");
        assert_eq!(scoped(ScopedKind::Workspace, 1), "ws_1");
    }

    #[test]
    fn random_identifiers_differ() {
        let ids = RandomIds::new();
        let first = ids.run();
        let second = ids.run();
        assert_ne!(first, second);
        assert_eq!(first.as_str().len(), "run_".len() + 16);
    }
}
