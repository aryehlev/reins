//! The host operations (protocol section 8), once for both transports: the pipe of
//! [`host`](crate::host) and the HTTP endpoint of [`http`](crate::http) parse and check a
//! request their own way and then call [`Ops::perform`], so an operation means the same on both.
//!
//! The differences are only those the specification makes, and they are decided by the
//! [`Origin`] of a request:
//!
//! * A run configuration with a worker of kind `remote` needs the host capability
//!   `remote_workers`: negotiated in the `hello` of a pipe, always in effect over HTTP
//!   (sections 3.3 and 11.6).
//! * Over HTTP the host serves nothing, so a controller or policy of kind `host` is refused
//!   before a run is created (section 11.4), and the settings decide whether a principal may
//!   name process workers (section 11.2).
//! * A runtime that serves a pipe and HTTP at once must not let an HTTP principal reach what the
//!   pipe host serves: the origin of the operation in progress is in scope ([`current_origin`])
//!   while the engine opens a run, so the resolver leaves the pipe host out of every run an HTTP
//!   operation starts or recovers, and a run started over HTTP is marked in the store
//!   ([`ORIGIN_REF`]) so that no later recovery serves it what a pipe host provides (section
//!   11.4).
//! * A run started over HTTP also records its principal ([`OWNER_REF`]); a principal whose
//!   settings say `"runs": "own"` finds every other run missing (`not_found`, section 11.2,
//!   revision 1.4), and `remote_workers` limits the remote workers its runs may name.
//!
//! The marks (origin, owner, and the announcements of the remote workers a run names) are
//! created in the commit that creates the run ([`Engine::start_marked`]), so a run never exists
//! without them.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use reins_core::engine::{MAX_MARK_BYTES, MAX_RUN_MARKS};
use reins_core::error::errors;
use reins_core::store::{ArtifactRecord, Store, StoreError};
use reins_core::time::Clock;
use reins_core::Engine;
use reins_protocol::config::{ControllerKind, Policy, RunConfig};
use reins_protocol::host::{
    ArtifactParams, CancelParams, EventsParams, ResolveParams, ResultParams, ResumeParams,
    SignalParams, StartParams,
};
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

use crate::lease::{Announcement, Remote};
use crate::log::Log;
use crate::recovery;
use crate::settings::RunScope;

/// A host operation with its params (`subscribe`, `unsubscribe` and `hello` are each
/// transport's own).
#[derive(Debug)]
pub(crate) enum HostOp {
    Start(Box<StartParams>),
    Events(EventsParams),
    Signal(SignalParams),
    Resolve(ResolveParams),
    Cancel(CancelParams),
    Resume(ResumeParams),
    Result(ResultParams),
    Artifact(ArtifactParams),
}

impl HostOp {
    /// The run the operation names (every operation but `start`).
    fn run(&self) -> Option<&RunId> {
        match self {
            HostOp::Start(_) => None,
            HostOp::Events(params) => Some(&params.run),
            HostOp::Signal(params) => Some(&params.run),
            HostOp::Resolve(params) => Some(&params.run),
            HostOp::Cancel(params) => Some(&params.run),
            HostOp::Resume(params) => Some(&params.run),
            HostOp::Result(params) => Some(&params.run),
            HostOp::Artifact(params) => Some(&params.run),
        }
    }
}

/// An HTTP principal, as far as the meaning of its host operations depends on it.
#[derive(Debug)]
pub(crate) struct Caller {
    /// Its name, recorded as the owner of the runs it starts.
    pub name: String,
    /// The runs it may name.
    pub runs: RunScope,
    /// The remote workers its runs may name; `None`, any.
    pub remote_workers: Option<BTreeSet<String>>,
    /// Whether its runs may name process workers.
    pub process_workers: bool,
}

/// Where a request came from, as far as its meaning depends on it.
#[derive(Clone, Debug)]
pub(crate) enum Origin {
    /// A pipe host, and the host capabilities its `hello` negotiated: `remote_workers` and
    /// `worker_policies`.
    Pipe {
        remote_workers: bool,
        worker_policies: bool,
    },
    /// An HTTP principal.
    Http(Arc<Caller>),
}

tokio::task_local! {
    /// The origin of the host operation this task performs, for the resolver.
    static ORIGIN: Origin;
}

/// The origin of the host operation in progress on this task, if any: set by [`Ops::perform`]
/// and by [`with_origin`].
pub(crate) fn current_origin() -> Option<Origin> {
    ORIGIN.try_with(Origin::clone).ok()
}

/// Run `future` as part of an operation of `origin` (a recovery a pipe host asked for).
pub(crate) async fn with_origin<F: Future>(origin: Origin, future: F) -> F::Output {
    ORIGIN.scope(origin, future).await
}

/// The reference of the artifact that marks a run started over HTTP. Store references the
/// runtime does not set itself are drawn by the store (`<kind>_<hex>`), and an artifact cannot be
/// stored again with other content, so neither a run nor a host can forge or remove the mark.
pub(crate) const ORIGIN_REF: &str = "x-origin";

/// The content of the mark.
pub(crate) fn origin_mark() -> Value {
    serde_json::json!({"origin": "http"})
}

/// The reference of the artifact that names the principal that started a run over HTTP
/// (revision 1.4). Like [`ORIGIN_REF`], nothing but the runtime can store it.
pub(crate) const OWNER_REF: &str = "x-owner";

/// The content of the owner mark of `principal`.
pub(crate) fn owner_mark(principal: &str) -> Value {
    serde_json::json!({"principal": principal})
}

/// A mark: an artifact under a reference of the runtime's own.
fn mark(reference: &str, value: &Value) -> ArtifactRecord {
    let mut record = ArtifactRecord::json(value);
    if let Ok(reference) = reference.parse() {
        record.descriptor.reference = reference;
    }
    record
}

/// The reference under which a run stores the announcement of a remote worker it uses, for
/// its recovery by a process the worker has not announced to yet.
pub(crate) fn announcement_ref(worker: &str) -> String {
    format!("x-remote-worker/{worker}")
}

/// The marks a child run copies from its parent when it is created (`EngineBuilder::
/// inherited_marks`): the origin ([`ORIGIN_REF`]) and owner ([`OWNER_REF`]) of a run started
/// over HTTP, so that a child of such a run is not served what a pipe host provides and
/// belongs to the same principal, and the announcements of the remote workers of the child's
/// configuration ([`announcement_ref`]), so that a process the worker has not announced to yet
/// can recover the child. Never a lease mark (`x-lease/...`): a lease belongs to one run.
pub(crate) fn inherited_marks(config: &RunConfig) -> Vec<String> {
    let mut marks = vec![ORIGIN_REF.to_owned(), OWNER_REF.to_owned()];
    marks.extend(
        config
            .workers
            .iter()
            .flatten()
            .filter(|(_, worker)| worker.is_remote())
            .map(|(name, _)| announcement_ref(name.as_str())),
    );
    marks
}

/// The host operations of a runtime process.
pub(crate) struct Ops {
    engine: Arc<Engine>,
    store: Arc<dyn Store>,
    remote: Arc<Remote>,
    clock: Arc<dyn Clock>,
}

fn value<T: serde::Serialize>(result: reins_core::Result<T>) -> Result<Value, ErrorObject> {
    let result = result.map_err(reins_core::Error::into_object)?;
    serde_json::to_value(result)
        .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
}

impl Ops {
    pub(crate) fn new(
        engine: Arc<Engine>,
        store: Arc<dyn Store>,
        remote: Arc<Remote>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            engine,
            store,
            remote,
            clock,
        }
    }

    /// Recover the runs of the store and retry those another process held
    /// ([`recovery::recover`]): the startup recovery of `--recover`.
    pub(crate) fn recover(&self, log: Log) -> impl Future<Output = ()> + Send + 'static {
        recovery::recover(
            self.engine.clone(),
            self.store.clone(),
            self.clock.clone(),
            log,
        )
    }

    /// The engine.
    pub(crate) fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Run `op`, with `origin` in scope for the resolver.
    pub(crate) async fn perform(&self, op: HostOp, origin: Origin) -> Result<Value, ErrorObject> {
        let run = op.run().cloned();
        if let Some(run) = &run {
            self.check_owner(run, &origin).await?;
        }
        match (
            with_origin(origin.clone(), self.dispatch(op, origin)).await,
            run,
        ) {
            (Err(error), Some(run)) => Err(recovery::owned_hint(
                &self.engine,
                self.store.as_ref(),
                self.clock.as_ref(),
                &run,
                error,
            )
            .await),
            (result, _) => result,
        }
    }

    /// Whether `origin` may name `run`: always, unless it is an HTTP principal restricted to
    /// its own runs and the run's owner mark does not name it. A run it may not name does not
    /// exist for it, so the error is the one of an unknown run (section 11.2).
    pub(crate) async fn check_owner(
        &self,
        run: &RunId,
        origin: &Origin,
    ) -> Result<(), ErrorObject> {
        let Origin::Http(caller) = origin else {
            return Ok(());
        };
        if caller.runs == RunScope::All {
            return Ok(());
        }
        let owned = match self.store.artifact(run, OWNER_REF).await {
            Ok(Some(record)) => serde_json::from_slice::<Value>(&record.content)
                .is_ok_and(|owner| owner == owner_mark(&caller.name)),
            Ok(None) | Err(StoreError::NotFound(_)) => false,
            Err(error) => return Err(error.to_error(run)),
        };
        if owned {
            Ok(())
        } else {
            Err(errors::not_found("run", "run", run.as_str()))
        }
    }

    async fn dispatch(&self, op: HostOp, origin: Origin) -> Result<Value, ErrorObject> {
        let engine = &self.engine;
        match op {
            HostOp::Start(params) => self.start(*params, origin).await,
            HostOp::Events(params) => value(
                engine
                    .events(
                        &params.run,
                        params.after,
                        params.limit.map(u64::from),
                        params.wait_ms,
                    )
                    .await,
            ),
            HostOp::Signal(params) => value(engine.signal(&params.run, params.input).await),
            HostOp::Resolve(params) => value(
                engine
                    .resolve(&params.run, &params.request, params.response)
                    .await,
            ),
            HostOp::Cancel(params) => value(engine.cancel(&params.run, params.reason).await),
            HostOp::Resume(params) => value(engine.resume(&params.run).await),
            HostOp::Result(params) => value(engine.result(&params.run, params.wait_ms).await),
            HostOp::Artifact(params) => value(
                engine
                    .artifact(&params.run, &params.reference, params.offset, params.limit)
                    .await,
            ),
        }
    }

    async fn start(&self, params: StartParams, origin: Origin) -> Result<Value, ErrorObject> {
        check_origin(&params.config, &origin)?;
        let (marks, later) = self.marks(&params.config, &origin);
        let snapshot = self.engine.start_marked(params, marks).await;
        let snapshot = snapshot.map_err(reins_core::Error::into_object)?;
        self.store_later(&snapshot.run, later).await;
        serde_json::to_value(snapshot)
            .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
    }

    /// The marks a run of `config` started from `origin` is created with: over HTTP, its origin
    /// and its owner; and the announcement of each remote worker it names that has announced,
    /// for a process that recovers the run before the worker announced there. The second list
    /// holds the announcements that do not fit in the marks (more than [`MAX_RUN_MARKS`] marks,
    /// or one larger than [`MAX_MARK_BYTES`]): they are stored after the run was created, as
    /// before revision 1.4.
    fn marks(
        &self,
        config: &RunConfig,
        origin: &Origin,
    ) -> (Vec<ArtifactRecord>, Vec<(String, ArtifactRecord)>) {
        let mut marks = Vec::new();
        if let Origin::Http(caller) = origin {
            marks.push(mark(ORIGIN_REF, &origin_mark()));
            marks.push(mark(OWNER_REF, &owner_mark(&caller.name)));
        }
        let mut later = Vec::new();
        for (name, worker) in config.workers.iter().flatten() {
            if !worker.is_remote() {
                continue;
            }
            let Some(announcement) = self.remote.announcement(name.as_str()) else {
                continue;
            };
            let record = stored_announcement(name.as_str(), &announcement);
            if marks.len() < MAX_RUN_MARKS && record.content.len() <= MAX_MARK_BYTES {
                marks.push(record);
            } else {
                later.push((name.to_string(), record));
            }
        }
        (marks, later)
    }

    /// Store the announcements that did not fit in the marks of `run`.
    async fn store_later(&self, run: &RunId, later: Vec<(String, ArtifactRecord)>) {
        for (name, record) in later {
            if let Err(error) = self.store.put_artifact(run, record).await {
                // The run goes on; a process that recovers it needs the announcement in effect
                // there, which it cannot have before it recovered (docs/reference/runtime.md,
                // "Announce").
                self.remote.log().say(format_args!(
                    "the announcement of the remote worker {name} could not be stored with the run {run}: {error}"
                ));
            }
        }
    }
}

/// The artifact that holds an announcement a run was started with.
pub(crate) fn stored_announcement(worker: &str, announcement: &Announcement) -> ArtifactRecord {
    mark(&announcement_ref(worker), &announcement.to_value())
}

/// The checks of `start` that depend on where it came from, before a run is created.
fn check_origin(config: &RunConfig, origin: &Origin) -> Result<(), ErrorObject> {
    if let Origin::Pipe {
        worker_policies: false,
        ..
    } = origin
    {
        if matches!(config.policy, Some(Policy::Worker(_))) {
            return Err(ErrorObject::new(
                ErrorCode::UnsupportedCapability,
                "a policy of kind worker needs the host capability worker_policies; it was not negotiated on this connection",
            )
            .with_data("capability", "worker_policies")
            .with_data("path", "/config/policy"));
        }
        for (name, worker) in config.workers.iter().flatten() {
            if worker
                .provides
                .as_ref()
                .is_some_and(|provides| provides.policies.is_some())
            {
                return Err(ErrorObject::new(
                    ErrorCode::UnsupportedCapability,
                    format!(
                        "the worker {name} lists provides.policies, which needs the host capability worker_policies; it was not negotiated on this connection"
                    ),
                )
                .with_data("capability", "worker_policies")
                .with_data("path", format!("/config/workers/{name}/provides/policies")));
            }
        }
    }
    if let Origin::Http(_) = origin {
        if config.controller.kind == ControllerKind::Host {
            return Err(errors::validation_failed_at(
                "config",
                "/config/controller/kind",
                "a host that uses HTTP serves no controller; use a worker, a remote worker or a built-in controller",
            ));
        }
        if matches!(config.policy, Some(Policy::Host(_))) {
            return Err(errors::validation_failed_at(
                "config",
                "/config/policy/kind",
                "a host that uses HTTP serves no policy; use a static policy, whose defer rules become approval requests, or a policy of kind worker, served by a remote worker",
            ));
        }
    }
    for (name, worker) in config.workers.iter().flatten() {
        let path = format!("/config/workers/{name}");
        match origin {
            Origin::Pipe {
                remote_workers: false,
                ..
            } if worker.is_remote() => {
                return Err(ErrorObject::new(
                    ErrorCode::UnsupportedCapability,
                    format!(
                        "the worker {name} is a remote worker, which needs the host capability remote_workers; it was not negotiated on this connection"
                    ),
                )
                .with_data("capability", "remote_workers")
                .with_data("path", path));
            }
            Origin::Http(caller) if !caller.process_workers && !worker.is_remote() => {
                return Err(ErrorObject::new(
                    ErrorCode::Denied,
                    format!(
                        "the settings do not allow this principal to start runs with process workers ({name}); process workers run programs as the runtime's user"
                    ),
                )
                .with_data("source", "settings")
                .with_data("reason", "process_workers_not_allowed")
                .with_data("path", path));
            }
            Origin::Http(caller)
                if worker.is_remote()
                    && caller
                        .remote_workers
                        .as_ref()
                        .is_some_and(|allowed| !allowed.contains(name.as_str())) =>
            {
                return Err(ErrorObject::new(
                    ErrorCode::Denied,
                    format!(
                        "the settings do not allow this principal to start runs with the remote worker {name}"
                    ),
                )
                .with_data("source", "settings")
                .with_data("reason", "remote_worker_not_allowed")
                .with_data("path", path));
            }
            _ => {}
        }
    }
    Ok(())
}
