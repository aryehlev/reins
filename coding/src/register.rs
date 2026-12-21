//! Registration of the built-in controllers `coding.repair` and `coding.review`.
//!
//! Three ways, depending on where a run's tools come from:
//!
//! * [`register_run_aware`] (revision 1.4, the one to use): run-aware factories. The engine
//!   calls them after it resolved the run's tools, whatever their origin (the engine's own, a
//!   host's `provides.tools`, worker or MCP tools), with the run's options, the specifications of
//!   exactly the run's tools and its gate ([`ControllerSetup`]).
//! * [`register`]: factories over options alone. A factory knows only the tool specifications it
//!   was given when it was registered: the engine's static tools. It does not see tools a run
//!   gets otherwise: an evidence name of one maps to the `check` tool (see
//!   [`checks`](crate::checks)), and the loop then stops with `blocked`, `data.reason`
//!   `check_unavailable`, when that check cannot run. Kept for existing callers.
//! * [`builtin`], from an [`Extensions`](reins_core::extensions::Extensions) resolver: its
//!   `controller(run)` sees the run and can build the controller with the specifications of the
//!   run's tools.

use std::sync::Arc;

use reins_core::controller::{
    Controller, ControllerFactory, ControllerSetup, RunControllerFactory,
};
use reins_core::EngineBuilder;
use reins_protocol::common::ToolSpec;
use reins_protocol::ErrorObject;
use serde_json::{Map, Value};

use crate::repair::{Repair, REPAIR};
use crate::review::{Review, REVIEW};

/// Register the run-aware factories of [`REPAIR`] (`coding.repair`) and [`REVIEW`]
/// (`coding.review`) on an engine builder (revision 1.4).
///
/// A run selects one with `config.controller = {"kind": "builtin", "name": "coding.repair",
/// "options": {...}}`. When the run starts and whenever it is recovered, the engine resolves the
/// run's tools and then calls the factory with the run's options, the specifications of exactly
/// the run's tools and its gate ([`ControllerSetup`]): the loop knows every tool the run has,
/// whatever serves it, and each name of `verify.require` whose evidence one of them produces
/// becomes a check of the loop ([`Repair::gate`]). Bad options refuse `start` with
/// `validation_failed` (stage `config`).
#[must_use]
pub fn register_run_aware(builder: EngineBuilder) -> EngineBuilder {
    builder
        .run_controller_factory(REPAIR, repair_run_factory(None))
        .run_controller_factory(REVIEW, review_run_factory())
}

/// The run-aware factory of `coding.repair` (revision 1.4): the loop from the run's options
/// (`defaults` when the run has none; `None` is `{}`), over the run's tools, with the run's gate
/// names its tools produce as further checks.
pub fn repair_run_factory(defaults: Option<Map<String, Value>>) -> Arc<RunControllerFactory> {
    Arc::new(
        move |setup: ControllerSetup<'_>| -> Result<Arc<dyn Controller>, ErrorObject> {
            Repair::from_options(setup.options.or(defaults.as_ref()))?
                .tools(setup.tools)
                .gate(setup.verify_require().iter().map(|name| name.as_str()))
                .build()
        },
    )
}

/// The run-aware factory of `coding.review` (revision 1.4): the reviewer from the run's options,
/// over the run's tools.
pub fn review_run_factory() -> Arc<RunControllerFactory> {
    Arc::new(
        |setup: ControllerSetup<'_>| -> Result<Arc<dyn Controller>, ErrorObject> {
            Review::from_options(setup.options)?
                .tools(setup.tools)
                .build()
        },
    )
}

/// Register the controller factories [`REPAIR`] (`coding.repair`) and [`REVIEW`]
/// (`coding.review`) on an engine builder, over options alone. Prefer
/// [`register_run_aware`].
///
/// A run selects one with `config.controller = {"kind": "builtin", "name": "coding.repair",
/// "options": {...}}`; the factory builds the controller from `options`
/// (`repair-options.schema.json`, `review-options.schema.json`) when the run starts and whenever
/// it is recovered. `specs` are the specifications of the tools the engine offers (from
/// `Tool::spec()`): the protocol gives a controller no way to learn them, and the engine gives a
/// factory nothing but the options, so the factories capture them here. Tools a run gets from an
/// [`Extensions`](reins_core::extensions::Extensions) resolver are not among them; build the
/// controller with [`builtin`] in the resolver for those (see the [module documentation](self)).
/// Bad options refuse `start` with `validation_failed` (stage `config`).
#[must_use]
pub fn register(builder: EngineBuilder, specs: &[ToolSpec]) -> EngineBuilder {
    builder
        .controller_factory(REPAIR, repair_factory(specs))
        .controller_factory(REVIEW, review_factory(specs))
}

/// Build the built-in `name` (`coding.repair` or `coding.review`) for one run, from its options
/// (`config.controller.options`) and the specifications of the run's tools; `None` for any
/// other name. For an [`Extensions`](reins_core::extensions::Extensions) resolver:
///
/// ```
/// use std::sync::Arc;
/// use async_trait::async_trait;
/// use reins_core::controller::Controller;
/// use reins_core::extensions::{Extensions, RunInfo};
/// use reins_protocol::common::ToolSpec;
/// use reins_protocol::ErrorObject;
///
/// struct Resolver {
///     /// The specifications of the tools every run may name (static and per run).
///     specs: Vec<ToolSpec>,
/// }
///
/// #[async_trait]
/// impl Extensions for Resolver {
///     async fn controller(
///         &self,
///         run: RunInfo<'_>,
///     ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
///         // Only the tools the run lists.
///         let tools = run.config.tools.clone().unwrap_or_default();
///         let specs: Vec<ToolSpec> = self
///             .specs
///             .iter()
///             .filter(|spec| tools.contains(&spec.name))
///             .cloned()
///             .collect();
///         let options = run.config.controller.options.as_ref();
///         reins_coding::register::builtin(run.controller.as_str(), options, &specs).transpose()
///     }
/// }
/// # let _ = Resolver { specs: Vec::new() };
/// ```
pub fn builtin(
    name: &str,
    options: Option<&Map<String, Value>>,
    specs: &[ToolSpec],
) -> Option<Result<Arc<dyn Controller>, ErrorObject>> {
    match name {
        REPAIR => {
            Some(Repair::from_options(options).and_then(|repair| repair.tools(specs).build()))
        }
        REVIEW => {
            Some(Review::from_options(options).and_then(|review| review.tools(specs).build()))
        }
        _ => None,
    }
}

/// The factory of `coding.repair` over these tool specifications.
pub fn repair_factory(specs: &[ToolSpec]) -> Arc<ControllerFactory> {
    let specs = specs.to_vec();
    Arc::new(
        move |options: Option<&Map<String, Value>>| -> Result<Arc<dyn Controller>, ErrorObject> {
            Repair::from_options(options)?.tools(&specs).build()
        },
    )
}

/// The factory of `coding.review` over these tool specifications.
pub fn review_factory(specs: &[ToolSpec]) -> Arc<ControllerFactory> {
    let specs = specs.to_vec();
    Arc::new(
        move |options: Option<&Map<String, Value>>| -> Result<Arc<dyn Controller>, ErrorObject> {
            Review::from_options(options)?.tools(&specs).build()
        },
    )
}
