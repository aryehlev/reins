//! The [`Extensions`] resolver of the runtime: where the controller, tools, model providers and
//! policies of a run come from.
//!
//! * Controllers of kind `builtin`: `coding.repair` and `coding.review` are built here, with the
//!   specifications of exactly the run's tools; `one-pass` and `repair` come from the engine's
//!   factories.
//! * Kind `host`, and the tools, models and policies the host listed under `provides`: served on
//!   the host connection (section 8.12), with the capability set negotiated in its `hello`.
//! * Kind `worker`, and what workers provide: the processes of `config.workers`, started when
//!   the run becomes active here and stopped when it is no longer, and the remote workers of
//!   `config.workers` (kind `remote`, section 11.6), served by leases under the announcement in
//!   effect when the run became active (see [`crate::lease`]).
//! * Tools named `mcp.<server>.<tool>` of a server of the settings (`mcp.servers`): the tools of
//!   MCP servers, started when a run that names them becomes active (see [`crate::mcp`]).
//! * Everything else: the runtime's built-in tools and model adapters. The tools `code.*` start
//!   the language servers of the settings when they need them; those of a run's disposable
//!   workspaces are stopped when the run is no longer active here.
//!
//! What the host serves is offered only to runs a pipe operation opens: a run that an operation
//! over HTTP starts or recovers, and a run started over HTTP (marked in the store, see
//! [`crate::ops::ORIGIN_REF`]) whoever recovers it, are served nothing by the pipe host of a
//! runtime that serves both (section 11.4). A controller of kind `host` then cannot be resolved
//! and the recovery fails; a host tool, provider or policy is missing for the run.
//!
//! A name the run refers to that more than one of these sources provides refuses the run
//! (`validation_failed`, stage `config`), so that a run never depends on an order of precedence.
//! When a stored run is recovered on a new host connection, it is served by that connection if
//! the host provides the same names and negotiated every capability the run uses; otherwise the
//! recovery fails (the engine reports `internal`) or the missing tool, provider or policy is
//! missing for the run, as section 10.3 and the core documentation describe.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::context::ContextBuilder;
use reins_core::controller::Controller;
use reins_core::error::errors;
use reins_core::extensions::{Extensions, RunInfo};
use reins_core::model::ModelProvider;
use reins_core::observer::Observer;
use reins_core::policy::Policy;
use reins_core::record::RunRecord;
use reins_core::store::Store;
use reins_core::tool::Tool;
use reins_lsp::LanguageServers;
use reins_protocol::adapter::WorkerProvides;
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{
    ChatFeatureSet, ChatFeatures, IsolationLevel, NamedItem, ToolSpec, WorkspaceKind,
};
use reins_protocol::config::{ControllerKind, RunConfig};
use reins_protocol::host::ProvidedNames;
use reins_protocol::ident::{Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use tokio::task::JoinSet;

use crate::allow::Allowlist;
use crate::lease::{Announcement, LeasedChannel, Remote};
use crate::log::Log;
use crate::mcp::{McpRegistry, RunMcp};
use crate::observe::{self, RemoteObserver};
use crate::ops::Origin;
use crate::peer::Peer;
use crate::remote::{
    Channel, HostChannel, Presence, RemoteContextBuilder, RemoteController, RemoteModel,
    RemotePolicy, RemoteTool,
};
use crate::settings::{ObserverSettings, PeerClaims, WorkerSettings};
use crate::worker::{Containment, Launch, WorkerHandle};

/// The decide deadline when the configuration sets none (section 9).
const DEFAULT_DECIDE_MS: u64 = 30_000;

/// What the host serves on its connection: from its `hello`, then as each `provide` leaves it
/// (section 8.15, revision 1.4). A `provide` replaces the whole value at once, and a run takes
/// the value in effect when it becomes active, so that it sees what the host provided before or
/// after a `provide`, never a mixture.
#[derive(Clone, Debug, Default)]
pub(crate) struct HostServed {
    /// The negotiated capability set of the connection.
    pub capabilities: CapabilitySet,
    /// The protocol capabilities the runtime listed in its reply to `hello`: what a
    /// controller's declared capabilities are intersected with (section 3.2).
    pub offered: CapabilitySet,
    /// The controllers, each with the set that governs its runs when it declared its
    /// capabilities in `provide` (section 3.2), `None` for the connection's set.
    pub controllers: BTreeMap<String, Option<CapabilitySet>>,
    /// The tools, by name.
    pub tools: BTreeMap<String, ToolSpec>,
    /// The models, with the chat features each declared in `provide` (section 7.7).
    pub models: BTreeMap<String, Option<ChatFeatures>>,
    /// The policies.
    pub policies: BTreeSet<String>,
    /// The context builders (section 7.9; provided with `provide` only).
    pub context_builders: BTreeSet<String>,
    /// The observers (section 7.9; provided with `provide` only).
    pub observers: BTreeSet<String>,
    /// Whether the host capability `remote_workers` was negotiated.
    pub remote_workers: bool,
    /// Whether the host capability `worker_policies` was negotiated (revision 1.4).
    pub worker_policies: bool,
    /// Whether the host capability `provide` was negotiated (revision 1.4).
    pub provide: bool,
}

/// A kind of item a host provides (section 8.15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostKind {
    Controller,
    Tool,
    Model,
    Policy,
    ContextBuilder,
    Observer,
}

impl HostServed {
    /// The capability set that governs the runs of the controller `name`: its own when it
    /// declared one (section 3.2, revision 1.4), otherwise the connection's. `None` when the
    /// host does not provide it.
    pub(crate) fn controller_set(&self, name: &str) -> Option<CapabilitySet> {
        self.controllers
            .get(name)
            .map(|declared| declared.unwrap_or(self.capabilities))
    }

    /// Whether the host provides the item `name` of `kind`.
    pub(crate) fn provides(&self, kind: HostKind, name: &str) -> bool {
        match kind {
            HostKind::Controller => self.controllers.contains_key(name),
            HostKind::Tool => self.tools.contains_key(name),
            HostKind::Model => self.models.contains_key(name),
            HostKind::Policy => self.policies.contains(name),
            HostKind::ContextBuilder => self.context_builders.contains(name),
            HostKind::Observer => self.observers.contains(name),
        }
    }

    /// How many items of `kind` the host provides.
    pub(crate) fn count(&self, kind: HostKind) -> usize {
        match kind {
            HostKind::Controller => self.controllers.len(),
            HostKind::Tool => self.tools.len(),
            HostKind::Model => self.models.len(),
            HostKind::Policy => self.policies.len(),
            HostKind::ContextBuilder => self.context_builders.len(),
            HostKind::Observer => self.observers.len(),
        }
    }

    /// What the connection provides, per kind, each list sorted (the result of `provide`).
    pub(crate) fn names(&self) -> ProvidedNames {
        fn names<'a>(keys: impl Iterator<Item = &'a String>) -> Vec<Name> {
            keys.filter_map(|name| name.parse().ok()).collect()
        }
        ProvidedNames {
            controllers: names(self.controllers.keys()),
            tools: names(self.tools.keys()),
            models: names(self.models.keys()),
            policies: names(self.policies.iter()),
            context_builders: names(self.context_builders.iter()),
            observers: names(self.observers.iter()),
        }
    }
}

/// The host connection, as the resolver sees it.
pub(crate) struct HostLink {
    /// The runtime's requests to the host.
    pub channel: Arc<HostChannel>,
    /// Set by a successful `hello`, replaced by each `provide`.
    served: RwLock<Option<Arc<HostServed>>>,
}

impl HostLink {
    pub(crate) fn new(peer: Arc<Peer>) -> Arc<Self> {
        Arc::new(Self {
            channel: Arc::new(HostChannel { peer }),
            served: RwLock::new(None),
        })
    }

    /// What the host serves now; `None` before its `hello`.
    pub(crate) fn served(&self) -> Option<Arc<HostServed>> {
        self.served
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether the host completed its `hello`.
    pub(crate) fn said_hello(&self) -> bool {
        self.served
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// Record what the `hello` provided. False, changing nothing, when a `hello` already did.
    pub(crate) fn hello(&self, served: HostServed) -> bool {
        let mut slot = self
            .served
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return false;
        }
        *slot = Some(Arc::new(served));
        true
    }

    /// Replace what the host serves (after its `hello`, by `provide`).
    pub(crate) fn replace(&self, served: HostServed) {
        *self
            .served
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(served));
    }

    /// A check that the host still provides the item `name` of `kind`, for the requests formed
    /// for a run that resolved it (section 8.15).
    fn presence(self: &Arc<Self>, kind: HostKind, name: &str) -> Presence {
        let link = Arc::downgrade(self);
        let name = name.to_owned();
        Presence::new(move || {
            link.upgrade()
                .and_then(|link| link.served())
                .is_some_and(|served| served.provides(kind, &name))
        })
    }
}

/// What the runtime registers on the engine itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct Builtin {
    /// The built-in tools, by name.
    pub tools: BTreeMap<String, ToolSpec>,
    /// The built-in model providers.
    pub providers: BTreeSet<String>,
    /// Those of them that send the runtime's credential to an endpoint.
    pub live: BTreeSet<String>,
    /// The context builders registered on the engine (`default` and the built-in ones).
    pub builders: BTreeSet<String>,
}

/// A worker of a run: a process the runtime started, or a remote worker.
#[derive(Clone)]
enum RunWorker {
    Process(Arc<WorkerHandle>),
    Remote(Arc<Announcement>),
}

impl RunWorker {
    fn provides(&self) -> &WorkerProvides {
        match self {
            RunWorker::Process(handle) => &handle.served().provides,
            RunWorker::Remote(announcement) => &announcement.provides,
        }
    }

    /// Add stopping the worker to `stops`.
    fn stop(&self, stops: &mut JoinSet<()>) {
        if let RunWorker::Process(handle) = self {
            let handle = handle.clone();
            stops.spawn(async move { handle.stop().await });
        }
    }
}

type RunWorkers = BTreeMap<String, RunWorker>;

/// What a shutdown gives workers and MCP servers beyond the time they have to exit by
/// themselves: to be killed, and to pass on the rest of their standard error. The
/// [`LanguageServers::stop_limit`] includes such a time.
const KILL_MARGIN: Duration = Duration::from_secs(2);

/// What one `open` of a run started: its workers, the MCP servers its tools name, and the
/// observers served to it.
#[derive(Default)]
struct Opened {
    workers: RunWorkers,
    mcp: RunMcp,
    /// The observers of the host and the workers that receive the run's events (section 7.9,
    /// revision 1.4), from the activation's [`Extensions::observers`].
    observers: Mutex<Vec<Arc<RemoteObserver>>>,
    /// What the pipe host served when the run became active, when it serves this run (see the
    /// module documentation). `None` by default, so a run the resolver did not open is served
    /// nothing by it. The run keeps what it resolved from this; only the presence of each item
    /// is checked again when a request is formed (section 8.15).
    host: Option<Arc<HostServed>>,
}

impl Opened {
    fn observers(&self) -> Vec<Arc<RemoteObserver>> {
        self.observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Deliver what the observers' queues hold, for at most `observers.flush_ms`, then stop
    /// the worker processes and the MCP servers of scope `run` (the run is no longer active
    /// here).
    async fn finish(&self) {
        // The delivery tasks run on their own: each is waited for until the same instant.
        observe::finish_all(&self.observers()).await;
        self.stop().await;
    }

    /// Stop the observers at once, then the worker processes and the MCP servers of scope `run`,
    /// all at the same time.
    async fn stop(&self) {
        let mut stops = JoinSet::new();
        self.begin_stop(&mut stops);
        stops.join_all().await;
    }

    fn begin_stop(&self, stops: &mut JoinSet<()>) {
        for observer in self.observers() {
            observer.abort();
        }
        for worker in self.workers.values() {
            worker.stop(stops);
        }
        self.mcp.begin_stop(stops);
    }
}

/// The runtime's resolver.
pub(crate) struct Resolver {
    host: Arc<HostLink>,
    store: Arc<dyn Store>,
    builtin: Builtin,
    allow: Allowlist,
    workers: WorkerSettings,
    /// How worker processes are started: the launcher (`RuntimeOptions::worker_launcher`), the
    /// `workers.limits`, the sandbox and its memo.
    containment: Containment,
    /// `isolation.peer_claims`.
    peer_claims: PeerClaims,
    /// `children.enabled`: whether the workers' `hello` offers `children`.
    children: bool,
    /// The MCP servers of the settings.
    mcp: Arc<McpRegistry>,
    /// The language servers of the settings.
    lsp: Option<Arc<LanguageServers>>,
    /// The remote workers of the process.
    remote: Arc<Remote>,
    /// `observers.*`: how events reach the observers of hosts and workers.
    observer_settings: ObserverSettings,
    log: Log,
    /// The workers and MCP servers of every open run: one entry per `open` not yet followed by
    /// its `close`, oldest first.
    runs: Mutex<HashMap<String, VecDeque<Arc<Opened>>>>,
    /// What a `close` is stopping right now. The engine closes a run's extensions in a task of
    /// its own, so a shutdown must find these too and wait for them: otherwise the process can
    /// exit while one is still being stopped, and what it started is left behind.
    closing: Mutex<Vec<Arc<Opened>>>,
    /// The runs an `open` is in progress for, with how many: their directory of workspace
    /// copies is not removed meanwhile ([`remove_empty_run_dir`](Self::remove_empty_run_dir)).
    opening: Mutex<HashMap<String, usize>>,
}

/// An `open` in progress, counted in [`Resolver::opening`] from its start until it is dropped.
struct Opening<'a> {
    resolver: &'a Resolver,
    run: &'a RunId,
    /// Whether the run was opened. Otherwise (it failed, or nobody waits for it any more) what the
    /// start of a sandboxed worker created for it is not needed.
    opened: bool,
}

impl<'a> Opening<'a> {
    fn start(resolver: &'a Resolver, run: &'a RunId) -> Self {
        *lock_ignoring_poison(&resolver.opening)
            .entry(run.as_str().to_owned())
            .or_insert(0) += 1;
        Self {
            resolver,
            run,
            opened: false,
        }
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        {
            let mut opening = lock_ignoring_poison(&self.resolver.opening);
            if let Some(count) = opening.get_mut(self.run.as_str()) {
                *count -= 1;
                if *count == 0 {
                    opening.remove(self.run.as_str());
                }
            }
        }
        if !self.opened {
            self.resolver.remove_empty_run_dir(self.run);
        }
    }
}

fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether a list of a worker's `provides` names `name`.
fn provides_named(items: &Option<Vec<NamedItem>>, name: &str) -> bool {
    items
        .iter()
        .flatten()
        .any(|item| item.name.as_str() == name)
}

/// Where a name comes from, for messages.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Host,
    Worker(String),
    Mcp(String),
    Runtime,
}

impl std::fmt::Display for Source {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Host => formatter.write_str("the host"),
            Source::Worker(name) => write!(formatter, "the worker {name}"),
            Source::Mcp(name) => write!(formatter, "the MCP server {name}"),
            Source::Runtime => formatter.write_str("the runtime"),
        }
    }
}

impl Resolver {
    pub(crate) fn new(
        host: Arc<HostLink>,
        store: Arc<dyn Store>,
        builtin: Builtin,
        allow: Allowlist,
        workers: WorkerSettings,
        containment: Containment,
        log: Log,
    ) -> Self {
        Self {
            host,
            remote: Remote::disabled(store.clone(), log),
            store,
            builtin,
            allow,
            workers,
            containment,
            peer_claims: PeerClaims::Accept,
            children: true,
            mcp: Arc::new(McpRegistry::empty(log)),
            lsp: None,
            observer_settings: ObserverSettings::default(),
            log,
            runs: Mutex::new(HashMap::new()),
            closing: Mutex::new(Vec::new()),
            opening: Mutex::new(HashMap::new()),
        }
    }

    /// Treat the isolation claims of host- and remote-served tools as `claims` says, and offer
    /// workers `children` when `children` is true.
    pub(crate) fn with_policy(mut self, claims: PeerClaims, children: bool) -> Self {
        self.peer_claims = claims;
        self.children = children;
        self
    }

    /// The levels a tool of a peer the runtime does not contain is contained at: the peer's
    /// claim (`None`) or nothing (`[none]`) when the settings refuse such claims.
    fn peer_contained(&self) -> Option<Vec<IsolationLevel>> {
        (self.peer_claims == PeerClaims::Refuse).then(|| vec![IsolationLevel::None])
    }

    /// Deliver events to served observers as `settings` say (`observers.*`, revision 1.4).
    pub(crate) fn with_observers(mut self, settings: ObserverSettings) -> Self {
        self.observer_settings = settings;
        self
    }

    /// Serve the remote workers of `remote`.
    pub(crate) fn with_remote(mut self, remote: Arc<Remote>) -> Self {
        self.remote = remote;
        self
    }

    /// Serve the tools of the MCP servers of `mcp`.
    pub(crate) fn with_mcp(mut self, mcp: McpRegistry) -> Self {
        self.mcp = Arc::new(mcp);
        self
    }

    /// Stop the language servers `servers` with the runs and with the runtime.
    pub(crate) fn with_lsp(mut self, servers: Option<Arc<LanguageServers>>) -> Self {
        self.lsp = servers;
        self
    }

    fn closing(&self) -> MutexGuard<'_, Vec<Arc<Opened>>> {
        self.closing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, VecDeque<Arc<Opened>>>> {
        self.runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What the run's latest `open` started.
    fn current(&self, run: &RunId) -> Arc<Opened> {
        self.opened(run).unwrap_or_default()
    }

    /// What the run's latest `open` started, if it is open.
    fn opened(&self, run: &RunId) -> Option<Arc<Opened>> {
        self.lock()
            .get(run.as_str())
            .and_then(|opens| opens.back().cloned())
    }

    /// Whether the pipe host may serve the run `info` is about to open (see the module
    /// documentation).
    async fn host_serves(&self, info: &RunInfo<'_>) -> bool {
        if !self.host.said_hello() {
            return false;
        }
        match crate::ops::current_origin() {
            Some(Origin::Http(_)) => false,
            // A pipe operation starts a run of the pipe host: it has no mark yet.
            Some(_) if !info.recovering => true,
            // A pipe operation on a stored run, or an activation inside the engine (a child
            // run the supervisor activates, which inherited its root's marks): the run's own
            // mark decides.
            _ => !self.started_over_http(info.run).await,
        }
    }

    /// Whether a stored run carries the mark of a start over HTTP. A store that cannot answer
    /// counts as a mark: the pipe host then serves the run nothing.
    async fn started_over_http(&self, run: &RunId) -> bool {
        match self.store.artifact(run, crate::ops::ORIGIN_REF).await {
            Ok(None) => false,
            Ok(Some(record)) => serde_json::from_slice::<serde_json::Value>(&record.content)
                .map_or(true, |value| value == crate::ops::origin_mark()),
            Err(_) => true,
        }
    }

    fn tool_sources(&self, opened: &Opened, name: &str) -> Vec<Source> {
        let mut sources = self.other_tool_sources(&opened.workers, name, opened.host.as_deref());
        if let Some(server) = opened.mcp.server_of(name) {
            sources.push(Source::Mcp(server.to_owned()));
        }
        sources
    }

    /// The sources of a tool other than the MCP servers.
    fn other_tool_sources(
        &self,
        workers: &RunWorkers,
        name: &str,
        host: Option<&HostServed>,
    ) -> Vec<Source> {
        let mut sources = Vec::new();
        if host.is_some_and(|served| served.tools.contains_key(name)) {
            sources.push(Source::Host);
        }
        for (worker_name, worker) in workers {
            let provides = worker.provides();
            if provides
                .tools
                .iter()
                .flatten()
                .any(|spec| spec.name.as_str() == name)
            {
                sources.push(Source::Worker(worker_name.clone()));
            }
        }
        if self.builtin.tools.contains_key(name) {
            sources.push(Source::Runtime);
        }
        sources
    }

    fn provider_sources(
        &self,
        workers: &RunWorkers,
        name: &str,
        host: Option<&HostServed>,
    ) -> Vec<Source> {
        let mut sources = Vec::new();
        if host.is_some_and(|served| served.models.contains_key(name)) {
            sources.push(Source::Host);
        }
        for (worker_name, worker) in workers {
            let provides = worker.provides();
            if provides
                .models
                .iter()
                .flatten()
                .any(|item| item.name.as_str() == name)
            {
                sources.push(Source::Worker(worker_name.clone()));
            }
        }
        if self.builtin.providers.contains(name) {
            sources.push(Source::Runtime);
        }
        sources
    }

    /// The sources of the context builder `name`: the host, the workers and the engine's
    /// registrations (section 7.9, revision 1.4).
    fn builder_sources(&self, opened: &Opened, name: &str) -> Vec<Source> {
        let mut sources = Vec::new();
        if opened
            .host
            .as_ref()
            .is_some_and(|served| served.context_builders.contains(name))
        {
            sources.push(Source::Host);
        }
        for (worker_name, worker) in &opened.workers {
            if provides_named(&worker.provides().context_builders, name) {
                sources.push(Source::Worker(worker_name.clone()));
            }
        }
        if self.builtin.builders.contains(name) {
            sources.push(Source::Runtime);
        }
        sources
    }

    /// Refuse names provided by more than one source, and a worker controller that does not
    /// exist.
    fn check_sources(&self, config: &RunConfig, opened: &Opened) -> Result<(), ErrorObject> {
        let workers = &opened.workers;
        let twice = |what: &str, name: &str, path: String, sources: &[Source]| {
            let list: Vec<String> = sources.iter().map(ToString::to_string).collect();
            errors::validation_failed_at(
                "config",
                &path,
                format!(
                    "the {what} {name} is provided twice: by {}",
                    list.join(" and ")
                ),
            )
        };
        for (index, name) in config.tools.iter().flatten().enumerate() {
            let sources = self.tool_sources(opened, name.as_str());
            if sources.len() > 1 {
                return Err(twice(
                    "tool",
                    name.as_str(),
                    format!("/config/tools/{index}"),
                    &sources,
                ));
            }
        }
        for (role, binding) in config.models.iter().flatten() {
            let mut targets = vec![(
                binding.provider.clone(),
                format!("/config/models/{role}/provider"),
            )];
            for (index, target) in binding.fallback.iter().flatten().enumerate() {
                targets.push((
                    target.provider.clone(),
                    format!("/config/models/{role}/fallback/{index}/provider"),
                ));
            }
            for (provider, path) in targets {
                let sources =
                    self.provider_sources(workers, provider.as_str(), opened.host.as_deref());
                if sources.len() > 1 {
                    return Err(twice("model provider", provider.as_str(), path, &sources));
                }
            }
        }
        if let Some(context) = &config.context {
            let name = context.builder.as_ref().map_or("default", Name::as_str);
            let sources = self.builder_sources(opened, name);
            if sources.len() > 1 {
                return Err(twice(
                    "context builder",
                    name,
                    "/config/context/builder".to_owned(),
                    &sources,
                ));
            }
        }
        if config.controller.kind == ControllerKind::Worker {
            let worker = config.controller.worker.as_ref().ok_or_else(|| {
                errors::validation_failed_at(
                    "config",
                    "/config/controller/worker",
                    "a controller of kind worker names its worker",
                )
            })?;
            if !workers.contains_key(worker.as_str()) {
                return Err(errors::validation_failed_at(
                    "config",
                    "/config/controller/worker",
                    format!("there is no worker {worker} in config.workers"),
                ));
            }
        }
        Ok(())
    }

    /// Refuse a tool of the language servers when there are none and nobody else provides it: the
    /// engine could only say that it is unknown.
    fn check_language_servers(
        &self,
        config: &RunConfig,
        opened: &Opened,
    ) -> Result<(), ErrorObject> {
        let missing =
            |name: &str| name.starts_with("code.") && self.tool_sources(opened, name).is_empty();
        let mut tools = config.tools.iter().flatten().map(Name::as_str).enumerate();
        match tools.find(|(_, name)| self.lsp.is_none() && missing(name)) {
            None => Ok(()),
            Some((index, name)) => Err(errors::validation_failed_at(
                "config",
                &format!("/config/tools/{index}"),
                format!(
                    "unknown tool {name}; the tools of language servers need the setting \
                     lsp.servers, which is missing or empty"
                ),
            )),
        }
    }

    /// The specifications of the run's tools, from wherever they come.
    fn run_tool_specs(&self, config: &RunConfig, opened: &Opened) -> Vec<ToolSpec> {
        let workers = &opened.workers;
        let mut specs = Vec::new();
        for name in config.tools.iter().flatten() {
            let name = name.as_str();
            let spec = opened
                .host
                .as_ref()
                .and_then(|served| served.tools.get(name).cloned())
                .or_else(|| {
                    workers.values().find_map(|worker| {
                        worker
                            .provides()
                            .tools
                            .iter()
                            .flatten()
                            .find(|spec| spec.name.as_str() == name)
                            .cloned()
                    })
                })
                .or_else(|| opened.mcp.spec(name))
                .or_else(|| self.builtin.tools.get(name).cloned());
            specs.extend(spec);
        }
        specs
    }

    /// At recovery: the connection that serves the controller must have negotiated every
    /// capability the run uses (the run keeps its negotiated set, section 3.3).
    async fn check_recovered(
        &self,
        run: &RunId,
        capabilities: CapabilitySet,
        who: &str,
    ) -> Result<(), ErrorObject> {
        let recorded = self.recorded_capabilities(run).await?;
        let missing: Vec<&str> = recorded
            .iter()
            .filter(|capability| !capabilities.contains(*capability))
            .map(|capability| capability.as_str())
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(ErrorObject::new(
                ErrorCode::Internal,
                format!(
                    "the run uses the capabilities {} that {who} did not negotiate",
                    missing.join(", ")
                ),
            ))
        }
    }

    /// The capability set a stored run was started with.
    async fn recorded_capabilities(&self, run: &RunId) -> Result<CapabilitySet, ErrorObject> {
        let stored = self
            .store
            .load(run)
            .await
            .map_err(|error| errors::internal(format!("the store failed: {error}")))?
            .ok_or_else(|| errors::not_found("run", "run", run.as_str()))?;
        let record: RunRecord = serde_json::from_value(stored.record)
            .map_err(|error| errors::internal(format!("the stored run cannot be read: {error}")))?;
        Ok(record.capability_set())
    }

    /// The announcement a run uses for the remote worker `name`: the one in effect; at a
    /// recovery, when none is, the one the run was started with (section 11.6: requests then
    /// wait in the queue until the worker announces).
    async fn remote_worker(
        &self,
        run: &RunId,
        name: &str,
        recovering: bool,
    ) -> Result<Arc<Announcement>, ErrorObject> {
        let path = format!("/config/workers/{name}");
        if !self.remote.enabled() {
            let message = format!(
                "the worker {name} is a remote worker, and this runtime process serves no HTTP endpoint for it to connect to"
            );
            return Err(if recovering {
                errors::internal(message)
            } else {
                errors::validation_failed_at("config", &path, message)
            });
        }
        if let Some(announcement) = self.remote.announcement(name) {
            return Ok(announcement);
        }
        if !recovering {
            return Err(errors::validation_failed_at(
                "config",
                &path,
                format!("no announcement of the remote worker {name} is in effect"),
            ));
        }
        let stored = self
            .store
            .artifact(run, &crate::ops::announcement_ref(name))
            .await
            .ok()
            .flatten()
            .and_then(|record| serde_json::from_slice::<serde_json::Value>(&record.content).ok())
            .and_then(|value| Announcement::from_value(&value));
        stored.map(Arc::new).ok_or_else(|| {
            errors::internal(format!(
                "the remote worker {name} has not announced to this process, and the run holds no announcement of it"
            ))
        })
    }

    /// Stop every worker and server at the same time (the runtime is shutting down): those of
    /// every open run, those a `close` is stopping, which are waited for, the MCP servers every
    /// run shares and the language servers. One limit holds for all of them, so that the
    /// shutdown takes no longer with many than with one: what is left then is killed and no
    /// longer waited for.
    pub(crate) async fn stop_all(&self) {
        let mut opens: Vec<Arc<Opened>> = self
            .lock()
            .drain()
            .flat_map(|(_, opens)| opens.into_iter())
            .collect();
        opens.extend(self.closing().iter().cloned());
        let mut stops = JoinSet::new();
        for opened in opens {
            opened.begin_stop(&mut stops);
        }
        self.mcp.begin_stop(&mut stops);
        let mut limit = Duration::from_millis(self.workers.stop_ms)
            .max(self.mcp.stop_limit())
            .saturating_add(KILL_MARGIN);
        if let Some(servers) = &self.lsp {
            servers.begin_stop(&mut stops);
            limit = limit.max(servers.stop_limit());
        }
        if tokio::time::timeout(limit, stops.join_all()).await.is_err() {
            self.log.say(format_args!(
                "some workers, MCP servers or language servers did not end within {} ms; they \
                 are killed",
                limit.as_millis()
            ));
        }
    }

    /// [`Extensions::open`]: start the run's workers and its MCP servers and take what the host
    /// serves; on an error, what was started is stopped again.
    async fn open_run(&self, info: RunInfo<'_>) -> Result<(), ErrorObject> {
        let config = info.config;
        self.allow
            .check(config, |provider| self.builtin.live.contains(provider))?;
        // What the host serves is taken once, now: the run resolves everything from it.
        let host = match self.host_serves(&info).await {
            true => self.host.served(),
            false => None,
        };
        let mut workers = RunWorkers::new();
        // A sandboxed worker may write the run's workspace copies and its local workspace root.
        let local_root = info
            .task
            .workspace
            .as_ref()
            .filter(|spec| spec.kind == WorkspaceKind::Local)
            .and_then(|spec| spec.root.as_deref())
            .map(PathBuf::from);
        for (name, worker) in config.workers.iter().flatten() {
            if worker.is_remote() {
                match self
                    .remote_worker(info.run, name.as_str(), info.recovering)
                    .await
                {
                    Ok(announcement) => {
                        workers.insert(name.as_str().to_owned(), RunWorker::Remote(announcement));
                        continue;
                    }
                    Err(error) => {
                        Self::stop(&workers).await;
                        return Err(error);
                    }
                }
            }
            let sandbox = self
                .containment
                .sandbox_for(info.run, local_root.as_deref());
            let started =
                match Launch::prepare(info.run, name, worker, &|key| std::env::var_os(key)) {
                    Ok(launch) => WorkerHandle::start(
                        launch.contained(&self.containment, sandbox),
                        self.workers.clone(),
                        self.children,
                        self.log,
                    )
                    .await
                    .map_err(|reason| {
                        errors::validation_failed_at(
                            "config",
                            &format!("/config/workers/{name}"),
                            format!("the worker {name} could not be started: {reason}"),
                        )
                    }),
                    Err(error) => Err(error),
                };
            match started {
                Ok(handle) => {
                    workers.insert(name.as_str().to_owned(), RunWorker::Process(handle));
                }
                Err(error) => {
                    Self::stop(&workers).await;
                    return Err(error);
                }
            }
        }
        let tools: Vec<Name> = config.tools.iter().flatten().cloned().collect();
        let mcp = match self
            .mcp
            .open(info.run, &tools, info.recovering, |name| {
                !self
                    .other_tool_sources(&workers, name, host.as_deref())
                    .is_empty()
            })
            .await
        {
            Ok(mcp) => mcp,
            Err(error) => {
                Self::stop(&workers).await;
                return Err(error);
            }
        };
        let opened = Opened {
            workers,
            mcp,
            host,
            observers: Mutex::new(Vec::new()),
        };
        let mut checked = self.check_sources(config, &opened);
        if !info.recovering {
            checked = checked.and_then(|()| self.check_language_servers(config, &opened));
        }
        if let Err(error) = checked {
            opened.stop().await;
            return Err(error);
        }
        self.lock()
            .entry(info.run.as_str().to_owned())
            .or_default()
            .push_back(Arc::new(opened));
        Ok(())
    }

    async fn stop(workers: &RunWorkers) {
        let mut stops = JoinSet::new();
        for worker in workers.values() {
            worker.stop(&mut stops);
        }
        stops.join_all().await;
    }

    /// Remove the run's directory of workspace copies (`<state_dir>/workspaces/runs/<run>`)
    /// when it is empty and the run is neither open nor being opened: the start of a sandboxed
    /// worker creates it before the run's first workspace exists
    /// ([`Containment::sandbox_for`](crate::worker::Containment::sandbox_for)), so a run whose
    /// start fails, or one that ended without a workspace, would leave it behind. `remove_dir`
    /// removes nothing that is not empty, so a run's copies stay. The check and the removal
    /// hold the lock an `open` counts itself under before it creates the directory, so an
    /// `open` never loses the directory it binds.
    fn remove_empty_run_dir(&self, run: &RunId) {
        if self.containment.sandbox.is_none() {
            return;
        }
        let Some(workspaces) = &self.containment.workspaces else {
            return;
        };
        let opening = lock_ignoring_poison(&self.opening);
        let open = opening.contains_key(run.as_str())
            || self
                .lock()
                .get(run.as_str())
                .is_some_and(|opens| !opens.is_empty());
        if !open {
            let _ = std::fs::remove_dir(workspaces.run_dir(run));
        }
    }

    /// The channel of a worker of the run: its connection, or leases of the remote worker.
    fn worker_channel(&self, name: &str, worker: &RunWorker) -> Arc<dyn Channel> {
        match worker {
            RunWorker::Process(handle) => handle.clone(),
            RunWorker::Remote(_) => LeasedChannel::adapter(self.remote.clone(), name),
        }
    }

    /// The model call deadline of a run.
    fn model_ms(config: &RunConfig) -> u64 {
        config
            .deadlines
            .as_ref()
            .and_then(|deadlines| deadlines.model_ms)
            .unwrap_or(reins_core::record::DEFAULT_MODEL_MS)
    }

    /// The decide deadline of a run.
    fn decide_ms(config: &RunConfig) -> u64 {
        config
            .deadlines
            .as_ref()
            .and_then(|deadlines| deadlines.decide_ms)
            .unwrap_or(DEFAULT_DECIDE_MS)
    }
}

#[async_trait]
impl Extensions for Resolver {
    async fn open(&self, info: RunInfo<'_>) -> Result<(), ErrorObject> {
        let mut opening = Opening::start(self, info.run);
        let opened = self.open_run(info).await;
        opening.opened = opened.is_ok();
        opened
    }

    async fn controller(
        &self,
        info: RunInfo<'_>,
    ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
        // The result of a run is bounded by the engine (`results.*`, section 8.10), so a
        // controller is used as it is: its `decide_within` gets the deadline and the token.
        self.find_controller(info).await
    }

    async fn tool(&self, info: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Tool>> {
        let opened = self.current(info.run);
        if let Some(spec) = opened
            .host
            .as_ref()
            .and_then(|served| served.tools.get(name.as_str()))
        {
            return Some(Arc::new(
                RemoteTool::new(self.host.channel.clone(), spec.clone(), false)
                    .contained_at(self.peer_contained())
                    .while_provided(self.host.presence(HostKind::Tool, name.as_str())),
            ));
        }
        opened
            .workers
            .iter()
            .find_map(|(worker_name, worker)| {
                let spec = worker
                    .provides()
                    .tools
                    .iter()
                    .flatten()
                    .find(|spec| spec.name == *name)?
                    .clone();
                let (channel, contained): (Arc<dyn Channel>, _) = match worker {
                    RunWorker::Process(handle) => (handle.clone(), handle.contained()),
                    RunWorker::Remote(_) => (
                        LeasedChannel::adapter(self.remote.clone(), worker_name),
                        self.peer_contained(),
                    ),
                };
                Some(
                    Arc::new(RemoteTool::new(channel, spec, true).contained_at(contained))
                        as Arc<dyn Tool>,
                )
            })
            .or_else(|| opened.mcp.tool(name.as_str()))
    }

    async fn model_provider(
        &self,
        info: RunInfo<'_>,
        name: &Name,
    ) -> Option<Arc<dyn ModelProvider>> {
        let opened = self.current(info.run);
        if let Some(features) = opened
            .host
            .as_ref()
            .and_then(|served| served.models.get(name.as_str()))
        {
            // The features the host declared in `provide` (section 7.7, revision 1.4).
            let features: ChatFeatureSet = features.iter().flatten().copied().collect();
            return Some(Arc::new(
                RemoteModel::new(self.host.channel.clone(), name.clone(), false, self.log)
                    .with_features(features)
                    .while_provided(self.host.presence(HostKind::Model, name.as_str())),
            ));
        }
        opened.workers.iter().find_map(|(worker_name, worker)| {
            let item = worker
                .provides()
                .models
                .iter()
                .flatten()
                .find(|item| item.name == *name)?;
            Some(Arc::new(
                RemoteModel::new(
                    self.worker_channel(worker_name, worker),
                    name.clone(),
                    true,
                    self.log,
                )
                .with_features(item.feature_set()),
            ) as Arc<dyn ModelProvider>)
        })
    }

    async fn policy(&self, info: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Policy>> {
        let served = self.current(info.run).host.clone()?;
        if !served.policies.contains(name.as_str()) {
            return None;
        }
        let deadline_ms = Self::decide_ms(info.config);
        let channel: Arc<dyn Channel> = self.host.channel.clone();
        Some(Arc::new(
            RemotePolicy::new(channel, name.clone(), info.run.clone(), deadline_ms)
                .while_provided(self.host.presence(HostKind::Policy, name.as_str())),
        ))
    }

    /// A policy a worker of the run serves (revision 1.4): queried on the worker's connection,
    /// or leased to the remote worker. The worker must have negotiated the worker capability
    /// `policies` and list the policy. A worker that stopped, or a remote worker whose
    /// announcement no longer lists the policy, fails the query, and the policy denies.
    async fn worker_policy(
        &self,
        info: RunInfo<'_>,
        worker: &Name,
        name: &Name,
    ) -> Option<Arc<dyn Policy>> {
        let opened = self.current(info.run);
        let channel: Arc<dyn Channel> = match opened.workers.get(worker.as_str())? {
            RunWorker::Process(handle) => {
                if !handle.served().serves_policy(name.as_str()) {
                    return None;
                }
                handle.clone()
            }
            RunWorker::Remote(announcement) => {
                if !announcement.serves_policy(name.as_str()) {
                    return None;
                }
                LeasedChannel::adapter(self.remote.clone(), worker.as_str())
            }
        };
        Some(Arc::new(
            RemotePolicy::new(
                channel,
                name.clone(),
                info.run.clone(),
                Self::decide_ms(info.config),
            )
            .resendable(),
        ))
    }

    /// A context builder the host (origin rule) or a worker of the run provides (section 7.9,
    /// revision 1.4); `None` leaves the name to the engine's registrations. A name more than one
    /// source provides refused the run at `open`.
    async fn context_builder(
        &self,
        info: RunInfo<'_>,
        name: &Name,
    ) -> Option<Arc<dyn ContextBuilder>> {
        let opened = self.current(info.run);
        let config = info.config;
        let grants = config.grants.clone().unwrap_or_default();
        let deadline_ms = Self::model_ms(config);
        if opened
            .host
            .as_ref()
            .is_some_and(|served| served.context_builders.contains(name.as_str()))
        {
            return Some(Arc::new(
                RemoteContextBuilder::new(
                    self.host.channel.clone(),
                    name.clone(),
                    grants,
                    deadline_ms,
                    false,
                )
                .while_provided(self.host.presence(HostKind::ContextBuilder, name.as_str())),
            ));
        }
        opened.workers.iter().find_map(|(worker_name, worker)| {
            provides_named(&worker.provides().context_builders, name.as_str()).then(|| {
                Arc::new(RemoteContextBuilder::new(
                    self.worker_channel(worker_name, worker),
                    name.clone(),
                    grants.clone(),
                    deadline_ms,
                    true,
                )) as Arc<dyn ContextBuilder>
            })
        })
    }

    /// The observers of the host (origin rule) and of the run's workers (section 7.9, revision
    /// 1.4), each with a delivery task for this activation, which `close` ends.
    async fn observers(
        &self,
        info: RunInfo<'_>,
    ) -> Result<Vec<(Name, Arc<dyn Observer>)>, ErrorObject> {
        let Some(opened) = self.opened(info.run) else {
            return Ok(Vec::new());
        };
        let mut started = Vec::new();
        if let Some(served) = &opened.host {
            for name in &served.observers {
                let Ok(name) = name.parse::<Name>() else {
                    continue;
                };
                let presence = self.host.presence(HostKind::Observer, name.as_str());
                started.push(RemoteObserver::start(
                    self.host.channel.clone(),
                    name,
                    info.run.clone(),
                    self.observer_settings,
                    Some(presence),
                    self.log,
                ));
            }
        }
        for (worker_name, worker) in &opened.workers {
            for item in worker.provides().observers.iter().flatten() {
                started.push(RemoteObserver::start(
                    self.worker_channel(worker_name, worker),
                    item.name.clone(),
                    info.run.clone(),
                    self.observer_settings,
                    None,
                    self.log,
                ));
            }
        }
        let found = started
            .iter()
            .map(|observer| {
                (
                    observer.name().clone(),
                    observer.clone() as Arc<dyn Observer>,
                )
            })
            .collect();
        opened
            .observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(started);
        Ok(found)
    }

    async fn close(&self, run: &RunId) {
        let opened = {
            let mut runs = self.lock();
            let opened = runs
                .get_mut(run.as_str())
                .and_then(|opens| opens.pop_front());
            if runs.get(run.as_str()).is_none_or(VecDeque::is_empty) {
                runs.remove(run.as_str());
            }
            // Listed as closing before it is out of the other list: `stop_all` finds it in one.
            self.closing().extend(opened.clone());
            opened
        };
        if let Some(opened) = opened {
            opened.finish().await;
            self.closing()
                .retain(|closing| !Arc::ptr_eq(closing, &opened));
        }
        // A newer activation of the run still uses its servers. It may have been opened while the
        // workers of this one ended.
        let open = self.lock().contains_key(run.as_str());
        if let (Some(servers), false) = (&self.lsp, open) {
            servers.release(run).await;
        }
        self.remove_empty_run_dir(run);
    }
}

impl Resolver {
    /// The controller of a run, from the source its kind names.
    async fn find_controller(
        &self,
        info: RunInfo<'_>,
    ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
        let config = info.config;
        let name = info.controller;

        match config.controller.kind {
            ControllerKind::Builtin => {
                let specs = self.run_tool_specs(config, &self.current(info.run));
                reins_coding::register::builtin(
                    name.as_str(),
                    config.controller.options.as_ref(),
                    &specs,
                )
                .transpose()
            }
            ControllerKind::Host => {
                let Some(served) = self.current(info.run).host.clone() else {
                    return Ok(None);
                };
                // The controller's own set when it declared one, else the connection's
                // (section 3.2, revision 1.4).
                let Some(capabilities) = served.controller_set(name.as_str()) else {
                    return Ok(None);
                };
                if info.recovering {
                    self.check_recovered(info.run, capabilities, "the host connection")
                        .await?;
                }
                // A host that negotiated `provide` may come to serve several controllers while
                // the run is active: its requests always name the controller.
                let member = (served.controllers.len() > 1 || served.provide).then(|| name.clone());
                Ok(Some(Arc::new(
                    RemoteController::new(self.host.channel.clone(), capabilities, member)
                        .while_provided(
                            self.host.presence(HostKind::Controller, name.as_str()),
                            name.clone(),
                        ),
                )))
            }
            ControllerKind::Worker => {
                let opened = self.current(info.run);
                let Some(worker) = config
                    .controller
                    .worker
                    .as_ref()
                    .and_then(|worker| opened.workers.get(worker.as_str()))
                else {
                    return Ok(None);
                };
                let controllers = worker.provides().controllers.clone().unwrap_or_default();
                if !controllers.iter().any(|item| item.name == *name) {
                    return Ok(None);
                }
                let member = (controllers.len() > 1).then(|| name.clone());
                match worker {
                    RunWorker::Process(handle) => {
                        let capabilities = handle.served().controller_set(name.as_str());
                        if info.recovering {
                            self.check_recovered(info.run, capabilities, &handle.label())
                                .await?;
                        }
                        Ok(Some(Arc::new(RemoteController::new(
                            handle.clone(),
                            capabilities,
                            member,
                        ))))
                    }
                    RunWorker::Remote(announcement) => {
                        // A run keeps its negotiated set (section 3.3). Whether an
                        // announcement negotiated all of it is checked when a request is
                        // leased under it, so a recovery need not wait for the worker.
                        let capabilities = if info.recovering {
                            self.recorded_capabilities(info.run).await?
                        } else {
                            announcement.controller_set(name.as_str())
                        };
                        let worker_name = config
                            .controller
                            .worker
                            .as_ref()
                            .map(Name::as_str)
                            .unwrap_or_default();
                        let channel = LeasedChannel::controller(
                            self.remote.clone(),
                            worker_name,
                            name.as_str(),
                            capabilities,
                            Self::decide_ms(config),
                        );
                        Ok(Some(Arc::new(RemoteController::new(
                            channel,
                            capabilities,
                            member,
                        ))))
                    }
                }
            }
        }
    }
}
