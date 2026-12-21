//! Protocol capabilities: what two peers negotiate in `hello`, and the checks that keep a
//! message inside the negotiated set (specification sections 3.2 and 3.3).
//!
//! The negotiated set of a connection is `base ∪ (request ∩ reply)`, where base is `model`,
//! `tool`, `finish` and `fail`. [`CapabilitySet::negotiate`] computes it;
//! [`CapabilitySet::check_action`] and its siblings report what falls outside it with the error
//! the specification prescribes: `unsupported_action` for an action type, `unsupported_capability`
//! for a gated member or event type.

use std::fmt;

use serde_json::Value;

use crate::common::{string_enum, ActionType, Capabilities, ProtocolRange};
use crate::controller::{Action, ControllerEvent, DecideReply, DecideRequest};
use crate::error::ErrorObject;
use crate::ident::CapabilityName;

string_enum! {
    /// A protocol capability of version 1.
    ///
    /// Not to be confused with an adapter capability such as `tool:parity`
    /// ([`AdapterCapability`](crate::common::AdapterCapability)).
    Capability, kind = "protocol capability" {
        /// Base. Action `model`; event `model`.
        Model = "model",
        /// Base. Action `tool`; event `tool`.
        Tool = "tool",
        /// Base. Action `finish`.
        Finish = "finish",
        /// Base. Action `fail`.
        Fail = "fail",
        /// Action `input`; event `input`.
        Input = "input",
        /// Action `checkpoint`; event `checkpoint`.
        Checkpoint = "checkpoint",
        /// Member `signals` of the decide request.
        Signal = "signal",
        /// Member `emit` of the decide reply.
        Emit = "emit",
        /// Actions `spawn` and `join`; events `spawn` and `join`.
        Children = "children",
        /// Event `finish`, which reports a `finish` that the verification gate rejected.
        Verify = "verify",
        /// Member `workspace` of the `tool` and `finish` actions.
        Workspaces = "workspaces",
        /// Member `budget` of the decide request.
        Budget = "budget",
        /// Member `deadline_ms` of the decide request. Revision 1.4.
        Deadline = "deadline",
        /// Member `run_info` of the decide request (section 6.1). Revision 1.4.
        RunInfo = "run_info",
    }
}

impl Capability {
    /// The base capabilities. They are always negotiated, whether a peer lists them or not.
    pub const BASE: &'static [Capability] = &[
        Capability::Model,
        Capability::Tool,
        Capability::Finish,
        Capability::Fail,
    ];

    /// Whether the capability belongs to the base set.
    pub const fn is_base(self) -> bool {
        matches!(
            self,
            Capability::Model | Capability::Tool | Capability::Finish | Capability::Fail
        )
    }

    /// The capability an action type requires.
    pub const fn for_action(action_type: ActionType) -> Capability {
        match action_type {
            ActionType::Model => Capability::Model,
            ActionType::Tool => Capability::Tool,
            ActionType::Finish => Capability::Finish,
            ActionType::Fail => Capability::Fail,
            ActionType::Input => Capability::Input,
            ActionType::Checkpoint => Capability::Checkpoint,
            ActionType::Spawn | ActionType::Join => Capability::Children,
        }
    }

    /// The capability a controller event type requires. `start` requires none, and so does a
    /// type version 1 does not define (the schema reports that one).
    pub fn for_event(event_type: &str) -> Option<Capability> {
        match event_type {
            "model" => Some(Capability::Model),
            "tool" => Some(Capability::Tool),
            "input" => Some(Capability::Input),
            "checkpoint" => Some(Capability::Checkpoint),
            "spawn" | "join" => Some(Capability::Children),
            "finish" => Some(Capability::Verify),
            _ => None,
        }
    }

    /// The capability as the name a peer lists in `hello`.
    pub fn name(self) -> CapabilityName {
        CapabilityName::new(self.as_str())
            .expect("the names of version 1 capabilities are valid capability names")
    }

    const fn bit(self) -> u16 {
        1 << self as u16
    }
}

impl From<Capability> for CapabilityName {
    fn from(capability: Capability) -> CapabilityName {
        capability.name()
    }
}

const BASE_BITS: u16 = Capability::Model.bit()
    | Capability::Tool.bit()
    | Capability::Finish.bit()
    | Capability::Fail.bit();

/// A negotiated capability set: the base capabilities plus any of the optional ones.
///
/// The base capabilities are members of every set, so a set cannot describe a connection that
/// lacks `model`, `tool`, `finish` or `fail`. Capability names version 1 does not define are not
/// representable: negotiation ignores them, as the specification requires.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CapabilitySet(u16);

impl CapabilitySet {
    /// The base set: `model`, `tool`, `finish`, `fail`. It is the set of a connection without a
    /// handshake (section 3.4).
    pub const fn base() -> Self {
        CapabilitySet(BASE_BITS)
    }

    /// Every capability of version 1. A controller built into the runtime supports this set.
    pub fn all() -> Self {
        Capability::ALL.iter().copied().collect()
    }

    /// The set a peer supports, from the names it lists. Names version 1 does not define are
    /// ignored; the base capabilities are added.
    pub fn from_names<I>(names: I) -> Self
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        names
            .into_iter()
            .filter_map(|name| Capability::from_wire(name.as_ref()))
            .collect()
    }

    /// The negotiated set of a connection: `base ∪ (request ∩ reply)`, where `request` and
    /// `reply` are the `capabilities` members of the `hello` request and of its reply.
    pub fn negotiate<A, B>(request: &[A], reply: &[B]) -> Self
    where
        A: AsRef<str>,
        B: AsRef<str>,
    {
        Self::from_names(request).intersection(Self::from_names(reply))
    }

    /// The set that governs the runs of a controller a host or a worker provides (section 3.2,
    /// revision 1.4): with `declared`, its `ProvidedController.capabilities`, the base set plus
    /// the names in both `declared` and `runtime`, the list the runtime gave in the negotiation
    /// that provided the controller (its `hello`, or its response to `provide` or to an
    /// announcement). It may hold capabilities `connection` lacks. Without `declared`, the set
    /// of the connection or announcement, `connection`.
    pub fn for_controller<A, B>(
        connection: CapabilitySet,
        declared: Option<&[A]>,
        runtime: &[B],
    ) -> Self
    where
        A: AsRef<str>,
        B: AsRef<str>,
    {
        match declared {
            Some(declared) => Self::negotiate(declared, runtime),
            None => connection,
        }
    }

    /// The capabilities in both sets. The base capabilities are in every set, so they stay.
    #[must_use]
    pub const fn intersection(self, other: CapabilitySet) -> CapabilitySet {
        CapabilitySet(self.0 & other.0)
    }

    /// The set with one more capability.
    #[must_use]
    pub const fn with(self, capability: Capability) -> CapabilitySet {
        CapabilitySet(self.0 | capability.bit())
    }

    /// Whether the capability was negotiated.
    pub const fn contains(self, capability: Capability) -> bool {
        self.0 & capability.bit() != 0
    }

    /// The capabilities of the set, in the order of the specification.
    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL
            .iter()
            .copied()
            .filter(move |capability| self.contains(*capability))
    }

    /// The set as a peer lists it in `hello`.
    pub fn to_names(self) -> Capabilities {
        self.iter().map(Capability::name).collect()
    }

    fn require(self, capability: Capability, what: &str) -> Result<(), ErrorObject> {
        if self.contains(capability) {
            Ok(())
        } else {
            Err(ErrorObject::unsupported_capability(
                capability.as_str(),
                what,
            ))
        }
    }

    /// Check that the action is allowed under this set.
    ///
    /// The action type is examined first: a type that requires a capability outside the set is
    /// `unsupported_action` with `data.type`. Then the gated member: `workspace` without the
    /// capability `workspaces` is `unsupported_capability` with `data.capability`.
    pub fn check_action(self, action: &Action) -> Result<(), ErrorObject> {
        let action_type = action.action_type();
        if !self.contains(Capability::for_action(action_type)) {
            return Err(ErrorObject::unsupported_action(&Value::from(
                action_type.as_str(),
            )));
        }
        if action.workspace().is_some() {
            self.require(
                Capability::Workspaces,
                "the member `workspace` of an action",
            )?;
        }
        Ok(())
    }

    /// Check that a decide reply stays inside this set: its action
    /// ([`check_action`](Self::check_action)), then the member `emit`.
    pub fn check_decide_reply(self, reply: &DecideReply) -> Result<(), ErrorObject> {
        let action_type = reply.action.action_type();
        if !self.contains(Capability::for_action(action_type)) {
            return Err(ErrorObject::unsupported_action(&Value::from(
                action_type.as_str(),
            )));
        }
        if reply.emit.is_some() {
            self.require(Capability::Emit, "the member `emit` of a decide reply")?;
        }
        self.check_action(&reply.action)
    }

    /// The check of [`check_decide_reply`](Self::check_decide_reply) on a reply that has not been
    /// validated yet, which is the order section 2.7 prescribes: capability checks come before
    /// the schema.
    ///
    /// An action whose `type` is present but is not a string version 1 defines is
    /// `unsupported_action`. A reply without an `action` object, or an action without `type`, is
    /// not a capability problem: this check passes and the schema reports it as
    /// `invalid_message`.
    pub fn check_decide_reply_value(self, reply: &Value) -> Result<(), ErrorObject> {
        let action = reply.get("action").and_then(Value::as_object);
        if let Some(found) = action.and_then(|action| action.get("type")) {
            let known = found.as_str().and_then(ActionType::from_wire);
            match known {
                Some(action_type) if self.contains(Capability::for_action(action_type)) => {}
                _ => return Err(ErrorObject::unsupported_action(found)),
            }
        }
        if reply.get("emit").is_some() {
            self.require(Capability::Emit, "the member `emit` of a decide reply")?;
        }
        if action.is_some_and(|action| action.contains_key("workspace")) {
            self.require(
                Capability::Workspaces,
                "the member `workspace` of an action",
            )?;
        }
        Ok(())
    }

    /// Check that a controller event type may be sent under this set. A type that requires a
    /// capability outside the set is `unsupported_capability` with `data.capability`.
    pub fn check_event_type(self, event_type: &str) -> Result<(), ErrorObject> {
        match Capability::for_event(event_type) {
            Some(capability) => {
                self.require(capability, &format!("the controller event `{event_type}`"))
            }
            None => Ok(()),
        }
    }

    /// Check that a decide request stays inside this set: the event type, then the members
    /// `signals`, `budget`, `deadline_ms` and `run_info`. The runtime runs it before it sends a
    /// request; a controller can run it on what it receives.
    pub fn check_decide_request(self, request: &DecideRequest) -> Result<(), ErrorObject> {
        self.check_event(&request.event)?;
        if request.signals.is_some() {
            self.require(
                Capability::Signal,
                "the member `signals` of a decide request",
            )?;
        }
        if request.budget.is_some() {
            self.require(
                Capability::Budget,
                "the member `budget` of a decide request",
            )?;
        }
        if request.deadline_ms.is_some() {
            self.require(
                Capability::Deadline,
                "the member `deadline_ms` of a decide request",
            )?;
        }
        if request.run_info.is_some() {
            self.require(
                Capability::RunInfo,
                "the member `run_info` of a decide request",
            )?;
        }
        Ok(())
    }

    /// The check of [`check_decide_request`](Self::check_decide_request) on a request that has
    /// not been validated yet. Anything that is not a capability problem passes and is left to
    /// the schema.
    pub fn check_decide_request_value(self, request: &Value) -> Result<(), ErrorObject> {
        let event_type = request
            .get("event")
            .and_then(|event| event.get("type"))
            .and_then(Value::as_str);
        if let Some(event_type) = event_type {
            self.check_event_type(event_type)?;
        }
        if request.get("signals").is_some() {
            self.require(
                Capability::Signal,
                "the member `signals` of a decide request",
            )?;
        }
        if request.get("budget").is_some() {
            self.require(
                Capability::Budget,
                "the member `budget` of a decide request",
            )?;
        }
        if request.get("deadline_ms").is_some() {
            self.require(
                Capability::Deadline,
                "the member `deadline_ms` of a decide request",
            )?;
        }
        if request.get("run_info").is_some() {
            self.require(
                Capability::RunInfo,
                "the member `run_info` of a decide request",
            )?;
        }
        Ok(())
    }

    /// Check that a controller event may be sent under this set.
    pub fn check_event(self, event: &ControllerEvent) -> Result<(), ErrorObject> {
        self.check_event_type(event.event_type())
    }
}

impl Default for CapabilitySet {
    /// The base set.
    fn default() -> Self {
        Self::base()
    }
}

impl FromIterator<Capability> for CapabilitySet {
    fn from_iter<I: IntoIterator<Item = Capability>>(capabilities: I) -> Self {
        capabilities.into_iter().fold(Self::base(), Self::with)
    }
}

impl Extend<Capability> for CapabilitySet {
    fn extend<I: IntoIterator<Item = Capability>>(&mut self, capabilities: I) {
        for capability in capabilities {
            *self = self.with(capability);
        }
    }
}

impl fmt::Debug for CapabilitySet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_set()
            .entries(self.iter().map(Capability::as_str))
            .finish()
    }
}

/// What the responder of a `hello` selects from the range the other side offers: the highest
/// version in both ranges.
///
/// When the ranges do not overlap the result is the `unsupported_version` error to reply with.
/// Its `data.supported` is this crate's range and its `data.received` is the lowest version the
/// sender offered, which is the `v` its request was framed with (section 3.2).
pub fn select_version(offered: ProtocolRange) -> Result<u32, ErrorObject> {
    ProtocolRange::SUPPORTED.select(&offered).ok_or_else(|| {
        ErrorObject::unsupported_version(u64::from(offered.min), ProtocolRange::SUPPORTED)
    })
}

string_enum! {
    /// A host capability (specification section 3.3): negotiated in the `hello` of a host
    /// connection only.
    ///
    /// A host capability governs what the host may send in its own requests. It is not a
    /// [`Capability`]: the runtime never offers it to a worker, it does not govern `decide`
    /// exchanges, and [`CapabilitySet`] ignores it. Over HTTP, where a host sends no `hello`,
    /// every host capability is in effect (section 11.4).
    HostCapability, kind = "host capability" {
        /// Worker entries of kind `remote` in the run configuration of `start` (sections 9 and
        /// 11.6).
        RemoteWorkers = "remote_workers",
        /// A policy of kind `worker` in the run configuration of `start`, and
        /// `provides.policies` in a worker entry with `handshake: false` (sections 7.8 and 9;
        /// revision 1.4).
        WorkerPolicies = "worker_policies",
        /// The operation `provide`, which changes what the host serves on its connection, and
        /// the member `capabilities` of a controller it provides (sections 3.2 and 8.15; revision
        /// 1.4). Pipe only.
        Provide = "provide",
        /// The operation `put_artifact` during an `invoke` in flight on the host connection
        /// (sections 7.10 and 8.16; revision 1.4). Pipe only.
        Artifacts = "artifacts",
    }
}

impl HostCapability {
    /// The capability as the name a peer lists in `hello`.
    pub fn name(self) -> CapabilityName {
        CapabilityName::new(self.as_str())
            .expect("the names of host capabilities are valid capability names")
    }

    /// Whether a host connection negotiated the capability: whether both the `capabilities` of
    /// the host's `hello` request and those of the runtime's reply list it.
    pub fn negotiated<A, B>(self, request: &[A], reply: &[B]) -> bool
    where
        A: AsRef<str>,
        B: AsRef<str>,
    {
        request.iter().any(|name| name.as_ref() == self.as_str())
            && reply.iter().any(|name| name.as_ref() == self.as_str())
    }
}

impl From<HostCapability> for CapabilityName {
    fn from(capability: HostCapability) -> CapabilityName {
        capability.name()
    }
}

string_enum! {
    /// A worker capability (specification section 3.3, revision 1.4): negotiated between the
    /// runtime and a worker only, in the worker's `hello` (its request and reply) or in a remote
    /// worker's announcement and the runtime's response to it.
    ///
    /// A worker capability permits something the worker sends, or a promise the runtime keeps
    /// towards that worker. It is not a [`Capability`]: it is never part of the set that governs
    /// a run, the runtime never offers it to a host, and [`CapabilitySet`] ignores it.
    WorkerCapability, kind = "worker capability" {
        /// A lease of a call of a tool that is not idempotent survives a restart of the runtime
        /// (section 11.6).
        DurableLeases = "durable_leases",
        /// Member `policies` of the worker's `provides`, and policy queries (`invoke` with
        /// `capability` `policy:<name>`) to that worker (sections 7.2 and 7.8; revision 1.4).
        Policies = "policies",
        /// The members `capabilities` of a provided controller, `features` of a provided model,
        /// `context_builders` and `observers` of the worker's `provides`, and a second
        /// announcement of a remote worker that changes them (sections 3.2, 7.2, 7.9 and 11.6;
        /// revision 1.4).
        Provide = "provide",
        /// The worker requests `artifact` and `put_artifact` during a call in flight, and over
        /// HTTP the lease paths `artifacts` (sections 7.10 and 11.6; revision 1.4).
        Artifacts = "artifacts",
    }
}

impl WorkerCapability {
    /// The capability as the name a peer lists.
    pub fn name(self) -> CapabilityName {
        CapabilityName::new(self.as_str())
            .expect("the names of worker capabilities are valid capability names")
    }

    /// Whether a worker negotiated the capability: whether both the worker's list (its `hello`
    /// reply or its announcement) and the runtime's list (its `hello` request or its response
    /// to the announcement) name it.
    pub fn negotiated<A, B>(self, worker: &[A], runtime: &[B]) -> bool
    where
        A: AsRef<str>,
        B: AsRef<str>,
    {
        worker.iter().any(|name| name.as_ref() == self.as_str())
            && runtime.iter().any(|name| name.as_ref() == self.as_str())
    }
}

impl From<WorkerCapability> for CapabilityName {
    fn from(capability: WorkerCapability) -> CapabilityName {
        capability.name()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn host_capabilities_are_negotiated_by_hosts_only() {
        let both = ["model", "remote_workers"];
        let without = ["model", "tool"];
        assert!(HostCapability::RemoteWorkers.negotiated(&both, &both));
        assert!(!HostCapability::RemoteWorkers.negotiated(&both, &without));
        assert!(!HostCapability::RemoteWorkers.negotiated(&without, &both));
        // A host capability is not a capability of the decide contract: a set built from the
        // same names does not change, and no name is shared.
        assert_eq!(
            CapabilitySet::from_names(both),
            CapabilitySet::from_names(["model"])
        );
        for host in HostCapability::ALL {
            assert_eq!(Capability::from_wire(host.as_str()), None);
            assert_eq!(host.name().as_str(), host.as_str());
        }
        assert_eq!(
            serde_json::to_value(HostCapability::RemoteWorkers).unwrap(),
            json!("remote_workers")
        );
        assert_eq!(
            serde_json::from_value::<HostCapability>(json!("worker_policies")).unwrap(),
            HostCapability::WorkerPolicies
        );
        assert!(serde_json::from_value::<HostCapability>(json!("workers")).is_err());
    }

    #[test]
    fn worker_capabilities_are_negotiated_with_workers_only() {
        let both = ["model", "durable_leases"];
        let without = ["model", "tool"];
        assert!(WorkerCapability::DurableLeases.negotiated(&both, &both));
        assert!(!WorkerCapability::DurableLeases.negotiated(&both, &without));
        assert!(!WorkerCapability::DurableLeases.negotiated(&without, &both));
        // Not part of a run's set, and no name is shared with the other kinds.
        assert_eq!(
            CapabilitySet::from_names(both),
            CapabilitySet::from_names(["model"])
        );
        for worker in WorkerCapability::ALL {
            assert_eq!(Capability::from_wire(worker.as_str()), None);
            // `provide` and `artifacts` are both a host and a worker capability (revision 1.4);
            // every other name belongs to one kind.
            let shared = matches!(
                worker,
                WorkerCapability::Provide | WorkerCapability::Artifacts
            );
            assert_eq!(HostCapability::from_wire(worker.as_str()).is_some(), shared);
            assert_eq!(worker.name().as_str(), worker.as_str());
        }
        assert_eq!(
            serde_json::to_value(WorkerCapability::DurableLeases).unwrap(),
            json!("durable_leases")
        );
        assert_eq!(
            serde_json::to_value(WorkerCapability::Policies).unwrap(),
            json!("policies")
        );
        assert!(WorkerCapability::Policies.negotiated(&["policies"], &["model", "policies"]));
        assert!(!WorkerCapability::Policies.negotiated(&["policies"], &["model"]));
    }

    #[test]
    fn deadline_ms_needs_the_capability_deadline() {
        let request = json!({
            "v": 1, "id": "r/0", "run": "r", "input": {}, "state": {},
            "event": {"type": "start"}, "deadline_ms": 30000
        });
        let typed: DecideRequest = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(typed.deadline_ms, Some(30000));
        for error in [
            CapabilitySet::base()
                .check_decide_request_value(&request)
                .unwrap_err(),
            CapabilitySet::base()
                .check_decide_request(&typed)
                .unwrap_err(),
        ] {
            assert_eq!(error.code, ErrorCode::UnsupportedCapability);
            assert_eq!(error.data_member("capability"), Some(&json!("deadline")));
        }
        let with = CapabilitySet::base().with(Capability::Deadline);
        assert!(with.check_decide_request_value(&request).is_ok());
        assert!(with.check_decide_request(&typed).is_ok());
        assert!(CapabilitySet::all().contains(Capability::Deadline));
        assert!(!Capability::Deadline.is_base());
    }

    #[test]
    fn run_info_needs_the_capability_run_info() {
        let request = json!({
            "v": 1, "id": "r/0", "run": "r", "input": {}, "state": {},
            "event": {"type": "start"},
            "run_info": {"tools": [], "models": [], "grants": []}
        });
        let typed: DecideRequest = serde_json::from_value(request.clone()).unwrap();
        assert!(typed.run_info.is_some());
        for error in [
            CapabilitySet::base()
                .check_decide_request_value(&request)
                .unwrap_err(),
            CapabilitySet::base()
                .check_decide_request(&typed)
                .unwrap_err(),
        ] {
            assert_eq!(error.code, ErrorCode::UnsupportedCapability);
            assert_eq!(error.data_member("capability"), Some(&json!("run_info")));
        }
        let with = CapabilitySet::base().with(Capability::RunInfo);
        assert!(with.check_decide_request_value(&request).is_ok());
        assert!(with.check_decide_request(&typed).is_ok());
        assert!(!Capability::RunInfo.is_base());
        assert_eq!(Capability::RunInfo.as_str(), "run_info");
    }

    #[test]
    fn a_provided_controller_has_its_own_set() {
        let connection = CapabilitySet::negotiate(&["input"], &["input", "children", "emit"]);
        let runtime = ["input", "children", "emit", "run_info"];
        let declared = ["children", "run_info", "x_unknown"];
        let own = CapabilitySet::for_controller(connection, Some(&declared[..]), &runtime);
        let names: Vec<&str> = own.iter().map(Capability::as_str).collect();
        // The base, plus what both the controller and the runtime list: wider than the
        // connection, which lacks `children` and `run_info`, and without its `input`.
        assert_eq!(
            names,
            ["model", "tool", "finish", "fail", "children", "run_info"]
        );
        let none: Option<&[&str]> = None;
        assert_eq!(
            CapabilitySet::for_controller(connection, none, &runtime),
            connection
        );
        let empty: [&str; 0] = [];
        assert_eq!(
            CapabilitySet::for_controller(connection, Some(&empty[..]), &runtime),
            CapabilitySet::base()
        );
    }

    #[test]
    fn provide_and_artifacts_are_host_and_worker_capabilities() {
        for name in ["provide", "artifacts"] {
            assert_eq!(HostCapability::from_wire(name).unwrap().as_str(), name);
            assert_eq!(WorkerCapability::from_wire(name).unwrap().as_str(), name);
            assert_eq!(Capability::from_wire(name), None);
        }
        assert!(HostCapability::Provide.negotiated(&["provide"], &["model", "provide"]));
        assert!(!HostCapability::Artifacts.negotiated(&["artifacts"], &["provide"]));
        assert!(WorkerCapability::Artifacts.negotiated(&["artifacts"], &["artifacts"]));
        // Not part of a run's set.
        assert_eq!(
            CapabilitySet::from_names(["provide", "artifacts"]),
            CapabilitySet::base()
        );
    }

    #[test]
    fn the_base_set_is_always_present() {
        let none: [&str; 0] = [];
        let negotiated = CapabilitySet::negotiate(&none, &none);
        assert_eq!(negotiated, CapabilitySet::base());
        for capability in Capability::BASE {
            assert!(negotiated.contains(*capability));
            assert!(capability.is_base());
        }
        assert_eq!(negotiated.iter().count(), 4);
        assert_eq!(CapabilitySet::default(), CapabilitySet::base());
        assert_eq!(
            format!("{negotiated:?}"),
            r#"{"model", "tool", "finish", "fail"}"#
        );
    }

    #[test]
    fn negotiation_is_the_intersection_and_ignores_unknown_names() {
        let request = [
            "model",
            "tool",
            "input",
            "emit",
            "children",
            "tool_streams",
            "x_acme_tracing",
        ];
        let reply = ["input", "children", "budget", "tool_streams"];
        let negotiated = CapabilitySet::negotiate(&request, &reply);
        let names: Vec<&str> = negotiated.iter().map(Capability::as_str).collect();
        assert_eq!(
            names,
            ["model", "tool", "finish", "fail", "input", "children"]
        );
        assert!(!negotiated.contains(Capability::Emit));
        assert!(!negotiated.contains(Capability::Budget));
        assert_eq!(negotiated.to_names().len(), 6);
        assert_eq!(CapabilitySet::all().iter().count(), Capability::ALL.len());
    }

    #[test]
    fn every_capability_has_its_own_bit() {
        let mut seen = 0u16;
        for capability in Capability::ALL {
            assert_eq!(seen & capability.bit(), 0);
            seen |= capability.bit();
            assert_eq!(capability.name().as_str(), capability.as_str());
        }
    }

    #[test]
    fn raw_and_typed_checks_agree() {
        let base = CapabilitySet::base();
        let reply =
            json!({"v": 1, "id": "r/0", "state": {}, "action": {"type": "input", "prompt": "?"}});
        let raw = base.check_decide_reply_value(&reply).unwrap_err();
        let typed = base
            .check_decide_reply(&serde_json::from_value(reply).unwrap())
            .unwrap_err();
        assert_eq!(raw, typed);
        assert_eq!(raw.code, ErrorCode::UnsupportedAction);
        assert_eq!(raw.data_member("type"), Some(&json!("input")));
    }

    #[test]
    fn version_selection() {
        assert_eq!(select_version(ProtocolRange { min: 1, max: 3 }).unwrap(), 1);
        let error = select_version(ProtocolRange { min: 2, max: 3 }).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsupportedVersion);
        assert_eq!(
            error.data_member("supported"),
            Some(&json!({"min": 1, "max": 1}))
        );
        assert_eq!(error.data_member("received"), Some(&json!(2)));
    }
}
