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
//! worker's next `renew`, `delta` or `reply` fails with `cancelled` or `deadline_exceeded`.
//!
//! When a lease expires without an answer, a `decide`, a model call and a call of an idempotent
//! tool go back to the front of the queue with the same `id`; a call of a tool that is not
//! idempotent fails with `unknown_outcome`. Before the `Lease` of such a call is sent, the
//! runtime stores a mark in the run's artifacts ("leasing is writing"): after a restart, a call
//! with the mark reconciles as unknown and a call without it, which was only queued, runs again.
//!
//! Everything else lives in memory and ends with the process, as a pipe does: after a restart
//! every earlier lease is unknown and `lease` answers `hello_required` until the worker
//! announces again. Every table is bounded (`http.limits`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::DeltaSink;
use reins_core::store::{ArtifactRecord, Store};
use reins_core::tool::Reconciliation;
use reins_protocol::adapter::{WorkerAnnouncement, WorkerProvides};
use reins_protocol::capability::{select_version, CapabilitySet};
use reins_protocol::codec::{self, MessageClass, Receiver};
use reins_protocol::host::HostHelloResult;
use reins_protocol::http::LeaseExpiredReason;
use reins_protocol::http::MAX_BODY_BYTES;
use reins_protocol::ident::{EffectId, RunId};
use reins_protocol::schema::{self, Definition};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Notify};
use tokio::time::Instant;

use crate::log::Log;
use crate::peer::Outcome;
use crate::remote::{examine_reply, Channel, Request, Resend};
use crate::worker::{runtime_info, supported};

/// A request closed this close to its deadline was closed by the deadline, not by a
/// cancellation: the engine drops a call at its deadline, measured from a moment just before
/// the request was queued.
const DEADLINE_MARGIN: Duration = Duration::from_millis(250);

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
}

/// An announcement in effect: what a remote worker provides, and the capability set
/// negotiated with it.
#[derive(Clone, Debug)]
pub(crate) struct Announcement {
    /// `base ∪ (announced ∩ supported)`.
    pub capabilities: CapabilitySet,
    /// What it provides.
    pub provides: WorkerProvides,
}

impl Announcement {
    /// Whether it provides the adapter capability `capability` (`tool:<name>`, `model:<name>`).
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
            _ => false,
        }
    }

    /// The announcement as it is stored with a run that uses it, for its recovery.
    pub(crate) fn to_value(&self) -> Value {
        json!({
            "capabilities": self.capabilities.to_names(),
            "provides": self.provides,
        })
    }

    /// An announcement stored with [`Announcement::to_value`].
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        let names: Vec<String> = serde_json::from_value(value.get("capabilities")?.clone()).ok()?;
        let provides = serde_json::from_value(value.get("provides")?.clone()).ok()?;
        Some(Self {
            capabilities: CapabilitySet::from_names(names),
            provides,
        })
    }
}

/// What a request is, for the checks at lease time and at the reply.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// A `decide`, with the capability set of its run and the decide deadline.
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
    message: Value,
    resend: Resend,
    deltas: Option<DeltaSink>,
    /// The run and the content of the mark stored before the `Lease` is sent (a tool that is
    /// not idempotent).
    mark: Option<(RunId, Value)>,
    reply: Option<oneshot::Sender<Outcome>>,
    queued_at: Instant,
    state: PendingState,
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
    expires: Instant,
    /// When an ended lease may be forgotten.
    forget: Instant,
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
}

impl State {
    fn notify(&mut self, worker: &str) -> Arc<Notify> {
        self.notify
            .entry(worker.to_owned())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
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
        if let Some(held) = self.held.get_mut(&principal) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                self.held.remove(&principal);
            }
        }
        self.active = self.active.saturating_sub(1);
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

/// The content of the mark stored before the `Lease` of a call of a tool that is not idempotent
/// is sent: an artifact of the run, content-addressed, so its reference follows from the run and
/// the request `id`.
fn mark(run: &RunId, id: &str) -> Value {
    json!({"reins_remote_lease": {"run": run, "request": id}})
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
        let ours = supported();
        let capabilities = CapabilitySet::negotiate(&announcement.capabilities, &ours.to_names());
        let entry = Arc::new(Announcement {
            capabilities,
            provides: announcement.provides,
        });
        let notify = {
            let mut state = lock(&self.state);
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
            capabilities: ours.to_names(),
        })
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
                tokio::spawn(async move { remote.take(&worker, &principal).await })
            };
            let taken = taking.await.map_err(|error| {
                ErrorObject::new(ErrorCode::Internal, format!("leasing failed: {error}"))
            })?;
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
            let (key, marked) = {
                let mut state = lock(&self.state);
                let Some(announcement) = state.announcements.get(worker).cloned() else {
                    return Ok(None);
                };
                let Some(key) = state.queues.get_mut(worker).and_then(VecDeque::pop_front) else {
                    return Ok(None);
                };
                let Some(pending) = state.pending.get_mut(&key) else {
                    continue;
                };
                let refusal = match (&pending.kind, &pending.capability) {
                    (Kind::Decide { capabilities, .. }, _) => {
                        let missing: Vec<&str> = capabilities
                            .iter()
                            .filter(|capability| !announcement.capabilities.contains(*capability))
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
                        Some(
                            ErrorObject::new(
                                ErrorCode::UnsupportedCapability,
                                format!(
                                    "the announcement of the remote worker {worker} in effect does not provide {capability}"
                                ),
                            )
                            .with_data("capability", capability.clone()),
                        )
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
                (key, pending.mark.clone())
            };
            if let Some((run, content)) = marked {
                let id = lock(&self.state)
                    .pending
                    .get(&key)
                    .map(|pending| pending.id.clone());
                let stored = match id {
                    Some(_) => {
                        let record = ArtifactRecord::json(&content);
                        self.store.put_artifact(&run, record).await
                    }
                    None => Ok(()),
                };
                if let Err(error) = stored {
                    let pending = lock(&self.state).pending.remove(&key);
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
            let busy = state.active >= self.settings.leases_total
                || state.held.get(principal).copied().unwrap_or(0)
                    >= self.settings.leases_per_principal;
            let Some(pending) = state.pending.get_mut(&key) else {
                // Closed while its mark was stored.
                continue;
            };
            if busy {
                pending.state = PendingState::Queued;
                state
                    .queues
                    .entry(worker.to_owned())
                    .or_default()
                    .push_front(key);
                return Ok(Some(Leased::Busy));
            }
            pending.state = PendingState::Leased(lease.clone());
            let mut request = pending.message.clone();
            if let (Kind::Invoke { deadline_ms }, Some(message)) =
                (pending.kind, request.as_object_mut())
            {
                let spent =
                    u64::try_from(pending.queued_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                message.insert(
                    "deadline_ms".to_owned(),
                    Value::from(deadline_ms.saturating_sub(spent).max(1)),
                );
            }
            state.leases.insert(
                lease.clone(),
                LeaseEntry {
                    worker: worker.to_owned(),
                    pending: key,
                    principal: principal.to_owned(),
                    state: LeaseState::Active,
                    expires,
                    forget: expires,
                },
            );
            *state.held.entry(principal.to_owned()).or_default() += 1;
            state.active += 1;
            drop(state);
            let remote = self.clone();
            let watched = lease.clone();
            tokio::spawn(async move { remote.watch(watched).await });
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

    /// The steps `delta`, `renew` and `reply` (section 11.6, in the order it gives).
    pub(crate) fn step(&self, worker: &str, lease: &str, step: Step) -> Result<Value, ErrorObject> {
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
            let Some(id) = body.get("id").and_then(Value::as_str) else {
                return Err(ErrorObject::invalid_message(
                    "the body has no string member id; it is a reply or stream item of the leased request",
                    Some("/id"),
                ));
            };
            if body.contains_key("op") {
                // A request, which a worker never sends: on a pipe the runtime answers such a
                // line with an error and the request it names stays pending (section 2.7), so
                // here it has no effect either.
                return Err(request_refusal(body));
            }
            if id != pending.id {
                return Err(ErrorObject::new(
                    ErrorCode::MismatchedReply,
                    format!("the id {id:?} is not the id of the request of this lease"),
                )
                .with_data("id", id)
                .with_data("lease", lease));
            }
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
            Step::Renew => unreachable!("renew was answered"),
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

    /// Step 1 of `delta`, `renew` and `reply` alone, before their body is read.
    pub(crate) fn check(&self, worker: &str, lease: &str) -> Result<(), ErrorObject> {
        let mut state = lock(&self.state);
        self.check_lease(&mut state, worker, lease)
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
        decide: Option<(CapabilitySet, u64)>,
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
            Some((capabilities, deadline_ms)) => Kind::Decide {
                capabilities,
                deadline_ms,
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
            .then(|| {
                let run: RunId = request.message.get("run")?.as_str()?.parse().ok()?;
                let content = mark(&run, &request.id);
                Some((run, content))
            })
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
                    message: request.message,
                    resend: request.resend,
                    deltas: request.deltas,
                    mark,
                    reply: Some(sender),
                    queued_at: Instant::now(),
                    state: PendingState::Queued,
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
                let deadline_ms = pending.kind.deadline_ms();
                let elapsed = pending.queued_at.elapsed() + DEADLINE_MARGIN;
                let closed = if u128::from(deadline_ms) <= elapsed.as_millis() {
                    Closed::Deadline(deadline_ms)
                } else {
                    Closed::Cancelled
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

    /// Whether the `Lease` of the `invoke` `id` of `run` was sent (its mark is stored).
    async fn was_leased(&self, run: &RunId, id: &str) -> Option<bool> {
        let record = ArtifactRecord::json(&mark(run, id));
        self.store
            .artifact(run, record.descriptor.reference.as_str())
            .await
            .ok()
            .map(|found| found.is_some())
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
    /// For a controller: the run's capability set and its decide deadline.
    decide: Option<(CapabilitySet, u64)>,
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

    /// The channel of a controller of `worker`, for a run with `capabilities` and a decide
    /// deadline of `decide_ms`.
    pub(crate) fn controller(
        remote: Arc<Remote>,
        worker: &str,
        capabilities: CapabilitySet,
        decide_ms: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            remote,
            worker: worker.to_owned(),
            decide: Some((capabilities, decide_ms)),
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
        let decide = if request.decide { self.decide } else { None };
        self.remote.call(&self.worker, request, decide).await
    }

    /// A call of a tool that is not idempotent, interrupted by a restart: `unknown` when its
    /// `Lease` was sent (its mark is stored), `not_applied` when it was only queued, so it is
    /// queued again (section 11.6, "Restarts").
    async fn reconcile(&self, run: &RunId, id: &str) -> Reconciliation {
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

    #[test]
    fn announcements_survive_storage() {
        let announcement = Announcement {
            capabilities: CapabilitySet::from_names(["model", "tool", "finish", "fail", "input"]),
            provides: serde_json::from_value(json!({"tools": [{"name": "ci.run",
                "description": "Run CI.", "input_schema": {"type": "object"}, "effects": ["exec"],
                "idempotent": true}]}))
            .unwrap(),
        };
        let stored = Announcement::from_value(&announcement.to_value()).unwrap();
        assert_eq!(stored.capabilities, announcement.capabilities);
        assert!(stored.provides("tool:ci.run"));
        assert!(!stored.provides("model:ci.run"));
    }
}
