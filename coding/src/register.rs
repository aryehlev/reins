//! Registration of the built-in controllers `coding.repair` and `coding.review`.
//!
//! Two ways, depending on where a run's tools come from:
//!
//! * [`register`]: the engine's own factories. The engine constructs a built-in from
//!   `config.controller.options` alone, so a factory knows only the tool specifications it was
//!   given when it was registered: the engine's static tools.
//! * [`builtin`], from an [`Extensions`](reins_core::extensions::Extensions) resolver whose runs
//!   get tools per run (a host's `provides.tools`, worker or MCP tools): its `controller(run)`
//!   sees the run and can build the controller with the specifications of exactly the run's
//!   tools. A factory registered with [`register`] does not see such tools: an evidence name of
//!   one maps to the `check` tool (see [`checks`](crate::checks)), and the loop then stops with
//!   `blocked`, `data.reason` `check_unavailable`, when that check cannot run. See
//!   `docs/missing-primitives.md`.

use std::sync::Arc;

use reins_core::controller::{Controller, ControllerFactory};
use reins_core::EngineBuilder;
use reins_protocol::common::ToolSpec;
use reins_protocol::ErrorObject;
use serde_json::{Map, Value};

use crate::repair::{Repair, REPAIR};
use crate::review::{Review, REVIEW};

/// Register the controller factories [`REPAIR`] (`coding.repair`) and [`REVIEW`]
/// (`coding.review`) on an engine builder.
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
