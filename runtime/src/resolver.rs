//! The [`Extensions`] resolver of the runtime: where the controller, tools, model providers and
//! policies of a run come from.
//!
//! * Controllers of kind `builtin`: `coding.repair` and `coding.review` are built here, with the
//!   specifications of exactly the run's tools; `one-pass` and `repair` come from the engine's
//!   factories.
//! * Kind `host`, and the tools, models and policies the host listed under `provides`: served on
//!   the host connection (section 8.12), with the capability set negotiated in its `hello`.
//! * Kind `worker`, and what workers provide: the processes of `config.workers`, started when
//!   the run becomes active here and stopped when it is no longer.
//! * Everything else: the runtime's built-in tools and model adapters.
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
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::ToolSpec;
use reins_protocol::config::{ControllerKind, RunConfig};
use reins_protocol::ident::{Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};

use crate::allow::Allowlist;
use crate::log::Log;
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

type RunWorkers = BTreeMap<String, Arc<WorkerHandle>>;

/// The runtime's resolver.
pub(crate) struct Resolver {
    host: Arc<HostLink>,
    store: Arc<dyn Store>,
    builtin: Builtin,
    allow: Allowlist,
    workers: WorkerSettings,
    /// The launcher every worker is started through (`RuntimeOptions::worker_launcher`).
    launcher: Option<PathBuf>,
    log: Log,
    /// The workers of every open run: one entry per `open` not yet followed by its `close`,
    /// oldest first.
    runs: Mutex<HashMap<String, VecDeque<Arc<RunWorkers>>>>,
    /// Workers a `close` is stopping right now. The engine closes a run's extensions in a task
    /// of its own, so a shutdown must find these too and wait for them: otherwise the process
    /// can exit while one is still being stopped, and what it started is left behind.
    closing: Mutex<Vec<Arc<RunWorkers>>>,
}

/// Where a name comes from, for messages.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Host,
    Worker(String),
    Runtime,
}

impl std::fmt::Display for Source {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Host => formatter.write_str("the host"),
            Source::Worker(name) => write!(formatter, "the worker {name}"),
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
            store,
            builtin,
            allow,
            workers,
            launcher,
            log,
            runs: Mutex::new(HashMap::new()),
            closing: Mutex::new(Vec::new()),
        }
    }

    fn closing(&self) -> MutexGuard<'_, Vec<Arc<RunWorkers>>> {
        self.closing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, VecDeque<Arc<RunWorkers>>>> {
        self.runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The workers of the run's latest `open`.
    fn current(&self, run: &RunId) -> Arc<RunWorkers> {
        self.lock()
            .get(run.as_str())
            .and_then(|opens| opens.back().cloned())
            .unwrap_or_default()
    }

    fn tool_sources(&self, workers: &RunWorkers, name: &str) -> Vec<Source> {
        let mut sources = Vec::new();
        if self
            .host
            .served
            .get()
            .is_some_and(|served| served.tools.contains_key(name))
        {
            sources.push(Source::Host);
        }
        for (worker_name, worker) in workers {
            let provides = &worker.served().provides;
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

    fn provider_sources(&self, workers: &RunWorkers, name: &str) -> Vec<Source> {
        let mut sources = Vec::new();
        if self
            .host
            .served
            .get()
            .is_some_and(|served| served.models.contains(name))
        {
            sources.push(Source::Host);
        }
        for (worker_name, worker) in workers {
            let provides = &worker.served().provides;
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
    fn check_sources(&self, config: &RunConfig, workers: &RunWorkers) -> Result<(), ErrorObject> {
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
            let sources = self.tool_sources(workers, name.as_str());
            if sources.len() > 1 {
                return Err(twice(
                    "tool",
                    name.as_str(),
                    format!("/tools/{index}"),
                    &sources,
                ));
            }
        }
        for (role, binding) in config.models.iter().flatten() {
            let mut targets = vec![(binding.provider.clone(), format!("/models/{role}/provider"))];
            for (index, target) in binding.fallback.iter().flatten().enumerate() {
                targets.push((
                    target.provider.clone(),
                    format!("/models/{role}/fallback/{index}/provider"),
                ));
            }
            for (provider, path) in targets {
                let sources = self.provider_sources(workers, provider.as_str());
                if sources.len() > 1 {
                    return Err(twice("model provider", provider.as_str(), path, &sources));
                }
            }
        }
        if config.controller.kind == ControllerKind::Worker {
            let worker = config.controller.worker.as_ref().ok_or_else(|| {
                errors::validation_failed_at(
                    "config",
                    "/controller/worker",
                    "a controller of kind worker names its worker",
                )
            })?;
            if !workers.contains_key(worker.as_str()) {
                return Err(errors::validation_failed_at(
                    "config",
                    "/controller/worker",
                    format!("there is no worker {worker} in config.workers"),
                ));
            }
        }
        Ok(())
    }

    /// The specifications of the run's tools, from wherever they come.
    fn run_tool_specs(&self, config: &RunConfig, workers: &RunWorkers) -> Vec<ToolSpec> {
        let mut specs = Vec::new();
        for name in config.tools.iter().flatten() {
            let name = name.as_str();
            let spec = self
                .host
                .served
                .get()
                .and_then(|served| served.tools.get(name).cloned())
                .or_else(|| {
                    workers.values().find_map(|worker| {
                        worker
                            .served()
                            .provides
                            .tools
                            .iter()
                            .flatten()
                            .find(|spec| spec.name.as_str() == name)
                            .cloned()
                    })
                })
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
        let stored = self
            .store
            .load(run)
            .await
            .map_err(|error| errors::internal(format!("the store failed: {error}")))?
            .ok_or_else(|| errors::not_found("run", "run", run.as_str()))?;
        let record: RunRecord = serde_json::from_value(stored.record)
            .map_err(|error| errors::internal(format!("the stored run cannot be read: {error}")))?;
        let missing: Vec<&str> = record
            .capability_set()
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

    /// Stop every worker of every open run, and wait for those a `close` is stopping (the
    /// runtime is shutting down).
    pub(crate) async fn stop_all(&self) {
        let mut opens: Vec<Arc<RunWorkers>> = self
            .lock()
            .drain()
            .flat_map(|(_, opens)| opens.into_iter())
            .collect();
        opens.extend(self.closing().iter().cloned());
        for workers in opens {
            for worker in workers.values() {
                worker.stop().await;
            }
        }
    }

    async fn stop(workers: &RunWorkers) {
        for worker in workers.values() {
            worker.stop().await;
        }
    }
}

#[async_trait]
impl Extensions for Resolver {
    async fn open(&self, info: RunInfo<'_>) -> Result<(), ErrorObject> {
        let config = info.config;
        self.allow
            .check(config, |provider| self.builtin.live.contains(provider))?;
        let mut workers = RunWorkers::new();
        for (name, worker) in config.workers.iter().flatten() {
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
                            &format!("/workers/{name}"),
                            format!("the worker {name} could not be started: {reason}"),
                        )
                    }),
                    Err(error) => Err(error),
                };
            match started {
                Ok(handle) => {
                    workers.insert(name.as_str().to_owned(), handle);
                }
                Err(error) => {
                    Self::stop(&workers).await;
                    return Err(error);
                }
            }
        }
        if let Err(error) = self.check_sources(config, &workers) {
            Self::stop(&workers).await;
            return Err(error);
        }
        self.lock()
            .entry(info.run.as_str().to_owned())
            .or_default()
            .push_back(Arc::new(workers));
        Ok(())
    }

    async fn controller(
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
                let Some(served) = self.host.served.get() else {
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
                let workers = self.current(info.run);
                let Some(worker) = config
                    .controller
                    .worker
                    .as_ref()
                    .and_then(|worker| workers.get(worker.as_str()))
                else {
                    return Ok(None);
                };
                let served = worker.served();
                let controllers = served.provides.controllers.clone().unwrap_or_default();
                if !controllers.iter().any(|item| item.name == *name) {
                    return Ok(None);
                }
                if info.recovering {
                    self.check_recovered(info.run, served.capabilities, &worker.label())
                        .await?;
                }
                let member = (controllers.len() > 1).then(|| name.clone());
                Ok(Some(Arc::new(RemoteController::new(
                    worker.clone(),
                    served.capabilities,
                    member,
                ))))
            }
        }
    }

    async fn tool(&self, info: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Tool>> {
        if let Some(spec) = self
            .host
            .served
            .get()
            .and_then(|served| served.tools.get(name.as_str()))
        {
            return Some(Arc::new(RemoteTool::new(
                self.host.channel.clone(),
                spec.clone(),
                false,
            )));
        }
        let workers = self.current(info.run);
        workers.values().find_map(|worker| {
            let spec = worker
                .served()
                .provides
                .tools
                .iter()
                .flatten()
                .find(|spec| spec.name == *name)?
                .clone();
            Some(Arc::new(RemoteTool::new(worker.clone(), spec, true)) as Arc<dyn Tool>)
        })
    }

    async fn model_provider(
        &self,
        info: RunInfo<'_>,
        name: &Name,
    ) -> Option<Arc<dyn ModelProvider>> {
        if self
            .host
            .served
            .get()
            .is_some_and(|served| served.models.contains(name.as_str()))
        {
            return Some(Arc::new(RemoteModel::new(
                self.host.channel.clone(),
                name.clone(),
                false,
            )));
        }
        let workers = self.current(info.run);
        workers.values().find_map(|worker| {
            worker
                .served()
                .provides
                .models
                .iter()
                .flatten()
                .any(|item| item.name == *name)
                .then(|| {
                    Arc::new(RemoteModel::new(worker.clone(), name.clone(), true))
                        as Arc<dyn ModelProvider>
                })
        })
    }

    async fn policy(&self, info: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Policy>> {
        let served = self.host.served.get()?;
        if !served.policies.contains(name.as_str()) {
            return None;
        }
        let deadline_ms = info
            .config
            .deadlines
            .as_ref()
            .and_then(|deadlines| deadlines.decide_ms)
            .unwrap_or(DEFAULT_DECIDE_MS);
        let channel: Arc<dyn Channel> = self.host.channel.clone();
        Some(Arc::new(RemotePolicy::new(
            channel,
            name.clone(),
            info.run.clone(),
            deadline_ms,
        )))
    }

    async fn close(&self, run: &RunId) {
        let workers = {
            let mut runs = self.lock();
            let workers = runs
                .get_mut(run.as_str())
                .and_then(|opens| opens.pop_front());
            if runs.get(run.as_str()).is_some_and(VecDeque::is_empty) {
                runs.remove(run.as_str());
            }
            workers
        };
        if let Some(workers) = workers {
            self.closing().push(workers.clone());
            Self::stop(&workers).await;
            self.closing()
                .retain(|closing| !Arc::ptr_eq(closing, &workers));
        }
    }
}
