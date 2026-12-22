//! Per-run resolution of extensions: where the controller, tools, model providers, host and
//! worker policies and context builders of a run come from.
//!
//! An [`Engine`](crate::engine::Engine) has static registrations made with its builder: native
//! controllers (as [`ControllerFactory`]s), tools, providers, policies and builders. That is
//! enough for an application that links everything in. A runtime process that serves hosts and
//! workers needs more (specification sections 8.2, 8.12 and 9): a controller of kind `host` or
//! `worker`, the tools a host announced under `provides` on its connection, the worker processes
//! of `config.workers`, tools discovered at run time (for example over MCP). An [`Extensions`]
//! resolver supplies them.
//!
//! # When the engine asks
//!
//! Every time a run becomes active in an engine: at `start`, before the run is created, and when
//! a stored run is recovered (`resume`, `resolve`, `signal`, [`recover_all`]), possibly in another
//! process than the one that started it. The engine first calls [`Extensions::open`] (start the
//! workers of `config.workers`, look up the host connection), then asks for the controller and for
//! every tool, provider, policy and builder the configuration names. Whatever the resolver does
//! not supply (`None`) comes from the engine's static registrations; a built-in controller is
//! constructed by its factory with `config.controller.options` (section 9). The run keeps what was
//! resolved while it is active here. When the run ends, is given up after a store failure or
//! another engine's change, or the engine shuts down, the engine calls [`Extensions::close`].
//!
//! At `start` a reference that cannot be resolved refuses the run with `validation_failed` (stage
//! `config`). At recovery a controller that cannot be resolved fails the recovery with `internal`;
//! a tool, provider or policy that cannot be resolved there is missing for the run (a tool action
//! then gets `not_found`, a model action `model_failed`, a host policy denies), as it would be
//! with a configuration the recovering process does not serve.
//!
//! [`recover_all`]: crate::engine::Engine::recover_all

use std::sync::Arc;

use async_trait::async_trait;
use reins_protocol::config::RunConfig;
use reins_protocol::host::Task;
use reins_protocol::ident::{Name, RunId};
use reins_protocol::ErrorObject;

use crate::context::ContextBuilder;
use crate::controller::Controller;
use crate::error::errors;
use crate::model::ModelProvider;
use crate::observer::Observer;
use crate::policy::Policy;
use crate::tool::Tool;

pub use crate::controller::ControllerFactory;

/// The run a resolver is asked about.
#[derive(Clone, Copy, Debug)]
pub struct RunInfo<'a> {
    /// The run.
    pub run: &'a RunId,
    /// The task as given to `start`.
    pub task: &'a Task,
    /// The configuration as given to `start`.
    pub config: &'a RunConfig,
    /// The effective controller name: `task.controller`, else `config.controller.name`.
    pub controller: &'a Name,
    /// False at `start`, true when a stored run is recovered.
    pub recovering: bool,
    /// The parent, when the run is a child run (revision 1.4). A child is opened like any run of
    /// its configuration; a resolver that decides by where a run came from can follow the
    /// parent.
    pub parent: Option<&'a RunId>,
}

/// Supplies the extensions of a run. See the module documentation. Every method has a default:
/// a resolver implements only what it serves.
#[async_trait]
pub trait Extensions: Send + Sync {
    /// The run becomes active in this engine. Start what it needs here (the processes of
    /// `config.workers`). An error refuses `start` (conventionally `validation_failed` with stage
    /// `config`) or fails the recovery; one that may pass is retryable, and the supervisor of a
    /// parent run then tries again to recover its child. A future that is dropped before it is
    /// ready, because the engine shuts down or another one took the run over, has opened nothing:
    /// it stops what it started, and no [`close`](Self::close) follows.
    ///
    /// This and the methods that supply the extensions are called on the task of the host
    /// operation that needs the run (`start`, `resume`, `recover_all`, ...), so a resolver may
    /// tell by a value local to that task where the operation came from. A run the engine recovers
    /// by itself (a child, or a run it gave up while the store was unavailable) is opened on a
    /// task of the engine.
    ///
    /// The default accepts every run without `config.workers` and refuses the others, since it
    /// runs no processes.
    async fn open(&self, run: RunInfo<'_>) -> Result<(), ErrorObject> {
        if run
            .config
            .workers
            .as_ref()
            .is_some_and(|workers| !workers.is_empty())
        {
            return Err(errors::validation_failed(
                "config",
                "this engine runs no worker processes (no resolver serves config.workers)",
            ));
        }
        Ok(())
    }

    /// The controller, for `config.controller` of any kind. `Ok(None)`: the engine uses its own
    /// factory of that name, for kind `builtin` only.
    async fn controller(
        &self,
        _run: RunInfo<'_>,
    ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
        Ok(None)
    }

    /// A tool `config.tools` lists. `None`: the engine's registration of that name.
    async fn tool(&self, _run: RunInfo<'_>, _name: &Name) -> Option<Arc<dyn Tool>> {
        None
    }

    /// A model provider a model binding names. `None`: the engine's registration.
    async fn model_provider(
        &self,
        _run: RunInfo<'_>,
        _name: &Name,
    ) -> Option<Arc<dyn ModelProvider>> {
        None
    }

    /// The host policy `config.policy` names. `None`: the engine's registration.
    async fn policy(&self, _run: RunInfo<'_>, _name: &Name) -> Option<Arc<dyn Policy>> {
        None
    }

    /// The policy `name` that the worker `worker` of `config.workers` serves, when
    /// `config.policy` is of kind `worker` (revision 1.4). The engine has no registrations of
    /// worker policies: `None` refuses the run at `start` (`validation_failed`, stage `config`,
    /// path `/config/policy/name`) and, at recovery, the policy is missing and denies every
    /// action. A policy whose worker went away answers `deny` itself.
    async fn worker_policy(
        &self,
        _run: RunInfo<'_>,
        _worker: &Name,
        _name: &Name,
    ) -> Option<Arc<dyn Policy>> {
        None
    }

    /// The context builder `config.context` names (`default` when it names none). `None`: the
    /// engine's registration.
    async fn context_builder(
        &self,
        _run: RunInfo<'_>,
        _name: &Name,
    ) -> Option<Arc<dyn ContextBuilder>> {
        None
    }

    /// The observers of the run, each with the name it is served under (revision 1.4, section
    /// 7.9): a host's observers for the runs it serves, a worker's for the runs whose
    /// `config.workers` names it. The engine asks once per activation, after the other
    /// extensions, and dispatches each committed event of the run to them, redacted as for the
    /// engine's own observers ([`EngineBuilder::observer`](crate::engine::EngineBuilder::observer)).
    /// An error refuses `start` with `validation_failed`, stage `config`, and the error as
    /// `data.cause`; at a recovery, where nothing can be refused, the run has no observers of the
    /// resolver. Default: none.
    async fn observers(
        &self,
        _run: RunInfo<'_>,
    ) -> Result<Vec<(Name, Arc<dyn Observer>)>, ErrorObject> {
        Ok(Vec::new())
    }

    /// The run is no longer active in this engine: it ended, another engine took it over, a store
    /// failure stopped it here, or the engine shut down. Stop what [`open`](Extensions::open)
    /// started. Called at most once per `open`, from a task of its own. An engine that is dropped
    /// without [`shutdown`](crate::engine::Engine::shutdown) calls it only when a Tokio runtime is
    /// still available.
    async fn close(&self, _run: &RunId) {}
}

/// The resolver of an engine built without one: the static registrations only.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticOnly;

impl Extensions for StaticOnly {}
