//! The convenience layer: compose a loop, tools, models and policy, then start tasks.
//!
//! [`Agent`] is the "compose the built-in loop" path of the plan: it builds an [`Engine`] and a
//! [`RunConfig`] from an [`AgentConfig`] and hands out [`Run`] handles. It adds no behaviour of
//! its own: everything it does goes through the engine's host API, and [`Agent::engine`] gives
//! access to all of it.
//!
//! ```
//! use std::sync::Arc;
//! use reins_core::agent::{Agent, AgentConfig, Task};
//! use reins_core::model::ScriptedProvider;
//! use reins_core::reference::OnePass;
//! use serde_json::json;
//!
//! # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
//! let agent = Agent::new(AgentConfig {
//!     controller: Arc::new(OnePass),
//!     models: [("coder".to_owned(), Arc::new(ScriptedProvider::new().respond_value("coder", json!({"answer": 42}))) as _)].into(),
//!     max_steps: Some(4),
//!     ..AgentConfig::default()
//! })
//! .unwrap();
//! let run = agent.start(Task::new("Answer the question.")).await.unwrap();
//! let result = run.result().await.unwrap();
//! assert_eq!(result.output, Some(json!({"answer": 42})));
//! # });
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;

use reins_protocol::common::{
    Budget, EffectClass, IsolationLevel, PolicyDecisionKind, RunStatus, WorkspaceSpec,
};
use reins_protocol::config::{
    Context, ControllerKind, Deadlines, ModelBinding, RunConfig, StaticPolicy, Verify,
};
use reins_protocol::host::{
    EventsResult, PendingRequest, ResolveResponse, ResultResult, RunSnapshot, SignalResult,
    StartParams,
};
use reins_protocol::ident::{Name, RequestId, RunId};
use serde_json::{json, Map, Value};

use crate::context::ContextBuilder;
use crate::controller::{Controller, RunControllerFactory};
use crate::engine::{Engine, Subscription, MAX_WAIT_MS};
use crate::error::{errors, Error, Result};
use crate::ids::IdSource;
use crate::model::ModelProvider;
use crate::observer::Observer;
use crate::policy::Policy;
use crate::reference::Repair;
use crate::store::Store;
use crate::time::Clock;
use crate::tool::Tool;
use crate::workspace::WorkspaceProvider;

/// The name under which the agent registers its controller, context builder and host policy.
pub const AGENT: &str = "agent";

/// Who decides about tool calls.
#[derive(Clone)]
pub enum AgentPolicy {
    /// Rules evaluated by the engine (section 10.4).
    Rules(StaticPolicy),
    /// A policy of the application, asked for every tool call.
    Host(Arc<dyn Policy>),
}

impl Default for AgentPolicy {
    /// Deny everything: tools need a rule that allows (or defers) them.
    fn default() -> Self {
        AgentPolicy::Rules(StaticPolicy {
            default: PolicyDecisionKind::Deny,
            rules: None,
        })
    }
}

impl std::fmt::Debug for AgentPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentPolicy::Rules(rules) => formatter.debug_tuple("Rules").field(rules).finish(),
            AgentPolicy::Host(_) => formatter.write_str("Host(..)"),
        }
    }
}

/// What an agent is made of. Every member has a default, so a configuration names only what it
/// changes: `AgentConfig { controller, models, tools, ..AgentConfig::default() }`.
#[derive(Clone)]
pub struct AgentConfig {
    /// The loop. Default: the reference controller `repair` (model role `coder`, tool
    /// `check_patch`, input `{"task", "max_attempts"}`). Unused when `controller_factory` is
    /// present.
    pub controller: Arc<dyn Controller>,
    /// Makes the loop per run (revision 1.4): it receives the run's controller options, its
    /// tools, the features of its model roles and its gate ([`ControllerSetup`]). When present
    /// it is registered in place of `controller`.
    ///
    /// [`ControllerSetup`]: crate::controller::ControllerSetup
    pub controller_factory: Option<Arc<RunControllerFactory>>,
    /// The default `config.controller.options` of every run; [`Agent::start_with`] can replace
    /// them for one run.
    pub controller_options: Option<Map<String, Value>>,
    /// A model provider per model role. The provider is registered under the role's name, and
    /// the role is bound to it (`{"provider": role}`) unless `bindings` binds the role.
    pub models: BTreeMap<String, Arc<dyn ModelProvider>>,
    /// Further model providers by name, for `bindings` (fallbacks, a router's targets).
    pub providers: BTreeMap<String, Arc<dyn ModelProvider>>,
    /// Full bindings of model roles (section 9): provider, model ID, options and the ordered
    /// fallback targets, so that every attempt is a call of its own with its own events. A role
    /// bound here needs no entry in `models`; its providers must be in `models` or `providers`.
    pub bindings: BTreeMap<String, ModelBinding>,
    /// Assembles model context before every model call, when present.
    pub context: Option<Arc<dyn ContextBuilder>>,
    /// The limits and options of the context (`max_tokens`, `max_bytes`, `options`; its
    /// `builder` is ignored). With `context` they go to that builder; without it, the engine's
    /// default builder assembles the context.
    pub context_settings: Option<Context>,
    /// The tools the loop may call.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Evidence names that must hold for the candidate revision before the run can complete.
    pub verify: Vec<String>,
    /// Who decides about tool calls. Default: deny everything.
    pub policy: AgentPolicy,
    /// Side-effect classes the run may use at all (section 10.4).
    pub grants: Vec<EffectClass>,
    /// The step limit: `budget.max_steps`.
    pub max_steps: Option<u64>,
    /// The other limits; `max_steps` above takes precedence over `budget.max_steps`.
    pub budget: Option<Budget>,
    /// Deadlines of decide requests, model calls and tool calls.
    pub deadlines: Option<Deadlines>,
    /// Durable state. Default: a new in-memory store.
    pub store: Option<Arc<dyn Store>>,
    /// Opens task workspaces. Default: in-memory workspaces.
    pub workspaces: Option<Arc<dyn WorkspaceProvider>>,
    /// Receive every event, redacted.
    pub observers: Vec<Arc<dyn Observer>>,
    /// Time. Default: the system clock.
    pub clock: Option<Arc<dyn Clock>>,
    /// Run IDs. Default: random IDs ([`RandomIds`](crate::ids::RandomIds)); use
    /// [`SeqIds`](crate::ids::SeqIds) for reproducible ones.
    pub ids: Option<Arc<dyn IdSource>>,
    /// The isolation levels the application can provide to tools. Default: `none`.
    pub isolation: Vec<IsolationLevel>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            controller: Arc::new(Repair),
            controller_factory: None,
            controller_options: None,
            models: BTreeMap::new(),
            providers: BTreeMap::new(),
            bindings: BTreeMap::new(),
            context: None,
            context_settings: None,
            tools: Vec::new(),
            verify: Vec::new(),
            policy: AgentPolicy::default(),
            grants: Vec::new(),
            max_steps: None,
            budget: None,
            deadlines: None,
            store: None,
            workspaces: None,
            observers: Vec::new(),
            clock: None,
            ids: None,
            isolation: vec![IsolationLevel::None],
        }
    }
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentConfig")
            .field("controller_factory", &self.controller_factory.is_some())
            .field("controller_options", &self.controller_options)
            .field("models", &self.models.keys().collect::<Vec<_>>())
            .field(
                "tools",
                &self
                    .tools
                    .iter()
                    .map(|tool| tool.spec().name.to_string())
                    .collect::<Vec<_>>(),
            )
            .field("verify", &self.verify)
            .field("policy", &self.policy)
            .field("grants", &self.grants)
            .field("max_steps", &self.max_steps)
            .finish_non_exhaustive()
    }
}

/// A task for an agent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Task {
    /// What to achieve, in words. It becomes the member `task` of the controller input.
    pub goal: String,
    /// Further input for the controller: an object whose members are added to the input (for
    /// the reference controllers, for example `max_attempts`), or `null`.
    pub input: Value,
    /// The workspace to work on.
    pub workspace: Option<WorkspaceSpec>,
}

impl Task {
    /// A task with a goal and nothing else.
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            input: Value::Null,
            workspace: None,
        }
    }

    /// The controller input: `input` with `task` set to the goal.
    pub fn controller_input(&self) -> Result<Value> {
        let mut input = match &self.input {
            Value::Null => Map::new(),
            Value::Object(members) => members.clone(),
            _ => {
                return Err(errors::validation_failed_at(
                    "task",
                    "/input",
                    "the input of an agent task must be an object or null",
                )
                .into())
            }
        };
        input.insert("task".to_owned(), Value::String(self.goal.clone()));
        Ok(Value::Object(input))
    }
}

/// How [`Agent::start_with`] starts one run, beyond the agent's configuration.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct StartOptions {
    /// The run's ID, chosen by the caller (as `StartParams.run`). Default: one from the
    /// engine's ID source.
    pub run: Option<RunId>,
    /// The run's `config.controller.options`, in place of the agent's
    /// [`controller_options`](AgentConfig::controller_options).
    pub controller_options: Option<Map<String, Value>>,
    /// Evidence names added to the agent's `verify.require` for this run, after the agent's own;
    /// a name already required is not added again.
    pub require: Vec<String>,
}

impl StartOptions {
    /// No options: the run starts as [`Agent::start`] starts it.
    pub fn new() -> Self {
        Self::default()
    }

    /// With the run's ID.
    pub fn with_run(mut self, run: RunId) -> Self {
        self.run = Some(run);
        self
    }

    /// With the run's controller options.
    pub fn with_controller_options(mut self, options: Map<String, Value>) -> Self {
        self.controller_options = Some(options);
        self
    }

    /// With evidence names added to the gate.
    pub fn with_require<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.require.extend(names.into_iter().map(Into::into));
        self
    }
}

/// An engine with one composed configuration.
pub struct Agent {
    engine: Arc<Engine>,
    config: RunConfig,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Agent")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// Build the engine and the run configuration. Fails with `validation_failed` when the
    /// configuration is not valid (for example a tool whose schemas do not compile).
    pub fn new(config: AgentConfig) -> Result<Self> {
        let mut builder = match &config.controller_factory {
            Some(factory) => Engine::builder().run_controller_factory(AGENT, factory.clone()),
            None => Engine::builder().controller(AGENT, config.controller.clone()),
        }
        .isolation(&config.isolation);
        if let Some(store) = config.store.clone() {
            builder = builder.store(store);
        }
        if let Some(workspaces) = config.workspaces.clone() {
            builder = builder.workspaces(workspaces);
        }
        if let Some(clock) = config.clock.clone() {
            builder = builder.clock(clock);
        }
        if let Some(ids) = config.ids.clone() {
            builder = builder.ids(ids);
        }
        for (role, provider) in &config.models {
            builder = builder.model_provider(role, provider.clone());
        }
        for (name, provider) in &config.providers {
            builder = builder.model_provider(name, provider.clone());
        }
        for tool in &config.tools {
            builder = builder.tool(tool.clone());
        }
        if let Some(context) = &config.context {
            builder = builder.context_builder(AGENT, context.clone());
        }
        if let AgentPolicy::Host(policy) = &config.policy {
            builder = builder.policy(AGENT, policy.clone());
        }
        for observer in &config.observers {
            builder = builder.observer(observer.clone());
        }
        let run_config = run_config(&config)?;
        Ok(Self {
            engine: Arc::new(builder.build()?),
            config: run_config,
        })
    }

    /// The engine, for every host operation.
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// The configuration every run of this agent starts with.
    pub fn run_config(&self) -> &RunConfig {
        &self.config
    }

    /// Start a task with the agent's configuration.
    pub async fn start(&self, task: Task) -> Result<Run> {
        self.start_with(task, StartOptions::default()).await
    }

    /// Start a task with the agent's configuration and `options` (revision 1.4): the run's ID,
    /// its controller options (in place of the agent's) and evidence names its gate requires
    /// besides the agent's. Fails with `validation_failed` stage `config` path `/verify/require`
    /// for a name that is not a valid evidence name.
    pub async fn start_with(&self, task: Task, options: StartOptions) -> Result<Run> {
        let mut config = self.config.clone();
        if let Some(controller_options) = options.controller_options {
            config.controller.options = Some(controller_options);
        }
        if !options.require.is_empty() {
            let mut require = config
                .verify
                .take()
                .map(|verify| verify.require)
                .unwrap_or_default();
            for name in options.require {
                let name = Name::new(name.as_str()).map_err(|_| {
                    Error::from(errors::validation_failed_at(
                        "config",
                        "/verify/require",
                        format!("the evidence name {name:?} is not a valid name"),
                    ))
                })?;
                if !require.contains(&name) {
                    require.push(name);
                }
            }
            config.verify = Some(Verify { require });
        }
        self.start_run(task, config, options.run).await
    }

    /// Start a task with a configuration of the caller's (revision 1.4), for what
    /// [`start_with`](Agent::start_with) does not cover. Its controller must be this agent's
    /// (`{"kind": "builtin", "name": "agent"}`), so that an agent never starts a run of another
    /// controller by accident; otherwise it fails with `validation_failed` stage `config` path
    /// `/config/controller`.
    pub async fn start_config(
        &self,
        task: Task,
        config: RunConfig,
        run: Option<RunId>,
    ) -> Result<Run> {
        if config.controller.kind != ControllerKind::Builtin
            || config.controller.name.as_str() != AGENT
        {
            return Err(errors::validation_failed_at(
                "config",
                "/config/controller",
                format!(
                    "an agent starts runs of its own controller only: the builtin controller {AGENT}"
                ),
            )
            .into());
        }
        self.start_run(task, config, run).await
    }

    async fn start_run(&self, task: Task, config: RunConfig, run: Option<RunId>) -> Result<Run> {
        let mut start = reins_protocol::host::Task::new(task.controller_input()?);
        start.workspace = task.workspace;
        let snapshot = self
            .engine
            .start(StartParams {
                task: start,
                config,
                run,
            })
            .await?;
        Ok(Run {
            engine: self.engine.clone(),
            id: snapshot.run,
        })
    }

    /// A handle for a run that exists, for example one started before a restart.
    pub fn run(&self, id: RunId) -> Run {
        Run {
            engine: self.engine.clone(),
            id,
        }
    }

    /// Shut the engine down ([`Engine::shutdown`]): stop its tasks and give up the leases of its
    /// runs at once, as a clean process exit would, so that another agent over the same store
    /// resumes them without waiting for a lease to expire. Works while [`Run`] handles (which
    /// share the engine) are alive. Afterwards this agent and its handles start, resume and
    /// change no run (`internal`, "the engine has shut down"); their reads of the store still
    /// work. Dropping the agent without it leaves each lease to expire.
    pub async fn shutdown(&self) {
        self.engine.shutdown().await;
    }
}

fn run_config(config: &AgentConfig) -> Result<RunConfig> {
    let mut value = json!({"version": 1, "controller": {"kind": "builtin", "name": AGENT}});
    if let Some(options) = &config.controller_options {
        value["controller"]["options"] = Value::Object(options.clone());
    }
    let mut models: Map<String, Value> = config
        .models
        .keys()
        .map(|role| (role.clone(), json!({"provider": role})))
        .collect();
    for (role, binding) in &config.bindings {
        models.insert(
            role.clone(),
            serde_json::to_value(binding)
                .map_err(|error| Error::from(errors::internal(error.to_string())))?,
        );
    }
    if !models.is_empty() {
        value["models"] = Value::Object(models);
    }
    if !config.tools.is_empty() {
        value["tools"] = config
            .tools
            .iter()
            .map(|tool| json!(tool.spec().name))
            .collect();
    }
    value["policy"] = match &config.policy {
        AgentPolicy::Rules(rules) => serde_json::to_value(rules)
            .map_err(|error| Error::from(errors::internal(error.to_string())))?,
        AgentPolicy::Host(_) => json!({"kind": "host", "name": AGENT}),
    };
    if !config.verify.is_empty() {
        value["verify"] = json!({"require": config.verify});
    }
    if config.context.is_some() || config.context_settings.is_some() {
        let mut context = config.context_settings.clone().unwrap_or_default();
        context.builder = config.context.as_ref().map(|_| crate::ids::name(AGENT));
        value["context"] = serde_json::to_value(context)
            .map_err(|error| Error::from(errors::internal(error.to_string())))?;
    }
    let mut budget = config.budget.unwrap_or_default();
    if config.max_steps.is_some() {
        budget.max_steps = config.max_steps;
    }
    if budget != Budget::default() {
        value["budget"] = serde_json::to_value(budget)
            .map_err(|error| Error::from(errors::internal(error.to_string())))?;
    }
    if !config.grants.is_empty() {
        value["grants"] = json!(config.grants);
    }
    if let Some(deadlines) = &config.deadlines {
        value["deadlines"] = serde_json::to_value(deadlines)
            .map_err(|error| Error::from(errors::internal(error.to_string())))?;
    }
    serde_json::from_value(value).map_err(|error| {
        errors::validation_failed(
            "config",
            format!("the agent configuration is not valid: {error}"),
        )
        .into()
    })
}

/// A handle for one run.
#[derive(Clone)]
pub struct Run {
    engine: Arc<Engine>,
    id: RunId,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Run")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Run {
    /// The run's ID.
    pub fn id(&self) -> &RunId {
        &self.id
    }

    /// Durable events after `after`, as many as one page holds.
    pub async fn events(&self, after: u64) -> Result<EventsResult> {
        self.engine.events(&self.id, after, None, None).await
    }

    /// Every event from the start: durable replay, then live, with ephemeral events.
    pub async fn subscribe(&self) -> Result<Subscription> {
        self.engine.subscribe(&self.id, 0).await
    }

    /// The requests that wait for the host.
    pub async fn pending(&self) -> Result<Vec<PendingRequest>> {
        self.engine.pending(&self.id).await
    }

    /// Answer a pending request.
    pub async fn resolve(
        &self,
        request: &RequestId,
        response: ResolveResponse,
    ) -> Result<reins_protocol::host::ResolveResult> {
        self.engine.resolve(&self.id, request, response).await
    }

    /// Send a signal (the controller must support `signal`).
    pub async fn signal(&self, input: Value) -> Result<SignalResult> {
        self.engine.signal(&self.id, input).await
    }

    /// Cancel the run.
    pub async fn cancel(&self, reason: Option<String>) -> Result<RunSnapshot> {
        self.engine.cancel(&self.id, reason).await
    }

    /// The result once the run has ended or waits for the host (`awaiting_approval`,
    /// `awaiting_input`); `pending` then lists what it waits for.
    pub async fn result(&self) -> Result<ResultResult> {
        loop {
            let result = self.engine.result(&self.id, Some(MAX_WAIT_MS)).await?;
            if result.status != RunStatus::Running {
                return Ok(result);
            }
        }
    }
}
