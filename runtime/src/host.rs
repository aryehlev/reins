//! The host connection (contract 1, protocol section 8): one JSON Lines connection, the host's
//! requests in one direction and the runtime's requests to a host that serves extensions in the
//! other (section 8.12).
//!
//! * Every line is checked in the order of section 2.7: well-formed, `id`, `v`, `op`, then the
//!   schema of the request. A line that is not well-formed, or has no usable `id`, is a
//!   connection fault: the connection is closed. The runtime shuts down as at the end of input
//!   and then fails its requests still in flight to the host with `invalid_message`; the runs
//!   that waited for them stay as they are in the store, for a new connection to recover.
//! * `hello` must come first (`conflict`, `data.reason` `hello_required`) and only once
//!   (`hello_repeated`). It is handled before the next line is read, so requests pipelined after
//!   it see its outcome.
//! * Every other request runs as a task of its own: no operation blocks the connection
//!   (section 8.1), and replies are written in the order they complete.
//! * A subscription writes its notifications one at a time, each after the previous one was
//!   written; the engine coalesces ephemeral events meanwhile, so a slow host never makes the
//!   runtime buffer without bound. After the reply to `unsubscribe`, nothing more is written for
//!   that subscription. Unsubscribing from a subscription that ended or was unsubscribed already
//!   changes nothing and succeeds (the connection remembers the last [`MAX_SUBSCRIPTIONS`] closed
//!   ones); a `sub` this connection never issued is `not_found`.
//! * The host chooses how large the replies to `events` (up to 1000 events) and `artifact` (up
//!   to 1 MiB) are. At most [`LARGE_REPLIES`] of them are prepared or waiting to be written at
//!   once; the next one is prepared when one of them was written. With `wait_ms`, `events` first
//!   waits for an event without taking a place, then reads. Together with the pause in reading
//!   (crate root, `OUTPUT_BACKLOG_BYTES`), a host that sends requests without reading the replies
//!   holds the runtime's memory to a few such replies, not to one per request.
//! * Bounds: at most [`MAX_REQUESTS_IN_FLIGHT`] host requests are served at once and at most
//!   [`MAX_SUBSCRIPTIONS`] subscriptions are open; beyond that a request is refused at once
//!   (`internal`, retryable, `data.reason` `too_many_requests` or `too_many_subscriptions`). A
//!   request whose `id` is that of a request still in flight is refused (`invalid_message`,
//!   `data.path` `/id`) and not executed: section 2.3 forbids reusing an `id`, and executing both
//!   would leave the host unable to tell their replies apart.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use reins_core::engine::Notification;
use reins_core::error::errors;
use reins_core::Engine;
use reins_protocol::capability::{select_version, CapabilitySet, HostCapability};
use reins_protocol::codec::{
    self, Disposition, Frame, LineError, MessageClass, Receiver, Rejection,
};
use reins_protocol::envelope::ErrorReply;
use reins_protocol::host::{
    EndNotification, EventNotification, HostHelloParams, HostHelloResult, HostRequest,
    ProvideParams, ProvideResult, SubscribeParams,
};
use reins_protocol::ident::MessageId;
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use tokio::sync::{Notify, Semaphore};
use tokio::time::Instant;

use crate::log::Log;
use crate::ops::{with_origin, HostOp, Ops, Origin};
use crate::peer::{put_artifact, Outbox};
use crate::resolver::{HostKind, HostLink, HostServed};
use crate::settings::HostSettings;
use crate::tasks::Tasks;
use crate::worker::{runtime_info, supported};

/// The most host requests one connection serves at once; more are refused at once.
pub(crate) const MAX_REQUESTS_IN_FLIGHT: usize = 4096;

/// The most subscriptions one connection has open at once; more are refused.
pub(crate) const MAX_SUBSCRIPTIONS: usize = 4096;

/// The most replies to `events` and `artifact` one connection prepares or holds unwritten at
/// once.
pub(crate) const LARGE_REPLIES: usize = 16;

/// How long the startup recovery waits for the first request of a host that negotiated `provide`
/// ([`Connection::recover`]).
const PROVIDE_WAIT: Duration = Duration::from_secs(2);

/// The subscriptions of a connection that are over, the most recent [`MAX_SUBSCRIPTIONS`]: an
/// `unsubscribe` that races their `end` succeeds without the connection keeping every
/// subscription it ever had.
#[derive(Default)]
struct Closed {
    names: HashSet<String>,
    order: VecDeque<String>,
}

impl Closed {
    fn insert(&mut self, sub: &str) {
        if !self.names.insert(sub.to_owned()) {
            return;
        }
        self.order.push_back(sub.to_owned());
        if self.order.len() > MAX_SUBSCRIPTIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.names.remove(&oldest);
            }
        }
    }
}

/// The gate of one subscription: open until `unsubscribe`.
struct Gate {
    open: Mutex<bool>,
    stop: Notify,
}

/// One host connection.
pub(crate) struct Connection {
    engine: Arc<Engine>,
    ops: Arc<Ops>,
    outbox: Outbox,
    host: Arc<HostLink>,
    recover: bool,
    /// Whether the runtime offers the host capability `remote_workers` (it serves the HTTP
    /// endpoint remote workers connect to).
    remote_workers: bool,
    /// The bounds of what the host provides (`host.*`, section 8.15).
    limits: HostSettings,
    /// Held while a `provide` builds and swaps what the host serves.
    providing: Mutex<()>,
    /// Told when a request of the host after its `hello` was read, and a `provide` applied.
    asked: Notify,
    log: Log,
    subscriptions: Mutex<HashMap<String, Arc<Gate>>>,
    closed: Mutex<Closed>,
    tasks: Tasks,
    /// The ids of the host's requests that are not answered yet.
    inflight: Mutex<HashSet<String>>,
    /// Places for replies to `events` and `artifact` ([`LARGE_REPLIES`]).
    large: Arc<Semaphore>,
}

fn too_many(what: &str, limit: usize, reason: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::Internal,
        format!("the host has {limit} {what}, the most this runtime serves on one connection; try again once some are done"),
    )
    .with_retryable(true)
    .with_data("reason", reason)
    .with_data("limit", limit)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Connection {
    pub(crate) fn new(
        ops: Arc<Ops>,
        outbox: Outbox,
        host: Arc<HostLink>,
        recover: bool,
        remote_workers: bool,
        limits: HostSettings,
        log: Log,
    ) -> Arc<Self> {
        Arc::new(Self {
            engine: ops.engine().clone(),
            ops,
            outbox,
            host,
            recover,
            remote_workers,
            limits,
            providing: Mutex::new(()),
            asked: Notify::new(),
            log,
            subscriptions: Mutex::new(HashMap::new()),
            closed: Mutex::new(Closed::default()),
            tasks: Tasks::default(),
            inflight: Mutex::new(HashSet::new()),
            large: Arc::new(Semaphore::new(LARGE_REPLIES)),
        })
    }

    /// Run `task` as part of this connection: it is aborted when the connection closes.
    fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(task);
    }

    /// Abort every task of the connection without waiting for it: each holds the connection.
    pub(crate) fn abort(&self) {
        self.tasks.abort();
    }

    /// Abort every task of the connection and wait until they are gone. Afterwards the
    /// connection holds the only reference to the engine it was given.
    pub(crate) async fn close(&self) {
        self.tasks.end(Instant::now()).await;
        for gate in lock(&self.subscriptions).values() {
            *lock(&gate.open) = false;
        }
    }

    fn reply(&self, id: &MessageId, result: Result<Value, ErrorObject>) {
        self.outbox.line(Self::reply_line(id, &result));
    }

    /// Queue a reply; the receiver completes once it was written.
    fn reply_acknowledged(
        &self,
        id: &MessageId,
        result: Result<Value, ErrorObject>,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.outbox.line_acknowledged(Self::reply_line(id, &result))
    }

    fn reply_line(id: &MessageId, result: &Result<Value, ErrorObject>) -> String {
        let line = match result {
            Ok(value) => codec::encode(&json!({"v": 1, "id": id, "result": value})),
            Err(error) => codec::encode(&ErrorReply::new(id.clone(), error.clone())),
        };
        let line = line.unwrap_or_else(|problem| {
            let error = ErrorObject::new(
                ErrorCode::Internal,
                format!("the reply cannot be written: {problem}"),
            );
            codec::encode(&ErrorReply::new(id.clone(), error))
                .expect("an error reply can always be written")
        });
        line
    }

    /// Reply to a request that was accepted for execution: its `id` is free again.
    fn answer(&self, id: &MessageId, result: Result<Value, ErrorObject>) {
        lock(&self.inflight).remove(id.as_str());
        self.reply(id, result);
    }

    /// Handle one line. The error of a connection fault, after which the connection must close.
    pub(crate) fn line(
        self: &Arc<Self>,
        line: Result<Vec<u8>, LineError>,
    ) -> Result<(), ErrorObject> {
        let decoded = match line {
            Ok(line) => codec::decode(&line, Receiver::RuntimeFromHost),
            Err(error) => Err(Rejection::connection_fault(&error)),
        };
        match decoded {
            Ok(None) => Ok(()),
            Ok(Some(frame)) => {
                match frame.class() {
                    MessageClass::Request => self.request(frame),
                    MessageClass::Reply | MessageClass::StreamItem => {
                        self.host.channel.peer.deliver(frame);
                    }
                    MessageClass::Notification => {}
                }
                Ok(())
            }
            Err(rejection) => self.rejected(rejection),
        }
    }

    fn rejected(&self, rejection: Rejection) -> Result<(), ErrorObject> {
        match rejection.disposition {
            Disposition::ConnectionFault => {
                self.log.say(format_args!(
                    "the host sent a line that is not well-formed ({}); the connection is closed",
                    rejection.error.message
                ));
                return Err(rejection.error);
            }
            Disposition::Reply(id) => self.reply(&id, Err(rejection.error)),
            Disposition::FailRequest(id) => {
                self.host.channel.peer.fail(id.as_str(), rejection.error);
            }
            Disposition::Discard => {}
        }
        Ok(())
    }

    fn request(self: &Arc<Self>, frame: Frame) {
        let id = frame.id().cloned().expect("a request has an id");
        let definition = frame
            .op()
            .and_then(Definition::host_request)
            .expect("the op of a host request is known");
        if let Err(rejection) = frame.validate(definition) {
            self.reply(&id, Err(rejection.error));
            return;
        }
        let request: HostRequest = match serde_json::from_value(frame.into_message()) {
            Ok(request) => request,
            Err(error) => {
                self.reply(
                    &id,
                    Err(ErrorObject::invalid_message(error.to_string(), None)),
                );
                return;
            }
        };
        if let HostRequest::Hello(hello) = request {
            let result = self.hello(hello.params);
            let recover = self.recover && result.is_ok();
            self.reply(&id, result);
            if recover {
                // Only now that the reply is queued: what a recovered run asks the host goes out
                // behind it, never as the first line of the connection (section 3.2).
                self.recover();
            }
            return;
        }
        if !self.host.said_hello() {
            self.reply(
                &id,
                Err(ErrorObject::new(
                    ErrorCode::Conflict,
                    "hello must be the first request on the connection",
                )
                .with_data("reason", "hello_required")),
            );
            return;
        }
        {
            let mut inflight = lock(&self.inflight);
            if inflight.contains(id.as_str()) {
                drop(inflight);
                self.reply(
                    &id,
                    Err(ErrorObject::invalid_message(
                        format!(
                            "the id {id} is the id of a request still in flight; a sender must not reuse an id on one connection, so this request is not executed"
                        ),
                        Some("/id"),
                    )),
                );
                return;
            }
            if inflight.len() >= MAX_REQUESTS_IN_FLIGHT {
                drop(inflight);
                self.reply(
                    &id,
                    Err(too_many(
                        "requests in flight",
                        MAX_REQUESTS_IN_FLIGHT,
                        "too_many_requests",
                    )),
                );
                return;
            }
            inflight.insert(id.as_str().to_owned());
        }
        if let HostRequest::Provide(provide) = request {
            // Applied before the next line is read, so that `provide` requests take effect in
            // the order they were read and a request read after one sees its outcome.
            let result = self.provide(provide.params);
            self.asked.notify_one();
            self.answer(&id, result);
            return;
        }
        self.asked.notify_one();
        let connection = self.clone();
        self.spawn(async move {
            if let HostRequest::Subscribe(subscribe) = request {
                connection.subscribe(id, subscribe.params).await;
                return;
            }
            if matches!(request, HostRequest::Events(_) | HostRequest::Artifact(_)) {
                connection.large(id, request).await;
                return;
            }
            let result = connection.operation(request).await;
            connection.answer(&id, result);
        });
    }

    /// The startup recovery (`--recover`), once the host's `hello` is answered. The pipe host asks
    /// for these recoveries: they are its operations ([`crate::ops`]). The retries of runs another
    /// process held end with the connection.
    ///
    /// `hello` cannot carry everything a host serves: the capabilities its controllers declare,
    /// the features of its models, its context builders and its observers follow in a `provide`
    /// (section 8.2), and a run takes what the host serves when it becomes active. So the recovery
    /// of a host that negotiated `provide` begins with its first request, or after
    /// [`PROVIDE_WAIT`] when it asks for nothing.
    fn recover(self: &Arc<Self>) {
        let recovery = with_origin(self.origin(), self.ops.recover(self.log));
        let waits = self.host.served().is_some_and(|served| served.provide);
        let connection = self.clone();
        self.spawn(async move {
            if waits {
                let _ = tokio::time::timeout(PROVIDE_WAIT, connection.asked.notified()).await;
            }
            recovery.await;
        });
    }

    /// Serve `events` or `artifact` in one of the [`LARGE_REPLIES`] places, which is free again
    /// once the reply was written (or could not be).
    async fn large(&self, id: MessageId, mut request: HostRequest) {
        if let HostRequest::Events(events) = &mut request {
            let params = &mut events.params;
            if params.wait_ms.unwrap_or(0) > 0 {
                // Wait for a first event without a place: a single event, then the real read.
                let waited = self
                    .engine
                    .events(&params.run, params.after, Some(1), params.wait_ms)
                    .await;
                if let Err(error) = waited {
                    self.answer(&id, Err(error.into_object()));
                    return;
                }
                params.wait_ms = None;
            }
        }
        let Ok(_place) = self.large.clone().acquire_owned().await else {
            return;
        };
        let result = self.operation(request).await;
        lock(&self.inflight).remove(id.as_str());
        if let Some(written) = self.reply_acknowledged(&id, result) {
            let _ = written.await;
        }
    }

    /// The origin of this connection's operations: the host capabilities its `hello`
    /// negotiated.
    fn origin(&self) -> Origin {
        let served = self.host.served();
        Origin::Pipe {
            remote_workers: served.as_ref().is_some_and(|served| served.remote_workers),
            worker_policies: served.as_ref().is_some_and(|served| served.worker_policies),
        }
    }

    fn hello(self: &Arc<Self>, params: HostHelloParams) -> Result<Value, ErrorObject> {
        if self.host.said_hello() {
            return Err(ErrorObject::new(
                ErrorCode::Conflict,
                "hello was already completed on this connection",
            )
            .with_data("reason", "hello_repeated"));
        }
        let protocol = select_version(params.protocol)?;
        let ours = supported(self.engine.child_settings().enabled);
        let mut offered = ours.to_names();
        if self.remote_workers {
            offered.push(HostCapability::RemoteWorkers.name());
        }
        offered.push(HostCapability::WorkerPolicies.name());
        offered.push(HostCapability::Provide.name());
        offered.push(HostCapability::Artifacts.name());
        let artifacts = HostCapability::Artifacts.negotiated(&params.capabilities, &offered);
        let mut served = HostServed {
            capabilities: CapabilitySet::negotiate(&params.capabilities, &ours.to_names()),
            offered: ours,
            remote_workers: HostCapability::RemoteWorkers
                .negotiated(&params.capabilities, &offered),
            worker_policies: HostCapability::WorkerPolicies
                .negotiated(&params.capabilities, &offered),
            provide: HostCapability::Provide.negotiated(&params.capabilities, &offered),
            ..HostServed::default()
        };
        if let Some(provides) = &params.provides {
            let twice = |list: &str, index: usize, name: &str| {
                ErrorObject::invalid_message(
                    format!("{name} is listed twice in provides.{list}"),
                    Some(&format!("/params/provides/{list}/{index}/name")),
                )
            };
            for (index, item) in provides.controllers.iter().flatten().enumerate() {
                if served
                    .controllers
                    .insert(item.name.as_str().to_owned(), None)
                    .is_some()
                {
                    return Err(twice("controllers", index, item.name.as_str()));
                }
            }
            for (index, spec) in provides.tools.iter().flatten().enumerate() {
                let name = spec.name.as_str().to_owned();
                if served.tools.insert(name.clone(), spec.clone()).is_some() {
                    return Err(twice("tools", index, &name));
                }
            }
            for (index, item) in provides.models.iter().flatten().enumerate() {
                if served
                    .models
                    .insert(item.name.as_str().to_owned(), None)
                    .is_some()
                {
                    return Err(twice("models", index, item.name.as_str()));
                }
            }
            for (index, item) in provides.policies.iter().flatten().enumerate() {
                if !served.policies.insert(item.name.as_str().to_owned()) {
                    return Err(twice("policies", index, item.name.as_str()));
                }
            }
        }
        if !self.host.hello(served) {
            return Err(ErrorObject::new(
                ErrorCode::Conflict,
                "hello was already completed on this connection",
            )
            .with_data("reason", "hello_repeated"));
        }
        if artifacts {
            self.host.channel.peer.allow_artifacts();
        }
        self.log.say(format_args!(
            "hello from {} {}",
            params.host.name, params.host.version
        ));
        let result = HostHelloResult {
            protocol,
            runtime: runtime_info(),
            capabilities: offered,
        };
        serde_json::to_value(result)
            .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
    }

    /// Run a host operation: the same code as over HTTP ([`Ops`]), with this connection's
    /// negotiated host capabilities.
    async fn operation(&self, request: HostRequest) -> Result<Value, ErrorObject> {
        let op = match request {
            HostRequest::Start(request) => HostOp::Start(request.params),
            HostRequest::Events(request) => HostOp::Events(request.params),
            HostRequest::Unsubscribe(request) => {
                return self.unsubscribe(request.params.sub.as_str())
            }
            HostRequest::Signal(request) => HostOp::Signal(request.params),
            HostRequest::Resolve(request) => HostOp::Resolve(request.params),
            HostRequest::Cancel(request) => HostOp::Cancel(request.params),
            HostRequest::Resume(request) => HostOp::Resume(request.params),
            HostRequest::Result(request) => HostOp::Result(request.params),
            HostRequest::Artifact(request) => HostOp::Artifact(request.params),
            // Revision 1.4 (section 8.16): an artifact of the host-served tool call in flight
            // whose host-connection invoke id is `invoke`.
            HostRequest::PutArtifact(request) => {
                let params = request.params;
                let handle = self
                    .host
                    .channel
                    .peer
                    .artifact_handle(&params.invoke, "the operation `put_artifact`")?;
                return put_artifact(&handle, &params.invoke, &params.artifact()).await;
            }
            HostRequest::Hello(_) | HostRequest::Subscribe(_) | HostRequest::Provide(_) => {
                unreachable!("hello, subscribe and provide are handled before")
            }
        };
        self.ops.perform(op, self.origin()).await
    }

    /// `provide` (section 8.15, revision 1.4): change what the host serves, all or nothing,
    /// and answer what it serves afterwards.
    fn provide(&self, params: ProvideParams) -> Result<Value, ErrorObject> {
        let _providing = lock(&self.providing);
        let current = self
            .host
            .served()
            .ok_or_else(|| errors::internal("provide before hello"))?;
        if !current.provide {
            return Err(ErrorObject::unsupported_capability(
                "provide",
                "the operation `provide`",
            ));
        }
        let mut next = (*current).clone();
        provision(&mut next, &params)?;
        for (kind, list, bound, limit) in [
            (
                HostKind::Controller,
                "controllers",
                "host.max_controllers",
                self.limits.max_controllers,
            ),
            (
                HostKind::Tool,
                "tools",
                "host.max_tools",
                self.limits.max_tools,
            ),
            (
                HostKind::Model,
                "models",
                "host.max_models",
                self.limits.max_models,
            ),
            (
                HostKind::Policy,
                "policies",
                "host.max_policies",
                self.limits.max_policies,
            ),
            (
                HostKind::ContextBuilder,
                "context_builders",
                "host.max_context_builders",
                self.limits.max_context_builders,
            ),
            (
                HostKind::Observer,
                "observers",
                "host.max_observers",
                self.limits.max_observers,
            ),
        ] {
            // The items of `hello` count, but `hello` itself is not bounded: a request is
            // refused only when it adds to a kind that is then over its bound.
            let after = next.count(kind) as u64;
            if after > limit && after > current.count(kind) as u64 {
                return Err(ErrorObject::invalid_message(
                    format!(
                        "the connection would provide {after} {list}; the runtime accepts at most {limit} ({bound})"
                    ),
                    Some(&format!("/params/provides/{list}")),
                )
                .with_data("reason", "too_large")
                .with_data("limit", limit)
                .with_data("bound", bound));
            }
        }
        let names = next.names();
        self.host.replace(next);
        serde_json::to_value(ProvideResult { provides: names })
            .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
    }

    async fn subscribe(&self, id: MessageId, params: SubscribeParams) {
        if lock(&self.subscriptions).len() >= MAX_SUBSCRIPTIONS {
            self.answer(
                &id,
                Err(too_many(
                    "subscriptions open",
                    MAX_SUBSCRIPTIONS,
                    "too_many_subscriptions",
                )),
            );
            return;
        }
        let mut subscription = match self.engine.subscribe(&params.run, params.after).await {
            Ok(subscription) => subscription,
            Err(error) => {
                self.answer(&id, Err(error.into_object()));
                return;
            }
        };
        let sub = subscription.id().clone();
        let gate = Arc::new(Gate {
            open: Mutex::new(true),
            stop: Notify::new(),
        });
        lock(&self.subscriptions).insert(sub.as_str().to_owned(), gate.clone());
        self.answer(&id, Ok(json!({"sub": sub})));
        self.follow(&mut subscription, &sub, &gate).await;
        // Ended, unsubscribed or stopped: the subscription is over.
        self.forget(sub.as_str());
    }

    /// Move a subscription from the open ones to the closed ones.
    fn forget(&self, sub: &str) -> Option<Arc<Gate>> {
        let mut subscriptions = lock(&self.subscriptions);
        let gate = subscriptions.remove(sub);
        lock(&self.closed).insert(sub);
        gate
    }

    /// Write the notifications of a subscription until it ends or is unsubscribed.
    async fn follow(
        &self,
        subscription: &mut reins_core::engine::Subscription,
        sub: &reins_protocol::ident::SubscriptionId,
        gate: &Gate,
    ) {
        loop {
            let next = tokio::select! {
                next = subscription.next() => next,
                () = gate.stop.notified() => return,
            };
            let (line, end) = match next {
                Some(Notification::Event(event)) => (
                    codec::encode(&EventNotification::new(sub.clone(), *event)),
                    false,
                ),
                Some(Notification::End) | None => {
                    (codec::encode(&EndNotification::new(sub.clone())), true)
                }
            };
            let line = match line {
                Ok(line) => line,
                Err(problem) => {
                    self.log.say(format_args!(
                        "an event of subscription {sub} cannot be written: {problem}"
                    ));
                    continue;
                }
            };
            let written = {
                let mut open = lock(&gate.open);
                if !*open {
                    return;
                }
                if end {
                    *open = false;
                }
                self.outbox.line_acknowledged(line)
            };
            if end {
                return;
            }
            let Some(written) = written else { return };
            tokio::select! {
                _ = written => {}
                () = gate.stop.notified() => return,
            }
        }
    }

    fn unsubscribe(&self, sub: &str) -> Result<Value, ErrorObject> {
        let known =
            lock(&self.subscriptions).contains_key(sub) || lock(&self.closed).names.contains(sub);
        if !known {
            return Err(errors::not_found("sub", "subscription", sub));
        }
        if let Some(gate) = self.forget(sub) {
            *lock(&gate.open) = false;
            gate.stop.notify_one();
        }
        Ok(json!({}))
    }
}

/// Apply `params` of a `provide` to `served`, or refuse it (`invalid_message` with `data.path`)
/// and leave `served` to be dropped: a name twice within one kind, or a name both added and
/// withdrawn (section 8.15). A controller that declares its capabilities gets its own set: the
/// base set plus those of them the runtime listed in its reply to `hello` (section 3.2).
fn provision(served: &mut HostServed, params: &ProvideParams) -> Result<(), ErrorObject> {
    use std::collections::BTreeSet;

    let empty = Default::default();
    let provides = params.provides.as_ref().unwrap_or(&empty);
    let empty = Default::default();
    let withdraw = params.withdraw.as_ref().unwrap_or(&empty);
    let added = |list: &str, names: Vec<&str>| -> Result<BTreeSet<String>, ErrorObject> {
        let mut seen = BTreeSet::new();
        for (index, name) in names.into_iter().enumerate() {
            if !seen.insert(name.to_owned()) {
                return Err(ErrorObject::invalid_message(
                    format!("{name} is listed twice in provides.{list}"),
                    Some(&format!("/params/provides/{list}/{index}/name")),
                ));
            }
        }
        Ok(seen)
    };
    let withdrawn = |list: &str,
                     names: &Option<Vec<reins_protocol::ident::Name>>,
                     added: &BTreeSet<String>|
     -> Result<Vec<String>, ErrorObject> {
        let mut seen = BTreeSet::new();
        for (index, name) in names.iter().flatten().enumerate() {
            let path = format!("/params/withdraw/{list}/{index}");
            if !seen.insert(name.as_str()) {
                return Err(ErrorObject::invalid_message(
                    format!("{name} is listed twice in withdraw.{list}"),
                    Some(&path),
                ));
            }
            if added.contains(name.as_str()) {
                return Err(ErrorObject::invalid_message(
                    format!("{name} is both provided and withdrawn in one request"),
                    Some(&path),
                ));
            }
        }
        Ok(seen.into_iter().map(str::to_owned).collect())
    };
    fn named(items: &Option<Vec<reins_protocol::common::NamedItem>>) -> Vec<&str> {
        items
            .iter()
            .flatten()
            .map(|item| item.name.as_str())
            .collect()
    }
    let controllers = added(
        "controllers",
        provides
            .controllers
            .iter()
            .flatten()
            .map(|item| item.name.as_str())
            .collect(),
    )?;
    let tools = added(
        "tools",
        provides
            .tools
            .iter()
            .flatten()
            .map(|spec| spec.name.as_str())
            .collect(),
    )?;
    let models = added(
        "models",
        provides
            .models
            .iter()
            .flatten()
            .map(|item| item.name.as_str())
            .collect(),
    )?;
    let policies = added("policies", named(&provides.policies))?;
    let context_builders = added("context_builders", named(&provides.context_builders))?;
    let observers = added("observers", named(&provides.observers))?;
    let gone_controllers = withdrawn("controllers", &withdraw.controllers, &controllers)?;
    let gone_tools = withdrawn("tools", &withdraw.tools, &tools)?;
    let gone_models = withdrawn("models", &withdraw.models, &models)?;
    let gone_policies = withdrawn("policies", &withdraw.policies, &policies)?;
    let gone_context_builders = withdrawn(
        "context_builders",
        &withdraw.context_builders,
        &context_builders,
    )?;
    let gone_observers = withdrawn("observers", &withdraw.observers, &observers)?;

    // Valid: apply. A name the host does not provide is ignored when withdrawn.
    for name in &gone_controllers {
        served.controllers.remove(name);
    }
    for name in &gone_tools {
        served.tools.remove(name);
    }
    for name in &gone_models {
        served.models.remove(name);
    }
    for name in &gone_policies {
        served.policies.remove(name);
    }
    for name in &gone_context_builders {
        served.context_builders.remove(name);
    }
    for name in &gone_observers {
        served.observers.remove(name);
    }
    let runtime = served.offered.to_names();
    for item in provides.controllers.iter().flatten() {
        let own = item
            .capabilities
            .as_deref()
            .map(|declared| CapabilitySet::negotiate(declared, &runtime));
        served
            .controllers
            .insert(item.name.as_str().to_owned(), own);
    }
    for spec in provides.tools.iter().flatten() {
        served
            .tools
            .insert(spec.name.as_str().to_owned(), spec.clone());
    }
    for item in provides.models.iter().flatten() {
        served
            .models
            .insert(item.name.as_str().to_owned(), item.features.clone());
    }
    served.policies.extend(policies);
    served.context_builders.extend(context_builders);
    served.observers.extend(observers);
    Ok(())
}
