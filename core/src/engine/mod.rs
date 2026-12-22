//! The engine: the host API of contract 1 (specification section 8) over the semantics of
//! section 10.
//!
//! An [`Engine`] is built once with its extensions — native controllers, tools, model providers,
//! host policies, context builders, observers, a workspace provider, a store, a clock and an
//! identifier source — and then serves any number of runs. Each host operation of section 8 is one
//! async method: [`start`](Engine::start), [`events`](Engine::events),
//! [`subscribe`](Engine::subscribe), [`signal`](Engine::signal), [`resolve`](Engine::resolve),
//! [`cancel`](Engine::cancel), [`resume`](Engine::resume), [`result`](Engine::result) and
//! [`artifact`](Engine::artifact). Errors are the structured error objects of the specification.
//!
//! # Execution model
//!
//! Every run that is active in an engine has one driver task. The driver plans the next step
//! under the run's lock, performs it (a decide call, a permission check, a model or tool call)
//! without the lock, and records the outcome through the pure [`crate::reducer`] in one
//! atomic [`Commit`]. Host operations take the same lock, so a cancellation, a signal or a
//! response is ordered with respect to every step. An outcome that arrives for a step that is no
//! longer current (the run was cancelled, or a deadline closed the call) is discarded.
//!
//! One timer task per active run expires approval and input requests when their deadline passes
//! (on the engine's [`Clock`]), renews the ownership lease while the run is running, and checks
//! the store every [`watch_ms`](EngineBuilder::watch_ms) of real time for a change another engine
//! made (a `cancel` it accepted, or a takeover): work in flight here is then told to stop.
//!
//! A panic never leaves a run `running` with nothing executing it: extensions run on tasks of
//! their own and a panic there is the extension's failure (section 10.7 outcomes), and a panic
//! anywhere else in a step fails the run with `internal`.
//!
//! # Durability
//!
//! A run lives in the [`Store`]; the engine keeps only a cache. A commit the store reports as
//! [unavailable](StoreError::Unavailable) is tried again a few times; the engine first reads the
//! run to learn whether the failed attempt took effect. When the store stays unavailable the run
//! is given up here (nothing further executes) and the engine tries to recover it in the
//! background, with growing pauses, as soon as the store answers again. Any engine on the same
//! store can recover a run with [`resume`](Engine::resume), which follows the table of section
//! 10.3. The ownership lease enforces at most one executing engine per run: it is held while a
//! run is `running`, renewed by the timer, and released when the run waits or ends.

mod bounds;
mod calls;
mod children;
mod diff_ref;
mod driver;
mod guard;
mod hub;
mod media;
mod structured;
mod turns;

pub use self::bounds::ResultLimits;
pub use self::children::{ChildSettings, InheritedMarks};
pub use self::media::MediaLimits;
pub use crate::artifacts::ArtifactLimits;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{
    ArtifactKind, ChatFeatureSet, DiffRef, IsolationLevel, RunStatus, WorkspaceHandle,
    WorkspaceKind,
};
use reins_protocol::config::{ControllerKind, Policy as ConfigPolicy};
use reins_protocol::controller::{RoleFeatures, RunInfo as WireRunInfo};
use reins_protocol::envelope::Reply;
use reins_protocol::events::{AnyEvent, Event};
use reins_protocol::host::{
    ArtifactEncoding, ArtifactResult, EndNotification, EventNotification, EventsResult,
    PendingRequest, ResolveResponse, ResolveResult, ResultResult, RunSnapshot, SignalResult,
    StartParams,
};
use reins_protocol::ident::{
    ArtifactId, Name, RequestId, RevisionId, RunId, SubscriptionId, WorkspaceId,
};
use reins_protocol::{CompiledSchema, ErrorCode, ErrorObject};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use self::guard::{contained, CatchUnwind};
use self::hub::{Hub, Queue};
use crate::artifacts::RunUsage;
use crate::call::CancelToken;
use crate::context::ContextBuilder;
use crate::context::WorkspaceFiles;
use crate::controller::{Controller, ControllerFactory, ControllerSetup, RunControllerFactory};
use crate::error::{errors, Error, Result};
use crate::extensions::{Extensions, RunInfo, StaticOnly};
use crate::ids::{IdSource, RandomIds};
use crate::model::ModelProvider;
use crate::observer::{redact, Observer};
use crate::policy::Policy;
use crate::record::{ChildState, Phase, RequestState, RunRecord, WorkspaceRecord};
use crate::reducer::{self, check_resolve, Facts, Input, NewRun, ResolveCheck};
use crate::store::{ArtifactRecord, Commit, LeaseChange, MemoryStore, RunHead, Store, StoreError};
use crate::time::{BoxFuture, Clock, SystemClock};
use crate::tool::Tool;
use crate::wire::{MessageKind, Tap};
use crate::workspace::{MemoryWorkspaces, OpenWorkspace, RunClaim, Workspace, WorkspaceProvider};

/// The default lease of a running run: renewed every third of it.
pub const DEFAULT_LEASE_MS: u64 = 60_000;
/// The longest `wait_ms` of `events` and `result` (section 8.4 allows capping at 30 000 or more).
pub const MAX_WAIT_MS: u64 = 60_000;
/// How often, in real time, the timer of a running run looks at the store for a change another
/// engine made (for example a `cancel` it accepted). This bounds how long work in flight outlives
/// a cancel accepted elsewhere.
pub const DEFAULT_WATCH_MS: u64 = 250;
/// How soon a waiting reader (`events`, `result`, a subscription) first looks at the store again
/// for changes made by another engine. This engine's own changes wake it at once.
const POLL_MS: u64 = 20;
/// The longest pause between two looks of a waiting reader that saw nothing change.
const POLL_MAX_MS: u64 = 250;
/// The pauses before the attempts to commit again after the store was unavailable.
const UNAVAILABLE_BACKOFF_MS: [u64; 3] = [5, 10, 20];
/// The first and the longest pause between the background attempts to recover a run that was
/// given up because the store was unavailable.
const RECOVER_FIRST_MS: u64 = 50;
const RECOVER_MAX_MS: u64 = 5_000;
/// How long after the pause of a child whose activation failed others may still come that did not
/// fail and go first.
const PASS_MS: u64 = 60_000;
/// How many runs `recover_all` recovers at a time.
const RECOVER_AT_ONCE: usize = 8;
/// How many run IDs `start` draws when the drawn one exists.
const RUN_ID_DRAWS: usize = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct RegisteredTool {
    pub(crate) tool: Arc<dyn Tool>,
    pub(crate) spec: reins_protocol::common::ToolSpec,
    pub(crate) input: CompiledSchema,
    pub(crate) output: Option<CompiledSchema>,
}

impl RegisteredTool {
    /// A tool with its schemas compiled; `validation_failed` (stage `config`) when one does not
    /// compile.
    fn compile(tool: Arc<dyn Tool>) -> Result<Self, ErrorObject> {
        let spec = tool.spec();
        let name = spec.name.as_str().to_owned();
        let input = CompiledSchema::compile(spec.input_schema.as_value()).map_err(|reason| {
            errors::validation_failed(
                "config",
                format!("the input schema of {name} does not compile: {reason}"),
            )
        })?;
        let output = match &spec.output_schema {
            Some(schema) => Some(
                CompiledSchema::compile(schema.as_value()).map_err(|reason| {
                    errors::validation_failed(
                        "config",
                        format!("the output schema of {name} does not compile: {reason}"),
                    )
                })?,
            ),
            None => None,
        };
        Ok(Self {
            tool,
            spec,
            input,
            output,
        })
    }
}

/// The extensions of one run while it is active in an engine: resolved when it became active
/// (see [`crate::extensions`]).
pub(crate) struct RunExtensions {
    /// The tools of `config.tools` that could be resolved.
    pub(crate) tools: BTreeMap<String, Arc<RegisteredTool>>,
    pub(crate) providers: HashMap<String, Arc<dyn ModelProvider>>,
    pub(crate) policies: HashMap<String, Arc<dyn Policy>>,
    pub(crate) builders: HashMap<String, Arc<dyn ContextBuilder>>,
    /// The run's observers from the resolver ([`Extensions::observers`]), revision 1.4.
    pub(crate) observers: Vec<(Name, Arc<dyn Observer>)>,
    /// The run as resolved here, as `run_info` describes it (revision 1.4): built once per
    /// activation, whether or not the controller negotiated `run_info`.
    pub(crate) info: Arc<WireRunInfo>,
}

impl Default for RunExtensions {
    fn default() -> Self {
        Self {
            tools: BTreeMap::new(),
            providers: HashMap::new(),
            policies: HashMap::new(),
            builders: HashMap::new(),
            observers: Vec::new(),
            info: Arc::new(WireRunInfo {
                tools: Vec::new(),
                models: Vec::new(),
                verify: None,
                grants: Vec::new(),
                options: None,
            }),
        }
    }
}

impl RunExtensions {
    /// The chat features of the model role `role` of `config`: those every binding of the role
    /// declares, as `run_info.models` reports them. A provider this activation could not
    /// resolve declares none.
    pub(crate) fn role_features(
        &self,
        config: &reins_protocol::config::RunConfig,
        role: &str,
    ) -> ChatFeatureSet {
        let Some(binding) = config
            .models
            .as_ref()
            .and_then(|models| models.iter().find(|(name, _)| name.as_str() == role))
            .map(|(_, binding)| binding)
        else {
            return ChatFeatureSet::empty();
        };
        ChatFeatureSet::common(reducer::model_targets(binding).iter().map(|(provider, _)| {
            self.providers
                .get(provider.as_str())
                .map_or(ChatFeatureSet::empty(), |found| found.chat_features())
        }))
    }
}

/// A controller registration: built from its options alone, or run-aware.
#[derive(Clone)]
pub(crate) enum Factory {
    /// [`EngineBuilder::controller_factory`] (and [`EngineBuilder::controller`]).
    Options(Arc<ControllerFactory>),
    /// [`EngineBuilder::run_controller_factory`] (revision 1.4).
    Run(Arc<RunControllerFactory>),
}

/// Builds an [`Engine`].
pub struct EngineBuilder {
    store: Option<Arc<dyn Store>>,
    controllers: HashMap<String, Factory>,
    /// Names registered by `run_controller_factory` and by another registration.
    clashes: Vec<String>,
    tools: Vec<Arc<dyn Tool>>,
    providers: HashMap<String, Arc<dyn ModelProvider>>,
    policies: HashMap<String, Arc<dyn Policy>>,
    builders: HashMap<String, Arc<dyn ContextBuilder>>,
    observers: Vec<Arc<dyn Observer>>,
    workspaces: Option<Arc<dyn WorkspaceProvider>>,
    clock: Option<Arc<dyn Clock>>,
    ids: Option<Arc<dyn IdSource>>,
    isolation: Vec<IsolationLevel>,
    lease_ms: u64,
    watch_ms: u64,
    results: ResultLimits,
    children: ChildSettings,
    inherited_marks: Option<Arc<InheritedMarks>>,
    tap: Option<Arc<dyn Tap>>,
    extensions: Option<Arc<dyn Extensions>>,
    run_info_limit: u64,
    context_items: usize,
    artifacts: ArtifactLimits,
    media: MediaLimits,
}

impl Default for EngineBuilder {
    fn default() -> Self {
        Self {
            store: None,
            controllers: HashMap::new(),
            clashes: Vec::new(),
            tools: Vec::new(),
            providers: HashMap::new(),
            policies: HashMap::new(),
            builders: HashMap::new(),
            observers: Vec::new(),
            workspaces: None,
            clock: None,
            ids: None,
            isolation: vec![IsolationLevel::None],
            lease_ms: DEFAULT_LEASE_MS,
            watch_ms: DEFAULT_WATCH_MS,
            results: ResultLimits::default(),
            children: ChildSettings::default(),
            inherited_marks: None,
            tap: None,
            extensions: None,
            run_info_limit: Self::DEFAULT_RUN_INFO_BYTES,
            context_items: Self::DEFAULT_CONTEXT_ITEMS,
            artifacts: ArtifactLimits::default(),
            media: MediaLimits::default(),
        }
    }
}

impl EngineBuilder {
    /// Default of [`run_info_limit`](Self::run_info_limit): 2 MiB.
    pub const DEFAULT_RUN_INFO_BYTES: u64 = 2_097_152;
    /// Bounds of [`run_info_limit`](Self::run_info_limit).
    pub const RUN_INFO_BYTES: std::ops::RangeInclusive<u64> = 65_536..=8_388_608;
    /// The runtime setting of [`run_info_limit`](Self::run_info_limit), as `data.bound` names
    /// it.
    pub const RUN_INFO_BOUND: &'static str = "controllers.run_info_bytes";
    /// Default of [`context_items`](Self::context_items).
    pub const DEFAULT_CONTEXT_ITEMS: usize = 4_096;
    /// Bounds of [`context_items`](Self::context_items).
    pub const CONTEXT_ITEMS: std::ops::RangeInclusive<usize> = 1..=65_536;
    /// The runtime setting of [`context_items`](Self::context_items).
    pub const CONTEXT_ITEMS_BOUND: &'static str = "context.items";
    /// What `controllers.run_info_bytes` and `children.join_bytes` may take together: the
    /// engine lowers [`ChildSettings::join_bytes`] to this less the run-info bound.
    pub const RUN_INFO_AND_JOIN_BYTES: u64 = 14_680_064;

    /// The store. Default: a new [`MemoryStore`].
    #[must_use]
    pub fn store(mut self, store: Arc<dyn Store>) -> Self {
        self.store = Some(store);
        self
    }

    /// A native controller, selected by `config.controller` `{"kind": "builtin", "name": name}`
    /// (or by `task.controller`). Every run shares the instance and `config.controller.options`
    /// is not looked at; use [`controller_factory`](Self::controller_factory) for a controller
    /// that takes options.
    #[must_use]
    pub fn controller(self, name: &str, controller: Arc<dyn Controller>) -> Self {
        self.controller_factory(
            name,
            Arc::new(move |_options: Option<&serde_json::Map<String, Value>>| {
                Ok(controller.clone())
            }),
        )
    }

    /// A native controller that is constructed for each run from `config.controller.options`
    /// (section 9), when the run starts and whenever it is recovered. An error of the factory
    /// refuses `start` with `validation_failed` (stage `config`).
    #[must_use]
    pub fn controller_factory(mut self, name: &str, factory: Arc<ControllerFactory>) -> Self {
        if let Some(Factory::Run(_)) = self
            .controllers
            .insert(name.to_owned(), Factory::Options(factory))
        {
            self.clashes.push(name.to_owned());
        }
        self
    }

    /// A native controller that is constructed for each run from a [`ControllerSetup`]: its
    /// options, the run, and the tools and model features the engine resolved for it (revision
    /// 1.4). The engine calls the factory after it resolved the run's other extensions, when the
    /// run starts and whenever it becomes active again. An error of the factory refuses `start`
    /// with `validation_failed` (stage `config`), as for
    /// [`controller_factory`](Self::controller_factory). A name registered here and by any other
    /// registration (this one included) makes [`build`](Self::build) fail.
    #[must_use]
    pub fn run_controller_factory(
        mut self,
        name: &str,
        factory: Arc<RunControllerFactory>,
    ) -> Self {
        if self
            .controllers
            .insert(name.to_owned(), Factory::Run(factory))
            .is_some()
        {
            self.clashes.push(name.to_owned());
        }
        self
    }

    /// The bound on the serialized `run_info` of a run (`controllers.run_info_bytes`, revision
    /// 1.4): default [`DEFAULT_RUN_INFO_BYTES`](Self::DEFAULT_RUN_INFO_BYTES), clamped into
    /// [`RUN_INFO_BYTES`](Self::RUN_INFO_BYTES). A `start` whose `run_info` is larger is refused
    /// with `validation_failed`, stage `config`, path `/config/tools`, `data.reason` `too_large`,
    /// `data.limit`, `data.bound` and `data.size`, and no run is created; a recovered run whose
    /// `run_info` is larger fails at its next decision with `controller_failed` whose `cause` is
    /// that error. Together with [`ChildSettings::join_bytes`] it may take at most
    /// [`RUN_INFO_AND_JOIN_BYTES`](Self::RUN_INFO_AND_JOIN_BYTES): the engine lowers
    /// `join_bytes` to fit.
    #[must_use]
    pub fn run_info_limit(mut self, bytes: u64) -> Self {
        self.run_info_limit =
            bytes.clamp(*Self::RUN_INFO_BYTES.start(), *Self::RUN_INFO_BYTES.end());
        self
    }

    /// The most items a context builder may report for one model call (`context.items`,
    /// revision 1.4): default [`DEFAULT_CONTEXT_ITEMS`](Self::DEFAULT_CONTEXT_ITEMS), clamped into
    /// [`CONTEXT_ITEMS`](Self::CONTEXT_ITEMS). More fail the attempt with `model_failed` whose
    /// `cause` is `validation_failed`, stage `output`, `data.reason` `too_many`.
    #[must_use]
    pub fn context_items(mut self, items: usize) -> Self {
        self.context_items = items.clamp(*Self::CONTEXT_ITEMS.start(), *Self::CONTEXT_ITEMS.end());
        self
    }

    /// The bounds on what one call may do with artifacts (revision 1.4, section 7.10). Default:
    /// [`ArtifactLimits::default`], clamped.
    #[must_use]
    pub fn artifact_limits(mut self, limits: ArtifactLimits) -> Self {
        self.artifacts = limits.clamped();
        self
    }

    /// The bounds on the images and documents of one model call (revision 1.4, section 7.7).
    /// Default: [`MediaLimits::default`], clamped.
    #[must_use]
    pub fn media_limits(mut self, limits: MediaLimits) -> Self {
        self.media = limits.clamped();
        self
    }

    /// The resolver of per-run extensions: controllers of kind `host` and `worker`, the worker
    /// processes of `config.workers`, and tools, providers, policies and builders that are not
    /// registered statically (see [`crate::extensions`]). Default: the static registrations only.
    #[must_use]
    pub fn extensions(mut self, extensions: Arc<dyn Extensions>) -> Self {
        self.extensions = Some(extensions);
        self
    }

    /// A tool, registered under the name of its specification. A run may use it when
    /// `config.tools` lists it.
    #[must_use]
    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// A model provider, selected by `config.models.<role>.provider` (and fallbacks).
    #[must_use]
    pub fn model_provider(mut self, name: &str, provider: Arc<dyn ModelProvider>) -> Self {
        self.providers.insert(name.to_owned(), provider);
        self
    }

    /// A host policy, selected by `config.policy` `{"kind": "host", "name": name}`.
    #[must_use]
    pub fn policy(mut self, name: &str, policy: Arc<dyn Policy>) -> Self {
        self.policies.insert(name.to_owned(), policy);
        self
    }

    /// A context builder, selected by `config.context.builder`; the one named `default` is used
    /// when `config.context` names none. Unless one is registered under `default`, that is
    /// [`WorkspaceFiles`].
    #[must_use]
    pub fn context_builder(mut self, name: &str, builder: Arc<dyn ContextBuilder>) -> Self {
        self.builders.insert(name.to_owned(), builder);
        self
    }

    /// An observer of redacted events.
    #[must_use]
    pub fn observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observers.push(observer);
        self
    }

    /// The workspace provider that opens `task.workspace`. Default: a new [`MemoryWorkspaces`].
    #[must_use]
    pub fn workspaces(mut self, provider: Arc<dyn WorkspaceProvider>) -> Self {
        self.workspaces = Some(provider);
        self
    }

    /// The clock. Default: the system clock.
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// The source of run and subscription IDs. Default: [`RandomIds`], so that a process that
    /// restarts over a durable store does not draw IDs it drew before.
    /// [`SeqIds`](crate::ids::SeqIds) gives reproducible IDs for tests.
    #[must_use]
    pub fn ids(mut self, ids: Arc<dyn IdSource>) -> Self {
        self.ids = Some(ids);
        self
    }

    /// The isolation levels this engine can provide to tools (section 10.12). Default: `none`
    /// only, since core runs no commands. A tool that requires another level fails with
    /// `isolation_unavailable` and does not run.
    #[must_use]
    pub fn isolation(mut self, levels: &[IsolationLevel]) -> Self {
        self.isolation = levels.to_vec();
        self
    }

    /// The ownership lease of running runs, in milliseconds of the engine's clock.
    #[must_use]
    pub fn lease_ms(mut self, lease_ms: u64) -> Self {
        self.lease_ms = lease_ms.max(3);
        self
    }

    /// How often, in real time, the timer of a running run checks the store for a change another
    /// engine made (default [`DEFAULT_WATCH_MS`]). A `cancel` accepted by another engine stops
    /// the calls in flight here within about this time.
    #[must_use]
    pub fn watch_ms(mut self, watch_ms: u64) -> Self {
        self.watch_ms = watch_ms.max(1);
        self
    }

    /// The bounds on what the result of a run may hold (revision 1.4; specification sections
    /// 5.3, 5.4, 8.4 and 8.10). Default: [`ResultLimits::default`]. Each limit is clamped into its
    /// bounds, as [`lease_ms`](Self::lease_ms) is.
    #[must_use]
    pub fn result_limits(mut self, limits: ResultLimits) -> Self {
        self.results = limits.clamped();
        self
    }

    /// The bounds on child runs (revision 1.4; specification sections 10.8 and 10.11), and
    /// whether the engine offers the capability `children` at all. Default:
    /// [`ChildSettings::default`], which offers it. Each number is clamped into its bounds, as
    /// [`lease_ms`](Self::lease_ms) is.
    #[must_use]
    pub fn children(mut self, settings: ChildSettings) -> Self {
        self.children = settings.clamped();
        self
    }

    /// The marks a child run copies from its parent when it is created (revision 1.4): `hook`
    /// gets the child's configuration and names the marks (see
    /// [`Engine::start_marked`]); those the parent has are stored with the child, in the commit
    /// that creates it, within the same bounds ([`MAX_RUN_MARKS`], [`MAX_MARK_BYTES`]). A
    /// breach of the bounds fails the parent with `internal`. Default: no mark is copied.
    #[must_use]
    pub fn inherited_marks(mut self, hook: Arc<InheritedMarks>) -> Self {
        self.inherited_marks = Some(hook);
        self
    }

    /// A tap that receives the wire form of every message (see [`crate::wire`]).
    #[must_use]
    pub fn tap(mut self, tap: Arc<dyn Tap>) -> Self {
        self.tap = Some(tap);
        self
    }

    /// Build the engine. Fails with `validation_failed` (stage `config`) when two tools have one
    /// name or a tool's schema does not compile.
    pub fn build(self) -> Result<Engine> {
        if let Some(name) = self.clashes.first() {
            return Err(errors::validation_failed(
                "config",
                format!("the controller {name} is registered twice"),
            )
            .into());
        }
        let mut tools = BTreeMap::new();
        for tool in self.tools {
            let name = tool.spec().name.as_str().to_owned();
            if tools.contains_key(&name) {
                return Err(errors::validation_failed(
                    "config",
                    format!("the tool {name} is provided twice"),
                )
                .into());
            }
            tools.insert(name, Arc::new(RegisteredTool::compile(tool)?));
        }
        let mut builders = self.builders;
        builders
            .entry("default".to_owned())
            .or_insert_with(|| Arc::new(WorkspaceFiles));
        let inner = Inner {
            store: self.store.unwrap_or_else(|| Arc::new(MemoryStore::new())),
            controllers: self.controllers,
            tools,
            providers: self.providers,
            policies: self.policies,
            builders,
            observers: self.observers,
            workspaces: self
                .workspaces
                .unwrap_or_else(|| Arc::new(MemoryWorkspaces::new())),
            clock: self.clock.unwrap_or_else(|| Arc::new(SystemClock)),
            ids: self.ids.unwrap_or_else(|| Arc::new(RandomIds::new())),
            isolation: self.isolation,
            lease_ms: self.lease_ms,
            watch_ms: self.watch_ms,
            results: self.results,
            children: {
                // `controllers.run_info_bytes + children.join_bytes` fit in 14 MiB together.
                let mut children = self.children;
                children.join_bytes = children
                    .join_bytes
                    .min(Self::RUN_INFO_AND_JOIN_BYTES - self.run_info_limit);
                children
            },
            run_info_limit: self.run_info_limit,
            context_items: self.context_items,
            artifacts: self.artifacts,
            media: self.media,
            schemas: structured::Schemas::default(),
            inherited_marks: self.inherited_marks,
            tap: self.tap,
            extensions: self.extensions.unwrap_or_else(|| Arc::new(StaticOnly)),
            owner: format!("engine_{:016x}", crate::ids::random_u64(0x6f776e6572)),
            runs: Mutex::new(HashMap::new()),
            turns: turns::Turns::default(),
            calls: Arc::default(),
            opening: tokio::sync::RwLock::new(()),
            hubs: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
            closed: CancelToken::new(),
            abandoned: CancelToken::new(),
            retrying: Mutex::default(),
            activating: Mutex::new(HashSet::new()),
            resting: Mutex::default(),
            queued: Mutex::default(),
        };
        Ok(Engine {
            inner: Arc::new(inner),
        })
    }
}

pub(crate) struct Inner {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) controllers: HashMap<String, Factory>,
    pub(crate) tools: BTreeMap<String, Arc<RegisteredTool>>,
    pub(crate) providers: HashMap<String, Arc<dyn ModelProvider>>,
    pub(crate) policies: HashMap<String, Arc<dyn Policy>>,
    pub(crate) builders: HashMap<String, Arc<dyn ContextBuilder>>,
    pub(crate) observers: Vec<Arc<dyn Observer>>,
    pub(crate) workspaces: Arc<dyn WorkspaceProvider>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) ids: Arc<dyn IdSource>,
    pub(crate) isolation: Vec<IsolationLevel>,
    pub(crate) lease_ms: u64,
    pub(crate) watch_ms: u64,
    /// The bounds of results, already clamped.
    pub(crate) results: ResultLimits,
    /// The bounds on child runs, already clamped.
    pub(crate) children: ChildSettings,
    /// The bound on a run's serialized `run_info`, already clamped (revision 1.4).
    pub(crate) run_info_limit: u64,
    /// The most items a context builder may report, already clamped (revision 1.4).
    pub(crate) context_items: usize,
    /// The bounds of artifacts of a call, already clamped (revision 1.4).
    pub(crate) artifacts: ArtifactLimits,
    /// The bounds of the media of a model call, already clamped (revision 1.4).
    pub(crate) media: MediaLimits,
    /// The compiled schemas of structured model calls (revision 1.4).
    pub(crate) schemas: structured::Schemas,
    /// The names of the marks a child copies from its parent.
    pub(crate) inherited_marks: Option<Arc<InheritedMarks>>,
    pub(crate) tap: Option<Arc<dyn Tap>>,
    pub(crate) extensions: Arc<dyn Extensions>,
    pub(crate) owner: String,
    runs: Mutex<HashMap<RunId, Arc<ActiveRun>>>,
    /// One start or activation of a run at a time.
    turns: turns::Turns,
    /// The tool calls in flight, also those that were told to stop.
    pub(crate) calls: Arc<calls::Calls>,
    /// Held for reading by whoever starts a run or takes the lease of one that is not in `runs`,
    /// until the run is listed there or was given back. [`Engine::shutdown`] takes it for writing.
    opening: tokio::sync::RwLock<()>,
    hubs: Mutex<HashMap<RunId, Arc<Hub>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Cancelled when the [`Engine`] shuts down or is dropped. Aborting a task takes effect only
    /// when it next yields, so a task in the middle of a poll checks this before it takes or
    /// extends a lease; no task is spawned once it is cancelled, and an activation in progress
    /// stops waiting for what it opens.
    closed: CancelToken,
    /// Cancelled when the starts and activations that [`Engine::shutdown`] waits for do not end:
    /// each is dropped at the step it is at.
    abandoned: CancelToken,
    /// Runs this engine gave up after the store was unavailable and tries to recover. `true` for
    /// one that was given up since the task that recovers it last looked.
    retrying: Mutex<HashMap<RunId, bool>>,
    /// Child runs a supervisor of this engine is activating (revision 1.4). They count as driven.
    activating: Mutex<HashSet<RunId>>,
    /// Child runs whose activation failed for a passing reason: until when they are left alone,
    /// and for how long after the next failure.
    resting: Mutex<HashMap<RunId, (tokio::time::Instant, Duration)>>,
    /// Child runs that found no place.
    queued: Mutex<HashMap<RunId, children::Queued>>,
}

/// A run that is active in this engine.
pub(crate) struct ActiveRun {
    pub(crate) id: RunId,
    pub(crate) cell: tokio::sync::Mutex<Cell>,
    /// Cancelled when the run ends or is evicted: stops work in flight.
    pub(crate) cancel: CancelToken,
    pub(crate) controller: Arc<dyn Controller>,
    pub(crate) capabilities: CapabilitySet,
    /// The run's tools, providers, policies and builders.
    pub(crate) ext: RunExtensions,
    pub(crate) workspaces: Mutex<HashMap<WorkspaceId, Arc<dyn Workspace>>>,
    driving: AtomicBool,
    /// Wakes the timer task: a request was created or the status changed.
    wake: Notify,
    /// Set once [`Extensions::close`] was called for this activation.
    released: AtomicBool,
    /// The parent, when the run is a child run: its timer watches the parent (revision 1.4).
    pub(crate) parent: Option<RunId>,
    /// Wakes the timer task to supervise the children: a child that this engine drives ended,
    /// or children were admitted (revision 1.4).
    pub(crate) children_changed: Notify,
    /// What every decide request carries when the run negotiated `run_info` (revision 1.4).
    pub(crate) run_info: Option<Arc<WireRunInfo>>,
    /// Set at a recovery whose `run_info` exceeds the bound: the next decision fails the run
    /// with `controller_failed` and this as its cause (revision 1.4).
    pub(crate) run_info_refused: Option<ErrorObject>,
    /// The bytes the run's calls put as artifacts in this activation (revision 1.4).
    pub(crate) artifact_usage: Arc<RunUsage>,
}

impl ActiveRun {
    pub(crate) fn workspace(&self, id: &WorkspaceId) -> Option<Arc<dyn Workspace>> {
        lock(&self.workspaces).get(id).cloned()
    }
}

/// Who makes a stored run active in this engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activation {
    /// A host operation (`resume`, `resolve`, `signal`, `recover_all`) or a retry after the store
    /// was unavailable: an error is returned.
    Host,
    /// The supervisor of a parent run, for a child it admitted (revision 1.4): bounded by
    /// `children.engine_active`, and a child that cannot be opened here is failed.
    Supervisor,
}

/// The extensions of a run that are open and that no active run answers for yet: given back when
/// this is dropped, whether the activation failed, panicked, or was dropped where it was.
struct OpenExtensions<'a> {
    inner: &'a Inner,
    run: &'a RunId,
    /// Set when the run is listed as active: [`Inner::release_extensions`] closes them then.
    kept: bool,
}

impl Drop for OpenExtensions<'_> {
    fn drop(&mut self) {
        if !self.kept {
            self.inner.close_failed(self.run);
        }
    }
}

/// How far a `start` came, and so what its failure leaves to be undone.
enum Begun {
    /// The extensions of the run are open.
    Extensions,
    /// Its workspace is open too, under the claim of the run.
    Workspace(RunClaim),
    /// The run is stored and active here.
    Active,
}

/// A run that is being started or made active, on the task of whoever asked for it: a resolver may
/// tell by a value local to that task where the request came from. When that task gives up waiting,
/// the rest is done on a task of its own with `stop` set: it opens nothing more, and gives back
/// what it has of the run (its extensions, and its workspace or its lease). A run whose creation
/// had begun is created, and goes on like any other.
struct Activating<T: Send + 'static> {
    made: Option<BoxFuture<Result<T>>>,
    stop: CancelToken,
}

impl<T: Send + 'static> Future for Activating<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        // Put back only when it is not done: one that panicked must not be polled again.
        let Some(mut made) = self.made.take() else {
            return Poll::Pending;
        };
        let outcome = made.as_mut().poll(context);
        if outcome.is_pending() {
            self.made = Some(made);
        }
        outcome
    }
}

impl<T: Send + 'static> Drop for Activating<T> {
    fn drop(&mut self) {
        let Some(made) = self.made.take() else {
            return;
        };
        self.stop.cancel();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { drop(made.await) });
        }
    }
}

/// The lease of a stored run while this engine makes the run active. Opening its extensions and
/// placing its workspaces can take longer than the lease lasts, and it is not renewed by the
/// timer yet.
struct Lease<'a> {
    inner: &'a Inner,
    run: &'a RunId,
    renewed_ms: u64,
    /// The version of the run as it was loaded: a step is given up when it changes.
    version: Option<u64>,
    /// Set when the engine shuts down, and when nobody waits for the run to become active.
    stop: &'a CancelToken,
}

impl Lease<'_> {
    /// Take the lease, or renew it, and return the version of the run.
    async fn renew(&mut self) -> Result<u64> {
        let now = self.inner.clock.now_ms();
        self.renewed_ms = now;
        self.inner
            .store
            .acquire(self.run, &self.inner.owner, now, now + self.inner.lease_ms)
            .await
            .map_err(|error| error.to_error(self.run).into())
    }

    /// The outcome of `step`, while the lease is renewed at every third of it. `step` is dropped
    /// when another engine has the run, and once `stop` is set.
    async fn during<T>(&mut self, step: impl Future<Output = T>) -> Result<T> {
        let mut step = std::pin::pin!(step);
        loop {
            let renew_at = self.renewed_ms + self.inner.lease_ms / 3;
            tokio::select! {
                biased;
                outcome = unless(self.stop, &mut step) => return outcome,
                _ = self.inner.clock.sleep_until(renew_at) => {}
            }
            // A store that does not answer is asked again at the next renewal.
            match self.renew().await {
                Err(error) if owned_elsewhere(&error) => return Err(error),
                Ok(actual) => self.unchanged(actual)?,
                Err(_) => {}
            }
        }
    }

    /// Whether the run is still as it was loaded.
    fn unchanged(&self, actual: u64) -> Result<()> {
        match self.version {
            Some(expected) if expected != actual => {
                Err(StoreError::VersionMismatch { expected, actual }
                    .to_error(self.run)
                    .into())
            }
            _ => Ok(()),
        }
    }

    /// Confirm that this engine still holds the lease and that the run is still as it was
    /// loaded.
    async fn confirm(&mut self) -> Result<()> {
        if self.inner.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        let actual = self.renew().await?;
        self.unchanged(actual)
    }
}

/// The outcome of `step`, which is not polled again once `stop` is set, and fails with
/// [`shut_down`] then.
async fn unless<T>(stop: &CancelToken, step: impl Future<Output = T>) -> Result<T> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(shut_down().into()),
        outcome = step => Ok(outcome),
    }
}

/// The error of a `start` that panicked.
fn start_panicked(message: &str) -> Error {
    errors::internal(format!("starting the run panicked: {message}")).into()
}

/// The error of a `start` with the identifier of a stored run.
fn run_exists(run: &RunId) -> ErrorObject {
    errors::conflict("run_exists", run.as_str(), format!("the run {run} exists"))
}

/// Whether a child run may be driven, as its parent's record says (revision 1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// The parent admitted it.
    Drive,
    /// The parent has not admitted it (planned or waiting): nobody drives it.
    Wait,
    /// The parent ended, or is missing: the child is cancelled.
    Ended,
}

/// The cached state of an active run.
pub(crate) struct Cell {
    pub(crate) record: RunRecord,
    pub(crate) version: u64,
    /// Since when active time is being counted (the run is `running` in this engine).
    pub(crate) mark_ms: Option<u64>,
    /// False once the run was evicted after a store failure.
    pub(crate) alive: bool,
}

impl Cell {
    /// Active time so far, including the time since the last commit.
    pub(crate) fn elapsed_ms(&self, now_ms: u64) -> u64 {
        self.record.usage.elapsed_ms
            + self
                .mark_ms
                .map(|mark| now_ms.saturating_sub(mark))
                .unwrap_or(0)
    }
}

/// The engine. See the [module documentation](self).
///
/// Dropping the engine stops its tasks immediately, as if the process ended: runs stay in the
/// store as they were last committed and another engine can resume them.
///
/// **Cancellation safety.** A `start`, `resume` or `recover_all` whose future is dropped gives
/// back what it had opened, on a task of its own, so drop it where a Tokio runtime runs. A run
/// whose creation had begun by then is created and goes on. `signal`, `resolve` and `cancel` are
/// to be awaited to their end: whether one that is dropped changed the run is unknown. To stop
/// waiting for one of them after a time, spawn it and give up the wait on its task, not the
/// operation. The operations that only read (`events`, `result`, `artifact`, a [`Subscription`])
/// can be dropped at any time.
pub struct Engine {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Engine")
            .field("owner", &self.inner.owner)
            .finish_non_exhaustive()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.inner.closed.cancel();
        for task in lock(&self.inner.tasks).drain(..) {
            task.abort();
        }
        let runs: Vec<Arc<ActiveRun>> = lock(&self.inner.runs).values().cloned().collect();
        for run in runs {
            run.cancel.cancel();
            self.inner.release_extensions(&run);
        }
    }
}

/// One item of a [`Subscription`].
#[derive(Clone, Debug, PartialEq)]
pub enum Notification {
    /// An event (durable or ephemeral).
    Event(Box<AnyEvent>),
    /// The run is in a final state and its last durable event was delivered.
    End,
}

/// A live subscription to the events of a run (section 8.5): every durable event after the
/// cursor, in order, then live events including ephemeral ones, then [`Notification::End`].
pub struct Subscription {
    inner: Arc<Inner>,
    id: SubscriptionId,
    run: RunId,
    cursor: u64,
    buffer: std::collections::VecDeque<Value>,
    queue: Arc<Queue>,
    hub: Arc<Hub>,
    ended: bool,
    /// The pause before the next look at the store while nothing changes.
    idle_ms: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.inner.prune_hub(&self.run, Some(&self.queue));
    }
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Subscription")
            .field("id", &self.id)
            .field("run", &self.run)
            .field("cursor", &self.cursor)
            .finish()
    }
}

impl Subscription {
    /// The subscription ID.
    pub fn id(&self) -> &SubscriptionId {
        &self.id
    }

    /// The `seq` of the last durable event delivered.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// The next notification; `None` after [`Notification::End`].
    pub async fn next(&mut self) -> Option<Notification> {
        loop {
            if self.ended {
                return None;
            }
            // Ephemeral events at the current position come before later durable events; those
            // behind it are stale and dropped.
            while let Some(seq) = self.queue.front_seq() {
                if seq < self.cursor {
                    self.queue.pop();
                    continue;
                }
                if seq == self.cursor {
                    let event = self.queue.pop()?;
                    return Some(self.deliver(event));
                }
                break;
            }
            if self.buffer.is_empty() {
                match self.inner.store.events(&self.run, self.cursor, 100).await {
                    Ok(events) => self.buffer.extend(events),
                    // The store is unavailable for now: look again later.
                    Err(StoreError::Unavailable(_)) => {
                        self.pause().await;
                        continue;
                    }
                    Err(_) => {
                        self.ended = true;
                        return None;
                    }
                }
            }
            if let Some(event) = self.buffer.pop_front() {
                self.cursor = event["seq"].as_u64().unwrap_or(self.cursor);
                self.idle_ms = POLL_MS;
                return Some(self.deliver(event));
            }
            // Nothing new: the run may have ended.
            let status = self.inner.status(&self.run).await;
            if status.is_ok_and(RunStatus::is_final) {
                let more = self
                    .inner
                    .store
                    .events(&self.run, self.cursor, 1)
                    .await
                    .map(|events| events.is_empty())
                    .unwrap_or(true);
                if more {
                    self.ended = true;
                    if self.inner.tap.is_some() {
                        let end = EndNotification::new(self.id.clone());
                        self.inner.tap(
                            MessageKind::Notification,
                            &serde_json::to_value(&end).unwrap_or_default(),
                        );
                    }
                    return Some(Notification::End);
                }
                continue;
            }
            self.pause().await;
        }
    }

    /// Wait for this engine to report a change, for an ephemeral event, or for the next look at
    /// the store (for changes made by another engine); the looks grow rarer while nothing changes.
    async fn pause(&mut self) {
        let mut watch = self.hub.watch();
        let idle = Duration::from_millis(self.idle_ms);
        tokio::select! {
            _ = watch.changed() => self.idle_ms = POLL_MS,
            _ = self.queue.notify.notified() => self.idle_ms = POLL_MS,
            _ = tokio::time::sleep(idle) => self.idle_ms = (self.idle_ms * 2).min(POLL_MAX_MS),
        }
    }

    fn deliver(&self, event: Value) -> Notification {
        if self.inner.tap.is_some() {
            if let Ok(typed) = serde_json::from_value::<AnyEvent>(event.clone()) {
                let notification = EventNotification::new(self.id.clone(), typed);
                self.inner.tap(
                    MessageKind::Notification,
                    &serde_json::to_value(&notification).unwrap_or_default(),
                );
            }
        }
        Notification::Event(Box::new(any_event(event)))
    }
}

impl Engine {
    /// A builder with the defaults: memory store, memory workspaces, system clock, random IDs.
    pub fn builder() -> EngineBuilder {
        EngineBuilder::default()
    }

    /// The identifier of this engine as a lease owner.
    pub fn owner(&self) -> &str {
        &self.inner.owner
    }

    /// The bounds on results this engine applies (after clamping).
    pub fn result_limits(&self) -> ResultLimits {
        self.inner.results
    }

    /// The bounds on child runs this engine applies (after clamping).
    pub fn child_settings(&self) -> ChildSettings {
        self.inner.children
    }

    /// The bound on a run's `run_info` this engine applies, in bytes (after clamping), revision
    /// 1.4.
    pub fn run_info_limit(&self) -> u64 {
        self.inner.run_info_limit
    }

    /// The most items a context builder may return (after clamping), revision 1.4.
    pub fn context_items(&self) -> usize {
        self.inner.context_items
    }

    /// The bounds on artifact puts and reads this engine applies (after clamping), revision 1.4.
    pub fn artifact_limits(&self) -> ArtifactLimits {
        self.inner.artifacts
    }

    /// The bounds on media in model requests this engine applies (after clamping), revision 1.4.
    pub fn media_limits(&self) -> MediaLimits {
        self.inner.media
    }

    fn reply<T: Serialize>(&self, op: &'static str, result: &T) {
        if self.inner.tap.is_some() {
            let reply = Reply::new(crate::ids::id("h1"), result);
            self.inner.tap(
                MessageKind::HostReply(op),
                &serde_json::to_value(&reply).unwrap_or_default(),
            );
        }
    }

    /// `start` (section 8.3): validate the configuration, create the run durably and return.
    ///
    /// When the returned future is dropped, what was opened for the run is given back and the run
    /// is not created; unless its creation had begun, in which case it is active as if somebody
    /// had waited for it.
    pub async fn start(&self, params: StartParams) -> Result<RunSnapshot> {
        self.start_marked(params, Vec::new()).await
    }

    /// [`start`](Self::start) with run marks: artifacts the embedding stores with the run in
    /// the commit that creates it, so that a run never exists without them (who started it, and
    /// over which transport). Each mark's reference starts with `x-`; at most
    /// [`MAX_RUN_MARKS`] marks of at most [`MAX_MARK_BYTES`] bytes each, with distinct
    /// references. Marks are the embedding's own, so breaking these rules is a programming
    /// error: the run is not created and the call fails with `internal`.
    pub async fn start_marked(
        &self,
        params: StartParams,
        marks: Vec<ArtifactRecord>,
    ) -> Result<RunSnapshot> {
        check_marks(&marks)?;
        let snapshot = self.inner.start(params, marks).await?;
        self.reply("start", &snapshot);
        Ok(snapshot)
    }

    /// `events` (section 8.4): durable events after `after`, at most `limit` (default 100, at
    /// most 1000), waiting up to `wait_ms` (real time, capped at [`MAX_WAIT_MS`]) for a first one.
    /// A run in a final state is answered at once: no event can follow its last one. A page holds
    /// fewer than `limit` events when more would not fit in
    /// [`result_bytes`](ResultLimits::result_bytes), and at least one when one is available
    /// (revision 1.4).
    pub async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: Option<u64>,
        wait_ms: Option<u64>,
    ) -> Result<EventsResult> {
        let limit = limit.unwrap_or(100);
        if !(1..=1000).contains(&limit) {
            return Err(ErrorObject::invalid_message(
                "limit is between 1 and 1000",
                Some("/params/limit"),
            )
            .into());
        }
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
        let mut poll = POLL_MS;
        loop {
            let status = self.inner.status(run).await?;
            let found = self
                .inner
                .store
                .events(run, after, limit as usize)
                .await
                .map_err(|error| error.to_error(run))?;
            let now = tokio::time::Instant::now();
            if !found.is_empty() || now >= deadline || status.is_final() {
                let found = bounds::page_within(&self.inner.results, found);
                let next = found
                    .last()
                    .and_then(|event| event["seq"].as_u64())
                    .unwrap_or(after);
                let last = self
                    .inner
                    .store
                    .head(run)
                    .await
                    .map_err(|error| error.to_error(run))?
                    .map(|head| head.seq)
                    .unwrap_or(next);
                let events = found.into_iter().map(any_event).collect();
                let result = EventsResult {
                    events,
                    next,
                    status,
                    done: status.is_final() && next >= last,
                };
                self.reply("events", &result);
                return Ok(result);
            }
            self.inner.wait_for_change(run, deadline, &mut poll).await;
        }
    }

    /// `subscribe` (section 8.5).
    pub async fn subscribe(&self, run: &RunId, after: u64) -> Result<Subscription> {
        self.inner.status(run).await?;
        let hub = self.inner.hub(run);
        let queue = hub.register();
        let id = self.inner.ids.subscription();
        self.reply("subscribe", &serde_json::json!({"sub": id}));
        Ok(Subscription {
            inner: self.inner.clone(),
            id,
            run: run.clone(),
            cursor: after,
            buffer: Default::default(),
            queue,
            hub,
            ended: false,
            idle_ms: POLL_MS,
        })
    }

    /// `signal` (section 8.6). Recovers a stored run that is not active here.
    pub async fn signal(&self, run: &RunId, input: Value) -> Result<SignalResult> {
        let mut attempt = 0;
        let result = loop {
            match self.inner.signal(run, input.clone()).await {
                Err(error) if attempt < CHANGED_RETRIES && owned_elsewhere(&error) => attempt += 1,
                other => break other?,
            }
        };
        self.reply("signal", &result);
        Ok(result)
    }

    /// `resolve` (section 8.7). Recovers a stored run that is not active here.
    pub async fn resolve(
        &self,
        run: &RunId,
        request: &RequestId,
        response: ResolveResponse,
    ) -> Result<ResolveResult> {
        let mut attempt = 0;
        let result = loop {
            match self.inner.resolve(run, request, response.clone()).await {
                Err(error) if attempt < CHANGED_RETRIES && owned_elsewhere(&error) => attempt += 1,
                other => break other?,
            }
        };
        self.reply("resolve", &result);
        Ok(result)
    }

    /// `cancel` (section 8.8). Works on a stored run without recovering it.
    pub async fn cancel(&self, run: &RunId, reason: Option<String>) -> Result<RunSnapshot> {
        if self.inner.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        let snapshot = self.inner.cancel(run, reason).await?;
        self.reply("cancel", &snapshot);
        Ok(snapshot)
    }

    /// `resume` (section 8.9): make a stored run active here and continue it.
    pub async fn resume(&self, run: &RunId) -> Result<RunSnapshot> {
        let snapshot = self.inner.resume(run).await?;
        self.reply("resume", &snapshot);
        Ok(snapshot)
    }

    /// `result` (section 8.10), waiting up to `wait_ms` (real time, capped at [`MAX_WAIT_MS`]) for
    /// the run to leave `running`.
    pub async fn result(&self, run: &RunId, wait_ms: Option<u64>) -> Result<ResultResult> {
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
        let mut poll = POLL_MS;
        loop {
            let status = self.inner.status(run).await?;
            if status != RunStatus::Running || tokio::time::Instant::now() >= deadline {
                break;
            }
            self.inner.wait_for_change(run, deadline, &mut poll).await;
        }
        let result = self.inner.result(run).await?;
        self.reply("result", &result);
        Ok(result)
    }

    /// `artifact` (section 8.11): a chunk of a stored artifact.
    pub async fn artifact(
        &self,
        run: &RunId,
        reference: &ArtifactId,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<ArtifactResult> {
        let artifact = self
            .inner
            .store
            .artifact(run, reference.as_str())
            .await
            .map_err(|error| error.to_error(run))?
            .ok_or_else(|| Error::from(errors::not_found("ref", "artifact", reference.as_str())))?;
        let result = chunk(
            &artifact,
            offset.unwrap_or(0),
            limit.unwrap_or(65_536).min(1_048_576),
        )?;
        self.reply("artifact", &result);
        Ok(result)
    }

    /// The pending requests of a run, as `result` lists them.
    pub async fn pending(&self, run: &RunId) -> Result<Vec<PendingRequest>> {
        let record = self.inner.record(run).await?;
        Ok(record.pending())
    }

    /// Recover every non-final run of the store that no live engine owns (section 10.3: a
    /// runtime MAY do this when it starts). Returns the runs it resumed, in the order of the
    /// store. Reads only the runs the store reports as active ([`Store::active_runs`]).
    ///
    /// Several runs are recovered at a time, so that one whose workers or workspaces are slow to
    /// open does not hold up the others. A run that cannot be recovered now stays in the store as
    /// it is, for a later `resume` or `recover_all`, and so do those that are still opening when
    /// the returned future is dropped.
    pub async fn recover_all(&self) -> Result<Vec<RunId>> {
        let runs = self.recover_each().await?.into_iter();
        Ok(runs
            .filter_map(|(run, recovered)| matches!(recovered, Ok(true)).then_some(run))
            .collect())
    }

    /// [`recover_all`](Self::recover_all), which says what became of every run the store reports
    /// as active: whether it is active here now (one that ended meanwhile, and a child its parent
    /// has not admitted, is not), or why it cannot be recovered. One that failed with a retryable
    /// error can be tried again with [`resume`](Self::resume).
    pub async fn recover_each(&self) -> Result<Vec<(RunId, Result<bool>)>> {
        let runs =
            self.inner.store.active_runs().await.map_err(|error| {
                Error::from(errors::internal(format!("the store failed: {error}")))
            })?;
        let mut outcomes: Vec<_> = runs.iter().map(|_| Ok(false)).collect();
        let mut waiting = runs.iter().cloned().enumerate();
        // On this task, as any host operation (see `Activating`).
        let mut recoveries: Vec<BoxFuture<(usize, Result<bool>)>> = Vec::new();
        std::future::poll_fn(|context| loop {
            while recoveries.len() < RECOVER_AT_ONCE {
                let Some((index, run)) = waiting.next() else {
                    break;
                };
                let inner = self.inner.clone();
                recoveries.push(Box::pin(async move {
                    let recovered = inner.active_or_recover(&run).await;
                    (index, recovered.map(|active| active.is_some()))
                }));
            }
            let started = recoveries.len();
            recoveries.retain_mut(|recovery| match recovery.as_mut().poll(context) {
                Poll::Ready((index, recovered)) => {
                    outcomes[index] = recovered;
                    false
                }
                Poll::Pending => true,
            });
            if recoveries.is_empty() && waiting.len() == 0 {
                return Poll::Ready(());
            }
            if recoveries.len() == started {
                return Poll::Pending;
            }
        })
        .await;
        Ok(runs.into_iter().zip(outcomes).collect())
    }

    /// Stop every task of the engine and give up the leases of its runs, as a clean process exit
    /// would. Runs stay in the store and can be resumed by another engine at once.
    ///
    /// Takes `&self`, so that an engine shared behind an `Arc` (an [`Agent`](crate::Agent), its
    /// `Run` handles) can be shut down while other references are alive. Afterwards the engine
    /// starts, resumes, cancels and changes no run: such calls fail with `internal` ("the engine
    /// has shut down") instead of taking a lease again; a start or a recovery in progress stops
    /// waiting for what it opens, gives back what it has, and fails the same way. A run whose
    /// creation had begun is left in the store without a lease for another engine to resume, and
    /// its `start` says so. A `cancel` that has begun is waited for, or a run that its user
    /// cancelled before leaving would go on: up to two seconds, also while it opens the workspace
    /// of a stored run for the partial result. Reads of the store (`events`, `result`, ...) still
    /// work. A second call does nothing more.
    ///
    /// Tool calls in flight are told to stop, and a run's lease is given up once its calls have
    /// ended, for which `shutdown` waits a moment. The lease of a run whose call goes on all the
    /// same is left to run out, so that no other engine executes the call again meanwhile. So is
    /// that of a run an operation is at work on which does not end within a few seconds, because
    /// the store does not answer or because nobody polls it: a `start` like that may have created
    /// its run. And so are the leases that the store does not take back: one second for the first
    /// of them is all that `shutdown` waits.
    pub async fn shutdown(&self) {
        self.inner.closed.cancel();
        for task in lock(&self.inner.tasks).drain(..) {
            task.abort();
        }
        // The calls in flight were told to stop just now.
        let deadline = calls::deadline();
        // The starts and activations in progress give their runs up, or have listed them as
        // active. One that waits for a store that does not answer is dropped where it is, and one
        // that nobody polls (the caller has it, and awaits this instead) is not waited for: it
        // sees the engine closed if it is ever polled again.
        let opening = || self.inner.opening.write();
        if tokio::time::timeout_at(deadline, opening()).await.is_err() {
            self.inner.abandoned.cancel();
            let grace = Duration::from_millis(driver::STOP_GRACE_MS);
            let _ = tokio::time::timeout(grace, opening()).await;
        }
        let runs: Vec<Arc<ActiveRun>> = lock(&self.inner.runs).values().cloned().collect();
        let mut leased = Vec::new();
        let grace = Duration::from_millis(driver::STOP_GRACE_MS);
        let settled = deadline.max(tokio::time::Instant::now() + grace);
        for run in runs {
            // Under the run's lock: a lease renewal or commit that was in the middle of a poll
            // when its task was aborted finishes first, and none follows (`closed`).
            let Ok(mut cell) = tokio::time::timeout_at(settled, run.cell.lock()).await else {
                // Whoever has it waits for the store, or is not polled either: no step of the
                // run follows, and its lease is left to run out.
                run.cancel.cancel();
                self.inner.forget(&run);
                continue;
            };
            if cell.alive {
                self.inner.evict(&run, &mut cell);
                leased.push(run.id.clone());
            }
        }
        // The runs that wait to be recovered are not active, and their leases are still held.
        leased.extend(lock(&self.inner.retrying).drain().map(|(run, _)| run));
        for run in leased {
            // A store that does not answer for one run is not asked for the others.
            if !self.inner.release_stopped(&run, deadline).await {
                break;
            }
        }
    }
}

/// The error of an operation that would change a run after [`Engine::shutdown`] (or while the
/// engine is dropped): it must not take or extend a lease.
fn shut_down() -> ErrorObject {
    errors::internal("the engine has shut down")
}

/// The run as resolved here, as the member `run_info` of a decide request describes it
/// (section 6.1, revision 1.4): the resolved tools in the order of `config.tools`, the chat
/// features of each model role (those every binding of the role declares), `verify`, `grants`
/// (`[]` when absent) and the controller's options. Nothing else of the configuration: no
/// credential, no worker `env`, no model binding's `options`.
fn build_run_info(config: &reins_protocol::config::RunConfig, ext: &RunExtensions) -> WireRunInfo {
    let tools = config
        .tools
        .iter()
        .flatten()
        .filter_map(|name| ext.tools.get(name.as_str()))
        .map(|registered| registered.spec.clone())
        .collect();
    let models = config
        .models
        .iter()
        .flatten()
        .map(|(role, _)| RoleFeatures {
            role: role.clone(),
            features: ext.role_features(config, role.as_str()).to_features(),
        })
        .collect();
    WireRunInfo {
        tools,
        models,
        verify: config.verify.clone(),
        grants: config.grants.clone().unwrap_or_default(),
        options: config.controller.options.clone(),
    }
}

/// The error of a `run_info` over `controllers.run_info_bytes` (section 6.1, revision 1.4).
fn run_info_too_large(limit: u64, size: u64) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!(
            "the run information of the run exceeds {} ({size} bytes, at most {limit})",
            EngineBuilder::RUN_INFO_BOUND
        ),
    )
    .with_data("stage", "config")
    .with_data("path", "/config/tools")
    .with_data("reason", "too_large")
    .with_data("limit", limit)
    .with_data("bound", EngineBuilder::RUN_INFO_BOUND)
    .with_data("size", size)
}

/// `run_info` for a run that negotiated it, measured against the bound: `Ok(None)` when the
/// capability is not negotiated, `Err` with [`run_info_too_large`] when it is over the bound.
fn negotiated_run_info(
    capabilities: CapabilitySet,
    info: &Arc<WireRunInfo>,
    limit: u64,
) -> std::result::Result<Option<Arc<WireRunInfo>>, ErrorObject> {
    if !capabilities.contains(Capability::RunInfo) {
        return Ok(None);
    }
    let size = serde_json::to_vec(info.as_ref())
        .map_err(|error| errors::internal(format!("run_info does not serialize: {error}")))?
        .len() as u64;
    if size > limit {
        return Err(run_info_too_large(limit, size));
    }
    Ok(Some(info.clone()))
}

/// The error of `start` for a controller factory that refused `config.controller.options`:
/// `validation_failed` (stage `config`) with the factory's message, the factory's whole error as
/// `data.cause`, and, when the factory's error has a JSON pointer in `data.path` (into the
/// options it was given), that pointer relative to the params of `start`
/// (`/config/controller/options/max_repairs` for `/max_repairs`), so that a host can point at the
/// member.
fn refused_options(controller: &Name, error: ErrorObject) -> ErrorObject {
    let path = error
        .data_member("path")
        .and_then(Value::as_str)
        .filter(|path| path.is_empty() || path.starts_with('/'))
        .map(|path| format!("/config/controller/options{path}"));
    let mut refused = errors::validation_failed(
        "config",
        format!(
            "the controller {controller} cannot be constructed from its options: {}",
            error.message
        ),
    );
    if let Some(path) = path {
        refused = refused.with_data("path", path);
    }
    match serde_json::to_value(&error) {
        Ok(cause) => refused.with_data("cause", cause),
        Err(_) => refused,
    }
}

/// How often `signal` and `resolve` start over when another engine changed the run between
/// reading it and committing (the compare-and-swap failed, so nothing was recorded), or owned
/// it a moment ago.
const CHANGED_RETRIES: usize = 3;

/// An `isolation_unavailable` from opening the default workspace of a `start`, with
/// `data.reason` `workspace` when the provider did not give a reason (sections 4.3 and 8.3,
/// revision 1.4).
fn workspace_unavailable_reason(mut error: ErrorObject) -> ErrorObject {
    if error.data_member("reason").is_none() {
        error = error.with_data("reason", crate::tool::IsolationReason::Workspace.as_str());
    }
    error
}

fn owned_elsewhere(error: &Error) -> bool {
    error.code() == &ErrorCode::Conflict
        && error.data_member("reason") == Some(&Value::from("run_owned"))
}

/// Whether the activation of a child failed for a reason that may pass: a later one is tried.
pub(crate) fn passing(error: &Error) -> bool {
    error.object().is_retryable() || owned_elsewhere(error)
}

/// A stored event as the protocol type. Every event the engine stores is a valid event; one that
/// does not decode (a store written by a newer implementation) is passed on as an unknown event
/// with its `type`, `run` and `seq`.
fn any_event(event: Value) -> AnyEvent {
    match serde_json::from_value::<AnyEvent>(event.clone()) {
        Ok(decoded) => decoded,
        Err(_) => {
            let skeleton = serde_json::json!({"type": "x_undecodable", "run": event["run"], "seq": event["seq"]});
            serde_json::from_value(skeleton)
                .expect("an unknown event with type, run and seq decodes")
        }
    }
}

/// Encode a chunk of an artifact (section 8.11).
///
/// `content` is always exactly the bytes from `offset` to `next`. Text kinds (`diff`, `log`,
/// `json`, `text`) are returned as `utf8` when those bytes are valid UTF-8; the chunk is then
/// shortened to the preceding character boundary, and holds at least one whole character when
/// `limit` is greater than 0. A text artifact whose stored bytes are not valid UTF-8 (a log of a
/// command that printed Latin-1, say) is returned as `base64` for the chunks that hold such bytes,
/// so a host that joins the chunks gets the stored bytes, of the descriptor's size and digest.
pub(crate) fn chunk(artifact: &ArtifactRecord, offset: u64, limit: u64) -> Result<ArtifactResult> {
    let bytes = &artifact.content;
    let size = bytes.len() as u64;
    if offset > size {
        return Err(ErrorObject::invalid_message(
            "offset is beyond the end of the artifact",
            Some("/params/offset"),
        )
        .into());
    }
    let start = offset as usize;
    let limited = (offset.saturating_add(limit)).min(size) as usize;
    let text = !matches!(artifact.descriptor.kind, ArtifactKind::Binary);
    let utf8 = if text {
        // Do not split a UTF-8 sequence; return at least one whole character when possible. A
        // character takes at most 4 bytes, so the chunk never grows past that to find one.
        let boundary = |index: usize| index >= bytes.len() || (bytes[index] & 0xC0) != 0x80;
        let mut end = limited;
        while end > start && !boundary(end) {
            end -= 1;
        }
        if end == start && limit > 0 && start < bytes.len() {
            end = start + 1;
            while end < bytes.len() && end < start + 4 && !boundary(end) {
                end += 1;
            }
        }
        std::str::from_utf8(&bytes[start..end])
            .ok()
            .map(|content| (content.to_owned(), end))
    } else {
        None
    };
    let (encoding, content, end) = match utf8 {
        Some((content, end)) => (ArtifactEncoding::Utf8, content, end),
        None => (
            ArtifactEncoding::Base64,
            base64(&bytes[start..limited]),
            limited,
        ),
    };
    Ok(ArtifactResult {
        artifact: artifact.descriptor.clone(),
        offset,
        next: end as u64,
        eof: end as u64 == size,
        encoding,
        content,
    })
}

/// RFC 4648 base64 with padding.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let b = [
            group[0],
            *group.get(1).unwrap_or(&0),
            *group.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= group.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Inner {
    pub(crate) fn spawn(self: &Arc<Self>, future: impl Future<Output = ()> + Send + 'static) {
        // Under the lock that `shutdown` drains the tasks under: a task is either aborted there
        // or never started.
        let mut tasks = lock(&self.tasks);
        if self.closed.is_cancelled() {
            return;
        }
        tasks.retain(|task| !task.is_finished());
        tasks.push(tokio::spawn(future));
    }

    /// The wire form of a message, to the tap. A tap that panics changes nothing.
    pub(crate) fn tap(&self, kind: MessageKind, message: &Value) {
        if let Some(tap) = &self.tap {
            contained(|| tap.message(kind, message));
        }
    }

    pub(crate) fn hub(&self, run: &RunId) -> Arc<Hub> {
        lock(&self.hubs)
            .entry(run.clone())
            .or_insert_with(|| Arc::new(Hub::new(0)))
            .clone()
    }

    fn existing_hub(&self, run: &RunId) -> Option<Arc<Hub>> {
        lock(&self.hubs).get(run).cloned()
    }

    /// Forget the hub of a run that is not active here and that nobody (but `leaving`)
    /// subscribes to.
    fn prune_hub(&self, run: &RunId, leaving: Option<&Arc<Queue>>) {
        if self.active(run).is_some() {
            return;
        }
        let mut hubs = lock(&self.hubs);
        if hubs.get(run).is_some_and(|hub| hub.idle(leaving)) {
            hubs.remove(run);
        }
    }

    fn active(&self, run: &RunId) -> Option<Arc<ActiveRun>> {
        lock(&self.runs).get(run).cloned()
    }

    /// Wait until this engine reports a change of the run, or the next look at the store (for
    /// changes another engine made; `poll` grows while nothing changes), or the deadline.
    async fn wait_for_change(&self, run: &RunId, deadline: tokio::time::Instant, poll: &mut u64) {
        let until = (tokio::time::Instant::now() + Duration::from_millis(*poll)).min(deadline);
        match self.existing_hub(run) {
            Some(hub) => {
                let mut watch = hub.watch();
                tokio::select! {
                    _ = watch.changed() => *poll = POLL_MS,
                    _ = tokio::time::sleep_until(until) => *poll = (*poll * 2).min(POLL_MAX_MS),
                }
            }
            None => {
                tokio::time::sleep_until(until).await;
                *poll = (*poll * 2).min(POLL_MAX_MS);
            }
        }
    }

    /// Whether the cache of an active run is still current. Another engine over the same store
    /// may have changed the run since this engine last committed: it recovered a waiting run
    /// (whose lease is released) to serve a `resolve`, or it cancelled the stored run. The stale
    /// copy is then evicted, which also stops whatever this engine still had in flight for the
    /// run, and the head of the stored run is returned. Reads only the head of the run.
    async fn cache_current(
        &self,
        active: &Arc<ActiveRun>,
        cell: &mut Cell,
    ) -> Result<(), Option<RunHead>> {
        if !cell.alive {
            return Err(None);
        }
        match self.store.head(&active.id).await {
            Ok(Some(head)) if head.version != cell.version => {
                self.evict(active, cell);
                Err(Some(head))
            }
            // Current, or the store cannot tell: the cache is what this engine knows.
            _ => Ok(()),
        }
    }

    /// The current record of a run: from the cache when active and current, else from the store.
    pub(crate) async fn record(&self, run: &RunId) -> Result<RunRecord> {
        if let Some(active) = self.active(run) {
            let mut cell = active.cell.lock().await;
            if self.cache_current(&active, &mut cell).await.is_ok() {
                return Ok(cell.record.clone());
            }
        }
        let stored = self
            .store
            .load(run)
            .await
            .map_err(|error| error.to_error(run))?
            .ok_or_else(|| Error::from(errors::not_found("run", "run", run.as_str())))?;
        serde_json::from_value(stored.record).map_err(|error| {
            errors::internal(format!(
                "the stored record of {run} does not decode: {error}"
            ))
            .into()
        })
    }

    /// The status of a run, from the cache when active and current, else from the head of the
    /// stored run (the record is not read). `not_found` for an unknown run; a store that cannot
    /// be read is reported as such (`internal`, retryable), never as a missing run.
    async fn status(&self, run: &RunId) -> Result<RunStatus> {
        if let Some(active) = self.active(run) {
            let mut cell = active.cell.lock().await;
            match self.cache_current(&active, &mut cell).await {
                Ok(()) => return Ok(cell.record.status),
                Err(Some(RunHead {
                    status: Some(status),
                    ..
                })) => return Ok(status),
                Err(_) => {}
            }
        }
        let head = self
            .store
            .head(run)
            .await
            .map_err(|error| error.to_error(run))?;
        let head =
            head.ok_or_else(|| Error::from(errors::not_found("run", "run", run.as_str())))?;
        head.status.ok_or_else(|| {
            errors::internal(format!("the stored record of {run} has no status")).into()
        })
    }

    /// Report committed events: tap, observers, hub.
    fn published(&self, run: &RunId, events: &[Value]) {
        let active = self.active(run);
        // The run's own observers (revision 1.4) see its events only while it is active here.
        let own = active
            .as_ref()
            .map(|active| active.ext.observers.as_slice())
            .unwrap_or_default();
        for event in events {
            self.observe(own, event);
        }
        // A run that is not active here (a cancel of a stored run) only wakes existing readers.
        let hub = if active.is_some() {
            Some(self.hub(run))
        } else {
            self.existing_hub(run)
        };
        let Some(hub) = hub else { return };
        if let Some(seq) = events.last().and_then(|event| event["seq"].as_u64()) {
            hub.durable(seq);
        } else {
            hub.poke();
        }
    }

    /// An event to the tap and, redacted, to the engine's observers and to `own`, the observers
    /// of the event's run from the resolver ([`Extensions::observers`]). An observer that
    /// panics changes nothing: the event is durable whatever it does.
    pub(crate) fn observe(&self, own: &[(Name, Arc<dyn Observer>)], event: &Value) {
        self.tap(MessageKind::Event, event);
        if !self.observers.is_empty() || !own.is_empty() {
            if let Ok(typed) = serde_json::from_value::<Event>(redact(event)) {
                for observer in &self.observers {
                    contained(|| observer.observe(&typed));
                }
                for (_, observer) in own {
                    contained(|| observer.observe(&typed));
                }
            }
        }
    }

    /// Record one input: reduce, commit atomically, update the cache. A store failure evicts the
    /// run from this engine (nothing further executes here) and is returned; when the store was
    /// unavailable the engine tries to recover the run in the background.
    pub(crate) async fn apply(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        cell: &mut Cell,
        input: Input,
    ) -> Result<(), ErrorObject> {
        if !cell.alive {
            return Err(errors::internal(
                "the run is no longer active in this engine",
            ));
        }
        let now = self.clock.now_ms();
        // Read after the clock: a commit at a time later than the drop of the engine would hold
        // the lease of a run its host considers abandoned for another lease period.
        // A `cancel` that has begun is committed: it gives the lease up, and `shutdown` waits for
        // it.
        if self.closed.is_cancelled() && !matches!(input, Input::Cancel { .. }) {
            self.evict(active, cell);
            self.release_stopped(&active.id, calls::deadline()).await;
            return Err(shut_down());
        }
        let mut base = cell.record.clone();
        if base.status == RunStatus::Running {
            if let Some(mark) = cell.mark_ms {
                base.usage.elapsed_ms += now.saturating_sub(mark);
            }
        }
        // Children were admitted, or a join waits: the supervisor looks at once (revision 1.4).
        let supervise = matches!(
            input,
            Input::Spawned { .. } | Input::ChildEnded { .. } | Input::Admitted { .. }
        );
        let reduced = reducer::reduce(&base, input, now)?;
        let supervise = supervise
            || (matches!(reduced.record.phase, Phase::Join { .. })
                && !matches!(cell.record.phase, Phase::Join { .. }));
        let running = reduced.record.status == RunStatus::Running;
        let lease = if running {
            LeaseChange::Hold {
                until_ms: now + self.lease_ms,
            }
        } else {
            LeaseChange::Release
        };
        let commit = Commit {
            run: active.id.clone(),
            owner: self.owner.clone(),
            expected_version: cell.version,
            now_ms: now,
            record: serde_json::to_value(&reduced.record)
                .map_err(|error| errors::internal(error.to_string()))?,
            events: reduced.events.clone(),
            effects: reduced.effects,
            artifacts: reduced.artifacts,
            lease,
            force: false,
        };
        match self.commit_retrying(commit).await {
            Ok(version) => {
                cell.version = version;
                cell.mark_ms = running.then_some(now);
                cell.record = reduced.record;
                self.published(&active.id, &reduced.events);
                active.wake.notify_one();
                if cell.record.status.is_final() {
                    active.cancel.cancel();
                    self.forget(active);
                    self.run_ended(&cell.record);
                } else if supervise {
                    active.children_changed.notify_one();
                }
                Ok(())
            }
            Err(error) => {
                if matches!(error, StoreError::Unavailable(_)) {
                    self.recover_later(active, cell);
                } else {
                    self.evict(active, cell);
                }
                Err(error.to_error(&active.id))
            }
        }
    }

    /// Commit, and when the store is unavailable, try again a few times after short pauses.
    /// Whether a failed attempt took effect is unknown, so the run is read before each new
    /// attempt: unchanged means it did not, the very record of the commit one version later means
    /// it did, anything else means another engine changed the run.
    async fn commit_retrying(&self, commit: Commit) -> Result<u64, StoreError> {
        let mut error = match self.store.commit(commit.clone()).await {
            Ok(version) => return Ok(version),
            Err(error) => error,
        };
        for pause in UNAVAILABLE_BACKOFF_MS {
            if !matches!(error, StoreError::Unavailable(_)) || self.closed.is_cancelled() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(pause)).await;
            match self.store.load(&commit.run).await {
                Ok(Some(stored)) if stored.version == commit.expected_version => {}
                Ok(Some(stored))
                    if stored.version == commit.expected_version + 1
                        && stored.record == commit.record =>
                {
                    return Ok(stored.version);
                }
                Ok(Some(stored)) => {
                    return Err(StoreError::VersionMismatch {
                        expected: commit.expected_version,
                        actual: stored.version,
                    })
                }
                Ok(None) => return Err(StoreError::NotFound(commit.run.clone())),
                Err(next) => {
                    error = next;
                    continue;
                }
            }
            match self.store.commit(commit.clone()).await {
                Ok(version) => return Ok(version),
                Err(next) => error = next,
            }
        }
        Err(error)
    }

    /// Give a run up here because the store stayed unavailable. This engine still holds its lease:
    /// recover it from the store in the background as soon as the store answers, with pauses that
    /// grow from [`RECOVER_FIRST_MS`] to [`RECOVER_MAX_MS`]. Stops when the run is active here
    /// again, has ended, belongs to another engine, cannot be recovered for another reason, or
    /// the engine is shut down or dropped: `shutdown` gives up the leases of the runs it finds in
    /// `retrying`.
    fn recover_later(self: &Arc<Self>, active: &Arc<ActiveRun>, cell: &mut Cell) {
        {
            // One step for everybody else: the run is active, or it is to be recovered.
            let mut retrying = lock(&self.retrying);
            self.evict(active, cell);
            if retrying.insert(active.id.clone(), true).is_some() {
                return;
            }
        }
        let inner = self.clone();
        let run = active.id.clone();
        self.spawn(async move {
            while inner.is_given_up(&run) {
                let mut pause = RECOVER_FIRST_MS;
                loop {
                    tokio::time::sleep(Duration::from_millis(pause)).await;
                    pause = (pause * 2).min(RECOVER_MAX_MS);
                    if inner.closed.is_cancelled() || inner.active(&run).is_some() {
                        break;
                    }
                    match inner.active_or_recover(&run).await {
                        Err(error) if error.object().is_retryable() => continue,
                        _ => break,
                    }
                }
            }
        });
    }

    /// Whether `run` was given up since the task that recovers it last asked: a recovered run may
    /// be given up again before that task goes on. Otherwise the task is done with the run, whose
    /// lease is left to `shutdown` when the engine shuts down.
    fn is_given_up(&self, run: &RunId) -> bool {
        let mut retrying = lock(&self.retrying);
        let given_up = retrying.get_mut(run).is_some_and(std::mem::take);
        if !given_up && !self.closed.is_cancelled() {
            retrying.remove(run);
        }
        given_up
    }

    /// Give up the lease of a run that this engine stopped executing because it shuts down, once
    /// the run's calls have ended: whoever recovers the run asks the tools about them. The lease
    /// of a run whose call has not ended at `deadline` is left to run out, and so is one that the
    /// store does not take back within a second: the answer is false then.
    async fn release_stopped(&self, run: &RunId, deadline: tokio::time::Instant) -> bool {
        if !self.calls.ended_by(run, deadline).await {
            return true;
        }
        let grace = Duration::from_millis(driver::STOP_GRACE_MS);
        let release = self.store.release(run, &self.owner);
        tokio::time::timeout(grace, release).await.is_ok()
    }

    /// Stop executing a run here (after a store failure or a concurrent change).
    pub(crate) fn evict(&self, active: &Arc<ActiveRun>, cell: &mut Cell) {
        cell.alive = false;
        active.cancel.cancel();
        active.wake.notify_one();
        self.forget(active);
        if let Some(hub) = self.existing_hub(&active.id) {
            hub.poke();
        }
    }

    /// The run is no longer active here: drop it from the table, tell the resolver, and forget
    /// its hub unless somebody subscribes to it.
    fn forget(&self, active: &Arc<ActiveRun>) {
        {
            let mut runs = lock(&self.runs);
            if runs
                .get(&active.id)
                .is_some_and(|current| Arc::ptr_eq(current, active))
            {
                runs.remove(&active.id);
            }
        }
        self.release_extensions(active);
        self.prune_hub(&active.id, None);
    }

    /// Call [`Extensions::close`] once for this activation of the run, on a task of its own.
    fn release_extensions(&self, active: &Arc<ActiveRun>) {
        if active.released.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (extensions, run) = (self.extensions.clone(), active.id.clone());
            runtime.spawn(async move { extensions.close(&run).await });
        }
    }

    /// Start the driver of a run unless it is running.
    pub(crate) fn ensure_driver(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        if active
            .driving
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let inner = self.clone();
            let active = active.clone();
            self.spawn(async move { inner.drive(active).await });
        }
    }

    async fn drive(self: Arc<Self>, active: Arc<ActiveRun>) {
        loop {
            match CatchUnwind::new(self.step(&active)).await {
                Ok(driver::Flow::Continue) => {}
                Ok(driver::Flow::Stop) => return,
                Err(message) => {
                    self.step_panicked(&active, message).await;
                    return;
                }
            }
        }
    }

    /// A step panicked outside the extensions, which run on tasks of their own: in a workspace,
    /// the store, or the engine itself. The driver is gone, so the run must not stay `running`
    /// with its lease renewed: it fails with `internal`, and when even that cannot be recorded it
    /// is given up here, so that another engine can recover it once the lease runs out.
    async fn step_panicked(self: &Arc<Self>, active: &Arc<ActiveRun>, message: String) {
        let mut cell = active.cell.lock().await;
        self.stop_driving(active);
        if !cell.alive || cell.record.status.is_final() {
            return;
        }
        let error = errors::internal(format!(
            "the engine failed while executing the run: {message}"
        ));
        // The facts read the workspace, which may be what panicked.
        let facts = {
            let (inner, run, record) = (self.clone(), active.clone(), cell.record.clone());
            driver::isolated(
                async move { inner.facts(&run, &record, None).await },
                |_| Facts::default(),
            )
            .await
        };
        let outcome =
            CatchUnwind::new(self.apply(active, &mut cell, Input::Failed { error, facts })).await;
        if outcome.is_err() {
            self.evict(active, &mut cell);
        }
    }

    /// Release the driver flag; called by the driver with the run's lock held.
    pub(crate) fn stop_driving(&self, active: &ActiveRun) {
        active.driving.store(false, Ordering::SeqCst);
    }

    /// The timer of an active run: expires requests on the engine's clock, renews the lease and
    /// watches the store for changes made by other engines. If it panics (a store or a clock that
    /// panics), the run is given up here: without the timer the lease is not renewed.
    fn spawn_timer(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let inner = self.clone();
        let active = active.clone();
        self.spawn(async move {
            if CatchUnwind::new(inner.timer(&active)).await.is_err() {
                let mut cell = active.cell.lock().await;
                inner.evict(&active, &mut cell);
            }
        });
    }

    async fn timer(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let mut renewed = self.clock.now_ms();
        loop {
            let (alive, running, supervising, next_expiry) = {
                let cell = active.cell.lock().await;
                let next = cell
                    .record
                    .requests
                    .iter()
                    .filter(|request| request.state == RequestState::Pending)
                    .filter_map(|request| request.expires_at_ms)
                    .min();
                (
                    cell.alive && !cell.record.status.is_final(),
                    cell.record.status == RunStatus::Running,
                    children::supervising(&cell.record),
                    next,
                )
            };
            if !alive {
                return;
            }
            let renew_at = running.then(|| renewed + self.lease_ms / 3);
            let wake_at = match (next_expiry, renew_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let clock = async {
                match wake_at {
                    Some(at) => self.clock.sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            // A run that waits for the host is not watched, but its children are supervised
            // (revision 1.4): they keep running and ending, and waiting children are admitted.
            let watch = async {
                if running || supervising {
                    tokio::time::sleep(Duration::from_millis(self.watch_ms)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = clock => {}
                _ = active.wake.notified() => continue,
                _ = active.children_changed.notified() => {
                    self.supervise(active).await;
                    continue;
                }
                _ = watch => {
                    if running {
                        self.watch(active).await;
                        self.watch_parent(active).await;
                    }
                    self.supervise(active).await;
                    continue;
                }
            }
            let now = self.clock.now_ms();
            if renew_at.is_some_and(|at| now >= at) {
                renewed = now;
                let mut cell = active.cell.lock().await;
                if !cell.alive || self.closed.is_cancelled() {
                    return;
                }
                // The commit that held the lock may have ended the run, or made it wait for the
                // host: it gave the lease up, and a run nobody executes holds none.
                if cell.record.status != RunStatus::Running {
                    continue;
                }
                // A store that does not answer is asked again at the next renewal.
                let _ = self.renew(active, &mut cell, now).await;
                if !cell.alive {
                    return;
                }
            }
            self.expire_due(active).await;
        }
    }

    /// Renew the lease of a running run, under the run's lock, so that the version cannot move
    /// here meanwhile. When another engine has the lease, or committed a version this engine did
    /// not (a cancel of the stored run), the run is evicted, which closes the calls in flight.
    async fn renew(
        &self,
        active: &Arc<ActiveRun>,
        cell: &mut Cell,
        now: u64,
    ) -> Result<(), StoreError> {
        let until = now + self.lease_ms;
        match self
            .store
            .acquire(&active.id, &self.owner, now, until)
            .await
        {
            Ok(version) if version == cell.version => Ok(()),
            Ok(actual) => {
                self.evict(active, cell);
                let _ = self.store.release(&active.id, &self.owner).await;
                Err(StoreError::VersionMismatch {
                    expected: cell.version,
                    actual,
                })
            }
            Err(error) => {
                if matches!(error, StoreError::Owned) {
                    self.evict(active, cell);
                }
                Err(error)
            }
        }
    }

    /// Confirm that this engine still executes `active`, and renew its lease, right before a call
    /// changes something that a later owner of the run would make as well. The timer renews the
    /// lease long before it runs out, but not while the process is stopped.
    pub(crate) async fn confirm(&self, active: &Arc<ActiveRun>) -> Result<(), ErrorObject> {
        let mut cell = active.cell.lock().await;
        if !cell.alive || cell.record.status != RunStatus::Running || self.closed.is_cancelled() {
            return Err(errors::internal(
                "the run is no longer active in this engine",
            ));
        }
        self.renew(active, &mut cell, self.clock.now_ms())
            .await
            .map_err(|error| error.to_error(&active.id))
    }

    /// One look at the store for a running run: when another engine changed it (a `cancel` it
    /// accepted) or took its lease over, stop executing it here, which closes the calls in flight.
    async fn watch(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let mut cell = active.cell.lock().await;
        if !cell.alive || self.closed.is_cancelled() {
            return;
        }
        if let Ok(Some(head)) = self.store.head(&active.id).await {
            let now = self.clock.now_ms();
            let taken = head
                .lease
                .as_ref()
                .is_some_and(|lease| lease.owner != self.owner && lease.expires_at_ms > now);
            if head.version != cell.version || taken {
                self.evict(active, &mut cell);
            }
        }
    }

    /// Expire every pending request whose deadline has passed.
    pub(crate) async fn expire_due(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let mut cell = active.cell.lock().await;
        let now = self.clock.now_ms();
        let due: Vec<RequestId> = cell
            .record
            .requests
            .iter()
            .filter(|request| {
                request.state == RequestState::Pending
                    && request.expires_at_ms.is_some_and(|at| at <= now)
            })
            .map(|request| request.id().clone())
            .collect();
        let mut changed = false;
        for request in due {
            if cell.record.status.is_final() || !cell.alive {
                break;
            }
            if self
                .apply(active, &mut cell, Input::Expired { request })
                .await
                .is_err()
            {
                return;
            }
            changed = true;
        }
        drop(cell);
        if changed {
            self.ensure_driver(active);
        }
    }

    /// Facts about the workspace `workspace` (or the default one) of a run, for ending it or for
    /// a `finish`. Diffs are stored as artifacts with the commit that uses them.
    pub(crate) async fn facts(
        &self,
        active: &ActiveRun,
        record: &RunRecord,
        workspace: Option<&WorkspaceId>,
    ) -> Facts {
        let id = workspace.or(record.workspace.as_ref());
        let Some(id) = id else {
            return Facts::default();
        };
        let found = active.workspace(id).zip(record.workspace_record(id));
        // A discarded workspace is one the run does not have (section 10.10, revision 1.4).
        let found = found.filter(|(handle, stored)| {
            !stored.discarded
                && !crate::workspace::DiscardedWorkspace::is_discarded(handle.as_ref())
        });
        let Some((handle, stored)) = found else {
            return Facts {
                workspace: Some(id.clone()),
                unknown_workspace: true,
                ..Facts::default()
            };
        };
        workspace_facts(handle.as_ref(), stored, &self.results).await
    }

    /// Resolve the extensions of a run that becomes active here (see [`crate::extensions`]),
    /// after [`Extensions::open`] succeeded. At `start` every reference must resolve
    /// (`validation_failed`, stage `config`, otherwise); at recovery only the controller must,
    /// and whatever else is missing is missing for the run.
    async fn resolve_extensions(
        &self,
        info: RunInfo<'_>,
    ) -> Result<(Arc<dyn Controller>, RunExtensions), ErrorObject> {
        let strict = !info.recovering;
        let config = info.config;
        let missing = |what: String| errors::validation_failed("config", what);
        // The controller's name is checked first, so that the order of errors does not depend on
        // the kind of factory; a run-aware factory is called once the rest is resolved.
        let mut run_aware = None;
        let controller = match self.extensions.controller(info).await? {
            Some(controller) => Some(controller),
            None if config.controller.kind != ControllerKind::Builtin => {
                return Err(missing(format!(
                    "no controller of kind {} named {} is available to this engine",
                    config.controller.kind.as_str(),
                    info.controller
                )));
            }
            None => match self.controllers.get(info.controller.as_str()) {
                None => return Err(missing(format!("unknown controller {}", info.controller))),
                Some(Factory::Options(factory)) => {
                    let options = config.controller.options.as_ref();
                    let built = CatchUnwind::new(async { factory(options) })
                        .await
                        .unwrap_or_else(|message| Err(errors::internal(message)));
                    Some(built.map_err(|error| refused_options(info.controller, error))?)
                }
                Some(Factory::Run(factory)) => {
                    run_aware = Some(factory.clone());
                    None
                }
            },
        };
        let mut ext = RunExtensions::default();
        for name in config.tools.iter().flatten() {
            let registered = match self.extensions.tool(info, name).await {
                Some(tool) => {
                    if tool.spec().name != *name {
                        return Err(missing(format!(
                            "the resolver supplied the tool {} for {name}",
                            tool.spec().name
                        )));
                    }
                    Some(Arc::new(RegisteredTool::compile(tool)?))
                }
                None => self.tools.get(name.as_str()).cloned(),
            };
            match registered {
                Some(registered) => {
                    ext.tools.insert(name.as_str().to_owned(), registered);
                }
                None if strict => return Err(missing(format!("unknown tool {name}"))),
                None => {}
            }
        }
        for (role, binding) in config.models.iter().flatten() {
            for (provider, _) in reducer::model_targets(binding) {
                if ext.providers.contains_key(provider.as_str()) {
                    continue;
                }
                let found = match self.extensions.model_provider(info, &provider).await {
                    Some(found) => Some(found),
                    None => self.providers.get(provider.as_str()).cloned(),
                };
                match found {
                    Some(found) => {
                        ext.providers.insert(provider.as_str().to_owned(), found);
                    }
                    None if strict => {
                        return Err(missing(format!(
                            "unknown model provider {provider} (role {role})"
                        )))
                    }
                    None => {}
                }
            }
        }
        if let Some(ConfigPolicy::Host(policy)) = &config.policy {
            let found = match self.extensions.policy(info, &policy.name).await {
                Some(found) => Some(found),
                None => self.policies.get(policy.name.as_str()).cloned(),
            };
            match found {
                Some(found) => {
                    ext.policies.insert(policy.name.as_str().to_owned(), found);
                }
                None if strict => {
                    return Err(missing(format!("unknown host policy {}", policy.name)))
                }
                None => {}
            }
        }
        if let Some(ConfigPolicy::Worker(policy)) = &config.policy {
            let configured = config
                .workers
                .as_ref()
                .is_some_and(|workers| workers.contains_key(&policy.worker));
            if strict && !configured {
                return Err(errors::validation_failed_at(
                    "config",
                    "/config/policy/worker",
                    format!("there is no worker {} in workers", policy.worker),
                ));
            }
            // Served by a worker only: the engine's registrations are host policies.
            match self
                .extensions
                .worker_policy(info, &policy.worker, &policy.name)
                .await
            {
                Some(found) => {
                    ext.policies.insert(worker_policy_key(policy), found);
                }
                None if strict => {
                    return Err(errors::validation_failed_at(
                        "config",
                        "/config/policy/name",
                        format!(
                            "the worker {} serves no policy {}",
                            policy.worker, policy.name
                        ),
                    ))
                }
                None => {}
            }
        }
        if let Some(context) = &config.context {
            let name = context
                .builder
                .clone()
                .unwrap_or_else(|| crate::ids::name("default"));
            let found = match self.extensions.context_builder(info, &name).await {
                Some(found) => Some(found),
                None => self.builders.get(name.as_str()).cloned(),
            };
            match found {
                Some(found) => {
                    ext.builders.insert(name.as_str().to_owned(), found);
                }
                None if strict => return Err(missing(format!("unknown context builder {name}"))),
                None => {}
            }
        }
        ext.observers = match self.extensions.observers(info).await {
            Ok(observers) => observers,
            Err(error) if strict => {
                return Err(errors::validation_failed(
                    "config",
                    format!(
                        "the observers of the run cannot be resolved: {}",
                        error.message
                    ),
                )
                .with_cause(&error))
            }
            Err(_) => Vec::new(),
        };
        ext.info = Arc::new(build_run_info(config, &ext));
        let controller = match (controller, run_aware) {
            (Some(controller), _) => controller,
            (None, Some(factory)) => {
                let setup = ControllerSetup::new(
                    config.controller.options.as_ref(),
                    info,
                    &ext.info.tools,
                    &ext.info.models,
                );
                let built = CatchUnwind::new(async { factory(setup) })
                    .await
                    .unwrap_or_else(|message| Err(errors::internal(message)));
                built.map_err(|error| refused_options(info.controller, error))?
            }
            (None, None) => {
                return Err(errors::internal(format!(
                    "the controller {} was not resolved",
                    info.controller
                )))
            }
        };
        Ok((controller, ext))
    }

    /// Give the resolver back a run whose activation failed after [`Extensions::open`].
    fn close_failed(&self, run: &RunId) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (extensions, run) = (self.extensions.clone(), run.clone());
            runtime.spawn(async move { extensions.close(&run).await });
        }
    }

    async fn start(
        self: &Arc<Self>,
        params: StartParams,
        marks: Vec<ArtifactRecord>,
    ) -> Result<RunSnapshot> {
        if self.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        let stop = self.closed.child();
        let (inner, stopped) = (self.clone(), stop.clone());
        let made = async move {
            let started = CatchUnwind::new(inner.start_unless(params, marks, &stopped));
            unless(&inner.abandoned, started)
                .await?
                .unwrap_or_else(|message| Err(start_panicked(&message)))
        };
        Activating {
            made: Some(Box::pin(made)),
            stop,
        }
        .await
    }

    /// [`start`](Self::start), which opens nothing more and creates no run once `stop` is set.
    async fn start_unless(
        self: &Arc<Self>,
        params: StartParams,
        marks: Vec<ArtifactRecord>,
        stop: &CancelToken,
    ) -> Result<RunSnapshot> {
        let StartParams { task, config, run } = params;
        // Free-form values nest at most 100 levels where they enter (section 12, rule 8).
        if let Some(error) = bounds::start_too_deep(&task, &config) {
            return Err(error.into());
        }
        let controller_name = task
            .controller
            .clone()
            .unwrap_or_else(|| config.controller.name.clone());
        // The run ID: the host's, or one the engine draws. A drawn ID that exists is drawn again
        // (section 8.3: `run_exists` is for an ID the host chose). The turn is held until the run
        // is active: another `start` with the same ID waits, then finds the run.
        let chosen = run.is_none();
        let mut run = run.unwrap_or_else(|| self.ids.run());
        let mut turn = unless(stop, self.turns.take(&run)).await?;
        let mut draws = 1;
        while self
            .store
            .load(&run)
            .await
            .map_err(|error| error.to_error(&run))?
            .is_some()
        {
            if !chosen || draws >= RUN_ID_DRAWS {
                return Err(run_exists(&run).into());
            }
            run = self.ids.run();
            drop(turn);
            turn = unless(stop, self.turns.take(&run)).await?;
            draws += 1;
        }
        // `shutdown` waits for `opening` after it closes the engine: it finds the run listed as
        // active, or everything given back.
        let opening = self.opening.read().await;
        if self.closed.is_cancelled() {
            return Err(shut_down().into());
        }

        // The extensions: everything the configuration refers to must exist before the run is
        // created.
        let info = RunInfo {
            run: &run,
            task: &task,
            config: &config,
            controller: &controller_name,
            recovering: false,
            parent: None,
        };
        // An `open` that is dropped opened nothing.
        unless(stop, self.extensions.open(info))
            .await?
            .map_err(Error::from)?;
        let mut extensions = OpenExtensions {
            inner: self,
            run: &run,
            kept: false,
        };
        let resolved = unless(stop, self.resolve_extensions(info)).await?;
        let resolved = resolved.map_err(Error::from)?;
        let mut begun = Begun::Extensions;
        // Caught here: what is given back below is not given back by unwinding.
        let created = CatchUnwind::new(self.create(
            run.clone(),
            task,
            config,
            controller_name,
            resolved,
            marks,
            stop,
            &mut extensions,
            &mut begun,
        ))
        .await
        .unwrap_or_else(|message| Err(start_panicked(&message)));
        // A run that became active is given back to the resolver when it is given up (once per
        // `open`); one that did not is given back here.
        if created.is_err() {
            drop(extensions);
            if let Begun::Workspace(_claim) = &begun {
                self.release_failed(&run).await;
            }
        }
        drop(begun);
        drop(opening);
        drop(turn);
        created
    }

    /// Release the workspaces of a run whose creation failed after its workspace was opened: the
    /// run is in no store, so nothing would ever release them. Only while the run's claim is
    /// held, and only when the store says that the run does not exist: a creation whose outcome
    /// is unknown may have taken effect, and then the workspaces are those of a run.
    async fn release_failed(&self, run: &RunId) {
        if matches!(self.store.load(run).await, Ok(None)) {
            let _ = self.workspaces.release_run(run).await;
        }
    }

    /// The second half of `start`: open the default workspace, negotiate, create the run with
    /// its marks, unless `stop` is set before that. `begun` follows how far it came.
    #[allow(clippy::too_many_arguments)]
    async fn create(
        self: &Arc<Self>,
        run: RunId,
        task: reins_protocol::host::Task,
        config: reins_protocol::config::RunConfig,
        controller_name: Name,
        (controller, ext): (Arc<dyn Controller>, RunExtensions),
        marks: Vec<ArtifactRecord>,
        stop: &CancelToken,
        extensions: &mut OpenExtensions<'_>,
        begun: &mut Begun,
    ) -> Result<RunSnapshot> {
        // Negotiation: what the engine offers (`children` unless its settings turn child runs
        // off) intersected with what the controller uses; the base set always.
        let children = self.children.enabled;
        let offered = CapabilitySet::all()
            .iter()
            .filter(|capability| children || *capability != Capability::Children)
            .collect::<CapabilitySet>();
        let capabilities = offered
            .intersection(controller.capabilities())
            .intersection(CapabilitySet::all());
        let capabilities = CapabilitySet::base()
            .iter()
            .fold(capabilities, CapabilitySet::with);
        // `run_info` is measured before anything is opened or created (section 6.1).
        let run_info = negotiated_run_info(capabilities, &ext.info, self.run_info_limit)?;

        // The default workspace.
        let mut workspaces = HashMap::new();
        let workspace = match &task.workspace {
            None => None,
            Some(spec) => {
                // The turn keeps this engine from starting the run twice, the claim keeps other
                // processes from it. The store is asked again under the claim: what the provider
                // finds in the run's workspaces then belongs to no run. Taken only now, so that
                // extensions that are slow to open hold up no other process.
                let claim = unless(stop, self.workspaces.claim(&run)).await?;
                let claim = claim.map_err(Error::from)?;
                let head = self.store.head(&run).await;
                if head.map_err(|error| error.to_error(&run))?.is_some() {
                    return Err(run_exists(&run).into());
                }
                let id: WorkspaceId = crate::ids::scoped(crate::ids::ScopedKind::Workspace, 1);
                let request = OpenWorkspace::new(run.clone(), id.clone(), spec.clone());
                let opened = unless(stop, self.workspaces.open(request)).await?;
                let opened = opened.map_err(|error| match error.code {
                    // The kind of workspace is not available here (section 8.3): a provider that
                    // does not say why gets `data.reason` `workspace` (revision 1.4).
                    ErrorCode::IsolationUnavailable => {
                        Error::from(workspace_unavailable_reason(error))
                    }
                    // Nothing is wrong with the configuration: the same request may succeed later.
                    _ if error.is_retryable() => Error::from(error),
                    _ => Error::from(errors::validation_failed(
                        "config",
                        format!("the workspace cannot be opened: {}", error.message),
                    )),
                })?;
                *begun = Begun::Workspace(claim);
                let base_revision = unless(stop, opened.revision()).await?;
                let base_revision = base_revision.map_err(Error::from)?;
                workspaces.insert(id.clone(), opened);
                let mut record = WorkspaceRecord::new(id, base_revision);
                record.spec = Some(spec.clone());
                Some(record)
            }
        };

        let now = self.clock.now_ms();
        let reduced = reducer::start(
            NewRun {
                run: run.clone(),
                task,
                config,
                controller: controller_name,
                capabilities,
                workspace,
                parent: None,
            },
            now,
        );
        let commit = Commit {
            run: run.clone(),
            owner: self.owner.clone(),
            expected_version: 0,
            now_ms: now,
            record: serde_json::to_value(&reduced.record)
                .map_err(|error| errors::internal(error.to_string()))?,
            events: reduced.events.clone(),
            effects: Vec::new(),
            // The marks are created with the run: no run exists without them.
            artifacts: marks,
            lease: LeaseChange::Hold {
                until_ms: now + self.lease_ms,
            },
            force: false,
        };
        // From here on the run may be in the store, so nothing is given up half done any more.
        if stop.is_cancelled() {
            return Err(shut_down().into());
        }
        let version = self
            .store
            .create(commit)
            .await
            .map_err(|error| error.to_error(&run))?;
        let active = Arc::new(ActiveRun {
            id: run.clone(),
            cell: tokio::sync::Mutex::new(Cell {
                record: reduced.record,
                version,
                mark_ms: Some(now),
                alive: true,
            }),
            cancel: CancelToken::new(),
            controller,
            capabilities,
            ext,
            workspaces: Mutex::new(workspaces),
            driving: AtomicBool::new(false),
            wake: Notify::new(),
            released: AtomicBool::new(false),
            parent: None,
            children_changed: Notify::new(),
            run_info,
            run_info_refused: None,
            artifact_usage: RunUsage::new(),
        });
        lock(&self.runs).insert(run.clone(), active.clone());
        extensions.kept = true;
        *begun = Begun::Active;
        // A `shutdown` meanwhile waits for this `start`. The run stays in the store, its lease
        // given up, and the host is told.
        if self.closed.is_cancelled() {
            let mut cell = active.cell.lock().await;
            if cell.alive {
                self.evict(&active, &mut cell);
            }
            drop(cell);
            let _ = self.store.release(&run, &self.owner).await;
            return Err(errors::internal(format!(
                "the engine has shut down: the run {run} was created and is left to be resumed"
            ))
            .into());
        }
        self.published(&run, &reduced.events);
        self.spawn_timer(&active);
        self.ensure_driver(&active);
        Ok(RunSnapshot {
            run,
            status: RunStatus::Running,
            seq: 1,
        })
    }

    /// The active run, recovering it from the store when it is not active here (section 10.3).
    /// `Ok(None)` for a run in a final state, which is never made active, and for a child run
    /// that is not to be driven (revision 1.4): one that waits for admission, or one whose parent
    /// ended, which is cancelled instead.
    /// After `shutdown` it fails (`shut_down`) instead of taking the lease again.
    async fn active_or_recover(self: &Arc<Self>, run: &RunId) -> Result<Option<Arc<ActiveRun>>> {
        self.activate(run, Activation::Host).await
    }

    /// [`active_or_recover`](Self::active_or_recover), for a host operation or for the
    /// supervisor of a parent run (see [`Activation`]).
    pub(crate) async fn activate(
        self: &Arc<Self>,
        run: &RunId,
        activation: Activation,
    ) -> Result<Option<Arc<ActiveRun>>> {
        if self.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        if let Some(active) = self.active(run) {
            return Ok(Some(active));
        }
        let stop = self.closed.child();
        let (inner, run, stopped) = (self.clone(), run.clone(), stop.clone());
        let made = async move {
            let active = inner.make_active(&run, activation, &stopped);
            unless(&inner.abandoned, active).await?
        };
        Activating {
            made: Some(Box::pin(made)),
            stop,
        }
        .await
    }

    /// Take the turn and the lease of a stored run and make it active here, unless `stop` is set
    /// meanwhile.
    async fn make_active(
        self: &Arc<Self>,
        run: &RunId,
        activation: Activation,
        stop: &CancelToken,
    ) -> Result<Option<Arc<ActiveRun>>> {
        // A run that is still being started, or activated, is active when the turn comes.
        let _turn = unless(stop, self.turns.take(run)).await?;
        if let Some(active) = self.active(run) {
            return Ok(Some(active));
        }
        let _opening = self.opening.read().await;
        // `shutdown` waits for `opening` after it closes the engine: it finds the run listed as
        // active, or its lease given up again.
        if self.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        let head = self
            .store
            .head(run)
            .await
            .map_err(|error| error.to_error(run))?
            .ok_or_else(|| Error::from(errors::not_found("run", "run", run.as_str())))?;
        if head.status.is_some_and(RunStatus::is_final) {
            return Ok(None);
        }
        let mut lease = Lease {
            inner: self,
            run,
            renewed_ms: 0,
            version: None,
            stop,
        };
        lease.renew().await?;
        // Read under the lease: nobody else commits now (a `cancel` of the stored run aside).
        let recovered = CatchUnwind::new(self.recover(run, &mut lease, activation)).await;
        let recovered = recovered.unwrap_or_else(|message| {
            Err(errors::internal(format!("recovering the run {run} panicked: {message}")).into())
        });
        if !matches!(recovered, Ok(Some(_))) {
            self.release_stopped(run, calls::deadline()).await;
        }
        recovered
    }

    /// Make a stored run active here; this engine holds its lease.
    ///
    /// A child run is first checked against its parent (revision 1.4): a child whose parent
    /// ended, or is missing, is cancelled; a child its parent has not admitted is not made
    /// active. A child that was never driven is activated without `run.resumed`: its log has
    /// only `run.started`, and nothing happened that a host would have to be told about.
    async fn recover(
        self: &Arc<Self>,
        run: &RunId,
        lease: &mut Lease<'_>,
        activation: Activation,
    ) -> Result<Option<Arc<ActiveRun>>> {
        let now = lease.renewed_ms;
        let stored = self
            .store
            .load(run)
            .await
            .map_err(|error| error.to_error(run))?
            .ok_or_else(|| Error::from(errors::not_found("run", "run", run.as_str())))?;
        let record: RunRecord = serde_json::from_value(stored.record).map_err(|error| {
            Error::from(errors::internal(format!(
                "the stored record of {run} does not decode: {error}"
            )))
        })?;
        if record.status.is_final() {
            // The run ended between the first read and the lease (its owner ended it, or another
            // engine cancelled it): there is nothing to recover, and `run.resumed` must not
            // follow the run's final event.
            return Ok(None);
        }
        if let Some(link) = &record.parent {
            match self.parent_gate(run, &link.run).await? {
                Gate::Drive => {}
                Gate::Wait => return Ok(None),
                Gate::Ended => {
                    let reason = Some(children::parent_ended(&link.run));
                    lease.during(self.cancel_stored(run, reason)).await??;
                    return Ok(None);
                }
            }
        }
        let first = record.never_driven();
        let parent = record.parent.as_ref().map(|link| link.run.clone());
        let info = RunInfo {
            run,
            task: &record.task,
            config: &record.config,
            controller: &record.controller,
            recovering: true,
            parent: parent.as_ref(),
        };
        let refused = |error: ErrorObject| {
            let message = format!("the run cannot be recovered here: {}", error.message);
            Error::from(ErrorObject {
                retryable: error.retryable,
                ..errors::internal(message)
            })
        };
        lease.version = Some(stored.version);
        // An `open` that is dropped, because the engine shuts down or lost the run, opened nothing,
        // and neither did one that panicked. A panic is an error like any other here: it fails a
        // child, which would otherwise be opened again at every tick.
        let opened = CatchUnwind::new(async {
            let open = lease.during(self.extensions.open(info)).await?;
            open.map_err(refused)?;
            let extensions = OpenExtensions {
                inner: self,
                run,
                kept: false,
            };
            let resolved = lease.during(self.resolve_extensions(info)).await?;
            let (controller, ext) = resolved.map_err(refused)?;
            let mut workspaces = HashMap::new();
            // A discarded workspace is not reopened: actions that name it fail with
            // `not_found`, as for a workspace the run never had (section 10.10).
            for workspace in record.workspaces.iter().filter(|stored| !stored.discarded) {
                let open = self.workspaces.open(reopen(&record, workspace));
                let opened = lease.during(open).await?.map_err(Error::from)?;
                workspaces.insert(workspace.id.clone(), opened);
            }
            Ok::<_, Error>((controller, ext, workspaces, extensions))
        })
        .await
        .unwrap_or_else(|message| {
            Err(errors::internal(format!("opening the run {run} panicked: {message}")).into())
        });
        // Whoever has the run now decides about it. A lease that ran out while the run was
        // opened, because the process was stopped, shows in no commit when nothing is committed.
        if first || opened.is_err() {
            lease.confirm().await?;
        }
        let (controller, ext, workspaces, mut extensions) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                // A child the supervisor admitted and that cannot be opened here is failed:
                // otherwise no engine might ever drive it, and its parent would wait for it. One
                // that may open later, or that another engine had meanwhile, is left to a later
                // tick.
                if activation == Activation::Supervisor && !passing(&error) {
                    self.fail_stored(run, error.into_object()).await?;
                    return Ok(None);
                }
                return Err(error);
            }
        };
        let capabilities = record.capability_set();
        // Nothing can be refused at a recovery: a `run_info` over the bound fails the run at its
        // next decision (section 6.1).
        let (run_info, run_info_refused) =
            match negotiated_run_info(capabilities, &ext.info, self.run_info_limit) {
                Ok(run_info) => (run_info, None),
                Err(error) => (None, Some(error)),
            };
        let running = record.status == RunStatus::Running;
        let active = Arc::new(ActiveRun {
            id: run.clone(),
            cell: tokio::sync::Mutex::new(Cell {
                record,
                version: stored.version,
                mark_ms: running.then_some(now),
                alive: true,
            }),
            cancel: CancelToken::new(),
            controller,
            capabilities,
            ext,
            workspaces: Mutex::new(workspaces),
            driving: AtomicBool::new(false),
            wake: Notify::new(),
            released: AtomicBool::new(false),
            parent,
            children_changed: Notify::new(),
            run_info,
            run_info_refused,
            artifact_usage: RunUsage::new(),
        });
        {
            let mut cell = active.cell.lock().await;
            lock(&self.runs).insert(run.clone(), active.clone());
            extensions.kept = true;
            if first {
                // Nothing is committed: as `apply` does, a shutdown meanwhile gives the run up.
                if self.closed.is_cancelled() {
                    self.evict(&active, &mut cell);
                    return Err(shut_down().into());
                }
            } else {
                self.apply(&active, &mut cell, Input::Resumed)
                    .await
                    .map_err(Error::from)?;
            }
        }
        self.expire_due(&active).await;
        self.spawn_timer(&active);
        self.ensure_driver(&active);
        Ok(Some(active))
    }

    /// Whether a child run may be driven, from its parent's stored record (revision 1.4).
    async fn parent_gate(&self, run: &RunId, parent: &RunId) -> Result<Gate> {
        let Some(stored) = self
            .store
            .load(parent)
            .await
            .map_err(|error| error.to_error(parent))?
        else {
            return Ok(Gate::Ended);
        };
        let record: RunRecord = serde_json::from_value(stored.record).map_err(|error| {
            Error::from(errors::internal(format!(
                "the stored record of {parent} does not decode: {error}"
            )))
        })?;
        if record.status.is_final() {
            return Ok(Gate::Ended);
        }
        Ok(match record.child(run).map(|child| child.state) {
            Some(ChildState::Admitted | ChildState::Ended | ChildState::Joined) => Gate::Drive,
            // Planned, waiting for a slot, or (a record this engine did not write) not listed.
            _ => Gate::Wait,
        })
    }

    async fn snapshot(&self, run: &RunId) -> Result<RunSnapshot> {
        let record = self.record(run).await?;
        Ok(RunSnapshot {
            run: run.clone(),
            status: record.status,
            seq: record.seq,
        })
    }

    async fn resume(self: &Arc<Self>, run: &RunId) -> Result<RunSnapshot> {
        if self.active_or_recover(run).await?.is_none() {
            // A final parent whose children were not all cancelled (its engine stopped after
            // its final commit): cancel them now, as that engine would have (revision 1.4).
            let record = self.record(run).await?;
            if record.status.is_final() {
                self.cascade(&record).await;
            }
        }
        self.snapshot(run).await
    }

    async fn signal(self: &Arc<Self>, run: &RunId, input: Value) -> Result<SignalResult> {
        if let Some(error) = bounds::signal_too_deep(&input) {
            return Err(error.into());
        }
        let record = self.record(run).await?;
        if !record.capability_set().contains(Capability::Signal) {
            return Err(ErrorObject::unsupported_capability(
                Capability::Signal.name().as_str(),
                "signal",
            )
            .into());
        }
        if record.status.is_final() {
            return Err(errors::run_final(run.as_str(), record.status).into());
        }
        // A child run that waits for admission is not driven: the signal is queued in its stored
        // record, for its first decision (revision 1.4).
        if record.parent.is_some() && self.active(run).is_none() {
            if let Some(result) = self.signal_waiting(run, &input).await? {
                return Ok(result);
            }
        }
        let Some(active) = self.active_or_recover(run).await? else {
            let record = self.record(run).await?;
            if record.status.is_final() {
                return Err(errors::run_final(run.as_str(), record.status).into());
            }
            // Admitted meanwhile, and driven elsewhere: as for any run another engine executes.
            return Err(errors::conflict(
                "run_owned",
                run.as_str(),
                "the run is executed by another process: send the signal again",
            )
            .into());
        };
        let mut cell = active.cell.lock().await;
        if cell.record.status.is_final() {
            return Err(errors::run_final(run.as_str(), cell.record.status).into());
        }
        self.apply(&active, &mut cell, Input::Signal { input })
            .await?;
        let signal = cell
            .record
            .signals
            .last()
            .map(|signal| signal.id.clone())
            .ok_or_else(|| Error::from(errors::internal("the signal was not queued")))?;
        Ok(SignalResult {
            signal,
            seq: cell.record.seq,
        })
    }

    /// A signal to a child run that its parent has not admitted (revision 1.4): queued in its
    /// stored record, due at its first decision. The child's turn and its lease are taken for the
    /// commit, so that neither this engine nor another one, when the child is admitted meanwhile,
    /// activates it before the signal is recorded. `Ok(None)` when the child is not waiting
    /// (admitted, or driven elsewhere): the signal is then accepted as for any run.
    async fn signal_waiting(
        self: &Arc<Self>,
        run: &RunId,
        input: &Value,
    ) -> Result<Option<SignalResult>> {
        let _turn = unless(&self.closed, self.turns.take(run)).await?;
        if self.active(run).is_some() {
            return Ok(None);
        }
        let _opening = self.opening.read().await;
        if self.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        let now = self.clock.now_ms();
        match self
            .store
            .acquire(run, &self.owner, now, now + self.lease_ms)
            .await
        {
            Ok(_) => {}
            Err(StoreError::Owned) => return Ok(None),
            Err(error) => return Err(error.to_error(run).into()),
        }
        let outcome = self.signal_waiting_held(run, input, now).await;
        let _ = self.store.release(run, &self.owner).await;
        outcome
    }

    async fn signal_waiting_held(
        self: &Arc<Self>,
        run: &RunId,
        input: &Value,
        now: u64,
    ) -> Result<Option<SignalResult>> {
        let stored = self
            .store
            .load(run)
            .await
            .map_err(|error| error.to_error(run))?
            .ok_or_else(|| Error::from(errors::not_found("run", "run", run.as_str())))?;
        let record: RunRecord = serde_json::from_value(stored.record).map_err(|error| {
            Error::from(errors::internal(format!(
                "the stored record of {run} does not decode: {error}"
            )))
        })?;
        if record.status.is_final() {
            return Err(errors::run_final(run.as_str(), record.status).into());
        }
        let Some(parent) = record.parent.as_ref().map(|link| link.run.clone()) else {
            return Ok(None);
        };
        if !record.never_driven() {
            return Ok(None);
        }
        match self.parent_gate(run, &parent).await? {
            Gate::Wait => {}
            Gate::Drive => return Ok(None),
            Gate::Ended => {
                let snapshot = self
                    .cancel_stored(run, Some(children::parent_ended(&parent)))
                    .await?;
                return Err(errors::run_final(run.as_str(), snapshot.status).into());
            }
        }
        let reduced = reducer::reduce(
            &record,
            Input::SignalWaiting {
                input: input.clone(),
            },
            now,
        )?;
        let commit = Commit {
            run: run.clone(),
            owner: self.owner.clone(),
            expected_version: stored.version,
            now_ms: now,
            record: serde_json::to_value(&reduced.record)
                .map_err(|error| errors::internal(error.to_string()))?,
            events: reduced.events.clone(),
            effects: reduced.effects,
            artifacts: reduced.artifacts,
            lease: LeaseChange::Release,
            force: false,
        };
        match self.store.commit(commit).await {
            Ok(_) => {}
            // A cancel of the stored run interleaved: the signal is decided again.
            Err(StoreError::VersionMismatch { .. }) => return Ok(None),
            Err(error) => return Err(error.to_error(run).into()),
        }
        self.published(run, &reduced.events);
        let signal = reduced
            .record
            .signals
            .last()
            .map(|signal| signal.id.clone())
            .ok_or_else(|| Error::from(errors::internal("the signal was not queued")))?;
        Ok(Some(SignalResult {
            signal,
            seq: reduced.record.seq,
        }))
    }

    async fn resolve(
        self: &Arc<Self>,
        run: &RunId,
        request: &RequestId,
        response: ResolveResponse,
    ) -> Result<ResolveResult> {
        if let Some(error) = bounds::response_too_deep(&response) {
            return Err(error.into());
        }
        // The response must have the form the schema defines (for example a non-empty identity).
        let probe = serde_json::json!({"v": 1, "id": "h1", "op": "resolve", "params": {"run": run, "request": request, "response": response}});
        if let Err(issues) = reins_protocol::schema::Definition::RESOLVE_REQUEST.validate(&probe) {
            let issue = &issues[0];
            let path = issue
                .path
                .strip_prefix("/params/response")
                .unwrap_or(&issue.path)
                .to_owned();
            return Err(
                errors::validation_failed_at("response", &path, issue.message.clone()).into(),
            );
        }
        let record = self.record(run).await?;
        if record.status.is_final() {
            return Err(ended(&record, request, &response));
        }
        // A request that is not pending never becomes pending again, and an unknown one never
        // appears: such answers need no change of the run, so they are given without recovering
        // it. This keeps a repeated `resolve` an `already_resolved` (section 10.3) even through an
        // engine that cannot recover the run because another live engine executes it.
        match check_resolve(&record, request.as_str(), &response) {
            Ok(ResolveCheck::AlreadyResolved) => {
                return Err(errors::already_resolved(request.as_str()).into())
            }
            Err(error)
                if matches!(
                    error.code,
                    ErrorCode::RequestNotPending | ErrorCode::NotFound
                ) =>
            {
                return Err(error.into())
            }
            _ => {}
        }
        let Some(active) = self.active_or_recover(run).await? else {
            let record = self.record(run).await?;
            return Err(ended(&record, request, &response));
        };
        // Expire first when the deadline has passed (deadlines are evaluated on the clock).
        self.expire_due(&active).await;
        let mut cell = active.cell.lock().await;
        match check_resolve(&cell.record, request.as_str(), &response)? {
            ResolveCheck::AlreadyResolved => {
                return Err(errors::already_resolved(request.as_str()).into())
            }
            ResolveCheck::Pending => {}
        }
        // Verify the binding when an allow arrives (section 10.4).
        if let ResolveResponse::Approval(answer) = &response {
            if answer.decision == reins_protocol::common::ApprovalDecision::Allow {
                if let Some(PendingRequest::Approval(view)) = cell
                    .record
                    .request(request.as_str())
                    .map(|found| found.view.clone())
                {
                    if let Some((reason, revision)) = binding_broken(&active, &view).await {
                        self.apply(
                            &active,
                            &mut cell,
                            Input::Invalidated {
                                request: request.clone(),
                                reason,
                                workspace_revision: revision,
                            },
                        )
                        .await?;
                        drop(cell);
                        self.ensure_driver(&active);
                        return Err(
                            errors::request_not_pending(request.as_str(), "invalidated").into()
                        );
                    }
                }
            }
        }
        self.apply(
            &active,
            &mut cell,
            Input::Resolved {
                request: request.clone(),
                response,
            },
        )
        .await?;
        let result = ResolveResult {
            run: run.clone(),
            request: request.clone(),
            status: cell.record.status,
            seq: cell.record.seq,
        };
        drop(cell);
        self.ensure_driver(&active);
        Ok(result)
    }

    async fn cancel(self: &Arc<Self>, run: &RunId, reason: Option<String>) -> Result<RunSnapshot> {
        // `shutdown` waits for it, as for a `start`: dropped in its commit, it would fail and the
        // run be cancelled all the same.
        let _opening = self.opening.read().await;
        if self.closed.is_cancelled() {
            return Err(shut_down().into());
        }
        unless(&self.abandoned, self.cancel_begun(run, reason)).await?
    }

    async fn cancel_begun(
        self: &Arc<Self>,
        run: &RunId,
        reason: Option<String>,
    ) -> Result<RunSnapshot> {
        if let Some(active) = self.active(run) {
            let mut cell = active.cell.lock().await;
            if cell.alive {
                if cell.record.status.is_final() {
                    return Ok(RunSnapshot {
                        run: run.clone(),
                        status: cell.record.status,
                        seq: cell.record.seq,
                    });
                }
                let facts = self.facts(&active, &cell.record, None).await;
                match self
                    .apply(
                        &active,
                        &mut cell,
                        Input::Cancel {
                            reason: reason.clone(),
                            facts,
                        },
                    )
                    .await
                {
                    Ok(()) => {
                        return Ok(RunSnapshot {
                            run: run.clone(),
                            status: cell.record.status,
                            seq: cell.record.seq,
                        })
                    }
                    // The store refused the commit and the copy here was evicted: the run changed
                    // elsewhere. Cancel the stored run below.
                    Err(_) if !cell.alive => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        // A stored run that is not active here: cancel it in the store, whoever owns it. An engine
        // that executes it finds out at its next commit and stops.
        self.cancel_stored(run, reason).await
    }

    /// Cancel a stored run that is not active here (see [`end_stored`](Self::end_stored)).
    pub(crate) async fn cancel_stored(
        self: &Arc<Self>,
        run: &RunId,
        reason: Option<String>,
    ) -> Result<RunSnapshot> {
        self.end_stored(run, true, |facts| Input::Cancel {
            reason: reason.clone(),
            facts,
        })
        .await
    }

    /// Fail a stored run that is not active here with `error`, without a partial result (see
    /// [`end_stored`](Self::end_stored)).
    async fn fail_stored(self: &Arc<Self>, run: &RunId, error: ErrorObject) -> Result<RunSnapshot> {
        self.end_stored(run, false, |facts| Input::Failed {
            error: error.clone(),
            facts,
        })
        .await
    }

    /// End a stored run that is not active here, whoever owns it, with the final input `input`
    /// makes of the run's facts (its partial result, when `facts`): a forced commit, tried again
    /// while other commits interleave, that gives up the lease whoever holds it, since a final
    /// run is never executed again (an owner that died, a child's engine killed before the
    /// cascade cancelled the child, would otherwise leave its lease in the store for good). An
    /// engine that executes the run finds out at its next commit and stops. A run that is final
    /// already stays as it is.
    async fn end_stored(
        self: &Arc<Self>,
        run: &RunId,
        facts: bool,
        input: impl Fn(Facts) -> Input,
    ) -> Result<RunSnapshot> {
        for _ in 0..8 {
            let stored = self
                .store
                .load(run)
                .await
                .map_err(|error| error.to_error(run))?
                .ok_or_else(|| Error::from(errors::not_found("run", "run", run.as_str())))?;
            let record: RunRecord = serde_json::from_value(stored.record).map_err(|error| {
                Error::from(errors::internal(format!(
                    "the stored record of {run} does not decode: {error}"
                )))
            })?;
            if record.status.is_final() {
                return Ok(RunSnapshot {
                    run: run.clone(),
                    status: record.status,
                    seq: record.seq,
                });
            }
            let facts = if facts {
                self.stored_facts(&record).await
            } else {
                Facts::default()
            };
            let now = self.clock.now_ms();
            let reduced = reducer::reduce(&record, input(facts), now)?;
            let commit = Commit {
                run: run.clone(),
                owner: self.owner.clone(),
                expected_version: stored.version,
                now_ms: now,
                record: serde_json::to_value(&reduced.record)
                    .map_err(|error| errors::internal(error.to_string()))?,
                events: reduced.events.clone(),
                effects: reduced.effects,
                artifacts: reduced.artifacts,
                lease: LeaseChange::Release,
                force: true,
            };
            match self.store.commit(commit).await {
                Ok(_) => {
                    self.published(run, &reduced.events);
                    self.run_ended(&reduced.record);
                    return Ok(RunSnapshot {
                        run: run.clone(),
                        status: reduced.record.status,
                        seq: reduced.record.seq,
                    });
                }
                Err(StoreError::VersionMismatch { .. }) => continue,
                Err(error) => return Err(error.to_error(run).into()),
            }
        }
        // Another engine kept committing: it executes the run.
        Err(errors::conflict(
            "run_owned",
            run.as_str(),
            "another process kept changing the run while it was being ended",
        )
        .into())
    }

    /// Facts of a stored run that is not active here: its workspace is opened again to compute
    /// the partial result. Best effort: without the workspace the partial result has no diff.
    ///
    /// A child that was never driven has changed nothing, and its workspace may not exist yet: it
    /// is made by the engine that activates the child, which holds its lease, and never from here.
    async fn stored_facts(&self, record: &RunRecord) -> Facts {
        let Some(id) = &record.workspace else {
            return Facts::default();
        };
        let Some(stored) = record.workspace_record(id) else {
            return Facts::default();
        };
        let unchanged = || Facts {
            workspace: Some(id.clone()),
            revision: Some(stored.base_revision.clone()),
            ..Facts::default()
        };
        if record.never_driven() {
            return unchanged();
        }
        match self.workspaces.open(reopen(record, stored)).await {
            Ok(workspace) => workspace_facts(workspace.as_ref(), stored, &self.results).await,
            Err(_) => unchanged(),
        }
    }

    async fn result(self: &Arc<Self>, run: &RunId) -> Result<ResultResult> {
        let record = self.record(run).await?;
        if let Some(result) = &record.result {
            return Ok(ResultResult {
                run: run.clone(),
                status: record.status,
                output: if record.status == RunStatus::Completed {
                    result.output.clone()
                } else {
                    None
                },
                diffs: result.diffs.clone(),
                evidence: result.evidence.clone(),
                usage: record.usage,
                error: if record.status == RunStatus::Failed {
                    result.error.clone()
                } else {
                    None
                },
                pending: Vec::new(),
            });
        }
        // The partial result: what the default workspace accumulated and the evidence recorded
        // for its current revision.
        let (facts, usage) = match self.active(run) {
            Some(active) => {
                let cell = active.cell.lock().await;
                let facts = self.facts(&active, &cell.record, None).await;
                let mut usage = cell.record.usage;
                usage.elapsed_ms = cell.elapsed_ms(self.clock.now_ms());
                (facts, usage)
            }
            None => (self.stored_facts(&record).await, record.usage),
        };
        for artifact in &facts.artifacts {
            self.store
                .put_artifact(run, artifact.clone())
                .await
                .map_err(|error| error.to_error(run))?;
        }
        Ok(ResultResult {
            run: run.clone(),
            status: record.status,
            output: None,
            diffs: facts.diffs,
            evidence: reducer::evidence_at(&record, facts.revision.as_ref()),
            usage,
            error: None,
            pending: record.pending(),
        })
    }
}

/// The specification a workspace is reopened from: its own, or that of the workspace it was
/// forked from.
/// The outcome of `resolve` for a run that ended (section 8.7): a request that was pending is
/// invalidated; unknown and already-settled requests report their own outcome.
fn ended(record: &RunRecord, request: &RequestId, response: &ResolveResponse) -> Error {
    match check_resolve(record, request.as_str(), response) {
        Ok(ResolveCheck::AlreadyResolved) => errors::already_resolved(request.as_str()).into(),
        Ok(ResolveCheck::Pending) => {
            errors::request_not_pending(request.as_str(), "invalidated").into()
        }
        Err(error) => error.into(),
    }
}

/// The most marks [`Engine::start_marked`] stores with a run.
pub const MAX_RUN_MARKS: usize = 64;

/// The largest mark [`Engine::start_marked`] stores, in bytes.
pub const MAX_MARK_BYTES: usize = 65_536;

/// Refuse marks that break the rules of [`Engine::start_marked`], with `internal`. A breach of a
/// bound names it in `data.bound` (`run_marks` or `mark_bytes`, both constants), with `data.limit`
/// and `data.size`.
fn check_marks(marks: &[ArtifactRecord]) -> Result<()> {
    if marks.len() > MAX_RUN_MARKS {
        return Err(errors::internal(format!(
            "a run has at most {MAX_RUN_MARKS} marks, not {}",
            marks.len()
        ))
        .with_data("limit", MAX_RUN_MARKS as u64)
        .with_data("bound", "run_marks")
        .with_data("size", marks.len() as u64)
        .into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for mark in marks {
        let reference = mark.descriptor.reference.as_str();
        if !reference.starts_with("x-") {
            return Err(
                errors::internal(format!("the mark {reference} is not named x-...")).into(),
            );
        }
        if mark.content.len() > MAX_MARK_BYTES {
            return Err(errors::internal(format!(
                "the mark {reference} has {} bytes, more than {MAX_MARK_BYTES}",
                mark.content.len()
            ))
            .with_data("limit", MAX_MARK_BYTES as u64)
            .with_data("bound", "mark_bytes")
            .with_data("size", mark.content.len() as u64)
            .into());
        }
        if !seen.insert(reference) {
            return Err(errors::internal(format!("the mark {reference} is given twice")).into());
        }
    }
    Ok(())
}

/// The key of a worker policy among a run's resolved policies: distinct from every host policy
/// name, since a name has no `/`.
pub(crate) fn worker_policy_key(policy: &reins_protocol::config::WorkerPolicy) -> String {
    format!("worker/{}/{}", policy.worker, policy.name)
}

/// What a recorded workspace is opened again with.
fn reopen(record: &RunRecord, workspace: &WorkspaceRecord) -> OpenWorkspace {
    let mut request = OpenWorkspace::new(
        record.run.clone(),
        workspace.id.clone(),
        workspace_spec(record, workspace),
    );
    request.parent = workspace.parent.clone();
    request.reopen = true;
    request.source = workspace.source.clone();
    request
}

fn workspace_spec(
    record: &RunRecord,
    workspace: &WorkspaceRecord,
) -> reins_protocol::common::WorkspaceSpec {
    if let Some(spec) = &workspace.spec {
        return spec.clone();
    }
    let mut current = workspace.parent.as_ref();
    while let Some(parent) = current.and_then(|id| record.workspace_record(id)) {
        if let Some(spec) = &parent.spec {
            return spec.clone();
        }
        current = parent.parent.as_ref();
    }
    record
        .task
        .workspace
        .clone()
        .unwrap_or(reins_protocol::common::WorkspaceSpec {
            kind: WorkspaceKind::Other(crate::workspace::MEMORY_KIND.to_owned()),
            root: None,
            grants: None,
            options: None,
        })
}

/// The revision of a workspace and the diff from its base, with the diff stored as an artifact.
/// The file list of the diff reference is omitted when it is longer than
/// [`diff_files_bytes`](ResultLimits::diff_files_bytes) (section 5.4, revision 1.4).
async fn workspace_facts(
    workspace: &dyn Workspace,
    stored: &WorkspaceRecord,
    limits: &ResultLimits,
) -> Facts {
    let id = stored.id.clone();
    let revision = match workspace.revision().await {
        Ok(revision) => revision,
        Err(_) => {
            return Facts {
                workspace: Some(id),
                revision: None,
                ..Facts::default()
            }
        }
    };
    if revision == stored.base_revision {
        return Facts {
            workspace: Some(id),
            revision: Some(revision),
            ..Facts::default()
        };
    }
    let Ok(diff) = workspace.diff(&stored.base_revision).await else {
        return Facts {
            workspace: Some(id),
            revision: Some(revision),
            ..Facts::default()
        };
    };
    let artifact = ArtifactRecord::new(
        ArtifactKind::Diff,
        Some("text/x-diff"),
        diff.text.clone().into_bytes(),
    );
    let reference = DiffRef {
        reference: artifact.descriptor.reference.clone(),
        workspace: id.clone(),
        base_revision: stored.base_revision.clone(),
        revision: revision.clone(),
        bytes: Some(artifact.descriptor.bytes),
        digest: artifact.descriptor.digest.clone(),
        files: bounds::files_within(limits, diff.files),
    };
    Facts {
        workspace: Some(id),
        revision: Some(revision),
        diffs: vec![reference],
        artifacts: vec![artifact],
        unknown_workspace: false,
    }
}

/// Whether the binding of an approval request still holds (section 10.4): every file in
/// `base_hashes` has its recorded digest, or, without base hashes, the workspace still has the
/// bound revision. Returns why not, and the revision the workspace has now.
pub(crate) async fn binding_broken(
    active: &ActiveRun,
    view: &reins_protocol::host::PendingApproval,
) -> Option<(String, Option<RevisionId>)> {
    let workspace = view
        .workspace
        .as_ref()
        .and_then(|id| active.workspace(id))?;
    let revision = workspace.revision().await.ok();
    if let Some(hashes) = &view.base_hashes {
        for (path, expected) in hashes {
            // A digest that cannot be read does not show that the binding holds.
            let actual = match workspace.hash(path).await {
                Ok(actual) => actual,
                Err(error) => {
                    return Some((
                        format!(
                            "the file {path} could not be read to check the approval: {}",
                            error.message
                        ),
                        revision,
                    ))
                }
            };
            if &actual != expected {
                return Some((
                    format!("the file {path} changed after the approval was requested"),
                    revision,
                ));
            }
        }
        return None;
    }
    if view.workspace_revision.is_some() && revision != view.workspace_revision {
        return Some((
            "the workspace changed after the approval was requested".to_owned(),
            revision,
        ));
    }
    None
}

/// The handle of a workspace for one call: its grants are the intersection of the run's grants,
/// the workspace's grants and the tool's declared effects (section 10.10).
pub(crate) async fn handle(
    workspace: &dyn Workspace,
    run_grants: &[reins_protocol::common::EffectClass],
    effects: &[reins_protocol::common::EffectClass],
) -> Result<WorkspaceHandle, ErrorObject> {
    let own = workspace.grants();
    let grants = effects
        .iter()
        .copied()
        .filter(|effect| run_grants.contains(effect) && own.contains(effect))
        .collect();
    Ok(WorkspaceHandle {
        id: workspace.id().clone(),
        kind: workspace.kind(),
        root: workspace.root(),
        revision: workspace.revision().await?,
        grants,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{Decision, FnController};

    fn finishing_engine() -> Engine {
        let finish = |_call| {
            Ok(Decision::new(
                serde_json::Map::new(),
                reins_protocol::controller::Action::finish(Value::from(1)),
            ))
        };
        Engine::builder()
            .controller("c", Arc::new(FnController::new(finish)))
            .build()
            .unwrap()
    }

    fn params() -> StartParams {
        let config = serde_json::from_value(
            serde_json::json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}}),
        )
        .unwrap();
        StartParams {
            task: reins_protocol::host::Task::new(Value::Null),
            config,
            run: None,
        }
    }

    #[tokio::test]
    async fn the_hub_of_a_run_nobody_watches_is_forgotten() {
        let engine = finishing_engine();
        let run = engine.start(params()).await.unwrap().run;
        assert_eq!(
            engine.result(&run, Some(5_000)).await.unwrap().status,
            RunStatus::Completed
        );
        assert!(
            lock(&engine.inner.hubs).is_empty(),
            "the run ended and nobody subscribes"
        );
        let mut subscription = engine.subscribe(&run, 0).await.unwrap();
        assert!(lock(&engine.inner.hubs).contains_key(&run));
        while subscription.next().await.is_some() {}
        drop(subscription);
        assert!(
            lock(&engine.inner.hubs).is_empty(),
            "the last subscription is gone"
        );
        // Waiting readers of runs that are not active here create none.
        engine.events(&run, 0, None, Some(30)).await.unwrap();
        assert!(lock(&engine.inner.hubs).is_empty());
    }

    #[tokio::test]
    async fn eviction_stops_the_timer_of_a_waiting_run() {
        let engine = finishing_engine();
        let run = engine.start(params()).await.unwrap().run;
        engine.result(&run, Some(5_000)).await.unwrap();
        // A run that is active and has no deadline parks its timer until woken; eviction wakes
        // it, so the task ends instead of waiting for the engine to be dropped.
        let active = Arc::new(ActiveRun {
            id: run.clone(),
            cell: tokio::sync::Mutex::new(Cell {
                record: engine.inner.record(&run).await.unwrap(),
                version: 0,
                mark_ms: None,
                alive: true,
            }),
            cancel: CancelToken::new(),
            controller: Arc::new(FnController::new(|_call| Err(errors::internal("unused")))),
            capabilities: CapabilitySet::base(),
            ext: RunExtensions::default(),
            workspaces: Mutex::new(HashMap::new()),
            driving: AtomicBool::new(false),
            wake: Notify::new(),
            released: AtomicBool::new(false),
            parent: None,
            children_changed: Notify::new(),
            run_info: None,
            run_info_refused: None,
            artifact_usage: RunUsage::new(),
        });
        active.cell.lock().await.record.status = RunStatus::AwaitingInput;
        let timer = {
            let (inner, active) = (engine.inner.clone(), active.clone());
            tokio::spawn(async move { inner.timer(&active).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!timer.is_finished(), "parked");
        engine.inner.evict(&active, &mut *active.cell.lock().await);
        tokio::time::timeout(Duration::from_secs(5), timer)
            .await
            .expect("the timer ended")
            .unwrap();
    }

    #[test]
    fn base64_follows_rfc_4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn chunks_do_not_split_characters() {
        let artifact = ArtifactRecord::new(ArtifactKind::Text, None, "aé€".as_bytes().to_vec());
        let first = chunk(&artifact, 0, 2).unwrap();
        assert_eq!(
            (first.content.as_str(), first.next, first.eof),
            ("a", 1, false)
        );
        let second = chunk(&artifact, 1, 1).unwrap();
        assert_eq!(
            (second.content.as_str(), second.next),
            ("é", 3),
            "at least one whole character"
        );
        let rest = chunk(&artifact, 3, 100).unwrap();
        assert_eq!((rest.content.as_str(), rest.eof), ("€", true));
        assert_eq!(
            chunk(&artifact, 7, 1).unwrap_err().code(),
            &ErrorCode::InvalidMessage
        );
        let binary = ArtifactRecord::new(ArtifactKind::Binary, None, vec![0, 1, 2]);
        let encoded = chunk(&binary, 0, 0).unwrap();
        assert_eq!(
            (encoded.content.as_str(), encoded.next, encoded.encoding),
            ("", 0, ArtifactEncoding::Base64)
        );
    }

    /// RFC 4648 base64 with padding, decoded (the test's own reading of `chunk`'s output).
    fn unbase64(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        for group in text.as_bytes().chunks(4) {
            let mut n = 0u32;
            let mut count = 0;
            for &c in group {
                n <<= 6;
                if c != b'=' {
                    n |= ALPHABET.iter().position(|&a| a == c).expect("base64") as u32;
                    count += 1;
                }
            }
            n <<= 6 * (4 - group.len() as u32);
            out.extend_from_slice(&n.to_be_bytes()[1..count]);
        }
        out
    }

    /// Read a whole artifact the way section 8.11 tells a host to: from 0, following `next`.
    fn read_whole(artifact: &ArtifactRecord, limit: u64) -> (Vec<u8>, Vec<ArtifactEncoding>) {
        let (mut bytes, mut encodings, mut offset) = (Vec::new(), Vec::new(), 0);
        loop {
            let part = chunk(artifact, offset, limit).unwrap();
            let decoded = match part.encoding {
                ArtifactEncoding::Utf8 => part.content.as_bytes().to_vec(),
                ArtifactEncoding::Base64 => unbase64(&part.content),
            };
            assert_eq!(
                decoded.len() as u64,
                part.next - part.offset,
                "content is exactly the bytes from offset to next"
            );
            assert!(
                part.next - part.offset <= limit.max(4),
                "the chunk stays bounded"
            );
            bytes.extend(decoded);
            encodings.push(part.encoding);
            if part.eof {
                return (bytes, encodings);
            }
            assert!(part.next > offset, "every read makes progress");
            offset = part.next;
        }
    }

    #[test]
    fn text_artifacts_that_are_not_utf8_are_served_as_their_bytes() {
        let mut latin1 = Vec::new();
        for _ in 0..50 {
            latin1.extend_from_slice(b"ok \xff\xfe latin1 caf\xe9 ");
        }
        let cases: Vec<Vec<u8>> = vec![
            latin1,
            "aé€😀 plain".as_bytes().to_vec(),
            b"truncated \xe2\x82".to_vec(),
            b"\x80\x80\x80\x80\x80\x80 stray continuation bytes".to_vec(),
            b"\xc3".to_vec(),
            [
                b"mixed ".as_slice(),
                "é".as_bytes(),
                b"\xa9\xa9 and ",
                "€".as_bytes(),
            ]
            .concat(),
        ];
        for content in cases {
            for kind in [ArtifactKind::Log, ArtifactKind::Diff, ArtifactKind::Text] {
                let artifact = ArtifactRecord::new(kind, None, content.clone());
                for limit in [1, 2, 3, 5, 7, 64, 1_048_576] {
                    let (bytes, encodings) = read_whole(&artifact, limit);
                    assert_eq!(bytes, content, "limit {limit}");
                    assert_eq!(
                        crate::hash::digest(&bytes),
                        artifact.descriptor.digest.clone().unwrap(),
                        "the joined chunks have the descriptor's digest"
                    );
                    if std::str::from_utf8(&content).is_ok() {
                        assert!(encodings.iter().all(|e| *e == ArtifactEncoding::Utf8));
                    }
                }
            }
        }
        let latin1 = ArtifactRecord::new(ArtifactKind::Log, None, b"caf\xe9".to_vec());
        let whole = chunk(&latin1, 0, 100).unwrap();
        assert_eq!(
            (
                whole.encoding,
                whole.content.as_str(),
                whole.next,
                whole.eof
            ),
            (ArtifactEncoding::Base64, "Y2Fm6Q==", 4, true)
        );
        let valid_part = chunk(&latin1, 0, 3).unwrap();
        assert_eq!(
            (valid_part.encoding, valid_part.content.as_str()),
            (ArtifactEncoding::Utf8, "caf"),
            "a chunk whose bytes are valid UTF-8 stays utf8"
        );
        let mid_character = chunk(
            &ArtifactRecord::new(ArtifactKind::Text, None, "é".as_bytes().to_vec()),
            1,
            10,
        )
        .unwrap();
        assert_eq!(
            (mid_character.encoding, mid_character.content.as_str()),
            (ArtifactEncoding::Base64, "qQ=="),
            "an offset inside a character returns that byte, not U+FFFD"
        );
        let continuation = ArtifactRecord::new(ArtifactKind::Log, None, vec![0x80; 100_000]);
        let one = chunk(&continuation, 0, 1).unwrap();
        assert_eq!(
            (one.encoding, one.next),
            (ArtifactEncoding::Base64, 1),
            "the search for a whole character never runs past the limit's neighbourhood"
        );
    }
}
