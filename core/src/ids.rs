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
//!
//! The run ID of a child run is derived from the `spawn` that creates it ([`child_run_id`]), so
//! that a `spawn` executed again after a crash finds the runs it created (revision 1.4).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use reins_protocol::ident::{EffectId, Id, Name, RunId, SubscriptionId, MAX_ID_LENGTH};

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

/// The longest child run ID in the plain form: room is left for a `/` and the 20 digits of any
/// revision, so that the child's own effect IDs (`<run>/<revision>`) are identifiers too.
const PLAIN_CHILD_ID_MAX: usize = MAX_ID_LENGTH - 21;

/// How many characters of the effect ID the long form of a child run ID keeps.
const LONG_CHILD_ID_PREFIX: usize = 100;

/// The run ID of the child `key` of the `spawn` whose effect ID is `effect` (revision 1.4).
///
/// * The plain form is `<effect>/<key>`: `fix-42/3/tests` for the key `tests` of the `spawn`
///   with the effect ID `fix-42/3`.
/// * When the plain form is longer than 179 characters, the long form is the first 100
///   characters of `effect`, then `/~`, then the first 16 hexadecimal digits of the SHA-256 of
///   the plain form. Either form leaves room for the child's own effect IDs.
///
/// The derivation is injective: a key contains no `/` and never starts with `~`, so the key is
/// what follows the last `/` of a plain form and no plain form equals a long form; two long
/// forms are equal only when 64 bits of SHA-256 collide, and the engine then finds a run that is
/// not its child under the identifier and never touches it. Like every identifier, a child run
/// ID is opaque to hosts and controllers.
pub fn child_run_id(effect: &EffectId, key: &Name) -> RunId {
    let plain = format!("{effect}/{key}");
    if plain.len() <= PLAIN_CHILD_ID_MAX {
        return id(plain);
    }
    let hash = crate::hash::sha256_hex(plain.as_bytes());
    // Identifiers are ASCII, so a byte index is a character index.
    let prefix = &effect.as_str()[..effect.as_str().len().min(LONG_CHILD_ID_PREFIX)];
    id(format!("{prefix}/~{}", &hash[..16]))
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

    fn effect(text: &str) -> EffectId {
        Id::new(text).unwrap()
    }

    fn key(text: &str) -> Name {
        Name::new(text).unwrap()
    }

    #[test]
    fn child_ids_follow_the_plain_form() {
        assert_eq!(
            child_run_id(&effect("fix-42/3"), &key("tests")),
            "fix-42/3/tests"
        );
    }

    #[test]
    fn child_ids_are_injective() {
        // Effect IDs with `/` and `~` in their run part, short and long; keys of every length.
        let mut effects: Vec<String> = vec![
            "a/1".into(),
            "a/1/b/2".into(),
            "a~/1".into(),
            "~/~/3".into(),
            "run/7/x/~0/1".into(),
        ];
        let mut state = 0x5eed_u64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state >> 33
        };
        for _ in 0..40 {
            let length = (next() % 190) as usize + 1;
            let run: String = (0..length)
                .map(|_| match next() % 4 {
                    0 => '/',
                    1 => '~',
                    _ => char::from(b'a' + (next() % 3) as u8),
                })
                .collect();
            effects.push(format!("{run}/{}", next() % 1000));
        }
        let effects: Vec<EffectId> = effects
            .iter()
            .filter(|text| text.len() <= MAX_ID_LENGTH)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|text| effect(text))
            .collect();
        let keys: Vec<Name> = ["a", "b", "tests", "x_1", &"k".repeat(60), &"k".repeat(128)]
            .iter()
            .map(|text| key(text))
            .collect();
        let mut seen = std::collections::HashMap::new();
        for effect in &effects {
            for key in &keys {
                let child = child_run_id(effect, key);
                assert!(child.as_str().len() <= PLAIN_CHILD_ID_MAX, "{child}");
                if let Some(earlier) = seen.insert(child.clone(), (effect.clone(), key.clone())) {
                    panic!("{child} is derived from {earlier:?} and from {effect}, {key}");
                }
            }
        }
    }

    #[test]
    fn long_child_ids_fit_and_differ() {
        let long = effect(&format!("{}/1", "r".repeat(197)));
        assert_eq!(long.as_str().len(), 199);
        let first = child_run_id(&long, &key("lexer"));
        let second = child_run_id(&long, &key("parser"));
        assert_ne!(first, second);
        for child in [&first, &second] {
            assert!(child.as_str().starts_with(&"r".repeat(100)));
            assert_eq!(child.as_str().len(), 100 + 2 + 16);
            // The child's own effect IDs are identifiers, and so are its children's run IDs.
            let child_effect = effect(&format!("{child}/{}", u64::MAX));
            let grandchild = child_run_id(&child_effect, &key(&"g".repeat(128)));
            assert!(grandchild.as_str().len() <= PLAIN_CHILD_ID_MAX);
        }
        // Derivation is stable: a `spawn` executed again finds the same runs.
        assert_eq!(first, child_run_id(&long, &key("lexer")));
        // The longest plain form, and the first long one.
        let edge = effect(&"e".repeat(PLAIN_CHILD_ID_MAX - 2));
        assert_eq!(
            child_run_id(&edge, &key("k")).as_str().len(),
            PLAIN_CHILD_ID_MAX
        );
        assert!(child_run_id(&edge, &key("kk")).as_str().contains("/~"));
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
