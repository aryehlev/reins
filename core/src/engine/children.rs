//! Child runs (revision 1.4; specification sections 6.4, 10.8, 10.9 and 10.11).
//!
//! A `spawn` decision moves the parent to [`Phase::Act`] like any other action (write P0). The
//! driver then executes it in three stages, each one commit, planning under the run's lock and
//! performing without it:
//!
//! 1. **Plan** (write P1, or P1' when the spawn is refused). [`precheck`] and [`plan`] check
//!    every specification in the order of section 10.11 and fix, for each child, its run ID
//!    ([`child_run_id`]), its controller and capabilities, its budget ([`shares`]), its grants
//!    and the revision of the parent's default workspace it starts from. The children are
//!    recorded as [`ChildState::Planned`], which reserves their budgets; the phase does not
//!    change. A recovery creates the children from this plan and never plans again.
//! 2. **Create** (write W1, once per child, in order). The child's first record is built from
//!    the plan alone ([`child_start`]) and created in the store without a lease, together with
//!    the marks [`EngineBuilder::inherited_marks`](super::EngineBuilder::inherited_marks) names,
//!    copied from the parent. A run that exists under the derived ID counts as created when its
//!    `parent` link is this spawn's (a W1 executed again); any other run is never touched, and
//!    the child is failed with `conflict` (`run_exists`).
//! 3. **Outcome** (write P2). The children become waiting, then admitted while the parent has
//!    slots ([`ChildSettings::slots`]); the parent's log gets one `child.started` per created
//!    child; the controller receives the `spawn` event.
//!
//! The supervisor ([`Inner::supervise`]) runs in the parent's timer every
//! [`watch_ms`](super::EngineBuilder::watch_ms) while the parent has children that have not
//! ended or waits in a `join`, and at once when children were admitted or a child this engine
//! drives ended. It activates the admitted children that are `running` and that nobody drives
//! (write A1: the existing recovery, which commits nothing and emits no `run.resumed` for a child
//! that was never driven), at most [`engine_active`](ChildSettings::engine_active) at once in one
//! engine, and leaves a child whose activation fails for a passing reason to a later tick; it
//! observes the children that ended (write W3: `child.finished`, the child's usage
//! replaces its reservation, waiting children are admitted) and completes a `join` once its
//! children have ended (write W5), building each `ChildResult` from the child's final record. A
//! `join` itself (write J0) is decided by the reducer alone.
//!
//! Who drives what: the parent, the engine that holds its lease (only it supervises); an admitted
//! child, the engine that activates it, and afterwards whichever engine holds its lease; a child
//! that waits for a slot, nobody: every recovery reads the parent's record first, a waiting child
//! is not made active (`resume` changes nothing for it), and a `signal` to it is queued in its
//! stored record, due at its first decision.
//!
//! When a run ends, however it ends, the engine that committed its end cancels each of its
//! children that has not ended (write C1, [`Inner::cascade`]), with the reason
//! [`parent_ended`]. Two more mechanisms cover an engine that stopped in between: the timer of a
//! running child watches its parent and cancels the child when the parent ended (write C2,
//! [`Inner::watch_parent`]), and a recovery of a child whose parent ended cancels it instead.
//! `resume` of a final parent cancels its children that have not ended as well.

use std::collections::{BTreeSet, HashMap};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{Budget, RunStatus, TerminalStatus, Usage, WorkspaceKind};
use reins_protocol::config::{ControllerKind, RunConfig};
use reins_protocol::controller::{Action, ChildResult, ChildSpec, Joined};
use reins_protocol::host::Task;
use reins_protocol::ident::{EffectId, Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;
use tokio::sync::MutexGuard;

use super::driver::Flow;
use super::guard::CatchUnwind;
use super::{check_marks, workspace_spec, Activation, ActiveRun, Cell, Inner};
use crate::error::errors;
use crate::extensions::RunInfo;
use crate::ids::{child_run_id, scoped, ScopedKind};
use crate::record::{
    ChildPlan, ChildRecord, ChildState, ParentLink, Phase, Reservation, RunRecord, WorkspaceRecord,
};
use crate::reducer::{self, Input, NewRun};
use crate::store::{ArtifactRecord, Commit, LeaseChange, StoreError};
use crate::workspace::RevisionSource;

/// The hook of [`EngineBuilder::inherited_marks`](super::EngineBuilder::inherited_marks): the
/// names of the marks a child run copies from its parent, given the child's configuration.
pub type InheritedMarks = dyn Fn(&RunConfig) -> Vec<String> + Send + Sync;

/// The engine's bounds on child runs (revision 1.4; specification sections 10.8 and 10.11).
///
/// Every number has a default and bounds; [`EngineBuilder::children`](super::EngineBuilder::children)
/// clamps a value into its bounds. The names of the members are the runtime settings
/// `children.<member>`, which is also what `data.bound` of a refusal says (section 4.3).
///
/// ```
/// use reins_core::engine::ChildSettings;
///
/// let settings = ChildSettings::default().with_per_spawn(1_000).clamped();
/// assert_eq!(settings.per_spawn, *ChildSettings::PER_SPAWN.end());
/// assert!(settings.enabled);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChildSettings {
    /// Whether the engine offers the capability `children` (`children.enabled`). Default: true.
    pub enabled: bool,
    /// The most children one `spawn` creates (`children.per_spawn`).
    pub per_spawn: u64,
    /// The most children one run creates over its life, refused spawns not counted
    /// (`children.per_run`). It bounds `RunRecord::children`.
    pub per_run: u64,
    /// The largest depth of a child: the children of a run without a parent have depth 1, and a
    /// run at this depth cannot spawn (`children.depth`).
    pub depth: u64,
    /// The most children of one parent admitted at once; the parent's `max_concurrency`, when it
    /// has one, admits fewer (`children.concurrency`).
    pub concurrency: u64,
    /// The most child runs one engine drives at once (`children.engine_active`): the supervisor
    /// activates admitted children only while fewer are active in the engine, and leaves the
    /// others to a later tick or another engine. A host operation on a child (`resume`,
    /// `resolve`, `signal`, `recover_all`) is not refused by it.
    pub engine_active: u64,
    /// The largest serialized `finish` output of a child run, in bytes; a larger one fails the
    /// child with `controller_failed` (`children.output_bytes`).
    pub output_bytes: u64,
    /// The largest serialized value of a `join` event, in bytes; a larger join is refused with
    /// `too_large` and joins nothing (`children.join_bytes`).
    pub join_bytes: u64,
}

impl ChildSettings {
    /// Default of [`per_spawn`](Self::per_spawn).
    pub const DEFAULT_PER_SPAWN: u64 = 8;
    /// Bounds of [`per_spawn`](Self::per_spawn).
    pub const PER_SPAWN: RangeInclusive<u64> = 1..=64;
    /// Default of [`per_run`](Self::per_run).
    pub const DEFAULT_PER_RUN: u64 = 32;
    /// Bounds of [`per_run`](Self::per_run).
    pub const PER_RUN: RangeInclusive<u64> = 1..=256;
    /// Default of [`depth`](Self::depth).
    pub const DEFAULT_DEPTH: u64 = 2;
    /// Bounds of [`depth`](Self::depth).
    pub const DEPTH: RangeInclusive<u64> = 1..=8;
    /// Default of [`concurrency`](Self::concurrency).
    pub const DEFAULT_CONCURRENCY: u64 = 4;
    /// Bounds of [`concurrency`](Self::concurrency).
    pub const CONCURRENCY: RangeInclusive<u64> = 1..=64;
    /// Default of [`engine_active`](Self::engine_active).
    pub const DEFAULT_ENGINE_ACTIVE: u64 = 64;
    /// Bounds of [`engine_active`](Self::engine_active).
    pub const ENGINE_ACTIVE: RangeInclusive<u64> = 1..=1_024;
    /// Default of [`output_bytes`](Self::output_bytes): 1 MiB.
    pub const DEFAULT_OUTPUT_BYTES: u64 = 1_048_576;
    /// Bounds of [`output_bytes`](Self::output_bytes).
    pub const OUTPUT_BYTES: RangeInclusive<u64> = 1_024..=8_388_608;
    /// Default of [`join_bytes`](Self::join_bytes): 8 MiB.
    pub const DEFAULT_JOIN_BYTES: u64 = 8_388_608;
    /// Bounds of [`join_bytes`](Self::join_bytes).
    pub const JOIN_BYTES: RangeInclusive<u64> = 65_536..=12_582_912;

    /// The runtime setting of [`per_spawn`](Self::per_spawn), as `data.bound` names it.
    pub const PER_SPAWN_BOUND: &'static str = "children.per_spawn";
    /// The runtime setting of [`per_run`](Self::per_run).
    pub const PER_RUN_BOUND: &'static str = "children.per_run";
    /// The runtime setting of [`depth`](Self::depth).
    pub const DEPTH_BOUND: &'static str = "children.depth";
    /// The runtime setting of [`output_bytes`](Self::output_bytes).
    pub const OUTPUT_BOUND: &'static str = "children.output_bytes";
    /// The runtime setting of [`join_bytes`](Self::join_bytes).
    pub const JOIN_BOUND: &'static str = "children.join_bytes";

    /// The same settings with `enabled` set.
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// The same settings with `per_spawn` set (clamped when the engine is built).
    #[must_use]
    pub fn with_per_spawn(mut self, count: u64) -> Self {
        self.per_spawn = count;
        self
    }

    /// The same settings with `per_run` set (clamped when the engine is built).
    #[must_use]
    pub fn with_per_run(mut self, count: u64) -> Self {
        self.per_run = count;
        self
    }

    /// The same settings with `depth` set (clamped when the engine is built).
    #[must_use]
    pub fn with_depth(mut self, depth: u64) -> Self {
        self.depth = depth;
        self
    }

    /// The same settings with `concurrency` set (clamped when the engine is built).
    #[must_use]
    pub fn with_concurrency(mut self, count: u64) -> Self {
        self.concurrency = count;
        self
    }

    /// The same settings with `engine_active` set (clamped when the engine is built).
    #[must_use]
    pub fn with_engine_active(mut self, count: u64) -> Self {
        self.engine_active = count;
        self
    }

    /// The same settings with `output_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_output_bytes(mut self, bytes: u64) -> Self {
        self.output_bytes = bytes;
        self
    }

    /// The same settings with `join_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_join_bytes(mut self, bytes: u64) -> Self {
        self.join_bytes = bytes;
        self
    }

    /// Every number moved into its bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        let clamp =
            |value: u64, bounds: &RangeInclusive<u64>| value.clamp(*bounds.start(), *bounds.end());
        Self {
            enabled: self.enabled,
            per_spawn: clamp(self.per_spawn, &Self::PER_SPAWN),
            per_run: clamp(self.per_run, &Self::PER_RUN),
            depth: clamp(self.depth, &Self::DEPTH),
            concurrency: clamp(self.concurrency, &Self::CONCURRENCY),
            engine_active: clamp(self.engine_active, &Self::ENGINE_ACTIVE),
            output_bytes: clamp(self.output_bytes, &Self::OUTPUT_BYTES),
            join_bytes: clamp(self.join_bytes, &Self::JOIN_BYTES),
        }
    }

    /// How many children of a parent with the limits `budget` may be admitted at once: its
    /// `max_concurrency`, at most [`concurrency`](Self::concurrency) (section 10.8: a runtime may
    /// admit fewer).
    pub fn slots(&self, budget: Option<&Budget>) -> u64 {
        budget
            .and_then(|budget| budget.max_concurrency)
            .unwrap_or(u64::MAX)
            .min(self.concurrency)
    }
}

impl Default for ChildSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            per_spawn: Self::DEFAULT_PER_SPAWN,
            per_run: Self::DEFAULT_PER_RUN,
            depth: Self::DEFAULT_DEPTH,
            concurrency: Self::DEFAULT_CONCURRENCY,
            engine_active: Self::DEFAULT_ENGINE_ACTIVE,
            output_bytes: Self::DEFAULT_OUTPUT_BYTES,
            join_bytes: Self::DEFAULT_JOIN_BYTES,
        }
    }
}

// --------------------------------------------------------------------------- budgets (C4)

/// A limit of section 10.8 that a child cannot be given (check 5 of section 10.11).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShareRefused {
    /// The index of the child's specification.
    pub(crate) index: usize,
    /// The member of `Budget`.
    pub(crate) member: &'static str,
    /// True when the child's value is a share: its specification does not name the limit.
    pub(crate) share: bool,
    /// The largest value the parent could give.
    pub(crate) limit: f64,
}

/// The first refusal: the lowest index.
fn first(a: Option<ShareRefused>, b: Option<ShareRefused>) -> Option<ShareRefused> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.index < a.index { b } else { a }),
        (a, b) => a.or(b),
    }
}

/// The values of an integer limit (`max_steps`, `max_tokens`) for each child: the parent's
/// `max` less what it used and reserved, and less `keep` for itself. A child that names a value
/// gets it capped by what is left, in the order of the specifications; the others get an equal
/// share, of which the parent keeps one. A parent without the limit gives what the
/// specifications name.
fn integer_shares(
    member: &'static str,
    max: Option<u64>,
    used: u64,
    keep: u64,
    asked: &[Option<u64>],
) -> Result<Vec<Option<u64>>, ShareRefused> {
    let Some(max) = max else {
        return Ok(asked.to_vec());
    };
    let mut rest = max.saturating_sub(used).saturating_sub(keep);
    let mut values = vec![None; asked.len()];
    let mut refused = None;
    for (index, value) in asked.iter().enumerate() {
        let Some(value) = value else { continue };
        let given = (*value).min(rest);
        if given < 1 && refused.is_none() {
            refused = Some(ShareRefused {
                index,
                member,
                share: false,
                limit: rest as f64,
            });
        }
        values[index] = Some(given);
        rest -= given;
    }
    let unnamed: Vec<usize> = (0..asked.len()).filter(|i| asked[*i].is_none()).collect();
    if let Some(first_unnamed) = unnamed.first() {
        let share = rest / (unnamed.len() as u64 + 1);
        if share < 1 {
            let short = ShareRefused {
                index: *first_unnamed,
                member,
                share: true,
                limit: rest as f64,
            };
            refused = first(refused, Some(short));
        }
        for index in &unnamed {
            values[*index] = Some(share);
        }
    }
    match refused {
        Some(refused) => Err(refused),
        None => Ok(values),
    }
}

/// [`integer_shares`] for `max_cost_usd`, divided without rounding. Its minimum is 0: a child
/// may ask for 0, but a value capped to nothing, or a share of nothing, refuses the spawn.
fn cost_shares(
    max: Option<f64>,
    used: f64,
    asked: &[Option<f64>],
) -> Result<Vec<Option<f64>>, ShareRefused> {
    const MEMBER: &str = "max_cost_usd";
    let Some(max) = max else {
        return Ok(asked.to_vec());
    };
    let mut rest = (max - used).max(0.0);
    let mut values = vec![None; asked.len()];
    let mut refused = None;
    for (index, value) in asked.iter().enumerate() {
        let Some(value) = value else { continue };
        let given = value.min(rest);
        if given <= 0.0 && given < *value && refused.is_none() {
            refused = Some(ShareRefused {
                index,
                member: MEMBER,
                share: false,
                limit: rest,
            });
        }
        values[index] = Some(given);
        rest = (rest - given).max(0.0);
    }
    let unnamed: Vec<usize> = (0..asked.len()).filter(|i| asked[*i].is_none()).collect();
    if let Some(first_unnamed) = unnamed.first() {
        let share = rest / (unnamed.len() as f64 + 1.0);
        if share <= 0.0 {
            let short = ShareRefused {
                index: *first_unnamed,
                member: MEMBER,
                share: true,
                limit: rest,
            };
            refused = first(refused, Some(short));
        }
        for index in &unnamed {
            values[*index] = Some(share);
        }
    }
    match refused {
        Some(refused) => Err(refused),
        None => Ok(values),
    }
}

/// The budget of each child of a `spawn` (section 10.8, revision 1.4), from the parent's limits
/// `parent`, what counts as used against them (`used`: its usage, that of its ended children
/// and what its other children hold in reserve) and its active time `elapsed_ms`, for the
/// budgets the specifications name (`asked`, in order).
///
/// * `max_steps`, `max_tokens` and `max_cost_usd`: the value named, capped by what the parent
///   has left, in the order of the specifications; otherwise an equal share of what is left
///   then, of which the parent keeps one share, and for `max_steps` also two steps (to join and
///   to act on the join).
/// * `max_elapsed_ms`: the value named, capped by the parent's remaining active time, or that
///   time. It is not divided: children run while the parent's time counts.
/// * `max_concurrency`: the value named, capped by the parent's, or the parent's.
///
/// A limit the parent does not have is what the specification names, or absent. The first
/// value below its minimum, in the order of the members of `Budget` and then of the children,
/// refuses the spawn.
pub(crate) fn shares(
    parent: Option<&Budget>,
    used: Reservation,
    elapsed_ms: u64,
    asked: &[Option<Budget>],
) -> Result<Vec<Option<Budget>>, ShareRefused> {
    let member = |pick: fn(&Budget) -> Option<u64>| -> Vec<Option<u64>> {
        asked
            .iter()
            .map(|budget| budget.as_ref().and_then(pick))
            .collect()
    };
    let steps = integer_shares(
        "max_steps",
        parent.and_then(|budget| budget.max_steps),
        used.steps,
        2,
        &member(|budget| budget.max_steps),
    )?;
    let tokens = integer_shares(
        "max_tokens",
        parent.and_then(|budget| budget.max_tokens),
        used.tokens,
        0,
        &member(|budget| budget.max_tokens),
    )?;
    let elapsed = {
        let asked = member(|budget| budget.max_elapsed_ms);
        match parent.and_then(|budget| budget.max_elapsed_ms) {
            None => asked,
            Some(max) => {
                let remaining = max.saturating_sub(elapsed_ms);
                let mut values = Vec::with_capacity(asked.len());
                for (index, value) in asked.iter().enumerate() {
                    let given = value.map_or(remaining, |value| value.min(remaining));
                    if given < 1 {
                        return Err(ShareRefused {
                            index,
                            member: "max_elapsed_ms",
                            share: value.is_none(),
                            limit: remaining as f64,
                        });
                    }
                    values.push(Some(given));
                }
                values
            }
        }
    };
    let cost = cost_shares(
        parent.and_then(|budget| budget.max_cost_usd),
        used.cost_usd,
        &asked
            .iter()
            .map(|budget| budget.as_ref().and_then(|budget| budget.max_cost_usd))
            .collect::<Vec<_>>(),
    )?;
    let concurrency = {
        let asked = member(|budget| budget.max_concurrency);
        match parent.and_then(|budget| budget.max_concurrency) {
            None => asked,
            Some(max) => asked
                .iter()
                .map(|value| Some(value.map_or(max, |value| value.min(max))))
                .collect(),
        }
    };
    Ok((0..asked.len())
        .map(|index| {
            let budget = Budget {
                max_steps: steps[index],
                max_tokens: tokens[index],
                max_elapsed_ms: elapsed[index],
                max_cost_usd: cost[index],
                max_concurrency: concurrency[index],
            };
            (budget != Budget::default()).then_some(budget)
        })
        .collect())
}

// --------------------------------------------------------------------------- the plan (C2-C5)

/// `validation_failed` with `data.reason` `fan_out` (check 1 of section 10.11).
fn fan_out(path: &str, bound: &str, limit: u64, size: u64) -> ErrorObject {
    errors::action_refused(
        path,
        "fan_out",
        format!("the spawn would reach {size} where {bound} allows {limit}"),
    )
    .with_data("bound", bound)
    .with_data("limit", limit)
    .with_data("size", size)
}

/// `validation_failed` with `data.reason` `budget` (check 5 of section 10.11).
fn budget_refused(refused: &ShareRefused) -> ErrorObject {
    let (path, message) = if refused.share {
        (
            format!("/children/{}", refused.index),
            format!(
                "an equal share of what the parent has left of {} is below its minimum",
                refused.member
            ),
        )
    } else {
        (
            format!("/children/{}/budget/{}", refused.index, refused.member),
            format!(
                "the parent cannot give the child its {}: what it has left is below the minimum",
                refused.member
            ),
        )
    };
    errors::action_refused(&path, "budget", message)
        .with_data("bound", refused.member)
        .with_data("limit", errors::number(refused.limit))
}

/// The controller a child specification names, else the parent's.
fn controller_of(record: &RunRecord, spec: &ChildSpec) -> Name {
    spec.controller
        .clone()
        .unwrap_or_else(|| record.controller.clone())
}

/// Checks 1 to 3 of section 10.11, which read the parent's record only: the fan-out bounds,
/// unique keys, and grants the parent holds. The first failure is the refusal.
pub(crate) fn precheck(
    record: &RunRecord,
    specs: &[ChildSpec],
    settings: &ChildSettings,
) -> Result<(), ErrorObject> {
    let count = specs.len() as u64;
    if count > settings.per_spawn {
        return Err(fan_out(
            "/children",
            ChildSettings::PER_SPAWN_BOUND,
            settings.per_spawn,
            count,
        ));
    }
    let total = record.children.len() as u64 + count;
    if total > settings.per_run {
        return Err(fan_out(
            "/children",
            ChildSettings::PER_RUN_BOUND,
            settings.per_run,
            total,
        ));
    }
    let depth = u64::from(record.depth()) + 1;
    if depth > settings.depth {
        return Err(fan_out(
            "",
            ChildSettings::DEPTH_BOUND,
            settings.depth,
            depth,
        ));
    }
    let mut keys = BTreeSet::new();
    for (index, spec) in specs.iter().enumerate() {
        if !keys.insert(spec.key.as_str()) {
            return Err(errors::action_refused(
                &format!("/children/{index}/key"),
                "duplicate_key",
                format!("the key {} is given twice", spec.key),
            ));
        }
    }
    let held = record.config.grants.as_deref().unwrap_or(&[]);
    for (index, spec) in specs.iter().enumerate() {
        for (position, grant) in spec.grants.iter().flatten().enumerate() {
            if !held.contains(grant) {
                return Err(errors::action_refused(
                    &format!("/children/{index}/grants/{position}"),
                    "grant_not_held",
                    format!("the parent does not hold the grant {}", grant.as_str()),
                ));
            }
        }
    }
    Ok(())
}

/// What a plan needs beyond the parent's record, gathered without the run's lock.
#[derive(Clone, Debug, Default)]
pub(crate) struct PlanFacts {
    /// For each controller name the specifications name: what its controller declares, `None`
    /// when the parent's controller configuration does not provide the name.
    pub(crate) controllers: HashMap<String, Option<CapabilitySet>>,
    /// For each specification, in order: whether a run that is not this spawn's child has the
    /// identifier derived for it.
    pub(crate) foreign: Vec<bool>,
    /// The revision of the parent's default workspace the children start from; `None` when the
    /// parent has no default workspace.
    pub(crate) source: Option<RevisionSource>,
    /// The parent's active time.
    pub(crate) elapsed_ms: u64,
}

/// The plan of a `spawn` (write P1): one [`ChildState::Planned`] record per specification, or
/// the `validation_failed` of the first check of section 10.11 that fails. `capabilities` is
/// the parent's negotiated set. Pure: a plan depends on the record, the settings and the facts
/// only.
pub(crate) fn plan(
    record: &RunRecord,
    effect: &EffectId,
    specs: &[ChildSpec],
    capabilities: CapabilitySet,
    settings: &ChildSettings,
    facts: &PlanFacts,
) -> Result<Vec<ChildRecord>, ErrorObject> {
    precheck(record, specs, settings)?;
    // Check 4: the controller. A child negotiates its own capabilities: the parent's,
    // intersected with what its controller declares; the base set always.
    let mut negotiated = Vec::with_capacity(specs.len());
    for (index, spec) in specs.iter().enumerate() {
        let name = controller_of(record, spec);
        match facts.controllers.get(name.as_str()).copied().flatten() {
            Some(declared) => {
                let set = CapabilitySet::base()
                    .iter()
                    .fold(capabilities.intersection(declared), CapabilitySet::with);
                negotiated.push((name, set));
            }
            None => {
                return Err(errors::action_refused(
                    &format!("/children/{index}/controller"),
                    "unknown_controller",
                    format!("the parent's controller configuration provides no controller {name}"),
                ))
            }
        }
    }
    // Check 5: the budgets.
    let asked: Vec<Option<Budget>> = specs.iter().map(|spec| spec.budget).collect();
    let budgets = shares(
        record.config.budget.as_ref(),
        record.budget_used(),
        facts.elapsed_ms,
        &asked,
    )
    .map_err(|refused| budget_refused(&refused))?;
    // Check 6: no run that is not this spawn's child has a derived identifier.
    for (index, spec) in specs.iter().enumerate() {
        if facts.foreign.get(index).copied().unwrap_or(false) {
            return Err(errors::action_refused(
                &format!("/children/{index}/key"),
                "run_exists",
                format!(
                    "a run that is not a child of this spawn has the identifier {}",
                    child_run_id(effect, &spec.key)
                ),
            ));
        }
    }
    let parent_grants = record.config.grants.clone().unwrap_or_default();
    Ok(specs
        .iter()
        .zip(negotiated)
        .zip(budgets)
        .map(|((spec, (controller, set)), budget)| {
            let plan = ChildPlan {
                controller,
                budget,
                grants: spec.grants.clone().unwrap_or_else(|| parent_grants.clone()),
                capabilities: set.to_names(),
                source: facts.source.clone(),
            };
            ChildRecord::planned(
                child_run_id(effect, &spec.key),
                spec.key.clone(),
                effect.clone(),
                plan,
            )
        })
        .collect())
}

/// The first record of a child (write W1), built from the parent's record, the child's plan
/// and its specification only, so that a W1 executed again builds the same run.
///
/// * The configuration is the parent's, with the planned budget, and the specification's
///   grants when it names any.
/// * The task is the specification's input, with the planned controller and a workspace of
///   the parent's default workspace's kind (`disposable` for a `local` one: a child never works
///   in place), its grants limited to the child's.
/// * The workspace record starts at the planned revision, which it is opened from.
pub(crate) fn child_start(parent: &RunRecord, child: &ChildRecord, spec: &ChildSpec) -> NewRun {
    let mut config = parent.config.clone();
    config.budget = child.plan.budget;
    if spec.grants.is_some() {
        config.grants = spec.grants.clone();
    }
    let workspace = child.plan.source.as_ref().and_then(|source| {
        let mut workspace_spec = match parent.workspace_record(&source.workspace) {
            Some(stored) => workspace_spec(parent, stored),
            None => parent.task.workspace.clone()?,
        };
        if workspace_spec.kind == WorkspaceKind::Local {
            workspace_spec.kind = WorkspaceKind::Disposable;
        }
        workspace_spec.grants = workspace_spec.grants.map(|grants| {
            grants
                .into_iter()
                .filter(|grant| child.plan.grants.contains(grant))
                .collect()
        });
        let mut record =
            WorkspaceRecord::new(scoped(ScopedKind::Workspace, 1), source.revision.clone());
        record.spec = Some(workspace_spec);
        record.source = Some(source.clone());
        Some(record)
    });
    let mut task = Task::new(spec.input.clone());
    task.workspace = workspace.as_ref().and_then(|record| record.spec.clone());
    task.controller = Some(child.plan.controller.clone());
    NewRun {
        run: child.run.clone(),
        task,
        config,
        controller: child.plan.controller.clone(),
        capabilities: CapabilitySet::from_names(&child.plan.capabilities),
        workspace,
        parent: Some(ParentLink::new(
            parent.run.clone(),
            child.key.clone(),
            child.effect.clone(),
            parent.depth() + 1,
        )),
    }
}

/// Whether the stored record `record` is that of the child `link` names.
fn linked(record: &Value, link: &ParentLink) -> bool {
    record
        .get("parent")
        .and_then(|value| serde_json::from_value::<ParentLink>(value.clone()).ok())
        .is_some_and(|found| &found == link)
}

/// Why a stage of a `spawn` could not be completed.
enum Failure {
    /// The store failed for a run.
    Store(StoreError, RunId),
    /// The run fails with this error.
    Run(ErrorObject),
}

/// What the supervisor observed of a child that ended (write W3).
struct ChildEnd {
    run: RunId,
    status: TerminalStatus,
    usage: Usage,
    error: Option<ErrorObject>,
}

/// What the supervisor observed of a child.
enum Observed {
    /// It ended.
    Ended(ChildEnd),
    /// It is `running` and nobody drives it: no live lease of another engine, not active here.
    Idle(RunId),
    /// Anything else.
    Busy,
}

/// A child run that found no place.
pub(crate) struct Queued {
    /// Its last activation failed.
    failed: bool,
    /// Its turn is after those with an earlier time.
    since: tokio::time::Instant,
    asked: tokio::time::Instant,
}

/// A place among the children this engine drives ([`ChildSettings::engine_active`]), taken for a
/// child while a supervisor activates it. A child that is active has its place by that.
struct Place {
    inner: Arc<Inner>,
    run: RunId,
}

impl Place {
    /// The place of `run`; `None` when the child has one already, or no place is free for it. One
    /// that failed goes after those that did not, unless they came more than [`PASS_MS`] after its
    /// pause ended, and after those that failed and whose pause ended before; whatever the parents.
    /// Children that did not fail do not wait for one another. A child asks at every tick of its
    /// parent; one that asked no more for a while (it ended, or another engine has it) is out of
    /// the queue.
    ///
    /// [`PASS_MS`]: super::PASS_MS
    fn take(inner: &Arc<Inner>, run: &RunId) -> Option<Self> {
        let now = tokio::time::Instant::now();
        let rested = super::lock(&inner.resting)
            .get(run)
            .map(|(until, _)| *until);
        let mut activating = super::lock(&inner.activating);
        if rested.is_some_and(|until| until > now) || activating.contains(run) {
            return None;
        }
        let active = super::lock(&inner.runs)
            .values()
            .filter(|active| active.parent.is_some() && !activating.contains(&active.id))
            .count();
        let mut queued = super::lock(&inner.queued);
        let failed = rested.is_some();
        let since = match rested {
            Some(until) => until + Duration::from_millis(super::PASS_MS),
            None => queued.get(run).map_or(now, |queued| queued.since),
        };
        // Two ticks at least: between them it is still in the queue.
        let max = super::RECOVER_MAX_MS.max(inner.watch_ms.saturating_mul(2));
        let max = Duration::from_millis(max);
        queued.retain(|other, queued| other != run && queued.asked + max > now);
        let ahead = |other: &&Queued| (failed || other.failed) && other.since < since;
        let first = queued.values().filter(ahead).count();
        let taken = (active + activating.len() + first) as u64;
        if taken >= inner.children.engine_active {
            let asked = now;
            queued.insert(
                run.clone(),
                Queued {
                    failed,
                    since,
                    asked,
                },
            );
            return None;
        }
        activating.insert(run.clone());
        Some(Self {
            inner: inner.clone(),
            run: run.clone(),
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        super::lock(&self.inner.activating).remove(&self.run);
    }
}

/// The reason a child run is cancelled with when its parent ended (section 10.11, revision
/// 1.4).
pub(crate) fn parent_ended(parent: &RunId) -> String {
    format!("the parent run {parent} ended")
}

/// Whether the timer of a run supervises children: some have not ended, or a `join` waits.
pub(crate) fn supervising(record: &RunRecord) -> bool {
    matches!(record.phase, Phase::Join { .. })
        || record
            .children
            .iter()
            .any(|child| matches!(child.state, ChildState::Waiting | ChildState::Admitted))
}

impl Inner {
    /// Execute the `spawn` action `effect` of an active run: plan it (P1 or P1') when it has no
    /// plan yet, else create its children (W1) and record the outcome (P2).
    pub(crate) async fn spawn_children(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        mut cell: MutexGuard<'_, Cell>,
        effect: EffectId,
        specs: Vec<ChildSpec>,
    ) -> Flow {
        if cell
            .record
            .children
            .iter()
            .any(|child| child.effect == effect)
        {
            return self.create_children(active, cell, effect, specs).await;
        }
        // Checks 1 to 3 read the record only: a refusal needs no I/O.
        if let Err(error) = precheck(&cell.record, &specs, &self.children) {
            return self
                .commit(active, &mut cell, Input::SpawnRefused { error })
                .await;
        }
        let phase = cell.record.phase.clone();
        let record = cell.record.clone();
        drop(cell);

        let facts = self.plan_facts(active, &record, &effect, &specs).await;

        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            return Flow::Continue;
        }
        let mut facts = match facts {
            Ok(facts) => facts,
            Err(failure) => return self.spawn_failed(active, &mut cell, failure).await,
        };
        facts.elapsed_ms = cell.elapsed_ms(self.clock.now_ms());
        let input = match plan(
            &cell.record,
            &effect,
            &specs,
            active.capabilities,
            &self.children,
            &facts,
        ) {
            Ok(children) => Input::SpawnPlanned { children },
            Err(error) => Input::SpawnRefused { error },
        };
        self.commit(active, &mut cell, input).await
    }

    /// Read what a plan needs: the capabilities of each controller the specifications name,
    /// whether a foreign run holds a derived identifier, and the revision of the parent's
    /// default workspace.
    async fn plan_facts(
        &self,
        active: &ActiveRun,
        record: &RunRecord,
        effect: &EffectId,
        specs: &[ChildSpec],
    ) -> Result<PlanFacts, Failure> {
        let mut facts = PlanFacts::default();
        facts.controllers.insert(
            record.controller.as_str().to_owned(),
            Some(active.capabilities),
        );
        for spec in specs {
            let name = controller_of(record, spec);
            if !facts.controllers.contains_key(name.as_str()) {
                let declared = self.declared(active, record, &name).await;
                facts.controllers.insert(name.as_str().to_owned(), declared);
            }
        }
        for spec in specs {
            let run = child_run_id(effect, &spec.key);
            let link = ParentLink::new(
                record.run.clone(),
                spec.key.clone(),
                effect.clone(),
                record.depth() + 1,
            );
            let foreign = match self.store.head(&run).await {
                Ok(None) => false,
                Ok(Some(_)) => match self.store.load(&run).await {
                    Ok(Some(stored)) => !linked(&stored.record, &link),
                    Ok(None) => false,
                    Err(error) => return Err(Failure::Store(error, run)),
                },
                Err(error) => return Err(Failure::Store(error, run)),
            };
            facts.foreign.push(foreign);
        }
        // A discarded default workspace is one the run does not have (section 10.10).
        let default = record
            .workspace
            .as_ref()
            .and_then(|id| record.workspace_record(id))
            .filter(|stored| !stored.discarded);
        if let Some(stored) = default {
            let handle = active.workspace(&stored.id).ok_or_else(|| {
                Failure::Run(errors::internal(format!(
                    "the workspace {} of the run is not open",
                    stored.id
                )))
            })?;
            let revision = handle.revision().await.map_err(Failure::Run)?;
            facts.source = Some(RevisionSource::new(
                record.run.clone(),
                stored.id.clone(),
                revision,
            ));
        }
        Ok(facts)
    }

    /// What the controller `name` of the parent's controller configuration declares, `None`
    /// when the configuration does not provide it (section 10.11, check 4). The resolver is
    /// asked as for the parent's run, with the child's controller name.
    async fn declared(
        &self,
        active: &ActiveRun,
        record: &RunRecord,
        name: &Name,
    ) -> Option<CapabilitySet> {
        let info = RunInfo {
            run: &record.run,
            task: &record.task,
            config: &record.config,
            controller: name,
            recovering: false,
            parent: record.parent.as_ref().map(|parent| &parent.run),
        };
        let controller = match self.extensions.controller(info).await {
            Ok(Some(controller)) => controller,
            Ok(None) if record.config.controller.kind == ControllerKind::Builtin => {
                let options = record.config.controller.options.as_ref();
                match self.controllers.get(name.as_str())? {
                    super::Factory::Options(factory) => {
                        CatchUnwind::new(async { factory(options) })
                            .await
                            .ok()?
                            .ok()?
                    }
                    // A run-aware factory sees the parent's resolution: the child shares the
                    // parent's configuration and is resolved like it (revision 1.4).
                    super::Factory::Run(factory) => {
                        let setup = crate::controller::ControllerSetup::new(
                            options,
                            info,
                            &active.ext.info.tools,
                            &active.ext.info.models,
                        );
                        CatchUnwind::new(async { factory(setup) })
                            .await
                            .ok()?
                            .ok()?
                    }
                }
            }
            _ => return None,
        };
        CatchUnwind::new(async { controller.capabilities() })
            .await
            .ok()
    }

    /// Create the planned children of the `spawn` `effect` (W1), then record the outcome (P2).
    async fn create_children(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        cell: MutexGuard<'_, Cell>,
        effect: EffectId,
        specs: Vec<ChildSpec>,
    ) -> Flow {
        let phase = cell.record.phase.clone();
        let record = cell.record.clone();
        drop(cell);

        let mut failed = Vec::new();
        let mut outcome = Ok(());
        for child in record
            .children
            .iter()
            .filter(|child| child.effect == effect)
        {
            let Some(spec) = specs.iter().find(|spec| spec.key == child.key) else {
                outcome = Err(Failure::Run(errors::internal(format!(
                    "the plan names a child {} the spawn does not have",
                    child.key
                ))));
                break;
            };
            match self.create_child(&record, child, spec).await {
                Ok(None) => {}
                Ok(Some(error)) => failed.push((child.run.clone(), error)),
                Err(failure) => {
                    outcome = Err(failure);
                    break;
                }
            }
        }

        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            // The run moved on while its children were created. When it ended meanwhile (a
            // cancel), the cascade of its end looked for children this loop had not created
            // yet: cancel them now that every create is done (write C1 again; a child that
            // ended already stays as it is). A run that ended in another engine is read from
            // the store.
            let (here, alive) = (cell.record.clone(), cell.alive);
            drop(cell);
            let ended = if here.status.is_final() {
                Some(here)
            } else if !alive {
                match self.store.load(&record.run).await {
                    Ok(Some(stored)) => serde_json::from_value::<RunRecord>(stored.record)
                        .ok()
                        .filter(|stored| stored.status.is_final()),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(ended) = ended {
                self.cascade(&ended).await;
            }
            return Flow::Continue;
        }
        if let Err(failure) = outcome {
            return self.spawn_failed(active, &mut cell, failure).await;
        }
        let slots = self.children.slots(cell.record.config.budget.as_ref());
        self.commit(active, &mut cell, Input::Spawned { failed, slots })
            .await
    }

    /// Create one planned child (W1). `Ok(Some(error))`: a run that is not this child has its
    /// identifier; it is not touched, and the child fails with `error`.
    async fn create_child(
        &self,
        parent: &RunRecord,
        child: &ChildRecord,
        spec: &ChildSpec,
    ) -> Result<Option<ErrorObject>, Failure> {
        let now = self.clock.now_ms();
        let start = child_start(parent, child, spec);
        let link = start.parent.clone();
        let reduced = reducer::start(start, now);
        let artifacts = self.inherited(&parent.run, &reduced.record.config).await?;
        let record = serde_json::to_value(&reduced.record)
            .map_err(|error| Failure::Run(errors::internal(error.to_string())))?;
        let commit = Commit {
            run: child.run.clone(),
            owner: self.owner.clone(),
            expected_version: 0,
            now_ms: now,
            record,
            events: reduced.events.clone(),
            effects: Vec::new(),
            // The marks are created with the run, as for `start_marked`.
            artifacts,
            // Nobody drives a child until it is admitted and activated.
            lease: LeaseChange::Release,
            force: false,
        };
        match self.store.create(commit).await {
            Ok(_) => {
                self.published(&child.run, &reduced.events);
                Ok(None)
            }
            Err(StoreError::RunExists(_)) => match self.store.load(&child.run).await {
                Ok(Some(stored))
                    if link
                        .as_ref()
                        .is_some_and(|link| linked(&stored.record, link)) =>
                {
                    Ok(None)
                }
                Ok(_) => Ok(Some(errors::conflict(
                    "run_exists",
                    child.run.as_str(),
                    format!(
                        "a run that is not a child of {} has the identifier {}",
                        parent.run, child.run
                    ),
                ))),
                Err(error) => Err(Failure::Store(error, child.run.clone())),
            },
            Err(error) => Err(Failure::Store(error, child.run.clone())),
        }
    }

    /// The marks a child copies from its parent: those the hook of
    /// [`EngineBuilder::inherited_marks`](super::EngineBuilder::inherited_marks) names and the
    /// parent has, within the bounds of `start_marked`.
    async fn inherited(
        &self,
        parent: &RunId,
        config: &RunConfig,
    ) -> Result<Vec<ArtifactRecord>, Failure> {
        let Some(hook) = self.inherited_marks.clone() else {
            return Ok(Vec::new());
        };
        let names = CatchUnwind::new(async { hook(config) })
            .await
            .map_err(|message| {
                Failure::Run(errors::internal(format!(
                    "the hook that names inherited marks panicked: {message}"
                )))
            })?;
        let names: BTreeSet<String> = names.into_iter().collect();
        let mut marks = Vec::new();
        for name in names {
            match self.store.artifact(parent, &name).await {
                Ok(Some(mark)) => marks.push(mark),
                Ok(None) => {}
                Err(error) => return Err(Failure::Store(error, parent.clone())),
            }
        }
        check_marks(&marks).map_err(|error| Failure::Run(error.into_object()))?;
        Ok(marks)
    }

    /// A stage of a `spawn` failed: a store that does not answer gives the run up here, to be
    /// recovered when it answers (the stage is executed again then); anything else fails the
    /// run.
    async fn spawn_failed(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        cell: &mut Cell,
        failure: Failure,
    ) -> Flow {
        let error = match failure {
            Failure::Store(StoreError::Unavailable(_), _) => {
                self.recover_later(active, cell);
                self.stop_driving(active);
                return Flow::Stop;
            }
            Failure::Store(error, run) => {
                errors::internal(format!("the store failed for the run {run}: {error}"))
            }
            Failure::Run(error) => error,
        };
        let facts = self.facts(active, &cell.record, None).await;
        self.commit(active, cell, Input::Failed { error, facts })
            .await
    }

    // ----------------------------------------------------------------------- supervision

    /// One look at the children of an active run (called by its timer every
    /// [`watch_ms`](super::EngineBuilder::watch_ms) while it has children that have not ended or
    /// waits in a join, and at once when a child this engine drives ended or children were
    /// admitted):
    ///
    /// * the admitted children that are `running` and that nobody drives are activated here
    ///   (write A1), while this engine drives fewer than
    ///   [`engine_active`](ChildSettings::engine_active) children;
    /// * the end of each child that ended is recorded (write W3), which admits waiting children;
    /// * waiting children are admitted when slots are free without an end (the settings
    ///   changed);
    /// * the run's `join` is completed once the children it waits for have ended (W5).
    ///
    /// A store that does not answer is asked again at the next tick. Ends and admissions are not
    /// recorded while the run is deciding: a decide request sent again after a recovery must be
    /// the one sent before (section 10.3), and an end changes the remaining budget it carries.
    pub(crate) async fn supervise(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let watched: Vec<(RunId, ChildState)> = {
            let cell = active.cell.lock().await;
            if !cell.alive || cell.record.status.is_final() {
                return;
            }
            cell.record
                .children
                .iter()
                .filter(|child| matches!(child.state, ChildState::Waiting | ChildState::Admitted))
                .map(|child| (child.run.clone(), child.state))
                .collect()
        };
        let mut ended = Vec::new();
        let mut idle = Vec::new();
        for (run, state) in watched {
            match self.observe_child(run).await {
                Ok(Observed::Ended(end)) => ended.push(end),
                Ok(Observed::Idle(run)) if state == ChildState::Admitted => idle.push(run),
                Ok(_) => {}
                Err(_) => return,
            }
        }
        self.activate_children(idle);
        let joining = {
            let mut cell = active.cell.lock().await;
            for end in ended {
                if !cell.alive
                    || cell.record.status.is_final()
                    || matches!(cell.record.phase, Phase::Decide { .. })
                {
                    break;
                }
                let watching = cell.record.child(&end.run).is_some_and(|child| {
                    matches!(child.state, ChildState::Waiting | ChildState::Admitted)
                });
                if !watching {
                    continue;
                }
                let slots = self.children.slots(cell.record.config.budget.as_ref());
                let input = Input::ChildEnded {
                    run: end.run,
                    status: end.status,
                    usage: end.usage,
                    error: end.error,
                    slots,
                };
                if let Flow::Stop = self.commit(active, &mut cell, input).await {
                    return;
                }
            }
            if !cell.alive || cell.record.status.is_final() {
                return;
            }
            let slots = self.children.slots(cell.record.config.budget.as_ref());
            let admissible = (cell.record.slots_used() as u64) < slots
                && cell
                    .record
                    .children
                    .iter()
                    .any(|child| child.state == ChildState::Waiting);
            if admissible && !matches!(cell.record.phase, Phase::Decide { .. }) {
                if let Flow::Stop = self
                    .commit(active, &mut cell, Input::Admitted { slots })
                    .await
                {
                    return;
                }
            }
            matches!(cell.record.phase, Phase::Join { .. })
        };
        if joining {
            self.try_join(active).await;
        }
    }

    /// What the store says of the child `run`: ended (and how), `running` with nobody driving
    /// it, or anything else (driven here or by another engine, or waiting for the host, whose
    /// `resolve` recovers it).
    async fn observe_child(&self, run: RunId) -> Result<Observed, StoreError> {
        let Some(head) = self.store.head(&run).await? else {
            // An observed child always exists (W1 precedes P2): the store lost it.
            let error = errors::internal(format!("the child run {run} is missing from the store"));
            return Ok(Observed::Ended(ChildEnd {
                run,
                status: TerminalStatus::Failed,
                usage: Usage::default(),
                error: Some(error),
            }));
        };
        if let Some(status) = head.status.and_then(RunStatus::terminal) {
            let usage = self
                .store
                .load(&run)
                .await?
                .and_then(|stored| {
                    serde_json::from_value::<Usage>(stored.record.get("usage")?.clone()).ok()
                })
                .unwrap_or_default();
            return Ok(Observed::Ended(ChildEnd {
                run,
                status,
                usage,
                error: None,
            }));
        }
        let now = self.clock.now_ms();
        let leased = head
            .lease
            .as_ref()
            .is_some_and(|lease| lease.owner != self.owner && lease.expires_at_ms > now);
        if head.status == Some(RunStatus::Running) && !leased && self.active(&run).is_none() {
            Ok(Observed::Idle(run))
        } else {
            Ok(Observed::Busy)
        }
    }

    /// Activate admitted children that nobody drives (write A1), the first ones when
    /// [`engine_active`](ChildSettings::engine_active) does not allow all of them, each on a task
    /// of its own: opening a child's extensions may start processes and placing its workspace may
    /// take long, and neither the parent's timer, which must keep renewing its lease, nor the
    /// other children wait for that. A child already being activated here is skipped.
    fn activate_children(self: &Arc<Self>, mut runs: Vec<RunId>) {
        // In the order of `Place::take`, which knows those that asked before.
        runs.sort_by_cached_key(|run| super::lock(&self.resting).get(run).map(|(until, _)| *until));
        for run in runs {
            let Some(place) = Place::take(self, &run) else {
                continue;
            };
            self.spawn(async move {
                // An error leaves the child to a later tick (or to another engine).
                let activation = Activation::Supervisor;
                let activated = place.inner.activate(&place.run, activation).await;
                let again = matches!(&activated, Err(error) if super::passing(error));
                place.inner.rest(&place.run, again);
            });
        }
    }

    /// After an activation of the child `run`: leave it alone for a while when it is to be tried
    /// `again`, longer after each failure, so that it neither takes the place of others nor starts
    /// its workers at every tick.
    fn rest(&self, run: &RunId, again: bool) {
        let max = Duration::from_millis(super::RECOVER_MAX_MS);
        let now = tokio::time::Instant::now();
        let mut resting = super::lock(&self.resting);
        let pause = resting.remove(run).map(|(_, pause)| pause);
        // One that nobody tried again for ten minutes (it ended, or another engine has it) is
        // forgotten. Opening one, or waiting for a place, may take longer than the pause.
        resting.retain(|_, (until, _)| *until + 120 * max > now);
        if again {
            let first = Duration::from_millis(super::RECOVER_FIRST_MS);
            let pause = pause.unwrap_or(first);
            resting.insert(run.clone(), (now + pause, (pause * 2).min(max)));
        }
    }

    // ----------------------------------------------------------------------- the cascade

    /// After this engine committed the final state of `record`: wake the supervisor of its
    /// parent when the parent is active here (its end is recorded at once), and cancel the
    /// run's children that have not ended (write C1) on a task of its own.
    pub(crate) fn run_ended(self: &Arc<Self>, record: &RunRecord) {
        if let Some(link) = &record.parent {
            if let Some(parent) = self.active(&link.run) {
                parent.children_changed.notify_one();
            }
        }
        if record.children.iter().any(|child| child.state.reserves()) {
            let (inner, record) = (self.clone(), record.clone());
            self.spawn(async move { inner.cascade(&record).await });
        }
    }

    /// Cancel every child of the final run `record` that its record does not show as ended,
    /// with the reason [`parent_ended`] (write C1): a child active here in this engine, any
    /// other with a stored cancel. A planned child that was never created is skipped, and so is
    /// a run under a child's identifier that is not this run's child. A child that ended
    /// already stays as it is. Grandchildren follow: a cancelled child is a run that ended.
    pub(crate) async fn cascade(self: &Arc<Self>, record: &RunRecord) {
        if !record.status.is_final() {
            return;
        }
        let reason = parent_ended(&record.run);
        for child in record
            .children
            .iter()
            .filter(|child| child.state.reserves())
        {
            let link = ParentLink::new(
                record.run.clone(),
                child.key.clone(),
                child.effect.clone(),
                record.depth() + 1,
            );
            match self.store.load(&child.run).await {
                Ok(Some(stored)) if linked(&stored.record, &link) => {}
                _ => continue,
            }
            let _ = self.cancel(&child.run, Some(reason.clone())).await;
        }
    }

    /// The parent watch of an active child run (write C2): when its parent ended, or is gone,
    /// the child cancels itself. Called by the child's timer while it runs.
    pub(crate) async fn watch_parent(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let Some(parent) = &active.parent else {
            return;
        };
        if self.closed.is_cancelled() {
            return;
        }
        let ended = match self.store.head(parent).await {
            Ok(None) => true,
            Ok(Some(head)) => head.status.is_some_and(RunStatus::is_final),
            Err(_) => false,
        };
        if ended {
            let _ = self.cancel(&active.id, Some(parent_ended(parent))).await;
        }
    }

    /// Complete the `join` of an active run once the children it waits for have ended (W5), or
    /// refuse it as too large; let the driver end a run whose active time ran out meanwhile.
    async fn try_join(self: &Arc<Self>, active: &Arc<ActiveRun>) {
        let (phase, record, runs) = {
            let cell = active.cell.lock().await;
            if !cell.alive || cell.record.status != RunStatus::Running {
                return;
            }
            let Phase::Join { runs, .. } = &cell.record.phase else {
                return;
            };
            let over = cell
                .record
                .config
                .budget
                .as_ref()
                .and_then(|budget| budget.max_elapsed_ms)
                .is_some_and(|max| cell.elapsed_ms(self.clock.now_ms()) >= max);
            if over {
                drop(cell);
                self.ensure_driver(active);
                return;
            }
            let ended = runs.iter().all(|run| {
                cell.record
                    .child(run)
                    .is_some_and(|child| child.state == ChildState::Ended)
            });
            if !ended {
                return;
            }
            (cell.record.phase.clone(), cell.record.clone(), runs.clone())
        };
        let mut results = Vec::with_capacity(runs.len());
        for run in &runs {
            let Some(child) = record.child(run) else {
                return;
            };
            match self.child_result(child).await {
                Ok(result) => results.push(result),
                Err(_) => return,
            }
        }
        let value = Joined { children: results };
        let size = super::bounds::json_size(&value);
        let input = if size > self.children.join_bytes {
            let limit = self.children.join_bytes;
            let error = errors::action_refused(
                "/runs",
                "too_large",
                format!(
                    "the results of the join are {size} bytes, more than the {limit} bytes a join \
                     returns: join fewer children at a time"
                ),
            )
            .with_data("bound", ChildSettings::JOIN_BOUND)
            .with_data("limit", limit)
            .with_data("size", size);
            Input::JoinRefused { error }
        } else if let Some(error) = super::bounds::joined_evidence_over(
            &self.results,
            &record.ledger,
            value
                .children
                .iter()
                .flat_map(|child| child.evidence.iter()),
        ) {
            // The joined evidence would exceed what this run records for one revision (or for
            // one item): refused like a join too large, and nothing is recorded.
            Input::JoinRefused { error }
        } else {
            Input::Joined {
                children: value.children,
            }
        };
        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            return;
        }
        if let Flow::Continue = self.commit(active, &mut cell, input).await {
            drop(cell);
            self.ensure_driver(active);
        }
    }

    /// The result of an ended child, from its final record (section 6.2): its output when it
    /// completed, the diffs and evidence of its result, its error when it failed, and the
    /// `cancelled` error with its reason when it was cancelled.
    async fn child_result(&self, child: &ChildRecord) -> Result<ChildResult, StoreError> {
        let status = child.status.unwrap_or(TerminalStatus::Failed);
        let mut result = ChildResult {
            key: child.key.clone(),
            run: child.run.clone(),
            status,
            output: None,
            diffs: Vec::new(),
            evidence: Vec::new(),
            error: None,
        };
        if let Some(error) = &child.error {
            result.error = Some(error.clone());
            return Ok(result);
        }
        let stored = self.store.load(&child.run).await?;
        let seq = stored.as_ref().map_or(0, |stored| stored.seq);
        let record =
            stored.and_then(|stored| serde_json::from_value::<RunRecord>(stored.record).ok());
        let Some(record) = record else {
            result.status = TerminalStatus::Failed;
            result.error = Some(errors::internal(format!(
                "the record of the child run {} cannot be read",
                child.run
            )));
            return Ok(result);
        };
        if let Some(final_result) = record.result {
            result.diffs = final_result.diffs;
            result.evidence = final_result.evidence;
            match status {
                TerminalStatus::Completed => result.output = final_result.output,
                TerminalStatus::Failed => result.error = final_result.error,
                TerminalStatus::Cancelled => {}
            }
        }
        match status {
            TerminalStatus::Failed if result.error.is_none() => {
                result.error = Some(errors::internal(format!(
                    "the child run {} failed without an error",
                    child.run
                )));
            }
            TerminalStatus::Cancelled => {
                // The reason is in the child's final event only.
                let last = self
                    .store
                    .events(&child.run, seq.saturating_sub(1), 1)
                    .await?;
                let reason = last
                    .first()
                    .filter(|event| event["type"] == "run.cancelled")
                    .and_then(|event| event["reason"].as_str())
                    .map(str::to_owned);
                let message = match reason {
                    Some(reason) => format!("the run was cancelled: {reason}"),
                    None => "the run was cancelled".to_owned(),
                };
                result.error = Some(ErrorObject::new(ErrorCode::Cancelled, message));
            }
            _ => {}
        }
        Ok(result)
    }
}

/// A `finish` of a child run whose output is larger than
/// [`output_bytes`](ChildSettings::output_bytes): the `validation_failed` the child's
/// `controller_failed` carries as `data.cause` (section 10.11). `None` for any other action or
/// a run without a parent.
pub(crate) fn output_too_large(
    record: &RunRecord,
    action: &Action,
    settings: &ChildSettings,
) -> Option<ErrorObject> {
    record.parent.as_ref()?;
    let Action::Finish {
        output: Some(output),
        ..
    } = action
    else {
        return None;
    };
    let size = super::bounds::json_size(output);
    let limit = settings.output_bytes;
    (size > limit).then(|| {
        ErrorObject::new(
            ErrorCode::ValidationFailed,
            format!(
                "the output of the child run is {size} bytes, more than the {limit} bytes a child \
                 run returns"
            ),
        )
        .with_data("stage", "output")
        .with_data("path", "/output")
        .with_data("reason", "too_large")
        .with_data("bound", ChildSettings::OUTPUT_BOUND)
        .with_data("limit", limit)
        .with_data("size", size)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(steps: Option<u64>, tokens: Option<u64>, cost: Option<f64>) -> Budget {
        Budget {
            max_steps: steps,
            max_tokens: tokens,
            max_cost_usd: cost,
            ..Budget::default()
        }
    }

    fn used(steps: u64, tokens: u64, cost_usd: f64) -> Reservation {
        Reservation {
            steps,
            tokens,
            cost_usd,
        }
    }

    #[test]
    fn shares_keep_one_for_the_parent() {
        // 1000 tokens left, three children without a value: four equal shares.
        let parent = budget(None, Some(1_000), Some(1.0));
        let given = shares(Some(&parent), used(0, 0, 0.0), 0, &[None, None, None]).unwrap();
        for child in &given {
            let child = child.unwrap();
            assert_eq!(child.max_tokens, Some(250));
            assert_eq!(child.max_cost_usd, Some(0.25));
            assert_eq!(child.max_steps, None);
        }
        // What is used and reserved is not shared.
        let given = shares(Some(&parent), used(0, 600, 0.5), 0, &[None]).unwrap();
        assert_eq!(given[0].unwrap().max_tokens, Some(200));
        assert_eq!(given[0].unwrap().max_cost_usd, Some(0.25));
    }

    #[test]
    fn explicit_budgets_are_capped_in_order() {
        let parent = budget(None, Some(1_000), None);
        let asked = [
            Some(budget(None, Some(700), None)),
            Some(budget(None, Some(700), None)),
            None,
        ];
        // The first gets 700, the second what is left (300), the third an equal share of
        // nothing and refuses the spawn.
        let refused = shares(Some(&parent), used(0, 0, 0.0), 0, &asked).unwrap_err();
        assert_eq!(
            refused,
            ShareRefused {
                index: 2,
                member: "max_tokens",
                share: true,
                limit: 0.0
            }
        );
        let given = shares(Some(&parent), used(0, 0, 0.0), 0, &asked[..2]).unwrap();
        assert_eq!(given[0].unwrap().max_tokens, Some(700));
        assert_eq!(given[1].unwrap().max_tokens, Some(300));
        // A parent without the limit gives what is named, and nothing else.
        let given = shares(None, used(0, 0, 0.0), 0, &asked).unwrap();
        assert_eq!(given[0].unwrap().max_tokens, Some(700));
        assert_eq!(given[2], None);
    }

    #[test]
    fn steps_keep_two_for_the_parent() {
        // 12 steps, 2 used: 10 left, 2 kept, 8 shared among three children and the parent.
        let parent = budget(Some(12), None, None);
        let given = shares(Some(&parent), used(2, 0, 0.0), 0, &[None, None, None]).unwrap();
        assert!(given
            .iter()
            .all(|child| child.unwrap().max_steps == Some(2)));
        // A value named is capped by what is left after the two.
        let asked = [Some(budget(Some(50), None, None))];
        let given = shares(Some(&parent), used(2, 0, 0.0), 0, &asked).unwrap();
        assert_eq!(given[0].unwrap().max_steps, Some(8));
    }

    #[test]
    fn a_zero_share_refuses_the_spawn() {
        // 4 steps, 1 used: 1 left after the two kept, and a share of it for two children and
        // the parent is 0.
        let parent = budget(Some(4), None, None);
        let refused = shares(Some(&parent), used(1, 0, 0.0), 0, &[None, None]).unwrap_err();
        assert_eq!(refused.index, 0);
        assert_eq!(refused.member, "max_steps");
        assert!(refused.share);
        assert_eq!(refused.limit, 1.0);
        // A value named that is capped to nothing names its member.
        let asked = [Some(budget(Some(3), None, None))];
        let refused = shares(Some(&parent), used(2, 0, 0.0), 0, &asked).unwrap_err();
        assert_eq!((refused.index, refused.share), (0, false));
        // The error says where and why.
        let error = budget_refused(&refused);
        assert_eq!(
            error.data_member("path"),
            Some(&Value::from("/children/0/budget/max_steps"))
        );
        assert_eq!(error.data_member("reason"), Some(&Value::from("budget")));
        assert_eq!(error.data_member("bound"), Some(&Value::from("max_steps")));
        assert_eq!(error.data_member("limit"), Some(&Value::from(0)));
        // Cost: 0 may be asked for, but nothing left refuses a share.
        let parent = budget(None, None, Some(1.0));
        let asked = [Some(budget(None, None, Some(0.0)))];
        let given = shares(Some(&parent), used(0, 0, 1.0), 0, &asked).unwrap();
        assert_eq!(given[0].unwrap().max_cost_usd, Some(0.0));
        let refused = shares(Some(&parent), used(0, 0, 1.0), 0, &[None]).unwrap_err();
        assert_eq!((refused.member, refused.share), ("max_cost_usd", true));
    }

    #[test]
    fn elapsed_time_is_capped_not_divided_and_concurrency_is_capped() {
        let parent = Budget {
            max_elapsed_ms: Some(10_000),
            max_concurrency: Some(3),
            ..Budget::default()
        };
        let asked = [
            None,
            Some(Budget {
                max_elapsed_ms: Some(60_000),
                max_concurrency: Some(8),
                ..Budget::default()
            }),
        ];
        let given = shares(Some(&parent), used(0, 0, 0.0), 4_000, &asked).unwrap();
        for child in given {
            let child = child.unwrap();
            assert_eq!(child.max_elapsed_ms, Some(6_000));
            assert_eq!(child.max_concurrency, Some(3));
        }
        let refused = shares(Some(&parent), used(0, 0, 0.0), 10_000, &asked).unwrap_err();
        assert_eq!((refused.index, refused.member), (0, "max_elapsed_ms"));
    }

    #[test]
    fn settings_are_clamped_and_give_slots() {
        let settings = ChildSettings::default()
            .with_per_spawn(0)
            .with_per_run(10_000)
            .with_depth(0)
            .with_concurrency(1_000)
            .with_engine_active(0)
            .with_output_bytes(1)
            .with_join_bytes(u64::MAX)
            .clamped();
        assert_eq!(settings.per_spawn, 1);
        assert_eq!(settings.per_run, 256);
        assert_eq!(settings.depth, 1);
        assert_eq!(settings.concurrency, 64);
        assert_eq!(settings.engine_active, 1);
        assert_eq!(settings.output_bytes, 1_024);
        assert_eq!(settings.join_bytes, 12_582_912);
        let defaults = ChildSettings::default();
        assert_eq!(defaults, defaults.clamped());
        assert_eq!(defaults.slots(None), 4);
        let budget = Budget {
            max_concurrency: Some(2),
            ..Budget::default()
        };
        assert_eq!(defaults.slots(Some(&budget)), 2);
    }
}
