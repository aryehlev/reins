//! Data types shared by the three contracts (`schema/common.schema.json`, specification
//! section 5).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::ident::{
    is_extension_word, ArtifactId, CallId, CapabilityName, Digest, EffectId, Name, RevisionId,
    SyntaxError, WorkspaceId,
};
use crate::serde_util::{float, int, opt_float, opt_int, present};

/// A string is not one of the values an enumeration defines.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind} {value:?}")]
pub struct UnknownValue {
    kind: &'static str,
    value: String,
}

impl UnknownValue {
    pub(crate) fn new(kind: &'static str, value: &str) -> Self {
        Self {
            kind,
            value: value.chars().take(80).collect(),
        }
    }
}

/// Define an enumeration whose values are fixed strings on the wire.
macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        $name:ident, kind = $kind:literal {
            $( $(#[$variant_meta:meta])* $variant:ident = $text:literal, )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $( $(#[$variant_meta])* $variant, )+
        }

        impl $name {
            /// Every value, in the order of the schema.
            pub const ALL: &'static [$name] = &[$( $name::$variant, )+];

            const NAMES: &'static [&'static str] = &[$( $text, )+];

            /// The value as it appears on the wire.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( $name::$variant => $text, )+
                }
            }

            /// The value a wire string stands for, if it is one of them.
            pub fn from_wire(value: &str) -> Option<Self> {
                match value {
                    $( $text => Some($name::$variant), )+
                    _ => None,
                }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::common::UnknownValue;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::from_wire(value).ok_or_else(|| $crate::common::UnknownValue::new($kind, value))
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct EnumVisitor;

                impl ::serde::de::Visitor<'_> for EnumVisitor {
                    type Value = $name;

                    fn expecting(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                        write!(formatter, "a {}", $kind)
                    }

                    fn visit_str<E: ::serde::de::Error>(self, value: &str) -> Result<$name, E> {
                        $name::from_wire(value).ok_or_else(|| E::unknown_variant(value, $name::NAMES))
                    }
                }

                deserializer.deserialize_str(EnumVisitor)
            }
        }
    };
}

pub(crate) use string_enum;

string_enum! {
    /// Side-effect class that policy reasons about.
    EffectClass, kind = "side-effect class" {
        /// Reading files of the workspace.
        FsRead = "fs.read",
        /// Changing files of the workspace.
        FsWrite = "fs.write",
        /// Executing commands.
        Exec = "exec",
        /// Network access.
        Net = "net",
        /// Calling a model from inside a tool.
        Model = "model",
    }
}

/// A set of side-effect classes, in the order the sender wrote them. Items are unique.
pub type EffectClasses = Vec<EffectClass>;

string_enum! {
    /// Minimum isolation a tool requires.
    IsolationLevel, kind = "isolation level" {
        /// The tool may run inside a trusted process.
        None = "none",
        /// A separate process with a scrubbed environment, its own process group, a deadline and
        /// output caps, ended with the runtime (section 10.12).
        Process = "process",
        /// Everything of `process`, and also: no network, its own process namespace, and a file
        /// system that is read-only outside the call's workspace and a private temporary
        /// directory, with the home directory hidden (section 10.12).
        Sandbox = "sandbox",
    }
}

string_enum! {
    /// State of a run.
    RunStatus, kind = "run status" {
        /// The run is executing.
        Running = "running",
        /// The run waits, durably, for the host to resolve an approval request.
        AwaitingApproval = "awaiting_approval",
        /// The run waits, durably, for the host to resolve an input request.
        AwaitingInput = "awaiting_input",
        /// A `finish` action was accepted. Final.
        Completed = "completed",
        /// The run ended with an error. Final.
        Failed = "failed",
        /// The run was cancelled. Final.
        Cancelled = "cancelled",
    }
}

impl RunStatus {
    /// Whether the run has ended: `completed`, `failed` or `cancelled`.
    pub const fn is_final(self) -> bool {
        self.terminal().is_some()
    }

    /// Whether the run waits for the host: `awaiting_approval` or `awaiting_input`.
    pub const fn is_waiting(self) -> bool {
        matches!(self, RunStatus::AwaitingApproval | RunStatus::AwaitingInput)
    }

    /// The final state this status is, if it is one.
    pub const fn terminal(self) -> Option<TerminalStatus> {
        match self {
            RunStatus::Completed => Some(TerminalStatus::Completed),
            RunStatus::Failed => Some(TerminalStatus::Failed),
            RunStatus::Cancelled => Some(TerminalStatus::Cancelled),
            RunStatus::Running | RunStatus::AwaitingApproval | RunStatus::AwaitingInput => None,
        }
    }
}

string_enum! {
    /// Final state of a run.
    TerminalStatus, kind = "final run status" {
        /// A `finish` action was accepted.
        Completed = "completed",
        /// The run ended with an error.
        Failed = "failed",
        /// The run was cancelled.
        Cancelled = "cancelled",
    }
}

impl From<TerminalStatus> for RunStatus {
    fn from(status: TerminalStatus) -> RunStatus {
        match status {
            TerminalStatus::Completed => RunStatus::Completed,
            TerminalStatus::Failed => RunStatus::Failed,
            TerminalStatus::Cancelled => RunStatus::Cancelled,
        }
    }
}

string_enum! {
    /// Type of a controller action in version 1.
    ActionType, kind = "action type" {
        /// Ask a model role for output. Base.
        Model = "model",
        /// Execute a tool. Base.
        Tool = "tool",
        /// Complete the run. Base.
        Finish = "finish",
        /// End the run as failed. Base.
        Fail = "fail",
        /// Ask the host for information. Capability `input`.
        Input = "input",
        /// Record an explicit recovery point. Capability `checkpoint`.
        Checkpoint = "checkpoint",
        /// Create child runs. Capability `children`.
        Spawn = "spawn",
        /// Wait for child runs. Capability `children`.
        Join = "join",
    }
}

string_enum! {
    /// A host's answer to an approval request.
    ApprovalDecision, kind = "approval decision" {
        /// The action may run, once.
        Allow = "allow",
        /// The action must not run.
        Deny = "deny",
    }
}

string_enum! {
    /// Outcome of a policy evaluation.
    PolicyDecisionKind, kind = "policy decision" {
        /// The action may run.
        Allow = "allow",
        /// The action must not run. Final for that exact action in that run.
        Deny = "deny",
        /// The host decides: a pending approval request is created.
        Defer = "defer",
    }
}

string_enum! {
    /// Kind of adapter an `invoke` request targets.
    AdapterKind, kind = "adapter kind" {
        /// A tool. Provided by workers and hosts.
        Tool = "tool",
        /// A model provider. Provided by workers and hosts.
        Model = "model",
        /// A policy. Provided by hosts, and by workers with the worker capability `policies`
        /// (revision 1.4).
        Policy = "policy",
        /// A context builder. Provided by hosts with the host capability `provide` and by
        /// workers with the worker capability `provide` (section 7.9, revision 1.4).
        Context = "context",
        /// Reserved: a verifier is never invoked on the wire. A verifier is a tool that returns
        /// evidence, which the runtime binds to the candidate revision (sections 5.3 and 10.9).
        Verifier = "verifier",
        /// An observer. Provided by hosts with the host capability `provide` and by workers with
        /// the worker capability `provide` (section 7.9, revision 1.4).
        Observer = "observer",
    }
}

/// Target of an `invoke` request: `<kind>:<name>`, for example `tool:parity`.
///
/// Not to be confused with a protocol capability such as `input`
/// ([`Capability`](crate::capability::Capability)).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdapterCapability {
    /// What kind of adapter.
    pub kind: AdapterKind,
    /// Its name.
    pub name: Name,
}

impl AdapterCapability {
    /// The adapter capability `<kind>:<name>`.
    pub fn new(kind: AdapterKind, name: Name) -> Self {
        Self { kind, name }
    }

    /// `tool:<name>`.
    pub fn tool(name: Name) -> Self {
        Self::new(AdapterKind::Tool, name)
    }

    /// `model:<name>`, where the name is that of the provider.
    pub fn model(provider: Name) -> Self {
        Self::new(AdapterKind::Model, provider)
    }

    /// `policy:<name>`.
    pub fn policy(name: Name) -> Self {
        Self::new(AdapterKind::Policy, name)
    }
}

impl fmt::Display for AdapterCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.kind, self.name)
    }
}

impl FromStr for AdapterCapability {
    type Err = SyntaxError;

    fn from_str(value: &str) -> Result<Self, SyntaxError> {
        let error = || {
            SyntaxError::new(
                "adapter capability",
                "<kind>:<name> with kind one of tool, model, policy, context, verifier, observer",
                value,
            )
        };
        let (kind, name) = value.split_once(':').ok_or_else(error)?;
        let kind = AdapterKind::from_wire(kind).ok_or_else(error)?;
        let name = Name::new(name).map_err(|_| error())?;
        Ok(Self { kind, name })
    }
}

impl Serialize for AdapterCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for AdapterCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// An embedded JSON Schema (draft 2020-12): a JSON object or a boolean.
///
/// It must not reference resources outside itself; the runtime never fetches a schema.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonSchema(Value);

impl JsonSchema {
    /// Wrap a schema. Fails unless `schema` is an object or a boolean.
    pub fn new(schema: Value) -> Result<Self, SyntaxError> {
        if schema.is_object() || schema.is_boolean() {
            Ok(Self(schema))
        } else {
            Err(SyntaxError::new(
                "JSON Schema",
                "a JSON object or a boolean",
                &schema.to_string(),
            ))
        }
    }

    /// The schema that accepts every value: `true`.
    pub fn any() -> Self {
        Self(Value::Bool(true))
    }

    /// The schema as a JSON value.
    pub fn as_value(&self) -> &Value {
        &self.0
    }

    /// Unwrap the JSON value.
    pub fn into_value(self) -> Value {
        self.0
    }
}

impl From<Map<String, Value>> for JsonSchema {
    fn from(schema: Map<String, Value>) -> Self {
        Self(Value::Object(schema))
    }
}

impl From<bool> for JsonSchema {
    fn from(schema: bool) -> Self {
        Self(Value::Bool(schema))
    }
}

impl TryFrom<Value> for JsonSchema {
    type Error = SyntaxError;

    fn try_from(schema: Value) -> Result<Self, SyntaxError> {
        Self::new(schema)
    }
}

impl Serialize for JsonSchema {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for JsonSchema {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Value::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// Inclusive range of protocol major versions a peer can speak.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolRange {
    /// Lowest version.
    #[serde(deserialize_with = "int")]
    pub min: u32,
    /// Highest version.
    #[serde(deserialize_with = "int")]
    pub max: u32,
}

impl ProtocolRange {
    /// The range this crate speaks: version 1 only.
    pub const SUPPORTED: ProtocolRange = ProtocolRange {
        min: crate::PROTOCOL_VERSION,
        max: crate::PROTOCOL_VERSION,
    };

    /// Whether `version` lies in the range.
    pub const fn contains(&self, version: u32) -> bool {
        self.min <= version && version <= self.max
    }

    /// The highest version in both ranges, which is what the responder of a `hello` selects.
    /// `None` when the ranges do not overlap (or one of them is empty).
    pub fn select(&self, other: &ProtocolRange) -> Option<u32> {
        let highest = self.max.min(other.max);
        let lowest = self.min.max(other.min);
        (lowest <= highest).then_some(highest)
    }
}

/// Name and version of an implementation, for diagnostics only. Never part of negotiation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerInfo {
    /// Name of the implementation, 1 to 128 characters.
    pub name: String,
    /// Its version, 1 to 64 characters.
    pub version: String,
}

impl PeerInfo {
    /// A name and a version.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

/// A named controller, model or policy that a peer provides.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedItem {
    /// The name it is addressed by.
    pub name: Name,
    /// What it is, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl NamedItem {
    /// An item without a description.
    pub fn new(name: Name) -> Self {
        Self {
            name,
            description: None,
        }
    }
}

/// A controller that a host or a worker provides (revision 1.4). It accepts every [`NamedItem`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedController {
    /// The name it is addressed by.
    pub name: Name,
    /// What it is, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The capabilities this controller handles (section 3.2). Absent: the set of the
    /// connection or announcement. Allowed only with the host or worker capability `provide`;
    /// the schema checks that, this type does not. See
    /// [`CapabilitySet::for_controller`](crate::capability::CapabilitySet::for_controller).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
}

impl ProvidedController {
    /// A controller without a description or capabilities of its own.
    pub fn new(name: Name) -> Self {
        Self {
            name,
            description: None,
            capabilities: None,
        }
    }
}

impl From<NamedItem> for ProvidedController {
    fn from(item: NamedItem) -> Self {
        Self {
            name: item.name,
            description: item.description,
            capabilities: None,
        }
    }
}

/// A model that a host or a worker provides (revision 1.4). It accepts every [`NamedItem`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedModel {
    /// The name it is addressed by.
    pub name: Name,
    /// What it is, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The chat features the model supports (section 7.7). Absent means none. Allowed only with
    /// the host or worker capability `provide`; the schema checks that, this type does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<ChatFeatures>,
}

impl ProvidedModel {
    /// A model without a description or features.
    pub fn new(name: Name) -> Self {
        Self {
            name,
            description: None,
            features: None,
        }
    }

    /// The features it declares, as a set. Absent means none.
    pub fn feature_set(&self) -> ChatFeatureSet {
        self.features.iter().flatten().copied().collect()
    }
}

impl From<NamedItem> for ProvidedModel {
    fn from(item: NamedItem) -> Self {
        Self {
            name: item.name,
            description: item.description,
            features: None,
        }
    }
}

string_enum! {
    /// A feature of the canonical chat shapes that a model provider declares it supports
    /// (section 7.7). Revision 1.4.
    ChatFeature, kind = "chat feature" {
        /// The member `structured` of a chat request.
        Structured = "structured",
        /// `image` blocks, in a message or in the content of a `tool_result` block.
        Image = "image",
        /// `document` blocks.
        Document = "document",
    }
}

/// A set of chat features as the wire writes it: unique items, in the sender's order.
pub type ChatFeatures = Vec<ChatFeature>;

impl ChatFeature {
    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// A set of chat features, for computing the features of a role: those every binding of the
/// role declares ([`ChatFeatureSet::common`]). Revision 1.4.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ChatFeatureSet(u8);

impl ChatFeatureSet {
    /// No feature: what a provider that declares none supports.
    pub const fn empty() -> Self {
        ChatFeatureSet(0)
    }

    /// Every feature of revision 1.4.
    pub fn all() -> Self {
        ChatFeature::ALL.iter().copied().collect()
    }

    /// The features in every one of `sets`: the features of a role whose bindings (the provider
    /// and each fallback) declare `sets`. No set gives no feature.
    pub fn common<I: IntoIterator<Item = ChatFeatureSet>>(sets: I) -> Self {
        let mut sets = sets.into_iter();
        match sets.next() {
            Some(first) => sets.fold(first, ChatFeatureSet::intersection),
            None => ChatFeatureSet::empty(),
        }
    }

    /// The set with one more feature.
    #[must_use]
    pub const fn with(self, feature: ChatFeature) -> Self {
        ChatFeatureSet(self.0 | feature.bit())
    }

    /// Whether the set holds the feature.
    pub const fn contains(self, feature: ChatFeature) -> bool {
        self.0 & feature.bit() != 0
    }

    /// The features in both sets.
    #[must_use]
    pub const fn intersection(self, other: ChatFeatureSet) -> Self {
        ChatFeatureSet(self.0 & other.0)
    }

    /// Whether the set holds no feature.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The features of the set, in the order of the specification.
    pub fn iter(self) -> impl Iterator<Item = ChatFeature> {
        ChatFeature::ALL
            .iter()
            .copied()
            .filter(move |feature| self.contains(*feature))
    }

    /// The set as the wire writes it, in the order of the specification.
    pub fn to_features(self) -> ChatFeatures {
        self.iter().collect()
    }
}

impl FromIterator<ChatFeature> for ChatFeatureSet {
    fn from_iter<I: IntoIterator<Item = ChatFeature>>(features: I) -> Self {
        features
            .into_iter()
            .fold(ChatFeatureSet::empty(), ChatFeatureSet::with)
    }
}

impl fmt::Debug for ChatFeatureSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_set()
            .entries(self.iter().map(ChatFeature::as_str))
            .finish()
    }
}

/// Resources consumed by a run so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// Accepted decisions.
    #[serde(deserialize_with = "int")]
    pub steps: u64,
    /// Input tokens of all model calls.
    #[serde(deserialize_with = "int")]
    pub input_tokens: u64,
    /// Output tokens of all model calls.
    #[serde(deserialize_with = "int")]
    pub output_tokens: u64,
    /// Cost in US dollars; 0 when the providers report no price.
    #[serde(serialize_with = "float")]
    pub cost_usd: f64,
    /// Active time in milliseconds. Time spent waiting for approval or input is not counted.
    #[serde(deserialize_with = "int")]
    pub elapsed_ms: u64,
}

/// Resources consumed by one model call.
///
/// The input counts do not overlap (specification section 5.1): `input_tokens` excludes the
/// tokens in `cache_read_tokens` and `cache_write_tokens`, so the whole input is their sum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUsage {
    /// Input tokens processed without a provider cache (cached input is counted in
    /// `cache_read_tokens` and `cache_write_tokens` instead).
    #[serde(deserialize_with = "int")]
    pub input_tokens: u64,
    /// Tokens the model wrote, reasoning included.
    #[serde(deserialize_with = "int")]
    pub output_tokens: u64,
    /// Input tokens served from a provider cache.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_read_tokens: Option<u64>,
    /// Input tokens written to a provider cache.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_write_tokens: Option<u64>,
    /// Output tokens spent on reasoning that is not part of the text.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_tokens: Option<u64>,
    /// Cost of the call in US dollars, when the adapter knows the price.
    #[serde(
        default,
        serialize_with = "opt_float",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost_usd: Option<f64>,
}

/// Observation or check result as returned by a tool.
///
/// The engine, not the tool, binds it to a call and a workspace revision; see [`BoundEvidence`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// Name that a verification requirement refers to.
    pub name: Name,
    /// Whether the check held.
    pub passed: bool,
    /// One line for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Free-form details.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub data: Option<Value>,
}

impl Evidence {
    /// An observation without summary or details.
    pub fn new(name: Name, passed: bool) -> Self {
        Self {
            name,
            passed,
            summary: None,
            data: None,
        }
    }
}

/// Evidence after the engine bound it to the call that produced it and to the workspace revision
/// that the call was given.
///
/// `workspace` and `revision` are present together, or both absent when the call had no
/// workspace handle; deserialization refuses one without the other, as the schema does
/// (`dependentRequired`), so that every reader (a script journal read in Rust or in another
/// language) sees the same evidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BoundEvidenceWire")]
pub struct BoundEvidence {
    /// Name that a verification requirement refers to.
    pub name: Name,
    /// Whether the check held.
    pub passed: bool,
    /// One line for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Free-form details.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub data: Option<Value>,
    /// The `invoke` request that produced the evidence.
    pub call: CallId,
    /// The effect that call executed.
    pub effect: EffectId,
    /// Tool that returned the evidence.
    pub tool: Name,
    /// Workspace the call was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
    /// Revision the workspace handle carried when the tool was invoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<RevisionId>,
}

/// The members of [`BoundEvidence`] as they arrive, before the pairing check.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoundEvidenceWire {
    name: Name,
    passed: bool,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default, deserialize_with = "present")]
    data: Option<Value>,
    call: CallId,
    effect: EffectId,
    tool: Name,
    #[serde(default)]
    workspace: Option<WorkspaceId>,
    #[serde(default)]
    revision: Option<RevisionId>,
}

impl TryFrom<BoundEvidenceWire> for BoundEvidence {
    type Error = &'static str;

    fn try_from(wire: BoundEvidenceWire) -> Result<Self, Self::Error> {
        match (&wire.workspace, &wire.revision) {
            (Some(_), None) => return Err("bound evidence with a workspace needs its revision"),
            (None, Some(_)) => return Err("bound evidence with a revision needs its workspace"),
            _ => {}
        }
        Ok(Self {
            name: wire.name,
            passed: wire.passed,
            summary: wire.summary,
            data: wire.data,
            call: wire.call,
            effect: wire.effect,
            tool: wire.tool,
            workspace: wire.workspace,
            revision: wire.revision,
        })
    }
}

string_enum! {
    /// What an artifact holds.
    ArtifactKind, kind = "artifact kind" {
        /// A unified diff.
        Diff = "diff",
        /// Output of a command or tool.
        Log = "log",
        /// A stored event payload.
        Json = "json",
        /// Other text.
        Text = "text",
        /// Bytes; returned base64-encoded.
        Binary = "binary",
    }
}

/// Descriptor of an artifact stored by the runtime. Large logs and patches travel as
/// references, never inline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    /// The reference (wire member `ref`), valid only together with the run that produced it.
    #[serde(rename = "ref")]
    pub reference: ArtifactId,
    /// What the artifact holds.
    pub kind: ArtifactKind,
    /// Total size in bytes.
    #[serde(deserialize_with = "int")]
    pub bytes: u64,
    /// Media type of the content, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// Digest of the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Digest>,
}

string_enum! {
    /// What an artifact that a host or a worker creates holds (section 7.10): every
    /// [`ArtifactKind`] but `diff`, which only the runtime creates from a workspace. Revision 1.4.
    PutKind, kind = "artifact kind of a put" {
        /// One JSON text.
        Json = "json",
        /// UTF-8 text.
        Text = "text",
        /// Output of a command or tool, UTF-8.
        Log = "log",
        /// Bytes; the content is base64-encoded.
        Binary = "binary",
    }
}

impl PutKind {
    /// The kind of the stored artifact.
    pub const fn artifact_kind(self) -> ArtifactKind {
        match self {
            PutKind::Json => ArtifactKind::Json,
            PutKind::Text => ArtifactKind::Text,
            PutKind::Log => ArtifactKind::Log,
            PutKind::Binary => ArtifactKind::Binary,
        }
    }
}

/// An artifact a host or a worker creates during a call (section 7.10): never `diff`. The body
/// of the remote-worker step `artifact_put`, and with `invoke` the params of `put_artifact`.
/// Revision 1.4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPut {
    /// What the artifact holds.
    pub kind: PutKind,
    /// The content, encoded as `encoding` says.
    pub content: String,
    /// How `content` is written. Absent means `utf8`; `binary` requires `base64` (the schema
    /// checks that, this type does not).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<crate::host::ArtifactEncoding>,
    /// Media type of the content, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

impl ArtifactPut {
    /// How `content` is written: `utf8` when `encoding` is absent.
    pub fn encoding(&self) -> crate::host::ArtifactEncoding {
        self.encoding.unwrap_or(crate::host::ArtifactEncoding::Utf8)
    }
}

string_enum! {
    /// How a diff changes one file.
    ChangeKind, kind = "file change" {
        /// The file is created.
        Added = "added",
        /// The file exists before and after.
        Modified = "modified",
        /// The file is removed.
        Deleted = "deleted",
        /// The file moves from another path.
        Renamed = "renamed",
    }
}

/// One file touched by a diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileChange {
    /// Workspace-relative path with `/` separators.
    pub path: String,
    /// What happens to the file.
    pub change: ChangeKind,
    /// Previous path, for `renamed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// Reference to a unified diff artifact that turns `base_revision` into `revision`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffRef {
    /// The artifact that holds the diff (wire member `ref`).
    #[serde(rename = "ref")]
    pub reference: ArtifactId,
    /// The workspace the diff belongs to.
    pub workspace: WorkspaceId,
    /// Revision the diff applies to.
    pub base_revision: RevisionId,
    /// Revision the diff produces.
    pub revision: RevisionId,
    /// Size of the diff text in bytes.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub bytes: Option<u64>,
    /// Digest of the diff text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Digest>,
    /// The files the diff touches. Absent when the runtime did not list them or the list exceeds
    /// its limit (section 5.4); the diff artifact always lists the files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<FileChange>>,
}

/// Declaration of a tool: typed input, typed output and side effects (section 5.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSpec {
    /// Name the tool is invoked by.
    pub name: Name,
    /// What the tool does. It may be shown to a model.
    pub description: String,
    /// Schema the arguments are validated against before the call.
    pub input_schema: JsonSchema,
    /// Schema the value is validated against after the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<JsonSchema>,
    /// Every side-effect class the tool can cause. Empty for a pure tool.
    pub effects: EffectClasses,
    /// True when executing the same call again is harmless. The runtime never blindly repeats a
    /// call to a tool that declares false.
    pub idempotent: bool,
    /// Isolation the tool requires. Absent means `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<IsolationLevel>,
    /// JSON Pointers into the arguments, each to a string or an array of strings that holds a
    /// workspace-relative path the call touches (protocol 1.3). Absent: the paths of a call are
    /// unknown. [`paths_in`](ToolSpec::paths_in) reads them. Reading a `ToolSpec` refuses a
    /// pointer that does not name a member (one that does not start with `/`, or has a `~` not
    /// followed by `0` or `1`), as the schema does.
    #[serde(
        default,
        deserialize_with = "member_pointers",
        skip_serializing_if = "Option::is_none"
    )]
    pub path_args: Option<Vec<String>>,
}

/// Read `path_args`: each string must be a JSON Pointer to a member, the schema's
/// `^(/([^~/]|~[01])*)+$`.
fn member_pointers<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    let pointers = Option::<Vec<String>>::deserialize(deserializer)?;
    if let Some(bad) = pointers
        .iter()
        .flatten()
        .find(|pointer| !is_member_pointer(pointer))
    {
        return Err(serde::de::Error::custom(format!(
            "path_args: {bad:?} is not a JSON Pointer to a member of the arguments"
        )));
    }
    Ok(pointers)
}

/// Whether `pointer` is a JSON Pointer (RFC 6901) that names a member: it starts with `/`, and
/// every `~` is followed by `0` or `1`.
fn is_member_pointer(pointer: &str) -> bool {
    let Some(tokens) = pointer.strip_prefix('/') else {
        return false;
    };
    let mut chars = tokens.chars();
    while let Some(char) = chars.next() {
        if char == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

impl ToolSpec {
    /// The isolation the tool requires, with the default applied.
    pub fn required_isolation(&self) -> IsolationLevel {
        self.isolation.unwrap_or(IsolationLevel::None)
    }

    /// The paths P (section 10.4) a call with `args` touches, as [`path_args`](ToolSpec::path_args)
    /// names them: every string a pointer resolves to, and every string of an array one resolves
    /// to, in order and without repeats. A pointer that resolves to nothing contributes nothing.
    /// `None` when the tool declares no `path_args`, or when a pointer is malformed or resolves to
    /// anything other than a string or an array of strings: P is then unknown, as section 5.2
    /// says. The paths are returned as the call gives them; the runtime rejects a call whose
    /// paths are not confined to its workspace.
    pub fn paths_in(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        let pointers = self.path_args.as_ref()?;
        let mut paths: Vec<String> = Vec::new();
        let mut add = |path: &String| {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        };
        for pointer in pointers {
            match resolve_pointer(args, pointer)? {
                None => {}
                Some(Value::String(path)) => add(path),
                Some(Value::Array(items)) => {
                    for item in items {
                        match item {
                            Value::String(path) => add(path),
                            _ => return None,
                        }
                    }
                }
                Some(_) => return None,
            }
        }
        Some(paths)
    }
}

/// Resolve the JSON Pointer `pointer` (RFC 6901) against the object `args`: `None` when the
/// pointer is malformed (it does not start with `/`, or a `~` is not followed by `0` or `1`),
/// `Some(None)` when it names nothing.
fn resolve_pointer<'a>(args: &'a Map<String, Value>, pointer: &str) -> Option<Option<&'a Value>> {
    let mut tokens = pointer.strip_prefix('/')?.split('/');
    let first = unescape_token(tokens.next()?)?;
    let mut value = args.get(&first);
    for token in tokens {
        let token = unescape_token(token)?;
        value = match value {
            Some(Value::Object(members)) => members.get(&token),
            Some(Value::Array(items)) => {
                let canonical = token == "0" || !token.starts_with('0');
                let index = token.parse::<usize>().ok().filter(|_| canonical);
                index.and_then(|index| items.get(index))
            }
            _ => None,
        };
    }
    Some(value)
}

/// One reference token of a JSON Pointer with `~1` and `~0` decoded, or `None` when it has a
/// `~` that is not followed by `0` or `1`.
fn unescape_token(token: &str) -> Option<String> {
    let mut decoded = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(character) = chars.next() {
        if character == '~' {
            match chars.next() {
                Some('0') => decoded.push('~'),
                Some('1') => decoded.push('/'),
                _ => return None,
            }
        } else {
            decoded.push(character);
        }
    }
    Some(decoded)
}

/// Kind of workspace.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceKind {
    /// Operate in place on a directory.
    Local,
    /// Operate on a private copy. The original is never changed.
    Disposable,
    /// An implementation-defined kind; the name starts with `x_`.
    Other(String),
}

impl WorkspaceKind {
    /// The kind as it appears on the wire.
    pub fn as_str(&self) -> &str {
        match self {
            WorkspaceKind::Local => "local",
            WorkspaceKind::Disposable => "disposable",
            WorkspaceKind::Other(kind) => kind,
        }
    }
}

impl fmt::Display for WorkspaceKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for WorkspaceKind {
    type Err = SyntaxError;

    fn from_str(value: &str) -> Result<Self, SyntaxError> {
        match value {
            "local" => Ok(WorkspaceKind::Local),
            "disposable" => Ok(WorkspaceKind::Disposable),
            other if is_extension_word(other) => Ok(WorkspaceKind::Other(other.to_owned())),
            other => Err(SyntaxError::new(
                "workspace kind",
                "local, disposable or an implementation-defined kind that starts with x_",
                other,
            )),
        }
    }
}

impl Serialize for WorkspaceKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WorkspaceKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Workspace a host attaches to a task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSpec {
    /// Kind of workspace.
    pub kind: WorkspaceKind,
    /// Absolute path of the directory (`local`) or of the directory to copy (`disposable`).
    /// Required for those two kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Side-effect classes permitted on this workspace. Absent means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<EffectClasses>,
    /// Settings of the workspace implementation, for any kind: for example what a local or
    /// disposable workspace ignores, or the settings of an implementation-defined kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

/// Scoped handle to a workspace, passed to an adapter for the duration of one call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceHandle {
    /// Identifier of the workspace.
    pub id: WorkspaceId,
    /// Kind of workspace.
    pub kind: WorkspaceKind,
    /// Absolute path of the working directory, when the workspace is reachable through the
    /// local filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Revision of the workspace when the call was dispatched.
    pub revision: RevisionId,
    /// Side-effect classes the call may cause on this workspace.
    pub grants: EffectClasses,
}

/// Scoped resource handles of one call. Version 1 defines one handle, `workspace`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handles {
    /// The workspace the call may use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceHandle>,
}

/// Limits of a run. An absent member means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Accepted decisions.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_steps: Option<u64>,
    /// Input plus output tokens over all model calls.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<u64>,
    /// Active time in milliseconds.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_elapsed_ms: Option<u64>,
    /// Reported cost of all model calls in US dollars.
    #[serde(
        default,
        serialize_with = "opt_float",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_cost_usd: Option<f64>,
    /// Child runs executing at the same time.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_concurrency: Option<u64>,
}

/// What is left of each configured limit. A member is present only when the limit is configured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetRemaining {
    /// Decisions left.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub steps: Option<u64>,
    /// Tokens left.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub tokens: Option<u64>,
    /// Active milliseconds left.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub elapsed_ms: Option<u64>,
    /// US dollars left.
    #[serde(
        default,
        serialize_with = "opt_float",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost_usd: Option<f64>,
}

impl BudgetRemaining {
    /// Whether no limit is configured, in which case the member is left out of a decide request.
    pub fn is_empty(&self) -> bool {
        self.steps.is_none()
            && self.tokens.is_none()
            && self.elapsed_ms.is_none()
            && self.cost_usd.is_none()
    }
}

/// Digest of each file an approval is bound to, by workspace-relative path. `None` (`null` on
/// the wire) binds to the absence of the file.
pub type BaseHashes = BTreeMap<String, Option<Digest>>;

/// Workspace-relative paths with `/` separators.
pub type Paths = Vec<String>;

/// Protocol capabilities as a peer lists them in `hello`, including names this crate does not
/// know. See [`CapabilitySet`](crate::capability::CapabilitySet) for negotiation.
pub type Capabilities = Vec<CapabilityName>;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn string_enums_match_the_wire() {
        assert_eq!(EffectClass::FsRead.as_str(), "fs.read");
        assert_eq!(
            serde_json::to_value(EffectClass::ALL).unwrap(),
            json!(["fs.read", "fs.write", "exec", "net", "model"])
        );
        assert_eq!(
            "fs.write".parse::<EffectClass>().unwrap(),
            EffectClass::FsWrite
        );
        assert!("fs.delete".parse::<EffectClass>().is_err());
        assert!(serde_json::from_value::<EffectClass>(json!("FS.READ")).is_err());
        assert!(serde_json::from_value::<EffectClass>(json!(1)).is_err());
        assert_eq!(RunStatus::AwaitingApproval.to_string(), "awaiting_approval");
        assert_eq!(
            serde_json::from_value::<RunStatus>(json!("awaiting_input")).unwrap(),
            RunStatus::AwaitingInput
        );
        assert_eq!(ActionType::ALL.len(), 8);
    }

    #[test]
    fn run_status_knows_what_is_final() {
        for status in RunStatus::ALL {
            let is_final = matches!(
                status,
                RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
            );
            assert_eq!(status.is_final(), is_final, "{status}");
            if let Some(terminal) = status.terminal() {
                assert_eq!(RunStatus::from(terminal), *status);
                assert_eq!(terminal.as_str(), status.as_str());
            }
        }
        assert!(RunStatus::AwaitingInput.is_waiting());
        assert!(!RunStatus::Running.is_waiting());
    }

    #[test]
    fn adapter_capabilities() {
        let capability: AdapterCapability = "tool:workspace.apply_patch".parse().unwrap();
        assert_eq!(capability.kind, AdapterKind::Tool);
        assert_eq!(capability.name, "workspace.apply_patch");
        assert_eq!(capability.to_string(), "tool:workspace.apply_patch");
        assert_eq!(
            serde_json::to_value(&capability).unwrap(),
            json!("tool:workspace.apply_patch")
        );
        assert_eq!(
            AdapterCapability::model("anthropic".parse().unwrap()).to_string(),
            "model:anthropic"
        );
        assert_eq!(
            AdapterCapability::policy("project".parse().unwrap()).to_string(),
            "policy:project"
        );
        assert_eq!(
            AdapterCapability::tool("parity".parse().unwrap()).to_string(),
            "tool:parity"
        );
        for bad in [
            "parity",
            "tool:",
            ":parity",
            "plugin:parity",
            "tool:a b",
            "tool:a:b",
            "Tool:parity",
        ] {
            assert!(bad.parse::<AdapterCapability>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn json_schema_is_an_object_or_a_boolean() {
        assert!(JsonSchema::new(json!({"type": "object"})).is_ok());
        assert!(JsonSchema::new(json!(false)).is_ok());
        assert_eq!(JsonSchema::any().as_value(), &json!(true));
        assert_eq!(JsonSchema::from(true), JsonSchema::any());
        for bad in [json!("object"), json!(null), json!([]), json!(1)] {
            assert!(JsonSchema::new(bad.clone()).is_err());
            assert!(serde_json::from_value::<JsonSchema>(bad).is_err());
        }
    }

    #[test]
    fn version_selection_takes_the_highest_common_version() {
        let one = ProtocolRange { min: 1, max: 1 };
        assert_eq!(ProtocolRange::SUPPORTED, one);
        assert_eq!(one.select(&ProtocolRange { min: 1, max: 2 }), Some(1));
        assert_eq!(
            ProtocolRange { min: 1, max: 3 }.select(&ProtocolRange { min: 2, max: 5 }),
            Some(3)
        );
        assert_eq!(one.select(&ProtocolRange { min: 2, max: 3 }), None);
        assert_eq!(ProtocolRange { min: 2, max: 3 }.select(&one), None);
        assert_eq!(
            ProtocolRange { min: 3, max: 2 }.select(&ProtocolRange { min: 1, max: 5 }),
            None
        );
        assert!(one.contains(1));
        assert!(!one.contains(2));
    }

    #[test]
    fn workspace_kinds() {
        assert_eq!(
            "local".parse::<WorkspaceKind>().unwrap(),
            WorkspaceKind::Local
        );
        assert_eq!(
            "disposable".parse::<WorkspaceKind>().unwrap(),
            WorkspaceKind::Disposable
        );
        assert_eq!(
            "x_remote".parse::<WorkspaceKind>().unwrap(),
            WorkspaceKind::Other("x_remote".to_owned())
        );
        assert!("container".parse::<WorkspaceKind>().is_err());
        assert!("x_".parse::<WorkspaceKind>().is_err());
        assert_eq!(
            serde_json::to_value(WorkspaceKind::Other("x_remote".to_owned())).unwrap(),
            json!("x_remote")
        );
    }

    #[test]
    fn base_hashes_keep_null() {
        let text = json!({"shout.py": "sha256:723acf80efba43c7be0aef80a254cfcd2df912f5a663398d8d8795f981469582", "new.py": null});
        let hashes: BaseHashes = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(hashes["new.py"], None);
        assert_eq!(serde_json::to_value(&hashes).unwrap(), text);
    }

    #[test]
    fn evidence_data_keeps_null_and_unknown_members_are_errors() {
        let text = json!({"name": "tests", "passed": true, "data": null});
        let evidence: Evidence = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(evidence.data, Some(Value::Null));
        assert_eq!(serde_json::to_value(&evidence).unwrap(), text);
        assert_eq!(
            serde_json::to_value(Evidence::new("tests".parse().unwrap(), false)).unwrap(),
            json!({"name": "tests", "passed": false})
        );
        // A tool cannot bind evidence itself.
        let forged = json!({"name": "tests", "passed": true, "revision": "rev_9"});
        assert!(serde_json::from_value::<Evidence>(forged).is_err());
    }

    #[test]
    fn bound_evidence_has_its_workspace_and_revision_together() {
        let base =
            json!({"name": "c", "passed": true, "call": "c1", "effect": "run/1", "tool": "read"});
        let with = |members: Value| {
            let mut value = base.clone();
            for (key, member) in members.as_object().unwrap() {
                value[key] = member.clone();
            }
            serde_json::from_value::<BoundEvidence>(value)
        };
        for half in [json!({"workspace": "ws_2"}), json!({"revision": "rev_2"})] {
            let error = with(half.clone()).unwrap_err().to_string();
            assert!(error.contains("needs its"), "{half}: {error}");
        }
        let both = with(json!({"workspace": "ws_2", "revision": "rev_2", "data": null})).unwrap();
        assert_eq!(
            (
                both.workspace.unwrap().as_str(),
                both.revision.unwrap().as_str()
            ),
            ("ws_2", "rev_2")
        );
        assert_eq!(both.data, Some(Value::Null), "null data is kept");
        let neither = with(json!({})).unwrap();
        assert_eq!(serde_json::to_value(&neither).unwrap(), base);
        assert!(
            with(json!({"extra": 1})).is_err(),
            "unknown members are errors"
        );
    }

    #[test]
    fn budget_remaining_emptiness() {
        assert!(BudgetRemaining::default().is_empty());
        assert!(!BudgetRemaining {
            cost_usd: Some(0.0),
            ..Default::default()
        }
        .is_empty());
        assert_eq!(
            serde_json::to_value(BudgetRemaining {
                steps: Some(3),
                cost_usd: Some(1.5),
                ..Default::default()
            })
            .unwrap(),
            json!({"steps": 3, "cost_usd": 1.5})
        );
    }

    #[test]
    fn path_args_name_the_paths_of_a_call() {
        let spec = |path_args: Value| -> ToolSpec {
            let mut spec = json!({
                "name": "edit",
                "description": "Edit files.",
                "input_schema": {"type": "object"},
                "effects": ["fs.write"],
                "idempotent": false,
            });
            if !path_args.is_null() {
                spec["path_args"] = path_args;
            }
            serde_json::from_value(spec).unwrap()
        };
        let args = |value: Value| value.as_object().unwrap().clone();

        // No `path_args`: the paths are unknown, and the member is not written back.
        let plain = spec(Value::Null);
        assert_eq!(plain.paths_in(&args(json!({"path": "a.txt"}))), None);
        assert!(serde_json::to_value(&plain)
            .unwrap()
            .get("path_args")
            .is_none());

        // Strings and arrays of strings, in order, without repeats; absent members add nothing.
        let edit = spec(json!(["/path", "/also", "/more/0", "/a~1b", "/t~0"]));
        assert_eq!(
            serde_json::to_value(&edit).unwrap()["path_args"],
            json!(["/path", "/also", "/more/0", "/a~1b", "/t~0"])
        );
        assert_eq!(
            edit.paths_in(&args(json!({
                "path": "src/a.rs",
                "also": ["src/b.rs", "src/a.rs"],
                "more": ["docs/c.md", "ignored.md"],
                "a/b": "x.txt",
                "t~": "y.txt",
            }))),
            Some(vec![
                "src/a.rs".to_owned(),
                "src/b.rs".to_owned(),
                "docs/c.md".to_owned(),
                "x.txt".to_owned(),
                "y.txt".to_owned(),
            ])
        );
        assert_eq!(edit.paths_in(&args(json!({}))), Some(Vec::new()));
        assert_eq!(edit.paths_in(&args(json!({"more": []}))), Some(Vec::new()));

        // Anything other than a string or an array of strings makes the paths unknown.
        assert_eq!(edit.paths_in(&args(json!({"path": 3}))), None);
        assert_eq!(edit.paths_in(&args(json!({"path": null}))), None);
        assert_eq!(edit.paths_in(&args(json!({"also": ["a", 1]}))), None);
        assert_eq!(edit.paths_in(&args(json!({"also": {"a": "b"}}))), None);

        // A pointer that does not name a member is refused when the spec is read, as by the schema.
        for bad in ["", "path", "/a~2", "/a~", "/ok/~x"] {
            let error = serde_json::from_value::<ToolSpec>(json!({
                "name": "edit",
                "description": "Edit files.",
                "input_schema": {"type": "object"},
                "effects": ["fs.write"],
                "idempotent": false,
                "path_args": ["/path", bad],
            }))
            .unwrap_err();
            assert!(error.to_string().contains("path_args"), "{bad:?}: {error}");
        }
        assert!(serde_json::from_value::<ToolSpec>(json!({
            "name": "edit",
            "description": "Edit files.",
            "input_schema": {"type": "object"},
            "effects": ["fs.write"],
            "idempotent": false,
            "path_args": ["/", "/~0~1", "/a/0"],
        }))
        .is_ok());

        // Array indexes are canonical decimal numbers.
        let indexed = spec(json!(["/files/1"]));
        let files = args(json!({"files": ["a", "b"]}));
        assert_eq!(indexed.paths_in(&files), Some(vec!["b".to_owned()]));
        let leading_zero = spec(json!(["/files/01"]));
        assert_eq!(leading_zero.paths_in(&files), Some(Vec::new()));

        // A malformed pointer, which reading a spec refuses but code can still set, makes the
        // paths unknown.
        for bad in ["path", "/a~2", "/a~"] {
            let mut malformed = spec(json!(["/files/0"]));
            malformed.path_args = Some(vec![bad.to_owned()]);
            assert_eq!(malformed.paths_in(&files), None, "{bad}");
        }
    }
}
