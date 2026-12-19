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

use std::future::Future;
use std::sync::Arc;

use reins_core::error::errors;
use reins_core::store::{ArtifactRecord, Store};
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

/// Where a request came from, as far as its meaning depends on it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Origin {
    /// A pipe host, and whether its `hello` negotiated `remote_workers`.
    Pipe { remote_workers: bool },
    /// An HTTP principal, and whether the settings let it name process workers.
    Http { process_workers: bool },
}

tokio::task_local! {
    /// The origin of the host operation this task performs, for the resolver.
    static ORIGIN: Origin;
}

/// The origin of the host operation in progress on this task, if any: set by [`Ops::perform`]
/// and by [`with_origin`].
pub(crate) fn current_origin() -> Option<Origin> {
    ORIGIN.try_with(|origin| *origin).ok()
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

/// The reference under which a run stores the announcement of a remote worker it uses, for
/// its recovery by a process the worker has not announced to yet.
pub(crate) fn announcement_ref(worker: &str) -> String {
    format!("x-remote-worker/{worker}")
}

/// The host operations of a runtime process.
pub(crate) struct Ops {
    engine: Arc<Engine>,
    store: Arc<dyn Store>,
    remote: Arc<Remote>,
}

fn value<T: serde::Serialize>(result: reins_core::Result<T>) -> Result<Value, ErrorObject> {
    let result = result.map_err(reins_core::Error::into_object)?;
    serde_json::to_value(result)
        .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
}

impl Ops {
    pub(crate) fn new(engine: Arc<Engine>, store: Arc<dyn Store>, remote: Arc<Remote>) -> Self {
        Self {
            engine,
            store,
            remote,
        }
    }

    /// The engine.
    pub(crate) fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Run `op`, with `origin` in scope for the resolver.
    pub(crate) async fn perform(&self, op: HostOp, origin: Origin) -> Result<Value, ErrorObject> {
        with_origin(origin, self.dispatch(op, origin)).await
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
        check_origin(&params.config, origin)?;
        let snapshot = self.engine.start(params.clone()).await;
        let snapshot = snapshot.map_err(reins_core::Error::into_object)?;
        if let Origin::Http { .. } = origin {
            self.mark_http(&snapshot.run).await;
        }
        self.store_announcements(&snapshot.run, &params.config)
            .await;
        serde_json::to_value(snapshot)
            .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
    }

    /// Mark `run` as started over HTTP. When the mark cannot be stored, the run is cancelled:
    /// without it, a later recovery in a process that also serves a pipe could serve the run
    /// what the pipe host provides.
    async fn mark_http(&self, run: &RunId) {
        let mut record = ArtifactRecord::json(&origin_mark());
        if let Ok(reference) = ORIGIN_REF.parse() {
            record.descriptor.reference = reference;
        }
        let Err(error) = self.store.put_artifact(run, record).await else {
            return;
        };
        self.remote.log().say(format_args!(
            "the run {run} was started over HTTP and the mark that says so could not be stored ({error}); the run is cancelled"
        ));
        let reason = "the runtime could not record that the run was started over HTTP".to_owned();
        if let Err(error) = self.engine.cancel(run, Some(reason)).await {
            self.remote.log().say(format_args!(
                "the run {run} could not be cancelled either: {}",
                error.object().message
            ));
        }
    }

    /// Store the announcements the run was started with, for a process that recovers it before
    /// its remote workers announced there.
    async fn store_announcements(&self, run: &RunId, config: &RunConfig) {
        for (name, worker) in config.workers.iter().flatten() {
            if !worker.is_remote() {
                continue;
            }
            let Some(announcement) = self.remote.announcement(name.as_str()) else {
                continue;
            };
            let record = stored_announcement(name.as_str(), &announcement);
            if let Err(error) = self.store.put_artifact(run, record).await {
                // The run goes on; a process that recovers it needs the announcement in effect
                // there, which it cannot have before it recovered (see the README).
                self.remote.log().say(format_args!(
                    "the announcement of the remote worker {name} could not be stored with the run {run}: {error}"
                ));
            }
        }
    }
}

/// The artifact that holds an announcement a run was started with.
pub(crate) fn stored_announcement(worker: &str, announcement: &Announcement) -> ArtifactRecord {
    let mut record = ArtifactRecord::json(&announcement.to_value());
    if let Ok(reference) = announcement_ref(worker).parse() {
        record.descriptor.reference = reference;
    }
    record
}

/// The checks of `start` that depend on where it came from, before a run is created.
fn check_origin(config: &RunConfig, origin: Origin) -> Result<(), ErrorObject> {
    if let Origin::Http { .. } = origin {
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
                "a host that uses HTTP serves no policy; use a static policy, whose defer rules become approval requests",
            ));
        }
    }
    for (name, worker) in config.workers.iter().flatten() {
        let path = format!("/config/workers/{name}");
        match origin {
            Origin::Pipe {
                remote_workers: false,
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
            Origin::Http {
                process_workers: false,
            } if !worker.is_remote() => {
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
            _ => {}
        }
    }
    Ok(())
}
