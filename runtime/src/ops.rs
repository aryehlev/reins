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

    /// Run `op`.
    pub(crate) async fn perform(&self, op: HostOp, origin: Origin) -> Result<Value, ErrorObject> {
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
        self.store_announcements(&snapshot.run, &params.config)
            .await;
        serde_json::to_value(snapshot)
            .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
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
                .with_data("reason", "process_workers_not_allowed")
                .with_data("path", path));
            }
            _ => {}
        }
    }
    Ok(())
}
