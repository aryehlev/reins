//! Remote workers (protocol section 11.6): workers that connect to the runtime's HTTP endpoint
//! and *lease* the requests addressed to their name, instead of being child processes.
//!
//! [`Remote`] is the one registry of a runtime process. It holds
//!
//! * the announcement in effect for each remote worker name: what the worker provides and the
//!   capability set negotiated with it;
//! * one queue per name of the requests addressed to it (a `decide` for a controller it
//!   provides, an `invoke` for a tool or model it provides), oldest first;
//! * the leases: which worker may answer which request until when, and the leases that ended,
//!   remembered until the time they would have expired (and at least `lease_ms`), so that a
//!   duplicate or late answer is told apart from an unknown lease.
//!
//! The runtime's side of a request is a [`LeasedChannel`], the [`Channel`] of the controllers,
//! tools and models a run uses from a remote worker: its `call` queues the request and waits for
//! the answer a lease delivers. Dropping the call (the engine does at a deadline and on
//! cancellation) takes a queued request out of its queue and closes a leased one, so the
//! worker's next `renew`, `delta` or `reply` fails with `cancelled` or `deadline_exceeded`: the
//! reason the engine gave the call's token ([`StopReason`]), never a guess from timing.
//!
//! When a lease expires without an answer, a `decide`, a model call and a call of an idempotent
//! tool go back to the front of the queue with the same `id`; a call of a tool that is not
//! idempotent fails with `unknown_outcome`. Before the `Lease` of such a call is sent, the
//! runtime stores a mark in the run's artifacts ("leasing is writing"), at the fixed reference
//! `x-lease/<call id>`: the worker name, the principal, the SHA-256 of the lease ID (never the ID
//! itself) and whether the announcement negotiated the worker capability `durable_leases`. After
//! a restart, a call without a mark, which was only queued, runs again; a call with a mark
//! reconciles as unknown, unless the mark is durable: then [`Remote::restore`], which runs
//! before the endpoint serves, restores its lease, the worker's `renew`, `delta` and `reply` are
//! answered as before the restart, and its reply decides the reconciliation (section 11.6,
//! revision 1.4).
//!
//! Everything else lives in memory and ends with the process, as a pipe does: after a restart
//! every other earlier lease is unknown and `lease` answers `hello_required` until the worker
//! announces again. Every table is bounded (`http.limits`; restored leases by `leases_total`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::artifacts::Artifacts;
use reins_core::call::{CancelToken, DeltaSink, StopReason};
use reins_core::error::errors;
use reins_core::record::{Phase, RunRecord};
use reins_core::store::{ArtifactRecord, Store};
use reins_core::tool::{Reconciliation, ToolOutput};
use reins_protocol::adapter::{InvokeReply, WorkerAnnouncement, WorkerProvides};
use reins_protocol::capability::{select_version, CapabilitySet, WorkerCapability};
use reins_protocol::codec::{self, MessageClass, Receiver};
use reins_protocol::common::{ArtifactPut, RunStatus};
use reins_protocol::host::HostHelloResult;
use reins_protocol::http::LeaseExpiredReason;
use reins_protocol::http::MAX_BODY_BYTES;
use reins_protocol::ident::{ArtifactId, EffectId, RunId};
use reins_protocol::schema::{self, Definition};
use reins_protocol::{ErrorCode, ErrorObject};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, Notify};
use tokio::time::Instant;

use crate::log::Log;
use crate::peer::{payload, Outcome};
use crate::remote::{examine_reply, Channel, Request, Resend};
use crate::tasks::Tasks;
use crate::worker::{runtime_info, supported};

/// How many ended leases are remembered at most, as a multiple of `leases_total`. Beyond it the
/// oldest is forgotten early, and an answer to it is `unknown` instead of `answered` or
/// `expired`: still `lease_expired`, still without effect.
const ENDED_FACTOR: usize = 4;

/// The settings of the registry (from `http` and `http.limits`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RemoteSettings {
    /// `expires_in_ms` of every lease.
    pub lease_ms: u64,
    /// The longest `wait_ms` of `lease`.
    pub max_wait_ms: u64,
    /// Leases one principal holds at once.
    pub leases_per_principal: usize,
    /// Leases held at once.
    pub leases_total: usize,
    /// Requests waiting for one name.
    pub queued_per_worker: usize,
    /// Whether the runtime offers the capability `children` (`children.enabled`).
    pub children: bool,
}

/// The first member of `provides` that needs the worker capability `provide`, as a JSON
/// Pointer into the announcement (section 7.2, revision 1.4).
fn provide_member(provides: &WorkerProvides) -> Option<String> {
    if let Some(index) = provides
        .controllers
        .iter()
        .flatten()
        .position(|item| item.capabilities.is_some())
    {
        return Some(format!("/provides/controllers/{index}/capabilities"));
    }
    if let Some(index) = provides
        .models
        .iter()
        .flatten()
        .position(|item| item.features.is_some())
    {
        return Some(format!("/provides/models/{index}/features"));
    }
    if provides.context_builders.is_some() {
        return Some("/provides/context_builders".to_owned());
    }
    provides
        .observers
        .is_some()
        .then(|| "/provides/observers".to_owned())
}

/// Keep in `provides` the members of `provide` that it leaves out and `previous` has (section
/// 11.6, revision 1.4).
fn keep_provide_members(provides: &mut WorkerProvides, previous: &WorkerProvides) {
    for item in provides.controllers.iter_mut().flatten() {
        if item.capabilities.is_none() {
            item.capabilities = previous
                .controllers
                .iter()
                .flatten()
                .find(|old| old.name == item.name)
                .and_then(|old| old.capabilities.clone());
        }
    }
    for item in provides.models.iter_mut().flatten() {
        if item.features.is_none() {
            item.features = previous
                .models
                .iter()
                .flatten()
                .find(|old| old.name == item.name)
                .and_then(|old| old.features.clone());
        }
    }
    if provides.context_builders.is_none() {
        provides
            .context_builders
            .clone_from(&previous.context_builders);
    }
    if provides.observers.is_none() {
        provides.observers.clone_from(&previous.observers);
    }
}

/// An announcement in effect: what a remote worker provides, and the capability set
/// negotiated with it.
#[derive(Clone, Debug)]
pub(crate) struct Announcement {
    /// `base ∪ (announced ∩ supported)`.
    pub capabilities: CapabilitySet,
    /// The protocol capabilities the runtime listed in its response: what a controller's
    /// declared capabilities are intersected with (section 3.2). For an announcement read back
    /// from a run, every capability (it is not used to check requests: the announcement in
    /// effect is).
    pub offered: CapabilitySet,
    /// Whether the worker capability `provide` was negotiated (revision 1.4): the worker
    /// listed it, and its controllers may declare their capabilities.
    pub provide: bool,
    /// Whether the worker capability `durable_leases` was negotiated: the worker listed it (the
    /// runtime always does).
    pub durable_leases: bool,
    /// Whether the worker capability `policies` was negotiated (revision 1.4): the worker
    /// listed it, and may list `provides.policies`.
    pub policies: bool,
    /// Whether the worker capability `artifacts` was negotiated (revision 1.4): the requests
    /// leased under it may use the lease steps `artifact_read` and `artifact_put`.
    pub artifacts: bool,
    /// What it provides. When the worker negotiated `policies` without listing
    /// `provides.policies`, the policies of the announcement it replaced, if that one
    /// negotiated `policies` too.
    pub provides: WorkerProvides,
}

impl Announcement {
    /// The capability set that governs the runs of its controller `name`: the controller's own
    /// when it declared one (section 3.2, revision 1.4), otherwise the announcement's.
    pub(crate) fn controller_set(&self, name: &str) -> CapabilitySet {
        let declared = self
            .provides
            .controllers
            .iter()
            .flatten()
            .find(|item| item.name.as_str() == name)
            .and_then(|item| item.capabilities.as_deref());
        CapabilitySet::for_controller(self.capabilities, declared, &self.offered.to_names())
    }

    /// Whether it serves the policy `name`.
    pub(crate) fn serves_policy(&self, name: &str) -> bool {
        self.policies
            && self
                .provides
                .policies
                .iter()
                .flatten()
                .any(|item| item.name.as_str() == name)
    }

    /// Whether it provides the adapter capability `capability` (`tool:<name>`, `model:<name>`,
    /// `policy:<name>`, `context:<name>`, `observer:<name>`).
    fn provides(&self, capability: &str) -> bool {
        match capability.split_once(':') {
            Some(("tool", name)) => self
                .provides
                .tools
                .iter()
                .flatten()
                .any(|spec| spec.name.as_str() == name),
            Some(("model", name)) => self
                .provides
                .models
                .iter()
                .flatten()
                .any(|item| item.name.as_str() == name),
            Some(("policy", name)) => self.serves_policy(name),
            // Revision 1.4 (section 7.9): served when the announcement lists them, which it
            // does only when it negotiated `provide`.
            Some(("context", name)) => self
                .provides
                .context_builders
                .iter()
                .flatten()
                .any(|item| item.name.as_str() == name),
            Some(("observer", name)) => self
                .provides
                .observers
                .iter()
                .flatten()
                .any(|item| item.name.as_str() == name),
            _ => false,
        }
    }

    /// The announcement as it is stored with a run that uses it, for its recovery. The worker
    /// capabilities `durable_leases` and `policies` are listed with the others when they were
    /// negotiated.
    pub(crate) fn to_value(&self) -> Value {
        let mut names: Vec<String> = self
            .capabilities
            .to_names()
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect();
        if self.durable_leases {
            names.push(WorkerCapability::DurableLeases.as_str().to_owned());
        }
        if self.policies {
            names.push(WorkerCapability::Policies.as_str().to_owned());
        }
        if self.provide {
            names.push(WorkerCapability::Provide.as_str().to_owned());
        }
        if self.artifacts {
            names.push(WorkerCapability::Artifacts.as_str().to_owned());
        }
        json!({
            "capabilities": names,
            "provides": self.provides,
        })
    }

    /// An announcement stored with [`Announcement::to_value`].
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        let names: Vec<String> = serde_json::from_value(value.get("capabilities")?.clone()).ok()?;
        let provides = serde_json::from_value(value.get("provides")?.clone()).ok()?;
        Some(Self {
            durable_leases: names
                .iter()
                .any(|name| name == WorkerCapability::DurableLeases.as_str()),
            policies: names
                .iter()
                .any(|name| name == WorkerCapability::Policies.as_str()),
            provide: names
                .iter()
                .any(|name| name == WorkerCapability::Provide.as_str()),
            artifacts: names
                .iter()
                .any(|name| name == WorkerCapability::Artifacts.as_str()),
            capabilities: CapabilitySet::from_names(names),
            offered: CapabilitySet::all(),
            provides,
        })
    }
}

/// What a request is, for the checks at lease time and at the reply.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// A `decide`, with the capability set of its run and its deadline: the request's
    /// `deadline_ms` when the run negotiated `deadline`, else the run's decide deadline.
    Decide {
        capabilities: CapabilitySet,
        deadline_ms: u64,
    },
    /// An `invoke`, with its `deadline_ms`.
    Invoke { deadline_ms: u64 },
}

impl Kind {
    fn deadline_ms(self) -> u64 {
        match self {
            Kind::Decide { deadline_ms, .. } | Kind::Invoke { deadline_ms } => deadline_ms,
        }
    }

    fn decide(self) -> Option<CapabilitySet> {
        match self {
            Kind::Decide { capabilities, .. } => Some(capabilities),
            Kind::Invoke { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingState {
    /// In its worker's queue.
    Queued,
    /// Taken from the queue by a `lease` that is storing its mark.
    Leasing,
    /// Leased: the lease ID.
    Leased(String),
}

/// A request addressed to a remote worker name.
struct Pending {
    worker: String,
    id: String,
    kind: Kind,
    /// The adapter capability of an `invoke`.
    capability: Option<String>,
    /// The controller of a `decide`.
    controller: Option<String>,
    message: Value,
    resend: Resend,
    deltas: Option<DeltaSink>,
    /// The run whose mark is stored before the `Lease` is sent (a tool that is not idempotent).
    mark: Option<RunId>,
    reply: Option<oneshot::Sender<Outcome>>,
    queued_at: Instant,
    state: PendingState,
    /// The call's token, whose reason says why a dropped call was closed.
    cancel: Option<CancelToken>,
    /// What the lease steps `artifact_read` and `artifact_put` may read and create while the
    /// request is leased (section 7.10, revision 1.4).
    artifacts: Option<Artifacts>,
}

impl Pending {
    fn finish(&mut self, outcome: Outcome) {
        if let Some(deltas) = &self.deltas {
            deltas.close();
        }
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(outcome);
        }
    }
}

/// Why a leased request was closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Closed {
    Cancelled,
    Deadline(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseState {
    Active,
    Answered,
    Expired,
    Closed(Closed),
}

struct LeaseEntry {
    worker: String,
    pending: u64,
    principal: String,
    state: LeaseState,
    /// Whether the announcement it was granted under negotiated `artifacts` (revision 1.4).
    artifacts: bool,
    expires: Instant,
    /// When an ended lease may be forgotten.
    forget: Instant,
}

/// A lease restored after a restart of the runtime from its durable mark (section 11.6,
/// revision 1.4). It is known by the SHA-256 of its ID, the only part of the ID the store keeps.
struct Restored {
    worker: String,
    /// Only this principal may step on it.
    principal: String,
    /// The run and the `id` of the `invoke`, whose reconciliation the reply decides.
    run: RunId,
    id: String,
    /// `Active`, `Answered`, `Expired`, or `Closed` when the reconciliation stopped waiting or
    /// the run ended.
    state: LeaseState,
    expires: Instant,
    /// The latest time it may expire, however often it is renewed: the call's tool deadline
    /// after the restart, when a reconciliation that began at the restart stops waiting, and
    /// `lease_ms` more, so that such a reconciliation closes it first and tells the worker why.
    cap: Instant,
    /// When an ended lease may be forgotten: once its reply was taken, or at once when no reply
    /// is kept for a reconciliation.
    forget: Instant,
    /// The reply, or the error that answered the lease, until the reconciliation takes it.
    reply: Option<Result<Value, ErrorObject>>,
    /// Whether the reconciliation took the outcome: until then an answered lease is kept.
    taken: bool,
}

#[derive(Default)]
struct State {
    announcements: HashMap<String, Arc<Announcement>>,
    queues: HashMap<String, VecDeque<u64>>,
    notify: HashMap<String, Arc<Notify>>,
    pending: HashMap<u64, Pending>,
    leases: HashMap<String, LeaseEntry>,
    /// Ended leases, oldest first, for the bound on remembered leases.
    ended: VecDeque<String>,
    /// Leases held, by principal.
    held: HashMap<String, usize>,
    /// Leases held in total.
    active: usize,
    next: u64,
    /// The restored leases, by the SHA-256 of their ID (hexadecimal).
    restored: HashMap<String, Restored>,
}

impl State {
    fn notify(&mut self, worker: &str) -> Arc<Notify> {
        self.notify
            .entry(worker.to_owned())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    /// Hold a lease for `principal`.
    fn hold(&mut self, principal: &str) {
        *self.held.entry(principal.to_owned()).or_default() += 1;
        self.active += 1;
    }

    /// A lease `principal` held ended, or a place reserved for one was given back.
    fn release(&mut self, principal: &str) {
        if let Some(held) = self.held.get_mut(principal) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                self.held.remove(principal);
            }
        }
        self.active = self.active.saturating_sub(1);
    }

    /// A lease that was active ended: release what it held, remember it until `forget`.
    fn ended(&mut self, lease: &str, state: LeaseState, keep: Duration, cap: usize) {
        let Some(entry) = self.leases.get_mut(lease) else {
            return;
        };
        if entry.state != LeaseState::Active {
            return;
        }
        entry.state = state;
        let now = Instant::now();
        // Remembered until the time it would have expired, and `keep` longer.
        entry.forget = entry.expires.max(now) + keep;
        let principal = entry.principal.clone();
        self.release(&principal);
        self.ended.push_back(lease.to_owned());
        while self.ended.len() > cap {
            if let Some(oldest) = self.ended.pop_front() {
                if self
                    .leases
                    .get(&oldest)
                    .is_some_and(|entry| entry.state != LeaseState::Active)
                {
                    self.leases.remove(&oldest);
                }
            }
        }
    }
}

/// What `lease` found.
#[derive(Debug)]
pub(crate) enum Leased {
    /// A request: the `Lease` body.
    Granted(Value),
    /// Nothing within the wait: 204.
    Empty,
    /// The principal or the runtime holds as many leases as it may: 204 with `Retry-After`.
    Busy,
}

/// A remote-worker step on a lease.
pub(crate) enum Step {
    /// `delta`: the body and the defect [`codec::parse_body`] found in it.
    Delta(Map<String, Value>, Option<ErrorObject>),
    /// `renew`.
    Renew,
    /// `reply`: the body and its defect.
    Reply(Map<String, Value>, Option<ErrorObject>),
    /// `artifact_read` (revision 1.4): the reference of the path and the query.
    ArtifactRead {
        /// The artifact.
        reference: ArtifactId,
        /// Its run, when not the run of the leased request.
        run: Option<RunId>,
        /// The first byte.
        offset: Option<u64>,
        /// At most this many bytes.
        limit: Option<u64>,
    },
    /// `artifact_put` (revision 1.4): the body and its defect.
    ArtifactPut(Map<String, Value>, Option<ErrorObject>),
}

impl Step {
    fn is_artifact(&self) -> bool {
        matches!(self, Step::ArtifactRead { .. } | Step::ArtifactPut(..))
    }
}

/// The remote workers of one runtime process.
pub(crate) struct Remote {
    /// Whether the process serves the HTTP endpoint, where remote workers connect.
    enabled: bool,
    settings: RemoteSettings,
    store: Arc<dyn Store>,
    log: Log,
    state: Mutex<State>,
    stopping: AtomicBool,
    stop: Notify,
    /// Notified whenever a restored lease changes, for the reconciliations waiting for one.
    restored_changed: Notify,
    /// The requests that are being taken from their queues and leased.
    taking: Tasks,
    /// The leases that are watched until they may be forgotten.
    watching: Tasks,
}

fn lease_expired(reason: LeaseExpiredReason, lease: &str) -> ErrorObject {
    let message = match reason {
        LeaseExpiredReason::Unknown => "the runtime does not know this lease for this worker name",
        LeaseExpiredReason::Answered => "the lease was already answered",
        LeaseExpiredReason::Expired => "the lease expired before this arrived",
    };
    ErrorObject::new(ErrorCode::LeaseExpired, message)
        .with_data("reason", reason.as_str())
        .with_data("lease", lease)
}

fn closed_error(closed: Closed, lease: &str) -> ErrorObject {
    match closed {
        Closed::Cancelled => ErrorObject::new(
            ErrorCode::Cancelled,
            "the request of this lease was cancelled; stop working on it",
        )
        .with_data("lease", lease),
        Closed::Deadline(deadline_ms) => ErrorObject::new(
            ErrorCode::DeadlineExceeded,
            "the deadline of the request of this lease passed; stop working on it",
        )
        .with_data("deadline_ms", deadline_ms)
        .with_data("lease", lease),
    }
}

/// The error of a lease that is not active, or `None` when it is.
fn not_active(entry: &LeaseEntry, lease: &str) -> Option<ErrorObject> {
    match entry.state {
        LeaseState::Active => None,
        LeaseState::Answered => Some(lease_expired(LeaseExpiredReason::Answered, lease)),
        LeaseState::Expired => Some(lease_expired(LeaseExpiredReason::Expired, lease)),
        LeaseState::Closed(closed) => Some(closed_error(closed, lease)),
    }
}

/// A new lease ID: `lease_` and 144 random bits in hexadecimal.
fn new_lease_id() -> Result<String, ErrorObject> {
    let mut bytes = [0u8; 18];
    getrandom::fill(&mut bytes).map_err(|error| {
        ErrorObject::new(
            ErrorCode::Internal,
            format!("no random lease identifier is available: {error}"),
        )
    })?;
    let mut id = String::with_capacity(6 + 36);
    id.push_str("lease_");
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    Ok(id)
}

/// The size of the body of the `Lease` of `message` at its largest: its lease ID, the longest
/// `expires_in_ms`, and the request (whose `deadline_ms` only shrinks). `None` when the request
/// cannot be serialized at all.
fn lease_size(message: &Value) -> Option<usize> {
    let request = serde_json::to_vec(message).ok()?.len();
    let frame = json!({
        "lease": format!("lease_{}", "0".repeat(36)),
        "expires_in_ms": u64::MAX,
        "request": null,
    });
    let frame = serde_json::to_vec(&frame).ok()?.len() - "null".len();
    Some(frame + request)
}

/// The request `id` of the `invoke` of call `call` of `run` to a remote worker: the call ID
/// itself, as on a worker's pipe, so that it is the `call` of the run's events and evidence
/// (section 7.3). One worker name serves the requests of every run, and call IDs are unique
/// within a run only; a reply is matched to its request by the lease it is posted to, never by
/// `id` alone, and the mark of a call is keyed by its run and `id`.
pub(crate) fn leased_id(_run: &RunId, call: &str) -> String {
    call.to_owned()
}

/// The prefix of the fixed reference of the mark of a lease: `x-lease/<id>`, where `id` is the
/// request `id` of the leased `invoke` (the call ID; revision 1.4).
const LEASE_MARK_PREFIX: &str = "x-lease/";

/// The reference of the mark of the lease of the `invoke` `id`.
fn lease_mark_ref(id: &str) -> String {
    format!("{LEASE_MARK_PREFIX}{id}")
}

/// The SHA-256 of a lease ID in hexadecimal: all that a mark and a restored lease keep of it.
fn lease_digest(lease: &str) -> String {
    Sha256::digest(lease.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The mark stored before the `Lease` of the `invoke` `id` of `run`, of a tool that is not
/// idempotent, is sent: at the fixed reference `x-lease/<id>`, with the worker name, the
/// principal, the SHA-256 of the lease ID and whether the lease is durable (the announcement
/// negotiated `durable_leases`). When `x-lease/<id>` is not a valid reference, the mark of
/// revision 1.3, which is never durable.
fn lease_mark(
    run: &RunId,
    id: &str,
    worker: &str,
    principal: &str,
    lease: &str,
    durable: bool,
) -> ArtifactRecord {
    let mut record = ArtifactRecord::json(&json!({
        "worker": worker,
        "principal": principal,
        "lease_sha256": lease_digest(lease),
        "durable": durable,
    }));
    match lease_mark_ref(id).parse() {
        Ok(reference) => {
            record.descriptor.reference = reference;
            record
        }
        Err(_) => ArtifactRecord::json(&old_mark(run, id)),
    }
}

/// The mark of revision 1.3, still read for the runs it was stored with: content-addressed, so
/// its reference follows from the run and the request `id`, and it holds no lease.
fn old_mark(run: &RunId, id: &str) -> Value {
    json!({"reins_remote_lease": {"run": run, "request": id}})
}

/// The content of a mark at `x-lease/<id>`, as [`lease_mark`] writes it.
#[derive(Debug, Deserialize)]
struct LeaseMark {
    worker: String,
    principal: String,
    lease_sha256: String,
    durable: bool,
}

/// The output of a restored lease's reply that has a value, or `None` for an error reply or a
/// reply that does not fit the `invoke` reply.
fn restored_output(reply: Value) -> Option<ToolOutput> {
    let reply = payload(reply, Definition::INVOKE_REPLY).ok()?;
    let reply: InvokeReply = serde_json::from_value(reply).ok()?;
    Some(ToolOutput {
        value: reply.value,
        evidence: reply.evidence.unwrap_or_default(),
    })
}

fn lock(mutex: &Mutex<State>) -> MutexGuard<'_, State> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Remote {
    /// The registry of a process; `enabled` when it serves the HTTP endpoint.
    pub(crate) fn new(
        enabled: bool,
        settings: RemoteSettings,
        store: Arc<dyn Store>,
        log: Log,
    ) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            settings,
            store,
            log,
            state: Mutex::new(State::default()),
            stopping: AtomicBool::new(false),
            stop: Notify::new(),
            restored_changed: Notify::new(),
            taking: Tasks::default(),
            watching: Tasks::default(),
        })
    }

    /// A registry of a process without the HTTP endpoint: no remote worker can connect.
    pub(crate) fn disabled(store: Arc<dyn Store>, log: Log) -> Arc<Self> {
        Self::new(
            false,
            RemoteSettings {
                lease_ms: 1,
                max_wait_ms: 0,
                leases_per_principal: 0,
                leases_total: 0,
                queued_per_worker: 0,
                children: true,
            },
            store,
            log,
        )
    }

    /// Whether remote workers can connect to this process.
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// How long an ended lease is remembered after the time it would have expired: as long
    /// again as a lease (section 11.6 asks for no more than until that time), so that a worker
    /// that was a little late learns why rather than `unknown`.
    fn keep(&self) -> Duration {
        Duration::from_millis(self.settings.lease_ms)
    }

    fn ended_cap(&self) -> usize {
        self.settings
            .leases_total
            .saturating_mul(ENDED_FACTOR)
            .max(1)
    }

    /// The log of the process.
    pub(crate) fn log(&self) -> &Log {
        &self.log
    }

    /// The announcement in effect for `worker`.
    pub(crate) fn announcement(&self, worker: &str) -> Option<Arc<Announcement>> {
        lock(&self.state).announcements.get(worker).cloned()
    }

    /// The process stops: every `lease` that waits answers now, and none waits again.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        let notifies: Vec<Arc<Notify>> = lock(&self.state).notify.values().cloned().collect();
        for notify in notifies {
            notify.notify_waiters();
        }
    }

    /// The process has stopped serving: the requests that are being leased get until `deadline`,
    /// and then no lease is watched any more. What a lease had left of its time is lost with the
    /// process, unless it is durable.
    pub(crate) async fn end(&self, deadline: Instant) {
        self.taking.end(deadline).await;
        self.watching.end(Instant::now()).await;
    }

    /// The step `announce`. `announcement` passed the schema `WorkerAnnouncement`.
    pub(crate) fn announce(
        &self,
        worker: &str,
        announcement: WorkerAnnouncement,
    ) -> Result<HostHelloResult, ErrorObject> {
        let protocol = select_version(announcement.protocol)?;
        let provides = &announcement.provides;
        let twice = |kind: &str, index: usize, name: &str| {
            ErrorObject::invalid_message(
                format!("{name} is listed twice in provides.{kind}"),
                Some(&format!("/provides/{kind}/{index}/name")),
            )
        };
        let mut seen = std::collections::BTreeSet::new();
        for (index, item) in provides.controllers.iter().flatten().enumerate() {
            if !seen.insert(item.name.as_str()) {
                return Err(twice("controllers", index, item.name.as_str()));
            }
        }
        seen.clear();
        for (index, spec) in provides.tools.iter().flatten().enumerate() {
            if !seen.insert(spec.name.as_str()) {
                return Err(twice("tools", index, spec.name.as_str()));
            }
        }
        seen.clear();
        for (index, item) in provides.models.iter().flatten().enumerate() {
            if !seen.insert(item.name.as_str()) {
                return Err(twice("models", index, item.name.as_str()));
            }
        }
        for (kind, items) in [
            ("policies", &provides.policies),
            ("context_builders", &provides.context_builders),
            ("observers", &provides.observers),
        ] {
            seen.clear();
            for (index, item) in items.iter().flatten().enumerate() {
                if !seen.insert(item.name.as_str()) {
                    return Err(twice(kind, index, item.name.as_str()));
                }
            }
        }
        let ours = supported(self.settings.children);
        let capabilities = CapabilitySet::negotiate(&announcement.capabilities, &ours.to_names());
        // The runtime lists the worker capabilities it supports after the protocol ones.
        let mut listed = ours.to_names();
        listed.push(WorkerCapability::DurableLeases.name());
        listed.push(WorkerCapability::Policies.name());
        listed.push(WorkerCapability::Provide.name());
        listed.push(WorkerCapability::Artifacts.name());
        let policies = WorkerCapability::Policies.negotiated(&announcement.capabilities, &listed);
        let artifacts = WorkerCapability::Artifacts.negotiated(&announcement.capabilities, &listed);
        if provides.policies.is_some() && !policies {
            // The schema refuses it first; the check keeps the rule where it is used.
            return Err(ErrorObject::invalid_message(
                "provides.policies needs the worker capability policies in capabilities",
                Some("/provides/policies"),
            ));
        }
        let provide = WorkerCapability::Provide.negotiated(&announcement.capabilities, &listed);
        if let Some(path) = provide_member(provides).filter(|_| !provide) {
            // The schema refuses it first; the check keeps the rule where it is used.
            return Err(ErrorObject::invalid_message(
                format!(
                    "{} needs the worker capability provide in capabilities",
                    path.trim_start_matches('/').replace('/', ".")
                ),
                Some(&path),
            ));
        }
        let durable_leases =
            WorkerCapability::DurableLeases.negotiated(&announcement.capabilities, &listed);
        let mut provides = announcement.provides;
        let notify = {
            let mut state = lock(&self.state);
            // An announcement that negotiates `policies` without `provides.policies` keeps the
            // policies of the announcement it replaces when that one negotiated `policies` too:
            // the first announcement of a restarting instance does not take them from the other
            // instances of its name. A list (an empty one withdraws them all) or an announcement
            // without the capability replaces them (section 11.6, revision 1.4).
            if policies && provides.policies.is_none() {
                if let Some(previous) = state
                    .announcements
                    .get(worker)
                    .filter(|previous| previous.policies)
                {
                    provides.policies.clone_from(&previous.provides.policies);
                }
            }
            // The same for the members of `provide` (revision 1.4): a controller item without
            // `capabilities` keeps those of the item it replaces, a model item without
            // `features` its features, and an announcement without `context_builders` or
            // `observers` the previous list.
            if provide {
                if let Some(previous) = state
                    .announcements
                    .get(worker)
                    .filter(|previous| previous.provide)
                {
                    keep_provide_members(&mut provides, &previous.provides);
                }
            }
            let entry = Arc::new(Announcement {
                capabilities,
                offered: ours,
                provide,
                durable_leases,
                policies,
                artifacts,
                provides,
            });
            state.announcements.insert(worker.to_owned(), entry);
            state.notify(worker)
        };
        notify.notify_waiters();
        self.log.say(format_args!(
            "the remote worker {worker} announced ({:?} {:?})",
            announcement.worker.name, announcement.worker.version
        ));
        Ok(HostHelloResult {
            protocol,
            runtime: runtime_info(),
            capabilities: listed,
        })
    }

    /// Restore the durable leases of the store's runs (section 11.6, revision 1.4). The runtime
    /// calls it once, when it starts and before its endpoint serves, so that the first `renew`,
    /// `delta` or `reply` of a worker that kept working through the restart finds its lease.
    ///
    /// A lease is restored for each run that is not final, is executing a call (its record is
    /// in the phase `act` with a started mark), and holds the mark `x-lease/<call>` of that call
    /// with `durable` set. A restored lease expires `lease_ms` after the restart unless it is
    /// renewed, and is known by the SHA-256 of its ID, which is all the mark keeps. At most
    /// `leases_total` leases are held: a lease beyond is not restored, and its call reconciles
    /// as `unknown`, as without the capability. Renewals never extend a restored lease past the
    /// run's tool deadline (`deadlines.tool_ms`) and one `lease_ms` after the restart, and a
    /// restored lease of a run that ended closes as `cancelled` at the worker's next step.
    /// Returns how many leases were restored.
    pub(crate) async fn restore(self: &Arc<Self>) -> usize {
        if !self.enabled {
            return 0;
        }
        let runs = match self.store.active_runs().await {
            Ok(runs) => runs,
            Err(error) => {
                self.log.say(format_args!(
                    "no lease is restored: the runs of the store cannot be listed ({error})"
                ));
                return 0;
            }
        };
        let mut restored = 0;
        for run in runs {
            let Some((id, mark, tool_ms)) = self.durable_mark(&run).await else {
                continue;
            };
            let now = Instant::now();
            let lease = Duration::from_millis(self.settings.lease_ms);
            let cap = now + Duration::from_millis(tool_ms) + lease;
            let expires = now + lease;
            {
                let mut state = lock(&self.state);
                if state.active >= self.settings.leases_total {
                    drop(state);
                    self.log.say(format_args!(
                        "the lease of the call {id} of the run {run} is not restored: {} leases are held, the most this runtime holds (http.limits.leases_total)",
                        self.settings.leases_total
                    ));
                    continue;
                }
                if state.restored.contains_key(&mark.lease_sha256) {
                    continue;
                }
                state.hold(&mark.principal);
                state.restored.insert(
                    mark.lease_sha256.clone(),
                    Restored {
                        worker: mark.worker,
                        principal: mark.principal,
                        run: run.clone(),
                        id,
                        state: LeaseState::Active,
                        expires,
                        cap,
                        forget: expires,
                        reply: None,
                        taken: false,
                    },
                );
            }
            restored += 1;
            let remote = self.clone();
            self.watching
                .spawn(async move { remote.watch_restored(mark.lease_sha256).await });
        }
        if restored > 0 {
            self.log.say(format_args!(
                "restored {restored} durable lease(s) of remote workers"
            ));
        }
        restored
    }

    /// The call `run` is executing, its durable lease mark when it has one, and the run's tool
    /// deadline.
    async fn durable_mark(&self, run: &RunId) -> Option<(String, LeaseMark, u64)> {
        let stored = self.store.load(run).await.ok()??;
        let record: RunRecord = serde_json::from_value(stored.record).ok()?;
        let Phase::Act { progress, .. } = &record.phase else {
            return None;
        };
        let id = progress.started.as_ref()?.call.as_str().to_owned();
        let artifact = self
            .store
            .artifact(run, &lease_mark_ref(&id))
            .await
            .ok()??;
        let mark: LeaseMark = serde_json::from_slice(&artifact.content).ok()?;
        mark.durable.then_some((id, mark, record.tool_ms()))
    }

    /// Whether `run` ended (it is final, or no longer stored): nobody takes the reply of its
    /// restored lease any more. `false` when the store cannot tell.
    async fn run_ended(&self, run: &RunId) -> bool {
        match self.store.head(run).await {
            Ok(Some(head)) => head.status.is_some_and(RunStatus::is_final),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Expire a restored lease when its time is up without a renewal, then forget it once it
    /// may be forgotten. A reply no reconciliation took yet is kept while its run may still
    /// reconcile the call, and forgotten once the run ended.
    async fn watch_restored(self: Arc<Self>, digest: String) {
        loop {
            let changed = self.restored_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let next = {
                let mut state = lock(&self.state);
                let Some(entry) = state.restored.get(&digest) else {
                    return;
                };
                let now = Instant::now();
                match (entry.state, entry.taken) {
                    (LeaseState::Active, _) if now >= entry.expires => {
                        self.end_restored(&mut state, &digest, LeaseState::Expired, None);
                        continue;
                    }
                    (LeaseState::Active, _) => Ok(entry.expires),
                    // A reply waits for the reconciliation of the call as long as the run may
                    // still reconcile it: looked at again every `keep`.
                    (LeaseState::Answered, false) if now >= entry.forget => Err(entry.run.clone()),
                    // Taken, or nothing to take: forgotten once it may be.
                    _ if now >= entry.forget => {
                        state.restored.remove(&digest);
                        return;
                    }
                    _ => Ok(entry.forget),
                }
            };
            let at = match next {
                Ok(at) => at,
                Err(run) => {
                    let ended = self.run_ended(&run).await;
                    let mut state = lock(&self.state);
                    let Some(entry) = state.restored.get_mut(&digest) else {
                        return;
                    };
                    if entry.taken {
                        continue;
                    }
                    if ended {
                        state.restored.remove(&digest);
                        return;
                    }
                    entry.forget = Instant::now() + self.keep();
                    entry.forget
                }
            };
            tokio::select! {
                () = tokio::time::sleep_until(at) => {}
                () = &mut changed => {}
            }
        }
    }

    /// A restored lease that was active ended: in `state`, with the reply or error that answered
    /// it. What it held is released, and the reconciliation waiting for it is told.
    fn end_restored(
        &self,
        state: &mut State,
        digest: &str,
        ended: LeaseState,
        reply: Option<Result<Value, ErrorObject>>,
    ) {
        let Some(entry) = state.restored.get_mut(digest) else {
            return;
        };
        if entry.state != LeaseState::Active {
            return;
        }
        entry.state = ended;
        entry.reply = reply;
        // Remembered until the time it would have expired, and `keep` longer, as a live lease.
        entry.forget = entry.expires.max(Instant::now()) + self.keep();
        let principal = entry.principal.clone();
        state.release(&principal);
        self.restored_changed.notify_waiters();
    }

    /// Close a restored lease for `closed` (the reconciliation stopped waiting, or the run
    /// ended): its worker learns to stop, and nothing waits for its reply any more.
    fn close_restored(&self, state: &mut State, digest: &str, closed: Closed) {
        self.end_restored(state, digest, LeaseState::Closed(closed), None);
        if let Some(entry) = state.restored.get_mut(digest) {
            entry.taken = true;
        }
        self.restored_changed.notify_waiters();
    }

    /// Step 1 for a lease that is not among the leases of this process: the restored lease whose
    /// ID has that SHA-256, for `worker` and `principal`. Its digest, or the error.
    fn check_restored(
        &self,
        state: &mut State,
        worker: &str,
        principal: &str,
        lease: &str,
    ) -> Result<String, ErrorObject> {
        let digest = lease_digest(lease);
        let Some(entry) = state
            .restored
            .get(&digest)
            .filter(|entry| entry.worker == worker && entry.principal == principal)
        else {
            return Err(lease_expired(LeaseExpiredReason::Unknown, lease));
        };
        if entry.state == LeaseState::Active && Instant::now() >= entry.expires {
            self.end_restored(state, &digest, LeaseState::Expired, None);
        }
        let entry = state.restored.get(&digest).expect("it was just found");
        let error = match entry.state {
            LeaseState::Active => return Ok(digest),
            LeaseState::Answered => lease_expired(LeaseExpiredReason::Answered, lease),
            LeaseState::Expired => lease_expired(LeaseExpiredReason::Expired, lease),
            LeaseState::Closed(closed) => closed_error(closed, lease),
        };
        Err(error)
    }

    /// The steps `delta`, `renew` and `reply` on a restored lease (section 11.6, revision 1.4):
    /// answered as before the restart. A `delta` is examined and dropped, since nobody streams
    /// the call any more; a reply is kept for the reconciliation of the call. The lease of a run
    /// that ended closes as `cancelled`, as a live lease does when its run is cancelled; a renewal
    /// extends it by `lease_ms` up to its cap.
    async fn step_restored(
        &self,
        worker: &str,
        principal: &str,
        lease: &str,
        step: Step,
    ) -> Result<Value, ErrorObject> {
        let run = {
            let mut state = lock(&self.state);
            let digest = self.check_restored(&mut state, worker, principal, lease)?;
            state.restored[&digest].run.clone()
        };
        if self.run_ended(&run).await {
            let mut state = lock(&self.state);
            let digest = self.check_restored(&mut state, worker, principal, lease)?;
            self.close_restored(&mut state, &digest, Closed::Cancelled);
            return Err(closed_error(Closed::Cancelled, lease));
        }
        let deadline_ms = {
            let mut state = lock(&self.state);
            let digest = self.check_restored(&mut state, worker, principal, lease)?;
            let entry = state
                .restored
                .get_mut(&digest)
                .expect("it was just checked");
            if step.is_artifact() {
                // The handle of the call did not survive the restart.
                return Err(lease_not_in_flight(lease));
            }
            if let Step::Renew = step {
                let now = Instant::now();
                entry.expires =
                    (now + Duration::from_millis(self.settings.lease_ms)).min(entry.cap);
                let left = entry.expires.saturating_duration_since(now).as_millis();
                self.restored_changed.notify_waiters();
                return Ok(json!({"expires_in_ms": u64::try_from(left).unwrap_or(u64::MAX)}));
            }
            let (Step::Delta(body, _) | Step::Reply(body, _)) = &step else {
                unreachable!("renew was answered")
            };
            check_body(body, &entry.id, lease)?;
            entry
                .expires
                .saturating_duration_since(Instant::now())
                .as_millis()
        };
        let kind = Kind::Invoke {
            deadline_ms: u64::try_from(deadline_ms).unwrap_or(u64::MAX),
        };
        let examined = match step {
            Step::Renew | Step::ArtifactRead { .. } | Step::ArtifactPut(..) => {
                unreachable!("renew and the artifact steps were answered")
            }
            Step::Delta(body, defect) => examine_delta(body, defect),
            Step::Reply(body, defect) => examine_reply_body(kind, body, defect),
        };
        let mut state = lock(&self.state);
        let digest = self.check_restored(&mut state, worker, principal, lease)?;
        match examined {
            Ok(Examined::Delta(_)) => Ok(json!({})),
            Ok(Examined::Reply(reply)) => {
                self.end_restored(&mut state, &digest, LeaseState::Answered, Some(Ok(reply)));
                Ok(json!({}))
            }
            Err(error) => {
                self.end_restored(
                    &mut state,
                    &digest,
                    LeaseState::Answered,
                    Some(Err(error.clone())),
                );
                Err(error)
            }
        }
    }

    /// The outcome of the call `id` of `run` that a restored lease decides, once its worker
    /// replied or the lease expired: `None` when no lease of the call was restored. A reply with a
    /// value is `applied`, with the value as the result; an error reply, a reply that fails its
    /// checks and expiry are `unknown` (section 11.6, revision 1.4). When `cancel` is cancelled
    /// or the future is dropped (the engine stopped waiting), the lease closes with the token's
    /// reason, `deadline_exceeded` with `deadline_ms` or `cancelled`, so its worker learns to stop.
    async fn restored_outcome(
        &self,
        run: &RunId,
        id: &str,
        cancel: &CancelToken,
        deadline_ms: u64,
    ) -> Option<Reconciliation> {
        let digest = {
            let state = lock(&self.state);
            state
                .restored
                .iter()
                .find(|(_, entry)| entry.run == *run && entry.id == id && !entry.taken)
                .map(|(digest, _)| digest.clone())?
        };
        let mut waiting = Waiting {
            remote: self,
            digest: digest.clone(),
            cancel,
            deadline_ms,
            armed: true,
        };
        loop {
            let changed = self.restored_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let expires = {
                let mut state = lock(&self.state);
                let entry = state.restored.get(&digest)?;
                if entry.state == LeaseState::Active && Instant::now() >= entry.expires {
                    self.end_restored(&mut state, &digest, LeaseState::Expired, None);
                }
                let entry = state.restored.get_mut(&digest)?;
                if entry.state == LeaseState::Active {
                    entry.expires
                } else {
                    entry.taken = true;
                    let reply = entry.reply.take();
                    self.restored_changed.notify_waiters();
                    waiting.armed = false;
                    return Some(match reply.map(|reply| reply.map(restored_output)) {
                        Some(Ok(Some(output))) => Reconciliation::Applied(output),
                        _ => Reconciliation::Unknown,
                    });
                }
            };
            tokio::select! {
                () = tokio::time::sleep_until(expires) => {}
                () = &mut changed => {}
                // Closed by `waiting`, with the token's reason.
                () = cancel.cancelled() => return Some(Reconciliation::Unknown),
            }
        }
    }

    /// The step `lease` of `principal` for `worker`, waiting up to `wait_ms` (capped).
    pub(crate) async fn lease(
        self: &Arc<Self>,
        worker: &str,
        principal: &str,
        wait_ms: u64,
    ) -> Result<Leased, ErrorObject> {
        if self.announcement(worker).is_none() {
            return Err(ErrorObject::new(
                ErrorCode::Conflict,
                format!(
                    "no announcement of the remote worker {worker} is in effect; announce first"
                ),
            )
            .with_data("reason", "hello_required"));
        }
        let until = Instant::now() + Duration::from_millis(wait_ms.min(self.settings.max_wait_ms));
        let notify = lock(&self.state).notify(worker);
        loop {
            if self.busy(principal) {
                return Ok(Leased::Busy);
            }
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let stopped = self.stop.notified();
            tokio::pin!(stopped);
            stopped.as_mut().enable();
            // Taking a request is not interrupted when the client goes away: a request taken
            // from its queue is always leased (and expires like an abandoned lease).
            let taking = {
                let remote = self.clone();
                let (worker, principal) = (worker.to_owned(), principal.to_owned());
                self.taking
                    .run(async move { remote.take(&worker, &principal).await })
            };
            let taken = taking
                .await
                .map_err(|_| ErrorObject::new(ErrorCode::Internal, "leasing failed"))?;
            if let Some(leased) = taken? {
                return Ok(leased);
            }
            if self.stopping.load(Ordering::SeqCst) || Instant::now() >= until {
                return Ok(Leased::Empty);
            }
            tokio::select! {
                () = &mut notified => {}
                () = &mut stopped => {}
                () = tokio::time::sleep_until(until) => {}
            }
        }
    }

    fn busy(&self, principal: &str) -> bool {
        let state = lock(&self.state);
        state.active >= self.settings.leases_total
            || state.held.get(principal).copied().unwrap_or(0) >= self.settings.leases_per_principal
    }

    /// Take the oldest request of `worker`'s queue that its announcement can serve, store its
    /// mark, and lease it. `None` when the queue holds none.
    async fn take(
        self: &Arc<Self>,
        worker: &str,
        principal: &str,
    ) -> Result<Option<Leased>, ErrorObject> {
        loop {
            // Drawn before a request leaves its queue: when no random identifier can be had, the
            // request stays queued, untouched, instead of being left half leased.
            let lease = new_lease_id()?;
            let (key, marked, artifacts) = {
                let mut state = lock(&self.state);
                let Some(announcement) = state.announcements.get(worker).cloned() else {
                    return Ok(None);
                };
                // The lease's place is reserved before a request leaves its queue, so that a
                // request whose mark is stored is always leased (its mark names this lease).
                if state.active >= self.settings.leases_total
                    || state.held.get(principal).copied().unwrap_or(0)
                        >= self.settings.leases_per_principal
                {
                    return Ok(Some(Leased::Busy));
                }
                let Some(key) = state.queues.get_mut(worker).and_then(VecDeque::pop_front) else {
                    return Ok(None);
                };
                let Some(pending) = state.pending.get_mut(&key) else {
                    continue;
                };
                let refusal = match (&pending.kind, &pending.capability) {
                    (Kind::Decide { capabilities, .. }, _) => {
                        // The announcement's set for the run's controller: the controller's own
                        // when it declares one (section 11.6, revision 1.4).
                        let set = match &pending.controller {
                            Some(controller) => announcement.controller_set(controller),
                            None => announcement.capabilities,
                        };
                        let missing: Vec<&str> = capabilities
                            .iter()
                            .filter(|capability| !set.contains(*capability))
                            .map(|capability| capability.as_str())
                            .collect();
                        (!missing.is_empty()).then(|| {
                            ErrorObject::new(
                                ErrorCode::UnsupportedCapability,
                                format!(
                                    "the announcement of the remote worker {worker} did not negotiate the capabilities {} the run uses",
                                    missing.join(", ")
                                ),
                            )
                            .with_data("capability", missing[0])
                        })
                    }
                    (Kind::Invoke { .. }, Some(capability))
                        if !announcement.provides(capability) =>
                    {
                        // A builder that is gone fails as an unknown one (section 11.6).
                        Some(match capability.strip_prefix("context:") {
                            Some(builder) => errors::unknown_context_builder(builder),
                            None => ErrorObject::new(
                                ErrorCode::UnsupportedCapability,
                                format!(
                                    "the announcement of the remote worker {worker} in effect does not provide {capability}"
                                ),
                            )
                            .with_data("capability", capability.clone()),
                        })
                    }
                    _ => None,
                };
                if let Some(error) = refusal {
                    let mut pending = state.pending.remove(&key).expect("it was just found");
                    drop(state);
                    pending.finish(Outcome::Failed(error));
                    continue;
                }
                pending.state = PendingState::Leasing;
                let marked = pending.mark.as_ref().map(|run| {
                    (
                        run.clone(),
                        lease_mark(
                            run,
                            &pending.id,
                            worker,
                            principal,
                            &lease,
                            announcement.durable_leases,
                        ),
                    )
                });
                state.hold(principal);
                (key, marked, announcement.artifacts)
            };
            if let Some((run, record)) = marked {
                let closed = !lock(&self.state).pending.contains_key(&key);
                let stored = match closed {
                    false => self.store.put_artifact(&run, record).await,
                    true => Ok(()),
                };
                if let Err(error) = stored {
                    let pending = {
                        let mut state = lock(&self.state);
                        state.release(principal);
                        state.pending.remove(&key)
                    };
                    if let Some(mut pending) = pending {
                        pending.finish(Outcome::Failed(ErrorObject::new(
                            ErrorCode::Internal,
                            format!(
                                "the call could not be leased: its started mark cannot be stored ({error})"
                            ),
                        )));
                    }
                    continue;
                }
            }
            let now = Instant::now();
            let expires = now + Duration::from_millis(self.settings.lease_ms);
            let mut state = lock(&self.state);
            let Some(pending) = state.pending.get_mut(&key) else {
                // Closed while its mark was stored: the reserved place is given back.
                state.release(principal);
                continue;
            };
            pending.state = PendingState::Leased(lease.clone());
            // The `deadline_ms` of a leased `invoke`, and of a leased `decide` that carries one
            // (capability `deadline`), is the time that is left (section 11.6).
            let mut request = pending.message.clone();
            if let Some(message) = request
                .as_object_mut()
                .filter(|message| message.contains_key("deadline_ms"))
            {
                let spent =
                    u64::try_from(pending.queued_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                message.insert(
                    "deadline_ms".to_owned(),
                    Value::from(pending.kind.deadline_ms().saturating_sub(spent).max(1)),
                );
            }
            state.leases.insert(
                lease.clone(),
                LeaseEntry {
                    worker: worker.to_owned(),
                    pending: key,
                    principal: principal.to_owned(),
                    state: LeaseState::Active,
                    artifacts,
                    expires,
                    forget: expires,
                },
            );
            drop(state);
            let remote = self.clone();
            let watched = lease.clone();
            self.watching
                .spawn(async move { remote.watch(watched).await });
            return Ok(Some(Leased::Granted(json!({
                "lease": lease,
                "expires_in_ms": self.settings.lease_ms,
                "request": request,
            }))));
        }
    }

    /// Expire the lease when its time is up without a renewal, then forget it once it may be.
    async fn watch(self: Arc<Self>, lease: String) {
        loop {
            let (active, at) = {
                let state = lock(&self.state);
                let Some(entry) = state.leases.get(&lease) else {
                    return;
                };
                match entry.state {
                    LeaseState::Active => (true, entry.expires),
                    _ => (false, entry.forget),
                }
            };
            tokio::time::sleep_until(at).await;
            let mut state = lock(&self.state);
            let Some(entry) = state.leases.get(&lease) else {
                return;
            };
            if active {
                if entry.state == LeaseState::Active && Instant::now() >= entry.expires {
                    self.expire(&mut state, &lease);
                }
            } else if entry.state != LeaseState::Active && Instant::now() >= entry.forget {
                state.leases.remove(&lease);
                state.ended.retain(|ended| *ended != lease);
                return;
            }
        }
    }

    /// The lease expired without an answer: offer its request again, or fail it as unknown.
    fn expire(&self, state: &mut State, lease: &str) {
        let Some(entry) = state.leases.get(lease) else {
            return;
        };
        let key = entry.pending;
        let worker = entry.worker.clone();
        state.ended(lease, LeaseState::Expired, self.keep(), self.ended_cap());
        let Some(pending) = state.pending.get_mut(&key) else {
            return;
        };
        match pending.resend {
            Resend::Yes => {
                pending.state = PendingState::Queued;
                self.log.say(format_args!(
                    "the lease {lease} of {} expired; the request goes back to the front of the queue of {worker}",
                    pending.id
                ));
                state
                    .queues
                    .entry(worker.clone())
                    .or_default()
                    .push_front(key);
                state.notify(&worker).notify_waiters();
            }
            Resend::Unknown | Resend::No => {
                let mut pending = state.pending.remove(&key).expect("it was just found");
                pending.finish(Outcome::Failed(ErrorObject::new(
                    ErrorCode::UnknownOutcome,
                    format!(
                        "the lease of the remote worker {worker} on a call of a tool that is not idempotent expired without a reply; whether the call took effect is unknown"
                    ),
                )));
            }
        }
    }

    /// The steps `delta`, `renew` and `reply` of `principal` (section 11.6, in the order it
    /// gives). A lease this process did not grant may be one it restored.
    pub(crate) async fn step(
        &self,
        worker: &str,
        principal: &str,
        lease: &str,
        step: Step,
    ) -> Result<Value, ErrorObject> {
        if !lock(&self.state).leases.contains_key(lease) {
            return self.step_restored(worker, principal, lease, step).await;
        }
        // The artifact steps (revision 1.4) are examined like `renew`: the lease, then what the
        // leased request allows.
        if step.is_artifact() {
            let handle = {
                let mut state = lock(&self.state);
                self.check_lease(&mut state, worker, lease)?;
                let entry = state.leases.get(lease).expect("it was just checked");
                if !entry.artifacts {
                    return Err(ErrorObject::unsupported_capability(
                        "artifacts",
                        "the lease steps artifact_read and artifact_put",
                    ));
                }
                state
                    .pending
                    .get(&entry.pending)
                    .and_then(|pending| pending.artifacts.clone())
            };
            return artifact_step(lease, handle, step).await;
        }
        // 1. The lease. 2. The body. 3. The request.
        let (kind, deltas) = {
            let mut state = lock(&self.state);
            self.check_lease(&mut state, worker, lease)?;
            let entry = state.leases.get_mut(lease).expect("it was just checked");
            if let Step::Renew = step {
                entry.expires = Instant::now() + Duration::from_millis(self.settings.lease_ms);
                return Ok(json!({"expires_in_ms": self.settings.lease_ms}));
            }
            let key = entry.pending;
            let pending = state
                .pending
                .get(&key)
                .expect("an active lease has its request");
            let (Step::Delta(body, _) | Step::Reply(body, _)) = &step else {
                unreachable!("renew was answered")
            };
            check_body(body, &pending.id, lease)?;
            if matches!(step, Step::Delta(..)) && pending.kind.decide().is_some() {
                return Err(ErrorObject::invalid_message(
                    "a decide request has no stream items; only invoke streams deltas",
                    Some(""),
                ));
            }
            (pending.kind, pending.deltas.clone())
        };
        // 4. The message, examined as on a pipe, without holding the registry.
        let examined = match step {
            Step::Renew | Step::ArtifactRead { .. } | Step::ArtifactPut(..) => {
                unreachable!("renew and the artifact steps were answered")
            }
            Step::Delta(body, defect) => examine_delta(body, defect),
            Step::Reply(body, defect) => examine_reply_body(kind, body, defect),
        };
        let mut state = lock(&self.state);
        self.check_lease(&mut state, worker, lease)?;
        let key = state
            .leases
            .get(lease)
            .expect("it was just checked")
            .pending;
        match examined {
            Ok(Examined::Delta(delta)) => {
                if let Some(deltas) = deltas {
                    deltas.send(delta);
                }
                Ok(json!({}))
            }
            Ok(Examined::Reply(reply)) => {
                state.ended(lease, LeaseState::Answered, self.keep(), self.ended_cap());
                if let Some(mut pending) = state.pending.remove(&key) {
                    drop(state);
                    pending.finish(Outcome::Reply(reply));
                }
                Ok(json!({}))
            }
            Err(error) => {
                state.ended(lease, LeaseState::Answered, self.keep(), self.ended_cap());
                if let Some(mut pending) = state.pending.remove(&key) {
                    drop(state);
                    pending.finish(Outcome::Failed(error.clone()));
                }
                Err(error)
            }
        }
    }

    /// Step 1 of `delta`, `renew` and `reply` of `principal` alone, before their body is read.
    pub(crate) fn check(
        &self,
        worker: &str,
        principal: &str,
        lease: &str,
    ) -> Result<(), ErrorObject> {
        let mut state = lock(&self.state);
        if state.leases.contains_key(lease) {
            self.check_lease(&mut state, worker, lease)
        } else {
            self.check_restored(&mut state, worker, principal, lease)
                .map(|_| ())
        }
    }

    /// Step 1: the lease is known for `worker` and active (an active lease whose time is up
    /// expires here, before its expiry task gets to it).
    fn check_lease(&self, state: &mut State, worker: &str, lease: &str) -> Result<(), ErrorObject> {
        let Some(entry) = state
            .leases
            .get(lease)
            .filter(|entry| entry.worker == worker)
        else {
            return Err(lease_expired(LeaseExpiredReason::Unknown, lease));
        };
        if entry.state == LeaseState::Active && Instant::now() >= entry.expires {
            self.expire(state, lease);
        }
        let entry = state.leases.get(lease).expect("it was just found");
        match not_active(entry, lease) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Queue `request` for `worker` and wait for its answer. Dropping the future takes it out
    /// of the queue, or closes its lease.
    async fn call(
        &self,
        worker: &str,
        request: Request,
        decide: Option<&DecideFor>,
    ) -> Result<Value, ErrorObject> {
        if !self.enabled {
            return Err(ErrorObject::new(
                ErrorCode::Internal,
                format!(
                    "the remote worker {worker} cannot connect: this runtime process serves no HTTP endpoint"
                ),
            ));
        }
        let kind = match decide {
            Some(decide) => Kind::Decide {
                capabilities: decide.capabilities,
                deadline_ms: request
                    .message
                    .get("deadline_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(decide.decide_ms),
            },
            None => Kind::Invoke {
                deadline_ms: request
                    .message
                    .get("deadline_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX),
            },
        };
        if let Some(size) = lease_size(&request.message).filter(|size| *size > MAX_BODY_BYTES) {
            // As on a pipe, where the line of the request cannot be written: the request is
            // never sent, so it cannot be leased.
            return Err(ErrorObject::new(
                ErrorCode::Internal,
                format!(
                    "the request to the remote worker {worker} cannot be written: its lease would be {size} bytes, larger than {MAX_BODY_BYTES}"
                ),
            ));
        }
        let capability = request
            .message
            .get("capability")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mark = (request.resend == Resend::Unknown)
            .then(|| request.message.get("run")?.as_str()?.parse::<RunId>().ok())
            .flatten();
        let (sender, receiver) = oneshot::channel();
        let (key, notify) = {
            let mut state = lock(&self.state);
            let queued = state.queues.get(worker).map_or(0, VecDeque::len);
            if queued >= self.settings.queued_per_worker {
                return Err(ErrorObject::new(
                    ErrorCode::Internal,
                    format!(
                        "{queued} requests already wait for the remote worker {worker}, the most this runtime queues"
                    ),
                )
                .with_retryable(true)
                .with_data("reason", "too_many_requests"));
            }
            state.next += 1;
            let key = state.next;
            state.pending.insert(
                key,
                Pending {
                    worker: worker.to_owned(),
                    id: request.id.clone(),
                    kind,
                    capability,
                    controller: decide.map(|decide| decide.controller.clone()),
                    message: request.message,
                    resend: request.resend,
                    deltas: request.deltas,
                    mark,
                    reply: Some(sender),
                    queued_at: Instant::now(),
                    state: PendingState::Queued,
                    cancel: request.cancel,
                    artifacts: request.artifacts,
                },
            );
            state
                .queues
                .entry(worker.to_owned())
                .or_default()
                .push_back(key);
            (key, state.notify(worker))
        };
        notify.notify_waiters();
        let _queued = Queued { remote: self, key };
        match receiver.await {
            Ok(Outcome::Reply(reply)) => Ok(reply),
            Ok(Outcome::Failed(error) | Outcome::Gone(error)) => Err(error),
            Err(_) => Err(ErrorObject::new(
                ErrorCode::Internal,
                format!("the request to the remote worker {worker} was dropped"),
            )),
        }
    }

    /// The call of `key` was dropped: take it out of its queue or close its lease.
    fn close(&self, key: u64) {
        let mut state = lock(&self.state);
        let Some(mut pending) = state.pending.remove(&key) else {
            return;
        };
        match &pending.state {
            PendingState::Queued => {
                if let Some(queue) = state.queues.get_mut(&pending.worker) {
                    queue.retain(|queued| *queued != key);
                }
            }
            PendingState::Leasing => {}
            PendingState::Leased(lease) => {
                // Why the engine stopped waiting, from the call's token. Without a reason (the
                // engine shut down, or a call made without a token) the request was cancelled.
                let closed = match pending.cancel.as_ref().and_then(CancelToken::reason) {
                    Some(StopReason::DeadlineExceeded) => {
                        Closed::Deadline(pending.kind.deadline_ms())
                    }
                    Some(StopReason::Cancelled) | None => Closed::Cancelled,
                };
                let lease = lease.clone();
                state.ended(
                    &lease,
                    LeaseState::Closed(closed),
                    self.keep(),
                    self.ended_cap(),
                );
            }
        }
        drop(state);
        if let Some(deltas) = &pending.deltas {
            deltas.close();
        }
        pending.reply.take();
    }

    /// Whether the `Lease` of the `invoke` `id` of `run` was sent: its mark is stored, at
    /// `x-lease/<id>` or, for a run leased by revision 1.3, content-addressed. `None` when the
    /// store cannot tell.
    async fn was_leased(&self, run: &RunId, id: &str) -> Option<bool> {
        if self
            .store
            .artifact(run, &lease_mark_ref(id))
            .await
            .ok()?
            .is_some()
        {
            return Some(true);
        }
        let old = ArtifactRecord::json(&old_mark(run, id));
        self.store
            .artifact(run, old.descriptor.reference.as_str())
            .await
            .ok()
            .map(|found| found.is_some())
    }
}

/// Steps 2 and 3 of a `delta` or `reply` (section 11.6): a body with a string `id` that is not a
/// request, and whose `id` is `id`, the `id` of the leased request.
fn check_body(body: &Map<String, Value>, id: &str, lease: &str) -> Result<(), ErrorObject> {
    let Some(sent) = body.get("id").and_then(Value::as_str) else {
        return Err(ErrorObject::invalid_message(
            "the body has no string member id; it is a reply or stream item of the leased request",
            Some("/id"),
        ));
    };
    if body.contains_key("op") {
        // A request, which a worker never sends: on a pipe the runtime answers such a line with
        // an error and the request it names stays pending (section 2.7), so here it has no
        // effect either.
        return Err(request_refusal(body));
    }
    if sent != id {
        return Err(ErrorObject::new(
            ErrorCode::MismatchedReply,
            format!("the id {sent:?} is not the id of the request of this lease"),
        )
        .with_data("id", sent)
        .with_data("lease", lease));
    }
    Ok(())
}

/// Closes a restored lease when the reconciliation that waits for it stops waiting (the engine
/// dropped it at its deadline or with the run), so that its worker learns to stop, and why.
struct Waiting<'a> {
    remote: &'a Remote,
    digest: String,
    /// The reconciliation's token, whose reason says why it stopped waiting.
    cancel: &'a CancelToken,
    /// The deadline of the reconciliation, for `deadline_exceeded`.
    deadline_ms: u64,
    armed: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // As `close` does for a live lease: without a reason (the engine shut down) the request
        // was cancelled.
        let closed = match self.cancel.reason() {
            Some(StopReason::DeadlineExceeded) => Closed::Deadline(self.deadline_ms),
            Some(StopReason::Cancelled) | None => Closed::Cancelled,
        };
        let mut state = lock(&self.remote.state);
        self.remote.close_restored(&mut state, &self.digest, closed);
    }
}

/// Takes a queued request out of the registry when its call is dropped.
struct Queued<'a> {
    remote: &'a Remote,
    key: u64,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.remote.close(self.key);
    }
}

enum Examined {
    Delta(Value),
    Reply(Value),
}

/// The error a pipe answers a request from a worker with (section 2.7, steps 3 and 4):
/// `unsupported_version`, `invalid_message` at `/op`, or `unsupported_op`, since a worker sends
/// no requests.
fn request_refusal(body: &Map<String, Value>) -> ErrorObject {
    let head: Map<String, Value> = ["v", "id", "op"]
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), body.get(key)?.clone())))
        .collect();
    match codec::classify(head, Receiver::RuntimeFromWorker) {
        Err(rejection) => rejection.error,
        Ok(_) => ErrorObject::unsupported_op(body["op"].as_str().unwrap_or_default()),
    }
}

/// `conflict` with `data.reason` `not_in_flight` and `data.lease`: the leased request allows
/// no artifact reads, or no puts (section 11.6, revision 1.4).
fn lease_not_in_flight(lease: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::Conflict,
        "the leased request does not allow this artifact step",
    )
    .with_data("reason", "not_in_flight")
    .with_data("lease", lease)
}

/// The lease steps `artifact_read` and `artifact_put` (sections 7.10 and 11.6, revision 1.4):
/// the worker requests `artifact` and `put_artifact` through the handle of the leased request.
async fn artifact_step(
    lease: &str,
    handle: Option<Artifacts>,
    step: Step,
) -> Result<Value, ErrorObject> {
    let Some(handle) = handle else {
        return Err(lease_not_in_flight(lease));
    };
    let named = |error: ErrorObject| {
        let reason = error
            .data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .and_then(Value::as_str);
        if error.code == ErrorCode::Conflict && reason == Some("not_in_flight") {
            lease_not_in_flight(lease)
        } else {
            error
        }
    };
    let internal =
        |error: serde_json::Error| ErrorObject::new(ErrorCode::Internal, error.to_string());
    match step {
        Step::ArtifactRead {
            reference,
            run,
            offset,
            limit,
        } => {
            let result = handle
                .read(run.as_ref(), &reference, offset.unwrap_or(0), limit)
                .await
                .map_err(named)?;
            serde_json::to_value(result).map_err(internal)
        }
        Step::ArtifactPut(body, defect) => {
            if let Some(defect) = defect {
                return Err(defect);
            }
            let body = Value::Object(body);
            Definition::ARTIFACT_PUT
                .validate(&body)
                .map_err(|issues| schema::invalid_message(&issues))?;
            let put: ArtifactPut = serde_json::from_value(body)
                .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
            let reference = handle.put_wire(&put).await.map_err(named)?;
            serde_json::to_value(reference).map_err(internal)
        }
        Step::Renew | Step::Delta(..) | Step::Reply(..) => {
            unreachable!("only the artifact steps come here")
        }
    }
}

fn examine_delta(
    body: Map<String, Value>,
    defect: Option<ErrorObject>,
) -> Result<Examined, ErrorObject> {
    let frame =
        codec::classify(body, Receiver::RuntimeFromWorker).map_err(|rejection| rejection.error)?;
    if frame.class() != MessageClass::StreamItem {
        return Err(ErrorObject::invalid_message(
            "the body of delta is a stream item: {\"v\": 1, \"id\": ..., \"delta\": ...}",
            Some(""),
        ));
    }
    if let Some(defect) = defect {
        return Err(defect);
    }
    Definition::INVOKE_DELTA
        .validate(frame.message())
        .map_err(|issues| schema::invalid_message(&issues))?;
    Ok(Examined::Delta(frame.message()["delta"].clone()))
}

fn examine_reply_body(
    kind: Kind,
    body: Map<String, Value>,
    defect: Option<ErrorObject>,
) -> Result<Examined, ErrorObject> {
    let frame =
        codec::classify(body, Receiver::RuntimeFromWorker).map_err(|rejection| rejection.error)?;
    if frame.class() != MessageClass::Reply {
        return Err(ErrorObject::invalid_message(
            "the body of reply is a reply message: {\"v\": 1, \"id\": ..., and its payload}",
            Some(""),
        ));
    }
    if let Some(defect) = defect {
        return Err(defect);
    }
    let reply = frame.into_message();
    examine_reply(kind.decide(), &reply)?;
    Ok(Examined::Reply(reply))
}

/// The [`Channel`] to a remote worker name, for one controller, tool or model of a run.
pub(crate) struct LeasedChannel {
    remote: Arc<Remote>,
    worker: String,
    /// For a controller: which, the run's capability set and its decide deadline.
    decide: Option<DecideFor>,
}

/// The `decide` requests of one run's controller on a [`LeasedChannel`].
#[derive(Clone, Debug)]
pub(crate) struct DecideFor {
    /// The controller: a lease checks the run's set against the announcement's set for it.
    controller: String,
    /// The run's capability set.
    capabilities: CapabilitySet,
    /// The run's decide deadline.
    decide_ms: u64,
}

impl LeasedChannel {
    /// The channel of a tool or model provider of `worker`.
    pub(crate) fn adapter(remote: Arc<Remote>, worker: &str) -> Arc<Self> {
        Arc::new(Self {
            remote,
            worker: worker.to_owned(),
            decide: None,
        })
    }

    /// The channel of the controller `controller` of `worker`, for a run with `capabilities`
    /// and a decide deadline of `decide_ms`.
    pub(crate) fn controller(
        remote: Arc<Remote>,
        worker: &str,
        controller: &str,
        capabilities: CapabilitySet,
        decide_ms: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            remote,
            worker: worker.to_owned(),
            decide: Some(DecideFor {
                controller: controller.to_owned(),
                capabilities,
                decide_ms,
            }),
        })
    }
}

#[async_trait]
impl Channel for LeasedChannel {
    fn label(&self) -> String {
        format!("the remote worker {}", self.worker)
    }

    fn invoke_id(&self, run: &RunId, call: &str) -> String {
        leased_id(run, call)
    }

    fn policy_id(&self, effect: &EffectId) -> String {
        format!("{effect}/policy")
    }

    async fn call(&self, request: Request) -> Result<Value, ErrorObject> {
        let decide = if request.decide {
            self.decide.as_ref()
        } else {
            None
        };
        self.remote.call(&self.worker, request, decide).await
    }

    /// A call of a tool that is not idempotent, interrupted by a restart or by the loss of its
    /// lease: when a durable lease of the call was restored, what its reply decides; otherwise
    /// `unknown` when its `Lease` was sent (its mark is stored), and `not_applied` when it was only
    /// queued, so it is queued again (section 11.6, "Restarts").
    async fn reconcile(
        &self,
        run: &RunId,
        id: &str,
        cancel: &CancelToken,
        deadline_ms: u64,
    ) -> Reconciliation {
        if let Some(outcome) = self
            .remote
            .restored_outcome(run, id, cancel, deadline_ms)
            .await
        {
            return outcome;
        }
        match self.remote.was_leased(run, id).await {
            Some(false) => Reconciliation::NotApplied,
            Some(true) | None => Reconciliation::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_ids_are_long_random_and_url_safe() {
        let first = new_lease_id().unwrap();
        let second = new_lease_id().unwrap();
        assert_ne!(first, second);
        assert_eq!(first.len(), 6 + 36);
        assert!(first
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)));
        assert!(first.parse::<reins_protocol::ident::LeaseId>().is_ok());
    }

    #[test]
    fn the_size_of_a_lease_is_never_underestimated() {
        let message = json!({"v": 1, "id": "c1", "deadline_ms": 30_000, "args": {"text": "é\n"}});
        let lease = json!({
            "lease": new_lease_id().unwrap(),
            "expires_in_ms": u64::MAX,
            "request": message,
        });
        assert_eq!(
            lease_size(&message),
            Some(serde_json::to_vec(&lease).unwrap().len())
        );
    }

    #[test]
    fn leased_ids_are_the_call_ids_of_events() {
        let run: RunId = "run_1".parse().unwrap();
        let other: RunId = "run_2".parse().unwrap();
        assert_eq!(leased_id(&run, "call_3"), "call_3");
        assert_eq!(leased_id(&other, "call_3"), "call_3");
    }

    fn registry(store: Arc<dyn Store>) -> Arc<Remote> {
        Remote::new(
            true,
            RemoteSettings {
                lease_ms: 60_000,
                max_wait_ms: 30_000,
                leases_per_principal: 8,
                leases_total: 8,
                queued_per_worker: 8,
                children: true,
            },
            store,
            Log::off(),
        )
    }

    fn announce(remote: &Remote, durable: bool) {
        let mut capabilities = vec!["model", "tool", "finish", "fail"];
        if durable {
            capabilities.push("durable_leases");
        }
        let announcement: WorkerAnnouncement = serde_json::from_value(json!({
            "protocol": {"min": 1, "max": 1},
            "worker": {"name": "test", "version": "1"},
            "capabilities": capabilities,
            "provides": {"tools": [{"name": "echo", "description": "Echo.",
                "input_schema": {"type": "object"}, "effects": [], "idempotent": false}]}
        }))
        .unwrap();
        remote.announce("w", announcement).unwrap();
    }

    fn invoke(
        run: &str,
        id: &str,
        deadline_ms: u64,
        resend: Resend,
        cancel: CancelToken,
    ) -> Request {
        Request {
            id: id.to_owned(),
            decide: false,
            message: json!({"v": 1, "op": "invoke", "id": id, "capability": "tool:echo",
                "run": run, "args": {}, "deadline_ms": deadline_ms}),
            deltas: None,
            resend,
            cancel: Some(cancel),
            artifacts: None,
        }
    }

    /// Queue `request` as an engine call does, dropping it when `cancel` fires, and lease it.
    /// The call's task and the lease ID.
    async fn leased(
        remote: &Arc<Remote>,
        request: Request,
        cancel: CancelToken,
    ) -> (tokio::task::JoinHandle<()>, String) {
        let calling = remote.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = calling.call("w", request, None) => {}
                () = cancel.cancelled() => {}
            }
        });
        let lease = loop {
            match remote.lease("w", "p", 1_000).await.unwrap() {
                Leased::Granted(body) => break body["lease"].as_str().unwrap().to_owned(),
                _ => tokio::task::yield_now().await,
            }
        };
        (task, lease)
    }

    /// H4: the reason of a closed lease comes from the call's token, never from timing. A run
    /// cancelled a moment before the request's deadline (within the 250 ms the registry used to
    /// allow) closes the lease as `cancelled`.
    #[tokio::test]
    async fn a_cancel_just_before_the_deadline_closes_as_cancelled() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        announce(&remote, false);
        let cancel = CancelToken::new();
        let request = invoke("run_1", "call_1", 600, Resend::Yes, cancel.clone());
        let (task, lease) = leased(&remote, request, cancel.clone()).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        cancel.cancel_because(StopReason::Cancelled);
        task.await.unwrap();
        let error = remote
            .step("w", "p", &lease, Step::Renew)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled, "{error:?}");
    }

    /// H4: an engine deadline shorter than the request's `deadline_ms` (the run's
    /// `max_elapsed_ms` leaves less) closes the lease as `deadline_exceeded`.
    #[tokio::test]
    async fn an_engine_deadline_shorter_than_the_request_closes_as_deadline_exceeded() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        announce(&remote, false);
        let cancel = CancelToken::new();
        let request = invoke("run_1", "call_1", 60_000, Resend::Yes, cancel.clone());
        let (task, lease) = leased(&remote, request, cancel.clone()).await;
        cancel.cancel_because(StopReason::DeadlineExceeded);
        task.await.unwrap();
        let error = remote
            .step("w", "p", &lease, Step::Renew)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::DeadlineExceeded, "{error:?}");
        assert_eq!(error.data_member("deadline_ms"), Some(&json!(60_000)));
        // A call dropped without a reason (the engine shut down) is cancelled.
        let cancel = CancelToken::new();
        let request = invoke("run_1", "call_2", 60_000, Resend::Yes, cancel.clone());
        let (task, lease) = leased(&remote, request, cancel.clone()).await;
        task.abort();
        let _ = task.await;
        let error = remote
            .step("w", "p", &lease, Step::Renew)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled, "{error:?}");
    }

    /// H2: the mark of a leased call of a tool that is not idempotent is stored at
    /// `x-lease/<call>`, holds the SHA-256 of the lease ID and never the ID, and says whether the
    /// announcement negotiated `durable_leases`.
    #[tokio::test]
    async fn the_lease_mark_is_at_a_fixed_reference_and_keeps_only_a_digest() {
        for durable in [false, true] {
            let store = Arc::new(reins_core::store::MemoryStore::new());
            let run: RunId = "run_1".parse().unwrap();
            store
                .create(reins_core::store::Commit {
                    run: run.clone(),
                    owner: "test".to_owned(),
                    expected_version: 0,
                    now_ms: 0,
                    record: json!({"run": "run_1"}),
                    events: Vec::new(),
                    effects: Vec::new(),
                    artifacts: Vec::new(),
                    lease: reins_core::store::LeaseChange::Keep,
                    force: false,
                })
                .await
                .unwrap();
            let remote = registry(store.clone());
            announce(&remote, durable);
            let cancel = CancelToken::new();
            let request = invoke("run_1", "call_7", 60_000, Resend::Unknown, cancel.clone());
            let (task, lease) = leased(&remote, request, cancel.clone()).await;
            let mark = store
                .artifact(&run, "x-lease/call_7")
                .await
                .unwrap()
                .unwrap();
            let content = String::from_utf8(mark.content.clone()).unwrap();
            assert!(!content.contains(&lease), "{content}");
            let mark: LeaseMark = serde_json::from_slice(&mark.content).unwrap();
            assert_eq!(mark.worker, "w");
            assert_eq!(mark.principal, "p");
            assert_eq!(mark.lease_sha256, lease_digest(&lease));
            assert_eq!(mark.durable, durable);
            assert_eq!(remote.was_leased(&run, "call_7").await, Some(true));
            assert_eq!(remote.was_leased(&run, "call_8").await, Some(false));
            cancel.cancel();
            task.await.unwrap();
        }
    }

    /// A mark of revision 1.3 (content-addressed, stored by a runtime before this one) still
    /// says that a call was leased, so its reconciliation is `unknown`; a call with no mark of
    /// either kind was never leased and is `not_applied`.
    #[tokio::test]
    async fn old_marks_still_reconcile_as_unknown() {
        let store = Arc::new(reins_core::store::MemoryStore::new());
        let run: RunId = "run_1".parse().unwrap();
        store
            .create(reins_core::store::Commit {
                run: run.clone(),
                owner: "test".to_owned(),
                expected_version: 0,
                now_ms: 0,
                record: json!({"run": "run_1"}),
                events: Vec::new(),
                effects: Vec::new(),
                artifacts: vec![ArtifactRecord::json(&old_mark(&run, "call_3"))],
                lease: reins_core::store::LeaseChange::Keep,
                force: false,
            })
            .await
            .unwrap();
        let remote = registry(store);
        assert_eq!(remote.was_leased(&run, "call_3").await, Some(true));
        assert_eq!(remote.was_leased(&run, "call_4").await, Some(false));
        assert!(remote
            .restored_outcome(&run, "call_3", &CancelToken::new(), 1)
            .await
            .is_none());
    }

    /// The response to an announcement lists the worker capabilities `durable_leases`,
    /// `policies`, `provide` and `artifacts` after the protocol capabilities, and the
    /// announcement in effect says whether the worker listed them too.
    #[test]
    fn durable_leases_are_negotiated_with_the_announcement() {
        for durable in [false, true] {
            let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
            announce(&remote, durable);
            assert_eq!(remote.announcement("w").unwrap().durable_leases, durable);
        }
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        let announcement: WorkerAnnouncement = serde_json::from_value(json!({
            "protocol": {"min": 1, "max": 1},
            "worker": {"name": "test", "version": "1"},
            "capabilities": ["model", "tool", "finish", "fail", "durable_leases"],
            "provides": {}
        }))
        .unwrap();
        let result = remote.announce("w", announcement).unwrap();
        let names: Vec<&str> = result
            .capabilities
            .iter()
            .map(|name| name.as_str())
            .collect();
        assert_eq!(
            names[names.len() - 4..],
            ["durable_leases", "policies", "provide", "artifacts"],
            "{names:?}"
        );
        assert!(!remote.announcement("w").unwrap().policies);
        assert!(!remote.announcement("w").unwrap().provide);
        assert!(!remote.announcement("w").unwrap().artifacts);
    }

    /// An announcement that lists `policies` may list `provides.policies`, which the worker
    /// then serves as `policy:<name>`; without the capability it may not (revision 1.4).
    #[test]
    fn policies_are_negotiated_with_the_announcement() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        let announcement = |capability: bool, policies: bool| -> WorkerAnnouncement {
            let mut capabilities = vec!["model", "tool", "finish", "fail"];
            if capability {
                capabilities.push("policies");
            }
            let provides = if policies {
                json!({"policies": [{"name": "review"}]})
            } else {
                json!({})
            };
            serde_json::from_value(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test", "version": "1"},
                "capabilities": capabilities,
                "provides": provides
            }))
            .unwrap()
        };
        // The first announcement of the double announcement: the capability, no policy yet.
        remote.announce("w", announcement(true, false)).unwrap();
        let first = remote.announcement("w").unwrap();
        assert!(first.policies);
        assert!(!first.provides("policy:review"));
        // The second adds the policies.
        remote.announce("w", announcement(true, true)).unwrap();
        let second = remote.announcement("w").unwrap();
        assert!(second.provides("policy:review"));
        assert!(!second.provides("policy:other"));
        assert!(!second.provides("tool:review"));
        // Without the capability, provides.policies is refused.
        let error = remote.announce("v", announcement(false, true)).unwrap_err();
        assert_eq!(error.code, reins_protocol::ErrorCode::InvalidMessage);
        assert_eq!(error.data.unwrap()["path"], "/provides/policies");
        assert!(remote.announcement("v").is_none());
    }

    #[test]
    fn announcements_survive_storage() {
        for (durable_leases, policies, provide, artifacts) in [
            (false, false, false, false),
            (true, false, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, false, true),
        ] {
            let announcement = Announcement {
                capabilities: CapabilitySet::from_names([
                    "model", "tool", "finish", "fail", "input",
                ]),
                offered: CapabilitySet::all(),
                provide,
                artifacts,
                durable_leases,
                policies,
                provides: serde_json::from_value(json!({"tools": [{"name": "ci.run",
                    "description": "Run CI.", "input_schema": {"type": "object"}, "effects": ["exec"],
                    "idempotent": true}], "policies": [{"name": "review"}]}))
                .unwrap(),
            };
            let stored = Announcement::from_value(&announcement.to_value()).unwrap();
            assert_eq!(stored.capabilities, announcement.capabilities);
            assert_eq!(stored.durable_leases, durable_leases);
            assert_eq!(stored.policies, policies);
            assert_eq!(stored.provide, provide);
            assert_eq!(stored.artifacts, artifacts);
            assert_eq!(stored.provides("policy:review"), policies);
            assert!(stored.provides("tool:ci.run"));
            assert!(!stored.provides("model:ci.run"));
        }
    }

    /// Announce `w`, with the worker capability `policies` when `capability` is set, and with
    /// `provides.policies` listing `policies` when it is `Some`.
    fn announce_policies(remote: &Remote, capability: bool, policies: Option<&[&str]>) {
        let mut capabilities = vec!["model", "tool", "finish", "fail"];
        if capability {
            capabilities.push("policies");
        }
        let mut provides = json!({"tools": [{"name": "echo", "description": "Echo.",
            "input_schema": {"type": "object"}, "effects": [], "idempotent": true}]});
        if let Some(policies) = policies {
            provides["policies"] = policies
                .iter()
                .map(|name| json!({"name": name}))
                .collect::<Value>();
        }
        let announcement: WorkerAnnouncement = serde_json::from_value(json!({
            "protocol": {"min": 1, "max": 1},
            "worker": {"name": "test", "version": "1"},
            "capabilities": capabilities,
            "provides": provides
        }))
        .unwrap();
        remote.announce("w", announcement).unwrap();
    }

    /// The body of the lease `principal` gets of `w`'s queue, which `task` filled. A request
    /// that the registry refused instead (`task` ended) fails the test, as does an empty queue.
    async fn granted(
        remote: &Arc<Remote>,
        principal: &str,
        task: &tokio::task::JoinHandle<Result<Value, ErrorObject>>,
    ) -> Value {
        for _ in 0..50 {
            if let Leased::Granted(body) = remote.lease("w", principal, 100).await.unwrap() {
                return body;
            }
            assert!(!task.is_finished(), "the request was not leased");
        }
        panic!("nothing was leased");
    }

    /// Rule K (section 11.6, revision 1.4): an announcement that negotiates `policies` and
    /// leaves out `provides.policies` keeps the policies of the announcement it replaces, when
    /// that one negotiated `policies` too. It is the first announcement of a restarting instance,
    /// which must not take the policies from the other instances of its name. It changes the
    /// rest: here the tools.
    #[test]
    fn an_announcement_that_leaves_out_the_policies_keeps_those_in_effect() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        // The first announcement ever: nothing to keep.
        announce_policies(&remote, true, None);
        assert!(!remote.announcement("w").unwrap().provides("policy:review"));
        announce_policies(&remote, true, Some(&["review", "audit"]));
        let mut restarted: WorkerAnnouncement = serde_json::from_value(json!({
            "protocol": {"min": 1, "max": 1},
            "worker": {"name": "test", "version": "2"},
            "capabilities": ["model", "tool", "finish", "fail", "policies"],
            "provides": {}
        }))
        .unwrap();
        remote.announce("w", restarted.clone()).unwrap();
        let kept = remote.announcement("w").unwrap();
        assert!(kept.policies);
        assert!(kept.provides("policy:review"));
        assert!(kept.provides("policy:audit"));
        assert!(!kept.provides("tool:echo"), "the tools are replaced");
        // What is stored with a run is the announcement in effect, policies included.
        let stored = Announcement::from_value(&kept.to_value()).unwrap();
        assert!(stored.provides("policy:audit"));
        // Again and again: still kept.
        remote.announce("w", restarted.clone()).unwrap();
        assert!(remote.announcement("w").unwrap().provides("policy:review"));
        // Another name keeps nothing of `w`.
        restarted.worker.version = "3".to_owned();
        remote.announce("v", restarted).unwrap();
        assert!(!remote.announcement("v").unwrap().provides("policy:review"));
    }

    /// Rule K: an announcement that lists the policies replaces them, and an empty list
    /// withdraws them all; a later announcement that leaves them out keeps none.
    #[test]
    fn an_empty_list_of_policies_withdraws_them() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        announce_policies(&remote, true, Some(&["review", "audit"]));
        announce_policies(&remote, true, Some(&["audit"]));
        let replaced = remote.announcement("w").unwrap();
        assert!(!replaced.provides("policy:review"));
        assert!(replaced.provides("policy:audit"));
        announce_policies(&remote, true, Some(&[]));
        let withdrawn = remote.announcement("w").unwrap();
        assert!(withdrawn.policies);
        assert!(!withdrawn.provides("policy:audit"));
        announce_policies(&remote, true, None);
        assert!(!remote.announcement("w").unwrap().provides("policy:audit"));
    }

    /// Rule K: an announcement that does not negotiate `policies` replaces the policies (it
    /// serves none), and a later announcement that negotiates it again without listing them
    /// has none to keep.
    #[test]
    fn an_announcement_without_the_capability_replaces_the_policies() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        announce_policies(&remote, true, Some(&["review"]));
        announce_policies(&remote, false, None);
        let without = remote.announcement("w").unwrap();
        assert!(!without.policies);
        assert!(!without.provides("policy:review"));
        announce_policies(&remote, true, None);
        let again = remote.announcement("w").unwrap();
        assert!(again.policies);
        assert!(!again.provides("policy:review"));
    }

    /// Rule K at the lease: a policy query queued while one instance restarts (between its first
    /// and its second announcement) is leased to an instance of the name, not refused.
    #[tokio::test]
    async fn a_policy_query_is_leased_between_the_announcements_of_a_restart() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        announce_policies(&remote, true, Some(&["review"]));
        // Instance A restarts: its first announcement lists the capability, not the policies.
        announce_policies(&remote, true, None);
        let cancel = CancelToken::new();
        let request = Request {
            id: "eff_1/policy".to_owned(),
            decide: false,
            message: json!({"v": 1, "op": "invoke", "id": "eff_1/policy",
                "capability": "policy:review", "run": "run_1", "args": {},
                "deadline_ms": 60_000}),
            deltas: None,
            resend: Resend::Yes,
            cancel: Some(cancel.clone()),
            artifacts: None,
        };
        let calling = remote.clone();
        let task = tokio::spawn(async move { calling.call("w", request, None).await });
        // Instance B leases it.
        let body = granted(&remote, "b", &task).await;
        assert_eq!(body["request"]["capability"], "policy:review", "{body}");
        let lease = body["lease"].as_str().unwrap().to_owned();
        // Instance A's second announcement changes nothing for the lease.
        announce_policies(&remote, true, Some(&["review"]));
        let body = json!({"v": 1, "id": "eff_1/policy", "value": {"decision": "allow"}});
        let Value::Object(body) = body else {
            unreachable!()
        };
        remote
            .step("w", "b", &lease, Step::Reply(body, None))
            .await
            .unwrap();
        let reply = task.await.unwrap().unwrap();
        assert_eq!(reply["value"]["decision"], "allow", "{reply}");
    }

    /// A request is formed under the announcement in effect when it is leased, and its reply is
    /// checked against the capabilities negotiated then: an announcement in between, which no
    /// longer negotiates `input`, does not make the reply of a leased `decide` invalid.
    #[tokio::test]
    async fn a_reply_is_checked_against_the_set_its_request_was_leased_under() {
        let remote = registry(Arc::new(reins_core::store::MemoryStore::new()));
        let announcement = |capabilities: &[&str]| -> WorkerAnnouncement {
            serde_json::from_value(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test", "version": "1"},
                "capabilities": capabilities,
                "provides": {"controllers": [{"name": "loop"}]}
            }))
            .unwrap()
        };
        remote
            .announce(
                "w",
                announcement(&["model", "tool", "finish", "fail", "input", "policies"]),
            )
            .unwrap();
        let run = CapabilitySet::from_names(["model", "tool", "finish", "fail", "input"]);
        let request = Request {
            id: "run_1/0".to_owned(),
            decide: true,
            message: json!({"v": 1, "op": "decide", "id": "run_1/0", "run": "run_1"}),
            deltas: None,
            resend: Resend::Yes,
            cancel: None,
            artifacts: None,
        };
        let calling = remote.clone();
        let decide = DecideFor {
            controller: "loop".to_owned(),
            capabilities: run,
            decide_ms: 60_000,
        };
        let task = tokio::spawn(async move { calling.call("w", request, Some(&decide)).await });
        let lease = granted(&remote, "p", &task).await["lease"]
            .as_str()
            .unwrap()
            .to_owned();
        remote
            .announce("w", announcement(&["model", "tool", "finish", "fail"]))
            .unwrap();
        let body = json!({"v": 1, "id": "run_1/0", "state": {}, "action": {"type": "input",
            "prompt": "Which version?"}});
        let Value::Object(body) = body else {
            unreachable!()
        };
        remote
            .step("w", "p", &lease, Step::Reply(body, None))
            .await
            .unwrap();
        let reply = task.await.unwrap().unwrap();
        assert_eq!(reply["action"]["type"], "input", "{reply}");
    }
}
