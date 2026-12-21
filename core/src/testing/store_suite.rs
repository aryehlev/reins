//! A conformance suite for [`Store`] implementations.
//!
//! The suite checks every behaviour [`MemoryStore`](crate::store::MemoryStore) guarantees and the
//! engine relies on: creation, compare-and-swap on the version, the contiguous event log and its
//! paging, effect records with at most one result, content-addressed artifacts, the ownership
//! lease (including `force` and expiry), `head`, `runs` and `active_runs`, atomicity of every
//! rejected commit, exact round trips of JSON values, two handles on the same data, races
//! between concurrent writers, and retention (revision 1.4): `final_runs`, `delete_run` and
//! `reclaim`.
//!
//! A store that does not delete runs (it keeps the default [`Store::delete_run`], which refuses
//! with [`StoreError::Rejected`]) passes the deletion checks when it refuses every deletion and
//! changes nothing; a store that deletes a missing run without an error is checked for the whole
//! behaviour.
//!
//! A store implementation runs it from one of its tests with a factory that returns a fresh,
//! empty store for every check:
//!
//! ```no_run
//! # async fn example() {
//! use std::sync::Arc;
//! use reins_core::store::MemoryStore;
//! use reins_core::testing::store_suite::{self, Subject};
//!
//! store_suite::assert_conforms(|| async {
//!     let store = MemoryStore::new();
//!     // Two handles on one store: here a clone, for a database the same file opened again.
//!     Subject::new(Arc::new(store.clone()), Arc::new(store))
//! })
//! .await;
//! # }
//! ```
//!
//! [`run`] returns the failures instead of panicking. Each check runs in its own Tokio task, so
//! the suite needs a Tokio runtime (`#[tokio::test]` is enough), and a check that panics is
//! reported as a failure of that check. The checks pass explicit times (`now_ms`) to the store;
//! none depends on a clock or on timing.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use reins_protocol::common::{ArtifactKind, RunStatus};
use reins_protocol::ident::{CallId, EffectId, RunId};
use serde_json::{json, Value};

use crate::record::RunRecord;
use crate::store::{
    ArtifactRecord, Commit, EffectRecord, Lease, LeaseChange, RunHead, Store, StoreError, StoredRun,
};

/// The store under test, for one check.
#[derive(Clone)]
pub struct Subject {
    /// A fresh, empty store.
    pub store: Arc<dyn Store>,
    /// A second handle on the same data: a clone of a shared in-memory store, or the same
    /// database opened again. A store with no second handle passes `store` again.
    pub other: Arc<dyn Store>,
}

impl Subject {
    /// A store and a second handle on its data.
    pub fn new(store: Arc<dyn Store>, other: Arc<dyn Store>) -> Self {
        Self { store, other }
    }

    /// A store without a second handle.
    pub fn single(store: Arc<dyn Store>) -> Self {
        Self {
            other: store.clone(),
            store,
        }
    }
}

/// A behaviour a store got wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The check, one of [`CHECKS`].
    pub check: &'static str,
    /// What went wrong.
    pub message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.check, self.message)
    }
}

/// The checks, in the order [`run`] runs them.
pub const CHECKS: &[&str] = &[
    "create_and_load",
    "compare_and_swap",
    "event_log",
    "rejected_commits_change_nothing",
    "effect_records",
    "artifacts",
    "lease",
    "head",
    "runs_and_active_runs",
    "values_round_trip",
    "child_run_records_round_trip",
    "handles_share_data",
    "concurrent_writers",
    "final_runs_pages_by_end_time",
    "delete_run_removes_everything_of_a_final_run",
    "delete_run_refuses_a_running_run",
    "delete_run_is_idempotent",
    "reclaim_keeps_every_run",
];

/// Run every check, each on a store from `factory`, and return the failures (empty when the
/// store conforms).
pub async fn run<F, Fut>(mut factory: F) -> Vec<Failure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Subject>,
{
    let mut failures = Vec::new();
    for check in CHECKS {
        let subject = factory().await;
        let outcome = tokio::spawn(dispatch(check, subject)).await;
        let message = match outcome {
            Ok(Ok(())) => continue,
            Ok(Err(message)) => message,
            Err(error) if error.is_panic() => {
                let payload = error.into_panic();
                let text = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| {
                        payload
                            .downcast_ref::<&str>()
                            .map(|text| (*text).to_owned())
                    })
                    .unwrap_or_else(|| "a panic".to_owned());
                format!("panicked: {text}")
            }
            Err(error) => format!("did not finish: {error}"),
        };
        failures.push(Failure { check, message });
    }
    failures
}

/// Run every check and panic with the list of failures, if there is any.
pub async fn assert_conforms<F, Fut>(factory: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Subject>,
{
    let failures = run(factory).await;
    if !failures.is_empty() {
        let list: Vec<String> = failures.iter().map(Failure::to_string).collect();
        panic!(
            "the store breaks {} of {} checks of the store suite:\n  {}",
            failures.len(),
            CHECKS.len(),
            list.join("\n  ")
        );
    }
}

async fn dispatch(check: &'static str, subject: Subject) -> Result<(), String> {
    match check {
        "create_and_load" => create_and_load(subject).await,
        "compare_and_swap" => compare_and_swap(subject).await,
        "event_log" => event_log(subject).await,
        "rejected_commits_change_nothing" => rejected_commits_change_nothing(subject).await,
        "effect_records" => effect_records(subject).await,
        "artifacts" => artifacts(subject).await,
        "lease" => lease(subject).await,
        "head" => head(subject).await,
        "runs_and_active_runs" => runs_and_active_runs(subject).await,
        "values_round_trip" => values_round_trip(subject).await,
        "child_run_records_round_trip" => child_run_records_round_trip(subject).await,
        "handles_share_data" => handles_share_data(subject).await,
        "concurrent_writers" => concurrent_writers(subject).await,
        "final_runs_pages_by_end_time" => final_runs_pages_by_end_time(subject).await,
        "delete_run_removes_everything_of_a_final_run" => {
            delete_run_removes_everything_of_a_final_run(subject).await
        }
        "delete_run_refuses_a_running_run" => delete_run_refuses_a_running_run(subject).await,
        "delete_run_is_idempotent" => delete_run_is_idempotent(subject).await,
        "reclaim_keeps_every_run" => reclaim_keeps_every_run(subject).await,
        other => Err(format!("no check is named {other}")),
    }
}

type Outcome = Result<(), String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

/// `actual == expected`, or a failure that shows both.
fn same<T: PartialEq + std::fmt::Debug>(actual: &T, expected: &T, what: &str) -> Outcome {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{what}: expected {expected:?}, found {actual:?}"))
    }
}

/// The result of an operation that must succeed.
fn ok<T>(result: Result<T, StoreError>, what: &str) -> Result<T, String> {
    result.map_err(|error| format!("{what} failed: {error:?}"))
}

/// An operation that must fail in the way `expected` says.
fn fails<T: std::fmt::Debug>(
    result: Result<T, StoreError>,
    expected: impl Fn(&StoreError) -> bool,
    what: &str,
) -> Outcome {
    match result {
        Err(error) if expected(&error) => Ok(()),
        other => Err(format!("{what}: unexpected outcome {other:?}")),
    }
}

/// How an operation is expected to fail.
type Expected = Box<dyn Fn(&StoreError) -> bool + Send>;

fn is_rejected(error: &StoreError) -> bool {
    matches!(error, StoreError::Rejected(_))
}

fn is_owned(error: &StoreError) -> bool {
    matches!(error, StoreError::Owned)
}

fn is_not_found(error: &StoreError) -> bool {
    matches!(error, StoreError::NotFound(_))
}

fn mismatch(expected: u64, actual: u64) -> impl Fn(&StoreError) -> bool {
    move |error| matches!(error, StoreError::VersionMismatch { expected: e, actual: a } if *e == expected && *a == actual)
}

fn run_id(text: &str) -> RunId {
    RunId::new(text).expect("a valid run ID")
}

const OWNER: &str = "engine_a";
const OTHER: &str = "engine_b";

/// A commit by [`OWNER`] at time 0 that keeps the lease, with nothing but the record.
fn commit(run: &RunId, expected: u64, record: Value) -> Commit {
    Commit {
        run: run.clone(),
        owner: OWNER.to_owned(),
        expected_version: expected,
        now_ms: 0,
        record,
        events: Vec::new(),
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease: LeaseChange::Keep,
        force: false,
    }
}

fn record(status: &str, n: u64) -> Value {
    json!({"run": "suite", "status": status, "revision": n, "state": {"n": n}})
}

fn event(run: &RunId, seq: u64) -> Value {
    json!({"type": "custom", "run": run.as_str(), "seq": seq, "name": "suite.step", "data": {"n": seq}})
}

fn events(run: &RunId, seqs: std::ops::RangeInclusive<u64>) -> Vec<Value> {
    seqs.map(|seq| event(run, seq)).collect()
}

fn effect(run: &RunId, revision: u64) -> EffectRecord {
    EffectRecord {
        effect: EffectId::new(format!("{run}/{revision}")).expect("a valid effect ID"),
        revision,
        action: "tool".to_owned(),
        name: Some("apply_patch".to_owned()),
        started: None,
        result: None,
    }
}

fn call(n: u64) -> CallId {
    CallId::new(format!("call_{n}")).expect("a valid call ID")
}

/// Create a run with `count` events and the lease of [`OWNER`] until `lease_until`.
async fn created(
    store: &dyn Store,
    run: &RunId,
    count: u64,
    lease_until: Option<u64>,
) -> Result<(), String> {
    let mut first = commit(run, 0, record("running", 0));
    first.events = events(run, 1..=count);
    if let Some(until_ms) = lease_until {
        first.lease = LeaseChange::Hold { until_ms };
    }
    let version = ok(store.create(first).await, "create")?;
    same(&version, &1, "the version of a new run")
}

async fn loaded(store: &dyn Store, run: &RunId) -> Result<StoredRun, String> {
    ok(store.load(run).await, "load")?.ok_or_else(|| format!("the run {run} is missing"))
}

async fn all_events(store: &dyn Store, run: &RunId) -> Result<Vec<Value>, String> {
    ok(store.events(run, 0, usize::MAX).await, "events")
}

/// Everything a store holds about one run, to compare before and after a rejected commit.
#[derive(Debug, PartialEq)]
struct Snapshot {
    stored: Option<StoredRun>,
    head: Option<RunHead>,
    events: Vec<Value>,
    effects: Vec<Option<EffectRecord>>,
    artifacts: Vec<Option<ArtifactRecord>>,
}

async fn snapshot(
    store: &dyn Store,
    run: &RunId,
    effects: &[EffectId],
    artifacts: &[&str],
) -> Result<Snapshot, String> {
    let mut snapshot = Snapshot {
        stored: ok(store.load(run).await, "load")?,
        head: ok(store.head(run).await, "head")?,
        events: all_events(store, run).await?,
        effects: Vec::new(),
        artifacts: Vec::new(),
    };
    for effect in effects {
        snapshot
            .effects
            .push(ok(store.effect(run, effect).await, "effect")?);
    }
    for reference in artifacts {
        snapshot
            .artifacts
            .push(ok(store.artifact(run, reference).await, "artifact")?);
    }
    Ok(snapshot)
}

async fn create_and_load(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_create");
    same(
        &ok(store.load(&run).await, "load of a missing run")?,
        &None,
        "load of a missing run",
    )?;
    same(
        &ok(store.head(&run).await, "head of a missing run")?,
        &None,
        "head of a missing run",
    )?;

    let mut first = commit(&run, 0, record("running", 0));
    first.events = events(&run, 1..=2);
    first.lease = LeaseChange::Hold { until_ms: 1_000 };
    same(
        &ok(store.create(first.clone()).await, "create")?,
        &1,
        "create",
    )?;
    let stored = loaded(store, &run).await?;
    same(
        &stored,
        &StoredRun {
            run: run.clone(),
            version: 1,
            record: record("running", 0),
            seq: 2,
            lease: Some(Lease {
                owner: OWNER.to_owned(),
                expires_at_ms: 1_000,
            }),
        },
        "the created run",
    )?;
    same(
        &all_events(store, &run).await?,
        &events(&run, 1..=2),
        "the events of the created run",
    )?;
    fails(
        store.create(first).await,
        |error| matches!(error, StoreError::RunExists(existing) if existing == &run),
        "create of an existing run",
    )?;
    same(
        &loaded(store, &run).await?.version,
        &1,
        "the version after a refused create",
    )?;

    // A first commit is based on version 0, and its events start the log at 1.
    let early = run_id("run_create_version");
    fails(
        store.create(commit(&early, 3, record("running", 0))).await,
        mismatch(3, 0),
        "create based on version 3",
    )?;
    let mut gap = commit(&early, 0, record("running", 0));
    gap.events = vec![event(&early, 2)];
    fails(
        store.create(gap).await,
        is_rejected,
        "create whose log starts at 2",
    )?;
    same(
        &ok(store.load(&early).await, "load")?,
        &None,
        "a refused create leaves nothing behind",
    )?;

    // Without `Hold` there is no lease; a create without events has seq 0.
    for (name, lease) in [
        ("run_create_keep", LeaseChange::Keep),
        ("run_create_release", LeaseChange::Release),
    ] {
        let run = run_id(name);
        let mut first = commit(&run, 0, json!({}));
        first.lease = lease;
        ok(store.create(first).await, "create")?;
        let stored = loaded(store, &run).await?;
        same(&(stored.seq, stored.lease), &(0, None), name)?;
    }
    Ok(())
}

async fn compare_and_swap(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_cas");
    fails(
        store.commit(commit(&run, 1, json!({}))).await,
        is_not_found,
        "commit to a missing run",
    )?;
    created(store, &run, 1, Some(100)).await?;

    let mut second = commit(&run, 1, record("running", 1));
    second.events = events(&run, 2..=3);
    same(&ok(store.commit(second).await, "commit")?, &2, "commit")?;
    let stored = loaded(store, &run).await?;
    same(
        &(stored.version, stored.seq, stored.record),
        &(2, 3, record("running", 1)),
        "the run after a commit",
    )?;
    same(
        &stored.lease.map(|lease| lease.expires_at_ms),
        &Some(100),
        "`Keep` keeps the lease",
    )?;

    let mut stale = commit(&run, 1, record("running", 9));
    stale.events = vec![event(&run, 4)];
    fails(
        store.commit(stale).await,
        mismatch(1, 2),
        "a commit based on version 1",
    )?;
    fails(
        store.commit(commit(&run, 5, json!({}))).await,
        mismatch(5, 2),
        "a commit based on version 5",
    )?;
    let after = loaded(store, &run).await?;
    same(
        &(after.version, after.seq, after.record),
        &(2, 3, record("running", 1)),
        "the run after refused commits",
    )?;

    // Every commit increments the version, also one without events.
    same(
        &ok(
            store.commit(commit(&run, 2, record("running", 2))).await,
            "commit",
        )?,
        &3,
        "a commit without events",
    )?;
    same(
        &loaded(store, &run).await?.seq,
        &3,
        "seq after a commit without events",
    )?;
    Ok(())
}

async fn event_log(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_log");
    fails(
        store.events(&run, 0, 10).await,
        is_not_found,
        "events of a missing run",
    )?;
    created(store, &run, 2, None).await?;
    let mut version = 1;
    for (name, bad) in [
        ("a gap", vec![event(&run, 4)]),
        ("a repeated seq", vec![event(&run, 2)]),
        (
            "a gap after a good event",
            vec![event(&run, 3), event(&run, 5)],
        ),
        (
            "an event without seq",
            vec![json!({"type": "custom", "run": run.as_str(), "name": "x"})],
        ),
        (
            "a seq that is a string",
            vec![json!({"type": "custom", "run": run.as_str(), "seq": "3", "name": "x"})],
        ),
    ] {
        let mut wrong = commit(&run, version, record("running", 9));
        wrong.events = bad;
        fails(store.commit(wrong).await, is_rejected, name)?;
    }
    same(
        &all_events(store, &run).await?,
        &events(&run, 1..=2),
        "the log after refused commits",
    )?;
    for next in [3..=3, 4..=5, 6..=6] {
        let mut append = commit(&run, version, record("running", version));
        append.events = events(&run, next);
        version = ok(store.commit(append).await, "append")?;
    }
    let all = events(&run, 1..=6);
    same(&all_events(store, &run).await?, &all, "the whole log")?;
    for (after, limit, expected) in [
        (0, 2, &all[0..2]),
        (2, 2, &all[2..4]),
        (4, 10, &all[4..]),
        (5, 1, &all[5..]),
        (6, 10, &all[6..]),
        (99, 10, &all[6..]),
        (0, 0, &all[0..0]),
        (3, usize::MAX, &all[3..]),
        (u64::MAX, usize::MAX, &all[6..]),
    ] {
        same(
            &ok(store.events(&run, after, limit).await, "events")?,
            &expected.to_vec(),
            &format!("events after {after}, at most {limit}"),
        )?;
    }
    same(&loaded(store, &run).await?.seq, &6, "seq")?;
    Ok(())
}

async fn rejected_commits_change_nothing(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_atomic");
    let done = EffectRecord {
        started: Some(call(1)),
        result: Some(json!({"value": {"revision": "rev_2"}})),
        ..effect(&run, 0)
    };
    let artifact = ArtifactRecord::new(ArtifactKind::Log, Some("text/plain"), b"one".to_vec());
    let reference = artifact.descriptor.reference.as_str().to_owned();
    let mut first = commit(&run, 0, record("running", 0));
    first.events = events(&run, 1..=1);
    first.effects = vec![done.clone()];
    first.artifacts = vec![artifact.clone()];
    first.lease = LeaseChange::Hold { until_ms: 1_000 };
    ok(store.create(first).await, "create")?;

    let fresh_effect = effect(&run, 1);
    let fresh_artifact = ArtifactRecord::json(&json!({"fresh": true}));
    let effects = [done.effect.clone(), fresh_effect.effect.clone()];
    let references = [
        reference.as_str(),
        fresh_artifact.descriptor.reference.as_str(),
    ];
    let before = snapshot(store, &run, &effects, &references).await?;

    // A commit that would change everything, broken in one place at a time.
    let full = |change: &dyn Fn(&mut Commit)| {
        let mut full = commit(&run, 1, record("completed", 1));
        full.events = events(&run, 2..=3);
        full.effects = vec![fresh_effect.clone()];
        full.artifacts = vec![fresh_artifact.clone()];
        full.lease = LeaseChange::Release;
        change(&mut full);
        full
    };
    let other_content = under_reference(&artifact, b"two");
    let cases: Vec<(&str, Commit, Expected)> = vec![
        (
            "a gap in the log",
            full(&|c| c.events[1] = event(&run, 4)),
            Box::new(is_rejected),
        ),
        (
            "a second result for an effect",
            full(&|c| {
                c.effects.push(EffectRecord {
                    result: Some(json!({"value": {"revision": "rev_3"}})),
                    ..done.clone()
                })
            }),
            Box::new(is_rejected),
        ),
        (
            "other content under an artifact reference",
            full(&|c| c.artifacts.push(other_content.clone())),
            Box::new(is_rejected),
        ),
        (
            "a stale version",
            full(&|c| c.expected_version = 0),
            Box::new(mismatch(0, 1)),
        ),
        (
            "another owner's lease",
            full(&|c| {
                c.owner = OTHER.to_owned();
                c.now_ms = 10;
            }),
            Box::new(is_owned),
        ),
    ];
    for (name, wrong, expected) in cases {
        fails(store.commit(wrong).await, expected, name)?;
        let after = snapshot(store, &run, &effects, &references).await?;
        same(
            &after,
            &before,
            &format!("the run after a commit with {name}"),
        )?;
    }
    fails(
        store.put_artifact(&run, other_content).await,
        is_rejected,
        "put_artifact with other content",
    )?;
    same(
        &snapshot(store, &run, &effects, &references).await?,
        &before,
        "the run after a refused put_artifact",
    )?;
    // The same commit without the fault applies entirely.
    same(
        &ok(store.commit(full(&|_| {})).await, "commit")?,
        &2,
        "commit",
    )?;
    let after = snapshot(store, &run, &effects, &references).await?;
    same(&after.events.len(), &3, "events")?;
    same(&after.effects[1], &Some(fresh_effect), "the new effect")?;
    same(
        &after.artifacts[1],
        &Some(fresh_artifact),
        "the new artifact",
    )?;
    same(
        &after.stored.map(|stored| stored.lease),
        &Some(None),
        "`Release` gives the lease up",
    )?;
    Ok(())
}

async fn effect_records(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_effects");
    let intent = effect(&run, 0);
    fails(
        store.effect(&run, &intent.effect).await,
        is_not_found,
        "effect of a missing run",
    )?;
    created(store, &run, 0, None).await?;
    same(
        &ok(store.effect(&run, &intent.effect).await, "effect")?,
        &None,
        "an effect never written",
    )?;
    let started = EffectRecord {
        started: Some(call(1)),
        ..intent.clone()
    };
    let restarted = EffectRecord {
        started: Some(call(2)),
        ..intent.clone()
    };
    let done = EffectRecord {
        result: Some(json!({"value": {"revision": "rev_2"}, "evidence": []})),
        ..restarted.clone()
    };
    let mut version = 1;
    // Intent, started mark, a second attempt, the result, and the same result again.
    for (name, record) in [
        ("the intent", &intent),
        ("the started mark", &started),
        ("a second attempt", &restarted),
        ("the result", &done),
        ("the same result again", &done),
    ] {
        let mut write = commit(&run, version, record_with(version));
        write.effects = vec![record.clone()];
        version = ok(store.commit(write).await, name)?;
        same(
            &ok(store.effect(&run, &intent.effect).await, "effect")?,
            &Some(record.clone()),
            name,
        )?;
    }
    for (name, record) in [
        (
            "another result",
            EffectRecord {
                result: Some(json!({"error": {"code": "tool_failed", "message": "no"}})),
                ..done.clone()
            },
        ),
        ("a record without the result", restarted.clone()),
        (
            "another started mark with the result",
            EffectRecord {
                started: Some(call(3)),
                ..done.clone()
            },
        ),
    ] {
        let mut write = commit(&run, version, record_with(version));
        write.effects = vec![record];
        fails(store.commit(write).await, is_rejected, name)?;
        same(
            &ok(store.effect(&run, &intent.effect).await, "effect")?,
            &Some(done.clone()),
            &format!("the effect after {name}"),
        )?;
    }
    // Effects are per run.
    let elsewhere = run_id("run_effects_other");
    created(store, &elsewhere, 0, None).await?;
    same(
        &ok(store.effect(&elsewhere, &intent.effect).await, "effect")?,
        &None,
        "the effect seen from another run",
    )?;
    let mut write = commit(&elsewhere, 1, json!({}));
    write.effects = vec![EffectRecord {
        result: Some(json!({"value": 2})),
        ..intent.clone()
    }];
    ok(
        store.commit(write).await,
        "an effect of the same ID in another run",
    )?;
    same(
        &ok(store.effect(&run, &intent.effect).await, "effect")?,
        &Some(done),
        "the effect of the first run",
    )?;
    Ok(())
}

/// An artifact with `content` under the reference of `artifact`: other content under one
/// reference. Its descriptor tells the truth about `content` (size and digest), so that a store
/// may refuse a descriptor that contradicts its content (as `reins-sqlite` does, to tell a damaged
/// artifact from an intact one) and still pass these checks.
fn under_reference(artifact: &ArtifactRecord, content: &[u8]) -> ArtifactRecord {
    let mut other = ArtifactRecord::new(
        artifact.descriptor.kind,
        artifact.descriptor.media_type.as_deref(),
        content.to_vec(),
    );
    other.descriptor.reference = artifact.descriptor.reference.clone();
    other
}

fn record_with(version: u64) -> Value {
    record("running", version)
}

async fn artifacts(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_artifacts");
    let bytes: Vec<u8> = (0..=255u8).chain((0..=255u8).rev()).collect();
    let binary = ArtifactRecord::new(ArtifactKind::Binary, None, bytes);
    let empty = ArtifactRecord::new(ArtifactKind::Text, Some("text/plain"), Vec::new());
    let json = ArtifactRecord::json(&json!({"patch": "--- a/x\n+++ b/x\n", "ünïcode": "✓"}));
    let reference = binary.descriptor.reference.as_str().to_owned();
    fails(
        store.artifact(&run, &reference).await,
        is_not_found,
        "artifact of a missing run",
    )?;
    fails(
        store.put_artifact(&run, binary.clone()).await,
        is_not_found,
        "put_artifact to a missing run",
    )?;
    let mut first = commit(&run, 0, json!({}));
    first.artifacts = vec![binary.clone(), empty.clone()];
    ok(store.create(first).await, "create")?;
    for artifact in [&binary, &empty] {
        same(
            &ok(
                store
                    .artifact(&run, artifact.descriptor.reference.as_str())
                    .await,
                "artifact",
            )?,
            &Some(artifact.clone()),
            "an artifact of a commit",
        )?;
    }
    same(
        &ok(
            store.artifact(&run, "json_0000000000000000").await,
            "artifact",
        )?,
        &None,
        "an artifact never stored",
    )?;

    ok(store.put_artifact(&run, json.clone()).await, "put_artifact")?;
    ok(
        store.put_artifact(&run, json.clone()).await,
        "put_artifact of the same content again",
    )?;
    same(
        &ok(
            store
                .artifact(&run, json.descriptor.reference.as_str())
                .await,
            "artifact",
        )?,
        &Some(json.clone()),
        "an artifact stored outside a commit",
    )?;
    same(
        &loaded(store, &run).await?.version,
        &1,
        "put_artifact does not change the version",
    )?;
    let forged = under_reference(&binary, b"other");
    fails(
        store.put_artifact(&run, forged.clone()).await,
        is_rejected,
        "put_artifact with other content",
    )?;
    let mut again = commit(&run, 1, json!({}));
    again.artifacts = vec![forged.clone()];
    fails(
        store.commit(again).await,
        is_rejected,
        "commit with other content",
    )?;
    let mut same_content = commit(&run, 1, json!({}));
    same_content.artifacts = vec![binary.clone(), json.clone()];
    ok(
        store.commit(same_content).await,
        "commit of artifacts stored already",
    )?;
    same(
        &ok(store.artifact(&run, &reference).await, "artifact")?,
        &Some(binary.clone()),
        "the artifact after attempts to change it",
    )?;

    // Artifacts are per run.
    let elsewhere = run_id("run_artifacts_other");
    ok(
        store.create(commit(&elsewhere, 0, json!({}))).await,
        "create",
    )?;
    same(
        &ok(store.artifact(&elsewhere, &reference).await, "artifact")?,
        &None,
        "the artifact seen from another run",
    )?;
    ok(
        store.put_artifact(&elsewhere, forged.clone()).await,
        "the same reference with other content in another run",
    )?;
    same(
        &ok(store.artifact(&elsewhere, &reference).await, "artifact")?,
        &Some(forged),
        "the artifact of the other run",
    )?;
    same(
        &ok(store.artifact(&run, &reference).await, "artifact")?,
        &Some(binary),
        "the artifact of the first run",
    )?;
    Ok(())
}

async fn lease(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_lease");
    fails(
        store.acquire(&run, OWNER, 0, 10).await,
        is_not_found,
        "acquire on a missing run",
    )?;
    fails(
        store.release(&run, OWNER).await,
        is_not_found,
        "release on a missing run",
    )?;
    created(store, &run, 1, Some(100)).await?;
    let lease_of = |owner: &str, until: u64| {
        Some(Lease {
            owner: owner.to_owned(),
            expires_at_ms: until,
        })
    };

    fails(
        store.acquire(&run, OTHER, 50, 150).await,
        is_owned,
        "acquire while another owner holds the lease",
    )?;
    let mut intruder = commit(&run, 1, record("running", 1));
    intruder.owner = OTHER.to_owned();
    intruder.now_ms = 99;
    fails(
        store.commit(intruder.clone()).await,
        is_owned,
        "commit while another owner holds the lease",
    )?;
    let mut stale = intruder.clone();
    stale.expected_version = 0;
    fails(
        store.commit(stale.clone()).await,
        mismatch(0, 1),
        "the version is checked before the lease",
    )?;
    stale.force = true;
    fails(
        store.commit(stale).await,
        mismatch(0, 1),
        "`force` does not skip the version check",
    )?;
    intruder.force = true;
    same(
        &ok(store.commit(intruder).await, "a forced commit")?,
        &2,
        "a forced commit",
    )?;
    same(
        &loaded(store, &run).await?.lease,
        &lease_of(OWNER, 100),
        "a forced commit that keeps the lease",
    )?;

    // The owner renews; renewing does not change the version.
    same(
        &ok(store.acquire(&run, OWNER, 60, 300).await, "renew")?,
        &2,
        "acquire returns the version",
    )?;
    let stored = loaded(store, &run).await?;
    same(
        &(stored.version, stored.lease),
        &(2, lease_of(OWNER, 300)),
        "a renewed lease",
    )?;
    let mut own = commit(&run, 2, record("running", 2));
    own.now_ms = 299;
    same(
        &ok(store.commit(own).await, "the owner commits")?,
        &3,
        "commit",
    )?;

    // A lease that expires at 300 no longer holds at 300.
    fails(
        store.acquire(&run, OTHER, 299, 400).await,
        is_owned,
        "acquire one millisecond before expiry",
    )?;
    same(
        &ok(
            store.acquire(&run, OTHER, 300, 400).await,
            "acquire at expiry",
        )?,
        &3,
        "acquire at expiry",
    )?;
    same(
        &loaded(store, &run).await?.lease,
        &lease_of(OTHER, 400),
        "the lease taken over",
    )?;

    // Release by someone who does not hold it changes nothing.
    ok(store.release(&run, OWNER).await, "release by a non-owner")?;
    same(
        &loaded(store, &run).await?.lease,
        &lease_of(OTHER, 400),
        "the lease after a release by a non-owner",
    )?;
    ok(store.release(&run, OTHER).await, "release")?;
    same(&loaded(store, &run).await?.lease, &None, "a released lease")?;
    same(
        &loaded(store, &run).await?.version,
        &3,
        "acquire and release do not change the version",
    )?;

    // A commit with `Hold` takes the lease for its owner; with `Release` gives it up.
    let mut take = commit(&run, 3, record("running", 3));
    take.owner = OTHER.to_owned();
    take.now_ms = 500;
    take.lease = LeaseChange::Hold { until_ms: 600 };
    ok(store.commit(take).await, "commit with Hold")?;
    same(
        &loaded(store, &run).await?.lease,
        &lease_of(OTHER, 600),
        "the lease of a commit with Hold",
    )?;
    let mut forced_hold = commit(&run, 4, record("running", 4));
    forced_hold.now_ms = 550;
    forced_hold.force = true;
    forced_hold.lease = LeaseChange::Hold { until_ms: 700 };
    ok(store.commit(forced_hold).await, "a forced commit with Hold")?;
    same(
        &loaded(store, &run).await?.lease,
        &lease_of(OWNER, 700),
        "a forced commit with Hold takes the lease",
    )?;
    let mut give_up = commit(&run, 5, record("awaiting_approval", 5));
    give_up.now_ms = 600;
    give_up.lease = LeaseChange::Release;
    ok(store.commit(give_up).await, "commit with Release")?;
    same(&loaded(store, &run).await?.lease, &None, "after Release")?;
    // Without a lease, anyone may commit and acquire.
    let mut anyone = commit(&run, 6, record("running", 6));
    anyone.owner = OTHER.to_owned();
    anyone.now_ms = 600;
    ok(store.commit(anyone).await, "commit without a lease")?;
    same(
        &ok(store.acquire(&run, OWNER, 600, u64::MAX).await, "acquire")?,
        &7,
        "acquire",
    )?;
    same(
        &loaded(store, &run).await?.lease,
        &lease_of(OWNER, u64::MAX),
        "a lease until the end of time",
    )?;
    fails(
        store.acquire(&run, OTHER, u64::MAX - 1, u64::MAX).await,
        is_owned,
        "acquire while a lease until the end of time holds",
    )?;
    Ok(())
}

async fn head(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_head");
    created(store, &run, 1, Some(100)).await?;
    let mut version = 1;
    let records = [
        json!({"status": "awaiting_approval"}),
        json!({"status": "awaiting_input", "seq": 1}),
        json!({"status": "not_a_status"}),
        json!({"status": 7}),
        json!({}),
        json!({"status": "running"}),
        json!({"status": "cancelled"}),
    ];
    let expected = [
        Some(RunStatus::AwaitingApproval),
        Some(RunStatus::AwaitingInput),
        None,
        None,
        None,
        Some(RunStatus::Running),
        Some(RunStatus::Cancelled),
    ];
    let check = |stored: &StoredRun, head: &Option<RunHead>, what: &str| {
        same(head, &Some(RunHead::of(stored)), what)
    };
    let stored = loaded(store, &run).await?;
    check(
        &stored,
        &ok(store.head(&run).await, "head")?,
        "head of a new run",
    )?;
    same(
        &stored.lease.is_some(),
        &true,
        "the lease of a new run is in its head",
    )?;
    for (index, (record, status)) in records.iter().zip(expected).enumerate() {
        let mut next = commit(&run, version, record.clone());
        next.events = vec![event(&run, version + 1)];
        if index % 2 == 1 {
            next.lease = LeaseChange::Release;
        }
        version = ok(store.commit(next).await, "commit")?;
        let stored = loaded(store, &run).await?;
        let head = ok(store.head(&run).await, "head")?;
        check(&stored, &head, &format!("head with the record {record}"))?;
        same(
            &head.map(|head| head.status),
            &Some(status),
            &format!("the status of {record}"),
        )?;
    }
    same(
        &ok(store.head(&run).await, "head")?.map(|head| (head.version, head.seq)),
        &Some((8, 8)),
        "version and seq in the head",
    )?;
    Ok(())
}

async fn runs_and_active_runs(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    same(
        &ok(store.runs().await, "runs")?,
        &Vec::new(),
        "runs of an empty store",
    )?;
    same(
        &ok(store.active_runs().await, "active_runs")?,
        &Vec::new(),
        "active runs of an empty store",
    )?;
    let statuses = [
        ("run_a", Some("running")),
        ("run_b", Some("completed")),
        ("run_c", None),
        ("run_d", Some("failed")),
        ("run_e", Some("awaiting_input")),
        ("run_f", Some("cancelled")),
        ("run_g", Some("awaiting_approval")),
        ("run_h", Some("not_a_status")),
    ];
    for (name, status) in statuses {
        let record = match status {
            Some(status) => json!({"status": status}),
            None => json!({"state": {}}),
        };
        ok(
            store.create(commit(&run_id(name), 0, record)).await,
            "create",
        )?;
    }
    let set = |runs: Vec<RunId>| -> BTreeSet<String> {
        runs.into_iter()
            .map(|run| run.as_str().to_owned())
            .collect()
    };
    let names = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    };
    let all = names(&statuses.map(|(name, _)| name));
    same(&set(ok(store.runs().await, "runs")?), &all, "runs")?;
    same(
        &set(ok(store.active_runs().await, "active_runs")?),
        &names(&["run_a", "run_c", "run_e", "run_g", "run_h"]),
        "active runs (not completed, failed or cancelled; no status counts as active)",
    )?;
    // A run that ends leaves the active runs; nothing brings an ended run back but a commit.
    ok(
        store
            .commit(commit(&run_id("run_a"), 1, json!({"status": "completed"})))
            .await,
        "commit",
    )?;
    ok(
        store
            .commit(commit(&run_id("run_b"), 1, json!({"status": "running"})))
            .await,
        "commit",
    )?;
    same(
        &set(ok(store.active_runs().await, "active_runs")?),
        &names(&["run_b", "run_c", "run_e", "run_g", "run_h"]),
        "active runs after status changes",
    )?;
    same(
        &set(ok(subject.other.active_runs().await, "active_runs")?),
        &names(&["run_b", "run_c", "run_e", "run_g", "run_h"]),
        "active runs through the other handle",
    )?;
    same(
        &set(ok(store.runs().await, "runs")?),
        &all,
        "runs after commits",
    )?;
    Ok(())
}

/// JSON that is easy to get wrong in a round trip through text: floats that need every digit,
/// integers at the edges of 64 bits, Unicode, escapes, deep nesting and long strings.
fn tricky() -> Value {
    let mut deep = json!("bottom");
    for level in 0..100 {
        deep = if level % 2 == 0 {
            json!([deep])
        } else {
            json!({"level": deep})
        };
    }
    json!({
        "floats": [
            0.1, 0.2, 0.30000000000000004, 1.0715660391465826e-75, 5e-324, 2.2250738585072014e-308,
            1.7976931348623157e308, -1.5, 1e21, 1e-7, 123456789.12345679, 4.35, 0.0, 1.0
        ],
        "integers": [0, 1, -1, i64::MIN, i64::MAX, u64::MAX, 9007199254740993u64],
        "strings": [
            "", " ", "ünïcödé", "日本語", "עברית", "e\u{301}", "😀🧪", "\u{0}", "\u{1f}", "\u{7f}",
            "quote \" backslash \\ slash / newline \n tab \t", "\u{2028}\u{2029}", "\u{feff}"
        ],
        "empty": {"object": {}, "array": [], "null": null, "false": false, "true": true},
        "deep": deep,
        "long": "x".repeat(1 << 20),
    })
}

async fn values_round_trip(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let run = run_id("run_values");
    let value = tricky();
    let mut first = commit(
        &run,
        0,
        json!({"status": "running", "state": value.clone()}),
    );
    let mut tricky_event = event(&run, 1);
    tricky_event["data"] = value.clone();
    first.events = vec![tricky_event.clone()];
    first.effects = vec![EffectRecord {
        started: Some(call(1)),
        result: Some(json!({"value": value.clone()})),
        ..effect(&run, 0)
    }];
    ok(store.create(first.clone()).await, "create")?;
    for handle in [&subject.store, &subject.other] {
        let stored = loaded(handle.as_ref(), &run).await?;
        ensure!(
            stored.record == first.record,
            "the record did not round trip: {}",
            difference(&stored.record, &first.record)
        );
        let events = all_events(handle.as_ref(), &run).await?;
        ensure!(
            events == vec![tricky_event.clone()],
            "the event did not round trip: {}",
            difference(&events[0], &tricky_event)
        );
        same(
            &ok(
                handle.effect(&run, &first.effects[0].effect).await,
                "effect",
            )?,
            &Some(first.effects[0].clone()),
            "the effect record",
        )?;
    }
    Ok(())
}

/// A parent waiting in a `join` for one ended and one admitted child, and the child's own
/// record (revision 1.4): the members `parent`, `children` and `child_usage` and the phase
/// `join` read back as they were written, from both handles.
fn family() -> Result<(RunRecord, RunRecord), String> {
    use crate::controller::Decision;
    use crate::record::{ChildRecord, ParentLink, WorkspaceRecord};
    use crate::reducer::{self, Input, NewRun};
    use crate::workspace::RevisionSource;
    use reins_protocol::capability::CapabilitySet;
    use reins_protocol::common::{TerminalStatus, Usage};
    use reins_protocol::host::Task;
    use reins_protocol::ident::{Name, RevisionId, WorkspaceId};

    let name = |text: &str| Name::new(text).map_err(|error| error.to_string());
    let config = |grants: Value| {
        serde_json::from_value(json!({
            "version": 1, "controller": {"kind": "builtin", "name": "planner"},
            "grants": grants, "budget": {"max_steps": 20, "max_tokens": 1000}
        }))
        .map_err(|error| error.to_string())
    };
    let workspace = WorkspaceRecord::new(
        WorkspaceId::new("ws_1").map_err(|error| error.to_string())?,
        RevisionId::new("rev_base").map_err(|error| error.to_string())?,
    );
    let reduce = |record: &RunRecord, input: Input| {
        reducer::reduce(record, input, 7)
            .map(|reduced| reduced.record)
            .map_err(|error| format!("the reducer refused an input: {error:?}"))
    };
    let decision = |action: Value| -> Result<Decision, String> {
        Ok(Decision::new(
            Default::default(),
            serde_json::from_value(action).map_err(|error| error.to_string())?,
        ))
    };
    let parent_run = run_id("run_family");
    let mut parent = reducer::start(
        NewRun {
            run: parent_run.clone(),
            task: Task::new(json!({"goal": "fan out"})),
            config: config(json!(["fs.read", "fs.write"]))?,
            controller: name("planner")?,
            capabilities: CapabilitySet::all(),
            workspace: Some(workspace.clone()),
            parent: None,
        },
        5,
    )
    .record;
    parent = reduce(
        &parent,
        Input::Decided {
            decision: decision(json!({"type": "spawn", "children": [
                {"key": "a", "input": 1}, {"key": "b", "input": 2, "grants": ["fs.read"]}
            ]}))?,
            facts: None,
        },
    )?;
    let effect = EffectId::new("run_family/0").map_err(|error| error.to_string())?;
    let source = RevisionSource::new(
        parent_run.clone(),
        workspace.id.clone(),
        workspace.base_revision.clone(),
    );
    let mut children = Vec::new();
    for (key, steps, tokens, grants) in [
        ("a", 5, 333, json!(["fs.read", "fs.write"])),
        ("b", 5, 333, json!(["fs.read"])),
    ] {
        let plan = serde_json::from_value(json!({
            "controller": "planner", "budget": {"max_steps": steps, "max_tokens": tokens},
            "grants": grants, "capabilities": ["children", "verify"],
            "source": source
        }))
        .map_err(|error| error.to_string())?;
        children.push(ChildRecord::planned(
            run_id(&format!("run_family/0/{key}")),
            name(key)?,
            effect.clone(),
            plan,
        ));
    }
    parent = reduce(&parent, Input::SpawnPlanned { children })?;
    parent = reduce(
        &parent,
        Input::Spawned {
            failed: Vec::new(),
            slots: 4,
        },
    )?;
    parent = reduce(
        &parent,
        Input::ChildEnded {
            run: run_id("run_family/0/a"),
            status: TerminalStatus::Completed,
            usage: Usage {
                steps: 3,
                input_tokens: 40,
                output_tokens: 2,
                cost_usd: 0.125,
                elapsed_ms: 9,
            },
            error: None,
            slots: 4,
        },
    )?;
    parent = reduce(
        &parent,
        Input::Decided {
            decision: decision(json!({"type": "join"}))?,
            facts: None,
        },
    )?;
    let child = reducer::start(
        NewRun {
            run: run_id("run_family/0/b"),
            task: Task::new(json!(2)),
            config: config(json!(["fs.read"]))?,
            controller: name("planner")?,
            capabilities: CapabilitySet::all(),
            workspace: Some(WorkspaceRecord {
                source: Some(source),
                ..workspace
            }),
            parent: Some(ParentLink::new(parent_run, name("b")?, effect, 1)),
        },
        6,
    )
    .record;
    Ok((parent, child))
}

async fn child_run_records_round_trip(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let (parent, child) = family()?;
    ensure!(
        matches!(parent.phase, crate::record::Phase::Join { .. }),
        "the parent is not joining: {:?}",
        parent.phase
    );
    for (index, record) in [&parent, &child].into_iter().enumerate() {
        let value = serde_json::to_value(record).map_err(|error| error.to_string())?;
        let mut first = commit(&record.run, 0, value.clone());
        first.events = vec![event(&record.run, 1)];
        ok(store.create(first).await, "create")?;
        // A second version, as the engine writes the next step.
        ok(
            store.commit(commit(&record.run, 1, value.clone())).await,
            "commit",
        )?;
        for handle in [&subject.store, &subject.other] {
            let stored = loaded(handle.as_ref(), &record.run).await?;
            ensure!(
                stored.record == value,
                "record {index} did not round trip: {}",
                difference(&stored.record, &value)
            );
            let read: RunRecord =
                serde_json::from_value(stored.record).map_err(|error| error.to_string())?;
            same(&read, record, "the run record read back")?;
            same(&read.parent, &record.parent, "the parent link")?;
            same(&read.children, &record.children, "the children")?;
            same(
                &read.child_usage,
                &record.child_usage,
                "the children's usage",
            )?;
            same(&read.reserved(), &record.reserved(), "the reservation")?;
        }
    }
    same(
        &child.parent.as_ref().map(|link| link.depth),
        &Some(1),
        "the child's depth",
    )?;
    let runs: BTreeSet<RunId> = ok(store.runs().await, "runs")?.into_iter().collect();
    ensure!(
        runs.contains(&parent.run) && runs.contains(&child.run),
        "runs does not list both: {runs:?}"
    );
    Ok(())
}

/// The first difference between two JSON values, as a JSON pointer and both sides.
fn difference(actual: &Value, expected: &Value) -> String {
    fn walk(actual: &Value, expected: &Value, path: &mut String) -> Option<String> {
        match (actual, expected) {
            (Value::Object(left), Value::Object(right)) => {
                for (key, value) in right {
                    let length = path.len();
                    path.push('/');
                    path.push_str(key);
                    match left.get(key) {
                        Some(other) => {
                            if let Some(found) = walk(other, value, path) {
                                return Some(found);
                            }
                        }
                        None => return Some(format!("{path}: missing")),
                    }
                    path.truncate(length);
                }
                left.keys()
                    .find(|key| !right.contains_key(*key))
                    .map(|key| format!("{path}/{key}: unexpected"))
            }
            (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
                for (index, (other, value)) in left.iter().zip(right).enumerate() {
                    let length = path.len();
                    path.push_str(&format!("/{index}"));
                    if let Some(found) = walk(other, value, path) {
                        return Some(found);
                    }
                    path.truncate(length);
                }
                None
            }
            _ if actual == expected => None,
            _ => {
                let show = |value: &Value| {
                    let text = value.to_string();
                    if text.len() > 80 {
                        let mut end = 80;
                        while !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        format!("{}… ({} bytes)", &text[..end], text.len())
                    } else {
                        text
                    }
                };
                Some(format!(
                    "{path}: expected {}, found {}",
                    show(expected),
                    show(actual)
                ))
            }
        }
    }
    walk(actual, expected, &mut String::new()).unwrap_or_else(|| "no difference".to_owned())
}

async fn handles_share_data(subject: Subject) -> Outcome {
    let (one, two) = (subject.store.as_ref(), subject.other.as_ref());
    let run = run_id("run_shared");
    created(one, &run, 1, Some(100)).await?;
    same(
        &loaded(two, &run).await?,
        &loaded(one, &run).await?,
        "the run through the other handle",
    )?;
    let mut through_two = commit(&run, 1, record("running", 1));
    through_two.events = vec![event(&run, 2)];
    through_two.effects = vec![effect(&run, 0)];
    through_two.artifacts = vec![ArtifactRecord::json(&json!({"shared": 1}))];
    ok(
        two.commit(through_two.clone()).await,
        "commit through the other handle",
    )?;
    same(
        &all_events(one, &run).await?,
        &events(&run, 1..=2),
        "events",
    )?;
    same(
        &ok(
            one.effect(&run, &through_two.effects[0].effect).await,
            "effect",
        )?,
        &Some(through_two.effects[0].clone()),
        "an effect written through the other handle",
    )?;
    same(
        &ok(
            one.artifact(&run, through_two.artifacts[0].descriptor.reference.as_str())
                .await,
            "artifact",
        )?,
        &Some(through_two.artifacts[0].clone()),
        "an artifact written through the other handle",
    )?;
    same(
        &ok(one.head(&run).await, "head")?.map(|head| head.version),
        &Some(2),
        "the head after a commit through the other handle",
    )?;

    // Both handles read version 2; the first commit wins, the second is refused.
    let mut first = commit(&run, 2, record("running", 2));
    first.events = vec![event(&run, 3)];
    let mut second = first.clone();
    second.record = record("running", 99);
    ok(
        one.commit(first).await,
        "the first of two commits on version 2",
    )?;
    fails(
        two.commit(second).await,
        mismatch(2, 3),
        "the second of two commits on version 2",
    )?;
    same(
        &loaded(two, &run).await?.record,
        &record("running", 2),
        "the record of the winner",
    )?;

    // The lease taken through one handle keeps the other out.
    fails(
        two.acquire(&run, OTHER, 50, 150).await,
        is_owned,
        "acquire through the other handle",
    )?;
    ok(one.release(&run, OWNER).await, "release")?;
    same(
        &ok(two.acquire(&run, OTHER, 50, 150).await, "acquire")?,
        &3,
        "acquire after a release through the other handle",
    )?;
    fails(
        one.acquire(&run, OWNER, 60, 160).await,
        is_owned,
        "acquire of a lease the other handle took",
    )?;
    Ok(())
}

async fn concurrent_writers(subject: Subject) -> Outcome {
    const WRITERS: u64 = 8;
    const APPENDS: u64 = 10;
    let handles = [subject.store.clone(), subject.other.clone()];
    let handle = |index: u64| handles[(index % 2) as usize].clone();

    // Many creates of one run: exactly one wins.
    let run = run_id("run_race");
    let mut tasks = Vec::new();
    for writer in 0..WRITERS {
        let store = handle(writer);
        let mut first = commit(&run, 0, json!({"creator": writer}));
        first.events = vec![event(&run, 1)];
        tasks.push(tokio::spawn(async move { store.create(first).await }));
    }
    let mut created = 0;
    for task in tasks {
        match task
            .await
            .map_err(|error| format!("a writer failed: {error}"))?
        {
            Ok(1) => created += 1,
            Err(StoreError::RunExists(_)) => {}
            other => return Err(format!("a racing create: unexpected outcome {other:?}")),
        }
    }
    same(&created, &1, "racing creates that succeed")?;

    // Many commits on one version: exactly one wins.
    let mut tasks = Vec::new();
    for writer in 0..WRITERS {
        let store = handle(writer);
        let mut next = commit(&run, 1, json!({"writer": writer}));
        next.events = vec![event(&run, 2)];
        tasks.push(tokio::spawn(async move { store.commit(next).await }));
    }
    let mut won = 0;
    for task in tasks {
        match task
            .await
            .map_err(|error| format!("a writer failed: {error}"))?
        {
            Ok(2) => won += 1,
            Err(StoreError::VersionMismatch {
                expected: 1,
                actual: 2,
            }) => {}
            other => return Err(format!("a racing commit: unexpected outcome {other:?}")),
        }
    }
    same(&won, &1, "racing commits that succeed")?;

    // Writers that retry on a conflict append every entry exactly once, in one contiguous log.
    let mut tasks = Vec::new();
    for writer in 0..WRITERS {
        let store = handle(writer);
        let run = run.clone();
        tasks.push(tokio::spawn(async move {
            let mut conflicts = 0u64;
            for append in 0..APPENDS {
                loop {
                    let Some(head) = store.head(&run).await? else {
                        return Err(StoreError::NotFound(run.clone()));
                    };
                    let mut next = commit(
                        &run,
                        head.version,
                        json!({"writer": writer, "append": append}),
                    );
                    next.events = vec![json!({
                        "type": "custom", "run": run.as_str(), "seq": head.seq + 1,
                        "name": "suite.append", "data": {"writer": writer, "append": append}
                    })];
                    match store.commit(next).await {
                        Ok(_) => break,
                        Err(StoreError::VersionMismatch { .. }) => conflicts += 1,
                        Err(other) => return Err(other),
                    }
                    tokio::task::yield_now().await;
                }
            }
            Ok(conflicts)
        }));
    }
    for task in tasks {
        task.await
            .map_err(|error| format!("a writer failed: {error}"))?
            .map_err(|error| format!("an appending writer failed: {error:?}"))?;
    }
    let log = all_events(subject.store.as_ref(), &run).await?;
    same(
        &(log.len() as u64),
        &(2 + WRITERS * APPENDS),
        "the length of the log",
    )?;
    for (index, event) in log.iter().enumerate() {
        same(
            &event["seq"].as_u64(),
            &Some(index as u64 + 1),
            "a seq of the log",
        )?;
    }
    for writer in 0..WRITERS {
        let mine: Vec<u64> = log
            .iter()
            .filter(|event| event["data"]["writer"] == json!(writer))
            .filter_map(|event| event["data"]["append"].as_u64())
            .collect();
        same(
            &mine,
            &(0..APPENDS).collect::<Vec<_>>(),
            &format!("the appends of writer {writer}, in order"),
        )?;
    }
    let stored = loaded(subject.other.as_ref(), &run).await?;
    same(
        &(stored.version, stored.seq),
        &(2 + WRITERS * APPENDS, 2 + WRITERS * APPENDS),
        "version and seq after the appends",
    )?;
    Ok(())
}

// ------------------------------------------------------------------------------------- retention

/// A final record that ended at `ended_ms` (`None`: before revision 1.4 recorded it).
fn ended(status: &str, ended_ms: Option<u64>) -> Value {
    let mut record = record(status, 1);
    if let Some(ended_ms) = ended_ms {
        record["ended_ms"] = json!(ended_ms);
    }
    record
}

fn names(runs: &[RunId]) -> Vec<String> {
    runs.iter().map(|run| run.as_str().to_owned()).collect()
}

fn texts(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// Every final run that ended before `before`, page after page of at most `limit` runs: each
/// page in run ID order after the cursor, the pages in order, and the listing ending.
async fn all_final_runs(
    store: &dyn Store,
    before: u64,
    limit: usize,
) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = Vec::new();
    let mut after: Option<RunId> = None;
    // A listing of the runs of this suite never needs more pages than there are runs plus one.
    for _ in 0..64 {
        let page = ok(
            store.final_runs(before, after.as_ref(), limit).await,
            "final_runs",
        )?;
        if page.runs.len() > limit {
            return Err(format!(
                "a page of {} runs for a limit of {limit}",
                page.runs.len()
            ));
        }
        for run in &page.runs {
            if after.as_ref().is_some_and(|after| run <= after)
                || found
                    .last()
                    .is_some_and(|last| run.as_str() <= last.as_str())
            {
                return Err(format!("{run} out of order after {after:?}"));
            }
            found.push(run.as_str().to_owned());
        }
        match page.next {
            None => return Ok(found),
            Some(next) => {
                if after.as_ref().is_some_and(|after| next <= *after)
                    || page.runs.last().is_some_and(|last| next < *last)
                {
                    return Err(format!("the cursor {next} does not go on after {after:?}"));
                }
                after = Some(next);
            }
        }
    }
    Err("the listing of final runs never ends".to_owned())
}

async fn final_runs_pages_by_end_time(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    same(
        &all_final_runs(store, u64::MAX, 10).await?,
        &Vec::<String>::new(),
        "final runs of an empty store",
    )?;
    let runs = [
        ("run_a", ended("completed", Some(100))),
        ("run_b", ended("failed", Some(300))),
        ("run_c", record("running", 0)),
        ("run_d", ended("cancelled", Some(200))),
        ("run_e", ended("completed", None)),
        ("run_f", ended("completed", Some(500))),
        // A record that is not final is never listed, whatever it holds.
        ("run_g", {
            let mut record = record("running", 0);
            record["ended_ms"] = json!(1);
            record
        }),
    ];
    // Created in an order other than the run IDs': the listing is in run ID order.
    for (name, record) in runs.iter().rev() {
        ok(
            store.create(commit(&run_id(name), 0, record.clone())).await,
            "create",
        )?;
    }
    // Every page size lists the same runs; a store with an index fills its pages (the first
    // page of two is run_a and run_b), one without may return shorter pages that go on.
    let listed =
        |before: u64, limit: usize| async move { all_final_runs(store, before, limit).await };
    for limit in [1, 2, 3, 10] {
        same(
            &listed(400, limit).await?,
            &texts(&["run_a", "run_b", "run_d"]),
            &format!("final runs that ended before 400, in run ID order, pages of {limit}"),
        )?;
        same(
            &listed(300, limit).await?,
            &texts(&["run_a", "run_d"]),
            "ended_ms must be strictly before the bound",
        )?;
        same(
            &listed(0, limit).await?,
            &Vec::<String>::new(),
            "nothing ended before 0",
        )?;
        same(
            &listed(u64::MAX, limit).await?,
            &texts(&["run_a", "run_b", "run_d", "run_f"]),
            "every final run with an end time",
        )?;
    }
    let first = ok(store.final_runs(400, None, 2).await, "final_runs")?;
    same(
        &names(&first.runs),
        &texts(&["run_a", "run_b"]),
        "the first page of two",
    )?;
    same(
        &first.next,
        &Some(run_id("run_b")),
        "the first page goes on",
    )?;
    let last = ok(
        store.final_runs(400, Some(&run_id("run_g")), 2).await,
        "final_runs",
    )?;
    same(&last.runs, &Vec::new(), "the page after the last run")?;
    same(
        &last.next,
        &None,
        "the page after the last run ends the listing",
    )?;
    let none = ok(store.final_runs(400, None, 0).await, "final_runs")?;
    same(&none.runs, &Vec::new(), "a limit of 0")?;
    // A run that becomes final is listed from then on.
    ok(
        store
            .commit(commit(&run_id("run_c"), 1, ended("failed", Some(50))))
            .await,
        "commit",
    )?;
    same(
        &listed(400, 10).await?,
        &texts(&["run_a", "run_b", "run_c", "run_d"]),
        "after run_c ended",
    )?;
    same(
        &all_final_runs(subject.other.as_ref(), 400, 10).await?,
        &texts(&["run_a", "run_b", "run_c", "run_d"]),
        "final runs through the other handle",
    )?;
    Ok(())
}

/// Whether the store deletes runs: deleting a run that does not exist succeeds exactly then.
async fn deletes(store: &dyn Store) -> Result<bool, String> {
    match store.delete_run(&run_id("run_never_created")).await {
        Ok(()) => Ok(true),
        Err(StoreError::Rejected(_)) => Ok(false),
        Err(error) => Err(format!(
            "delete_run of a missing run: unexpected outcome {error:?}"
        )),
    }
}

/// A run with events, an effect record and two artifacts, final when `status` is.
async fn populated(store: &dyn Store, run: &RunId, status: &str) -> Result<(), String> {
    let mut first = commit(run, 0, record("running", 0));
    first.events = events(run, 1..=3);
    first.effects = vec![effect(run, 1)];
    first.artifacts = vec![ArtifactRecord::json(&json!({"run": run.as_str()}))];
    ok(store.create(first).await, "create")?;
    ok(
        store
            .put_artifact(
                run,
                ArtifactRecord::new(ArtifactKind::Text, Some("text/plain"), b"note".to_vec()),
            )
            .await,
        "put_artifact",
    )?;
    let mut last = commit(run, 1, ended(status, Some(10)));
    last.events = events(run, 4..=4);
    ok(store.commit(last).await, "commit")?;
    Ok(())
}

async fn everything(store: &dyn Store, run: &RunId) -> Result<Snapshot, String> {
    let effect = effect(run, 1).effect;
    let json = ArtifactRecord::json(&json!({"run": run.as_str()}));
    let text = ArtifactRecord::new(ArtifactKind::Text, Some("text/plain"), b"note".to_vec());
    snapshot(
        store,
        run,
        &[effect],
        &[
            json.descriptor.reference.as_str(),
            text.descriptor.reference.as_str(),
        ],
    )
    .await
}

async fn delete_run_removes_everything_of_a_final_run(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let gone = run_id("run_deleted");
    let kept = run_id("run_kept");
    populated(store, &gone, "completed").await?;
    populated(store, &kept, "completed").await?;
    let kept_before = everything(store, &kept).await?;
    if !deletes(store).await? {
        let before = everything(store, &gone).await?;
        fails(
            store.delete_run(&gone).await,
            is_rejected,
            "delete_run of a store that does not delete runs",
        )?;
        same(
            &everything(store, &gone).await?,
            &before,
            "a refused deletion changes nothing",
        )?;
        return Ok(());
    }
    ok(store.delete_run(&gone).await, "delete_run of a final run")?;
    for handle in [store, subject.other.as_ref()] {
        same(
            &ok(handle.load(&gone).await, "load")?,
            &None,
            "load of a deleted run",
        )?;
        same(
            &ok(handle.head(&gone).await, "head")?,
            &None,
            "head of a deleted run",
        )?;
        fails(
            handle.events(&gone, 0, 10).await,
            is_not_found,
            "events of a deleted run",
        )?;
        fails(
            handle.effect(&gone, &effect(&gone, 1).effect).await,
            is_not_found,
            "an effect record of a deleted run",
        )?;
        fails(
            handle
                .artifact(
                    &gone,
                    ArtifactRecord::json(&json!({"run": gone.as_str()}))
                        .descriptor
                        .reference
                        .as_str(),
                )
                .await,
            is_not_found,
            "an artifact of a deleted run",
        )?;
        same(
            &names(&ok(handle.runs().await, "runs")?),
            &texts(&["run_kept"]),
            "runs after the deletion",
        )?;
        same(
            &all_final_runs(handle, u64::MAX, 10).await?,
            &texts(&["run_kept"]),
            "final runs after the deletion",
        )?;
    }
    same(
        &everything(store, &kept).await?,
        &kept_before,
        "another run is untouched",
    )?;
    // Nothing of the deleted run is left behind: the ID starts afresh.
    let mut again = commit(&gone, 0, record("running", 0));
    again.events = events(&gone, 1..=1);
    same(
        &ok(store.create(again).await, "create of a deleted run's ID")?,
        &1,
        "the version of a run created again",
    )?;
    same(
        &all_events(store, &gone).await?,
        &events(&gone, 1..=1),
        "the events of a run created again",
    )?;
    same(
        &ok(
            store.effect(&gone, &effect(&gone, 1).effect).await,
            "effect",
        )?,
        &None,
        "the effect records of a run created again",
    )?;
    Ok(())
}

async fn delete_run_refuses_a_running_run(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let supported = deletes(store).await?;
    let run = run_id("run_running");
    let mut first = commit(&run, 0, record("running", 0));
    first.events = events(&run, 1..=2);
    first.effects = vec![effect(&run, 1)];
    first.artifacts = vec![ArtifactRecord::json(&json!({"run": run.as_str()}))];
    first.lease = LeaseChange::Hold { until_ms: 1_000 };
    ok(store.create(first).await, "create")?;
    let before = everything(store, &run).await?;
    for status in ["running", "awaiting_approval", "awaiting_input"] {
        let version = loaded(store, &run).await?.version;
        ok(
            store
                .commit(commit(&run, version, record(status, version)))
                .await,
            "commit",
        )?;
        let before = everything(store, &run).await?;
        fails(
            store.delete_run(&run).await,
            is_rejected,
            &format!("delete_run of a run that is {status}"),
        )?;
        same(
            &everything(store, &run).await?,
            &before,
            "a refused deletion changes nothing",
        )?;
    }
    // A record without a status is not final either.
    let bare = run_id("run_bare");
    ok(
        store.create(commit(&bare, 0, json!({"state": {}}))).await,
        "create",
    )?;
    fails(
        store.delete_run(&bare).await,
        is_rejected,
        "delete_run of a run without a status",
    )?;
    same(
        &ok(store.load(&bare).await, "load")?.map(|stored| stored.version),
        &Some(1),
        "the run without a status is kept",
    )?;
    if supported {
        // Once final, it can be deleted.
        let version = loaded(store, &run).await?.version;
        ok(
            store
                .commit(commit(&run, version, ended("cancelled", Some(5))))
                .await,
            "commit",
        )?;
        ok(store.delete_run(&run).await, "delete_run once final")?;
        same(
            &ok(store.load(&run).await, "load")?,
            &None,
            "the run is gone",
        )?;
    } else {
        ensure!(
            everything(store, &run).await?.stored.is_some() && before.stored.is_some(),
            "the run is kept"
        );
    }
    Ok(())
}

async fn delete_run_is_idempotent(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let supported = deletes(store).await?;
    let run = run_id("run_twice");
    populated(store, &run, "failed").await?;
    if !supported {
        let before = everything(store, &run).await?;
        for attempt in ["first", "second"] {
            fails(
                store.delete_run(&run).await,
                is_rejected,
                &format!("the {attempt} deletion by a store that does not delete runs"),
            )?;
        }
        return same(
            &everything(store, &run).await?,
            &before,
            "refused deletions change nothing",
        );
    }
    ok(store.delete_run(&run).await, "the first deletion")?;
    ok(store.delete_run(&run).await, "the second deletion")?;
    ok(
        subject.other.delete_run(&run).await,
        "a deletion through the other handle",
    )?;
    same(
        &ok(store.load(&run).await, "load")?,
        &None,
        "the run is gone",
    )?;
    same(
        &ok(store.runs().await, "runs")?,
        &Vec::new(),
        "no run is left",
    )?;
    Ok(())
}

async fn reclaim_keeps_every_run(subject: Subject) -> Outcome {
    let store = subject.store.as_ref();
    let supported = deletes(store).await?;
    let runs = [run_id("run_r1"), run_id("run_r2"), run_id("run_r3")];
    for run in &runs {
        populated(store, run, "completed").await?;
    }
    ok(store.reclaim(0).await, "reclaim of no pages")?;
    if supported {
        ok(store.delete_run(&runs[1]).await, "delete_run")?;
    }
    let mut before = Vec::new();
    for run in &runs {
        before.push(everything(store, run).await);
    }
    ok(store.reclaim(1_000_000).await, "reclaim")?;
    ok(store.reclaim(1).await, "reclaim again")?;
    for (run, before) in runs.iter().zip(before) {
        let after = everything(store, run).await;
        same(&after, &before, &format!("{run} after reclaim"))?;
    }
    same(
        &all_final_runs(subject.other.as_ref(), u64::MAX, 10).await?,
        &if supported {
            texts(&["run_r1", "run_r3"])
        } else {
            texts(&["run_r1", "run_r2", "run_r3"])
        },
        "final runs after reclaim",
    )?;
    Ok(())
}
