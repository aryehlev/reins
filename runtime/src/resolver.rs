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
//! * Everything else: the runtime's built-in tools and model adapters.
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
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use async_trait::async_trait;
use reins_core::controller::Controller;
use reins_core::error::errors;
use reins_core::extensions::{Extensions, RunInfo};
use reins_core::model::ModelProvider;
use reins_core::policy::Policy;
use reins_core::record::RunRecord;
use reins_core::store::Store;
use reins_core::tool::Tool;
use reins_protocol::adapter::WorkerProvides;
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::ToolSpec;
use reins_protocol::config::{ControllerKind, RunConfig};
use reins_protocol::ident::{Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};

use crate::allow::Allowlist;
use crate::lease::{Announcement, LeasedChannel, Remote};
use crate::log::Log;
use crate::mcp::{McpRegistry, RunMcp};
use crate::ops::Origin;
use crate::peer::Peer;
use crate::remote::{
    Channel, HostChannel, RemoteController, RemoteModel, RemotePolicy, RemoteTool,
};
use crate::settings::WorkerSettings;
use crate::worker::{Launch, WorkerHandle};

/// The decide deadline when the configuration sets none (section 9).
const DEFAULT_DECIDE_MS: u64 = 30_000;

/// What the host serves on its connection, from its `hello`.
#[derive(Clone, Debug, Default)]
pub(crate) struct HostServed {
    /// The negotiated capability set of the connection.
    pub capabilities: CapabilitySet,
    /// `provides.controllers`.
    pub controllers: BTreeSet<String>,
    /// `provides.tools`, by name.
    pub tools: BTreeMap<String, ToolSpec>,
    /// `provides.models`.
    pub models: BTreeSet<String>,
    /// `provides.policies`.
    pub policies: BTreeSet<String>,
    /// Whether the host capability `remote_workers` was negotiated.
    pub remote_workers: bool,
}

/// The host connection, as the resolver sees it.
pub(crate) struct HostLink {
    /// The runtime's requests to the host.
    pub channel: Arc<HostChannel>,
    /// Set by a successful `hello`.
    pub served: OnceLock<HostServed>,
}

impl HostLink {
    pub(crate) fn new(peer: Arc<Peer>) -> Arc<Self> {
        Arc::new(Self {
            channel: Arc::new(HostChannel { peer }),
            served: OnceLock::new(),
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

    async fn stop(&self) {
        if let RunWorker::Process(handle) = self {
            handle.stop().await;
        }
    }
}

type RunWorkers = BTreeMap<String, RunWorker>;

/// What one `open` of a run started: its workers, and the MCP servers its tools name.
#[derive(Default)]
struct Opened {
    workers: RunWorkers,
    mcp: RunMcp,
    /// Whether the pipe host serves this run (see the module documentation). False by default,
    /// so a run the resolver did not open is served nothing by it.
    host: bool,
}

impl Opened {
    /// Stop the worker processes and the MCP servers of scope `run`.
    async fn stop(&self) {
        for worker in self.workers.values() {
            worker.stop().await;
        }
        self.mcp.stop().await;
    }
}

/// The runtime's resolver.
pub(crate) struct Resolver {
    host: Arc<HostLink>,
    store: Arc<dyn Store>,
    builtin: Builtin,
    allow: Allowlist,
    workers: WorkerSettings,
    /// The launcher every worker is started through (`RuntimeOptions::worker_launcher`).
    launcher: Option<PathBuf>,
    /// The MCP servers of the settings.
    mcp: Arc<McpRegistry>,
    /// The remote workers of the process.
    remote: Arc<Remote>,
    log: Log,
    /// The workers and MCP servers of every open run: one entry per `open` not yet followed by
    /// its `close`, oldest first.
    runs: Mutex<HashMap<String, VecDeque<Arc<Opened>>>>,
    /// What a `close` is stopping right now. The engine closes a run's extensions in a task of
    /// its own, so a shutdown must find these too and wait for them: otherwise the process can
    /// exit while one is still being stopped, and what it started is left behind.
    closing: Mutex<Vec<Arc<Opened>>>,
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
        launcher: Option<PathBuf>,
        log: Log,
    ) -> Self {
        Self {
            host,
            remote: Remote::disabled(store.clone(), log),
            store,
            builtin,
            allow,
            workers,
            launcher,
            mcp: Arc::new(McpRegistry::empty(log)),
            log,
            runs: Mutex::new(HashMap::new()),
            closing: Mutex::new(Vec::new()),
        }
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
        self.lock()
            .get(run.as_str())
            .and_then(|opens| opens.back().cloned())
            .unwrap_or_default()
    }

    /// What the pipe host serves, when it serves this run.
    fn served(&self, host: bool) -> Option<&HostServed> {
        host.then(|| self.host.served.get()).flatten()
    }

    /// Whether the pipe host may serve the run `info` is about to open (see the module
    /// documentation).
    async fn host_serves(&self, info: &RunInfo<'_>) -> bool {
        if self.host.served.get().is_none() {
            return false;
        }
        if matches!(crate::ops::current_origin(), Some(Origin::Http { .. })) {
            return false;
        }
        !(info.recovering && self.started_over_http(info.run).await)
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
        let mut sources = self.other_tool_sources(&opened.workers, name, opened.host);
        if opened.mcp.tool(name).is_some() {
            if let Some((server, _)) = reins_mcp::split_tool_name(name) {
                sources.push(Source::Mcp(server.to_owned()));
            }
        }
        sources
    }

    /// The sources of a tool other than the MCP servers.
    fn other_tool_sources(&self, workers: &RunWorkers, name: &str, host: bool) -> Vec<Source> {
        let mut sources = Vec::new();
        if self
            .served(host)
            .is_some_and(|served| served.tools.contains_key(name))
        {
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

    fn provider_sources(&self, workers: &RunWorkers, name: &str, host: bool) -> Vec<Source> {
        let mut sources = Vec::new();
        if self
            .served(host)
            .is_some_and(|served| served.models.contains(name))
        {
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
                let sources = self.provider_sources(workers, provider.as_str(), opened.host);
                if sources.len() > 1 {
                    return Err(twice("model provider", provider.as_str(), path, &sources));
                }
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

    /// The specifications of the run's tools, from wherever they come.
    fn run_tool_specs(&self, config: &RunConfig, opened: &Opened) -> Vec<ToolSpec> {
        let workers = &opened.workers;
        let mut specs = Vec::new();
        for name in config.tools.iter().flatten() {
            let name = name.as_str();
            let spec = self
                .served(opened.host)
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

    /// Stop every worker and MCP server of every open run, wait for those a `close` is
    /// stopping, then stop the MCP servers every run shares (the runtime is shutting down).
    pub(crate) async fn stop_all(&self) {
        let mut opens: Vec<Arc<Opened>> = self
            .lock()
            .drain()
            .flat_map(|(_, opens)| opens.into_iter())
            .collect();
        opens.extend(self.closing().iter().cloned());
        for opened in opens {
            opened.stop().await;
        }
        self.mcp.stop_all().await;
    }

    async fn stop(workers: &RunWorkers) {
        for worker in workers.values() {
            worker.stop().await;
        }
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
        let config = info.config;
        self.allow
            .check(config, |provider| self.builtin.live.contains(provider))?;
        let host = self.host_serves(&info).await;
        let mut workers = RunWorkers::new();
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
            let started =
                match Launch::prepare(info.run, name, worker, &|key| std::env::var_os(key)) {
                    Ok(launch) => WorkerHandle::start(
                        launch.with_launcher(self.launcher.clone()),
                        self.workers.clone(),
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
                !self.other_tool_sources(&workers, name, host).is_empty()
            })
            .await
        {
            Ok(mcp) => mcp,
            Err(error) => {
                Self::stop(&workers).await;
                return Err(error);
            }
        };
        let opened = Opened { workers, mcp, host };
        if let Err(error) = self.check_sources(config, &opened) {
            opened.stop().await;
            return Err(error);
        }
        self.lock()
            .entry(info.run.as_str().to_owned())
            .or_default()
            .push_back(Arc::new(opened));
        Ok(())
    }

    async fn controller(
        &self,
        info: RunInfo<'_>,
    ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
        let controller = self.find_controller(info).await?;
        Ok(controller.map(|inner| Arc::new(Bounded(inner)) as Arc<dyn Controller>))
    }

    async fn tool(&self, info: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Tool>> {
        let opened = self.current(info.run);
        if let Some(spec) = self
            .served(opened.host)
            .and_then(|served| served.tools.get(name.as_str()))
        {
            return Some(Arc::new(RemoteTool::new(
                self.host.channel.clone(),
                spec.clone(),
                false,
            )));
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
                let channel: Arc<dyn Channel> = match worker {
                    RunWorker::Process(handle) => handle.clone(),
                    RunWorker::Remote(_) => {
                        LeasedChannel::adapter(self.remote.clone(), worker_name)
                    }
                };
                Some(Arc::new(RemoteTool::new(channel, spec, true)) as Arc<dyn Tool>)
            })
            .or_else(|| {
                opened
                    .mcp
                    .tool(name.as_str())
                    .map(|tool| tool as Arc<dyn Tool>)
            })
    }

    async fn model_provider(
        &self,
        info: RunInfo<'_>,
        name: &Name,
    ) -> Option<Arc<dyn ModelProvider>> {
        let opened = self.current(info.run);
        if self
            .served(opened.host)
            .is_some_and(|served| served.models.contains(name.as_str()))
        {
            return Some(Arc::new(RemoteModel::new(
                self.host.channel.clone(),
                name.clone(),
                false,
                self.log,
            )));
        }
        opened.workers.iter().find_map(|(worker_name, worker)| {
            worker
                .provides()
                .models
                .iter()
                .flatten()
                .any(|item| item.name == *name)
                .then(|| {
                    let channel: Arc<dyn Channel> = match worker {
                        RunWorker::Process(handle) => handle.clone(),
                        RunWorker::Remote(_) => {
                            LeasedChannel::adapter(self.remote.clone(), worker_name)
                        }
                    };
                    Arc::new(RemoteModel::new(channel, name.clone(), true, self.log))
                        as Arc<dyn ModelProvider>
                })
        })
    }

    async fn policy(&self, info: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Policy>> {
        let served = self.served(self.current(info.run).host)?;
        if !served.policies.contains(name.as_str()) {
            return None;
        }
        let deadline_ms = Self::decide_ms(info.config);
        let channel: Arc<dyn Channel> = self.host.channel.clone();
        Some(Arc::new(RemotePolicy::new(
            channel,
            name.clone(),
            info.run.clone(),
            deadline_ms,
        )))
    }

    async fn close(&self, run: &RunId) {
        let opened = {
            let mut runs = self.lock();
            let opened = runs
                .get_mut(run.as_str())
                .and_then(|opens| opens.pop_front());
            if runs.get(run.as_str()).is_some_and(VecDeque::is_empty) {
                runs.remove(run.as_str());
            }
            opened
        };
        if let Some(opened) = opened {
            self.closing().push(opened.clone());
            opened.stop().await;
            self.closing()
                .retain(|closing| !Arc::ptr_eq(closing, &opened));
        }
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
                let Some(served) = self.served(self.current(info.run).host) else {
                    return Ok(None);
                };
                if !served.controllers.contains(name.as_str()) {
                    return Ok(None);
                }
                if info.recovering {
                    self.check_recovered(info.run, served.capabilities, "the host connection")
                        .await?;
                }
                let member = (served.controllers.len() > 1).then(|| name.clone());
                Ok(Some(Arc::new(RemoteController::new(
                    self.host.channel.clone(),
                    served.capabilities,
                    member,
                ))))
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
                        let served = handle.served();
                        if info.recovering {
                            self.check_recovered(info.run, served.capabilities, &handle.label())
                                .await?;
                        }
                        Ok(Some(Arc::new(RemoteController::new(
                            handle.clone(),
                            served.capabilities,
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
                            announcement.capabilities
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

/// The largest output of `finish` the runtime accepts, in bytes of JSON: 1 MiB less than a line
/// (section 2.1). The `result` of a run and its final event carry the output inline, next to the
/// run's ID, diffs, evidence and usage, in one message of at most 16 MiB (section 11.7 over HTTP),
/// so a larger output would complete a run whose result could never be read.
pub(crate) const MAX_FINISH_OUTPUT_BYTES: usize =
    reins_protocol::codec::MAX_LINE_BYTES - 1024 * 1024;

/// A controller whose `finish` the runtime can return: a decision to finish with an output
/// larger than [`MAX_FINISH_OUTPUT_BYTES`] fails the run (`controller_failed`, with the cause
/// `internal`) at the decision, instead of completing it.
struct Bounded(Arc<dyn Controller>);

/// Counts the bytes written to it.
struct Counted(usize);

impl std::io::Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Controller for Bounded {
    async fn decide(
        &self,
        call: reins_core::controller::DecideCall,
    ) -> Result<reins_core::controller::Decision, ErrorObject> {
        let decision = self.0.decide(call).await?;
        if let reins_protocol::controller::Action::Finish {
            output: Some(output),
            ..
        } = &decision.action
        {
            let mut counted = Counted(0);
            let size = match serde_json::to_writer(&mut counted, output) {
                Ok(()) => counted.0,
                Err(_) => usize::MAX,
            };
            if size > MAX_FINISH_OUTPUT_BYTES {
                return Err(ErrorObject::new(
                    ErrorCode::Internal,
                    format!(
                        "the output of finish is {size} bytes of JSON; the runtime returns an output of at most {MAX_FINISH_OUTPUT_BYTES}, so that the result of the run fits in a message"
                    ),
                ));
            }
        }
        Ok(decision)
    }

    fn capabilities(&self) -> CapabilitySet {
        self.0.capabilities()
    }
}
