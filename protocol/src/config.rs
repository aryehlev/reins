//! The run configuration (`schema/config.schema.json`, specification section 9).
//!
//! A host passes it in `start`. It names the controller, binds model roles to providers, lists
//! the tools of the run, describes the workers to launch, and sets policy, verification, limits
//! and deadlines. Credentials are never part of it: a worker's environment refers to variables
//! of the runtime's environment by name ([`EnvValue::FromEnvironment`]).

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::adapter::WorkerProvides;
use crate::common::{string_enum, Budget, EffectClass, EffectClasses, PolicyDecisionKind};
use crate::envelope::Extensions;
use crate::ident::{checked_string, Name};
use crate::serde_util::{int, opt_int, string_constant};

/// The version of the configuration format: `1`.
pub const CONFIG_VERSION: u32 = 1;

/// The member `version` of a run configuration: the constant `1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ConfigVersion;

impl Serialize for ConfigVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(CONFIG_VERSION)
    }
}

impl<'de> Deserialize<'de> for ConfigVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let version: u64 = int(deserializer)?;
        if version == u64::from(CONFIG_VERSION) {
            Ok(ConfigVersion)
        } else {
            Err(de::Error::custom(format_args!(
                "unsupported configuration version {version}, expected {CONFIG_VERSION}"
            )))
        }
    }
}

string_enum! {
    /// Where the controller of a run lives.
    ControllerKind, kind = "controller kind" {
        /// Built into the runtime.
        Builtin = "builtin",
        /// Served by the host over its connection.
        Host = "host",
        /// Served by a worker of this configuration.
        Worker = "worker",
    }
}

/// The controller of a run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Controller {
    /// Where the controller lives.
    pub kind: ControllerKind,
    /// Name of the controller.
    pub name: Name,
    /// Key in `workers` of the worker that serves it. Required for the kind `worker`, forbidden
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<Name>,
    /// Settings for a built-in controller. Not sent on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

/// A provider and a model to call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelTarget {
    /// Model adapter: built into the runtime, or listed under `provides.models` by a worker or
    /// the host.
    pub provider: Name,
    /// The provider's model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider options, for example `{"api_key_env": "NAME"}`. Never a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

/// What a model role is bound to: a target and the targets to fall back to, in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBinding {
    /// Model adapter: built into the runtime, or listed under `provides.models` by a worker or
    /// the host.
    pub provider: Name,
    /// The provider's model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider options, for example `{"api_key_env": "NAME"}`. Never a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
    /// Targets tried in order when the previous one fails with `model_failed` or
    /// `deadline_exceeded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Vec<ModelTarget>>,
}

checked_string! {
    /// Name of an environment variable: `^[A-Za-z_][A-Za-z0-9_]*$`.
    EnvName, kind = "environment variable name", expected = "a letter or _ followed by letters, digits and _", check = is_env_name
}

fn is_env_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Value of an environment variable of a worker.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EnvValue {
    /// A literal string. It must not be a credential.
    Literal(String),
    /// The value of a variable of the runtime's own environment (`{"from": "<name>"}`). This is
    /// how a credential reaches a worker without appearing in the configuration.
    FromEnvironment(EnvName),
}

impl Serialize for EnvValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            EnvValue::Literal(value) => serializer.serialize_str(value),
            EnvValue::FromEnvironment(name) => {
                let mut object = serializer.serialize_struct("EnvValue", 1)?;
                object.serialize_field("from", name)?;
                object.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for EnvValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvValueVisitor;

        impl<'de> Visitor<'de> for EnvValueVisitor {
            type Value = EnvValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or an object with the member `from`")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<EnvValue, E> {
                Ok(EnvValue::Literal(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<EnvValue, E> {
                Ok(EnvValue::Literal(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<EnvValue, A::Error> {
                let mut from = None;
                while let Some(member) = map.next_key::<String>()? {
                    if member != "from" {
                        return Err(de::Error::unknown_field(&member, &["from"]));
                    }
                    if from.is_some() {
                        return Err(de::Error::duplicate_field("from"));
                    }
                    from = Some(map.next_value::<EnvName>()?);
                }
                from.map(EnvValue::FromEnvironment)
                    .ok_or_else(|| de::Error::missing_field("from"))
            }
        }

        deserializer.deserialize_any(EnvValueVisitor)
    }
}

string_enum! {
    /// How a worker of the configuration is reached (section 9).
    WorkerKind, kind = "worker kind" {
        /// A process the runtime starts and supervises.
        Process = "process",
        /// A remote worker that connects to the runtime over HTTP and leases requests (section
        /// 11.6). It requires the host capability `remote_workers`.
        Remote = "remote",
    }
}

/// A worker of the run: a process to launch, or a remote worker that leases requests.
///
/// A remote entry is `{"kind":"remote"}` and nothing else: its key in `workers` is the remote
/// worker name, and what it provides comes from its announcement (section 11.6). For a remote
/// entry `command` is empty and the other members are `None`; deserializing refuses a remote
/// entry with any other member, and a process entry without `command`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Worker {
    /// `process` or `remote`. Absent means `process`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<WorkerKind>,
    /// Program and arguments. No shell is involved. Empty for a remote worker.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Absent means true. With false the runtime sends no `hello` and uses only the base
    /// capabilities (section 3.4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handshake: Option<bool>,
    /// Variables added to the environment of the worker. Beyond these and the fixed baseline the
    /// specification lists, nothing is inherited from the runtime.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<EnvName, EnvValue>>,
    /// What the worker serves. Required when `handshake` is false, forbidden otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provides: Option<WorkerProvides>,
}

impl Worker {
    /// A process worker that runs `command`, with a handshake and no added environment.
    pub fn process(command: Vec<String>) -> Self {
        Self {
            kind: None,
            command,
            handshake: None,
            env: None,
            provides: None,
        }
    }

    /// The remote worker entry `{"kind":"remote"}`.
    pub fn remote() -> Self {
        Self {
            kind: Some(WorkerKind::Remote),
            command: Vec::new(),
            handshake: None,
            env: None,
            provides: None,
        }
    }

    /// How the worker is reached, with the default applied.
    pub fn kind(&self) -> WorkerKind {
        self.kind.unwrap_or(WorkerKind::Process)
    }

    /// Whether this is a remote worker (section 11.6).
    pub fn is_remote(&self) -> bool {
        self.kind() == WorkerKind::Remote
    }

    /// Whether the runtime sends `hello` to the worker, with the default applied.
    pub fn handshake(&self) -> bool {
        self.handshake.unwrap_or(true)
    }
}

/// The members of a worker entry as they are read, before the rules that relate them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerMembers {
    #[serde(default)]
    kind: Option<WorkerKind>,
    #[serde(default)]
    command: Option<Vec<String>>,
    #[serde(default)]
    handshake: Option<bool>,
    #[serde(default)]
    env: Option<BTreeMap<EnvName, EnvValue>>,
    #[serde(default)]
    provides: Option<WorkerProvides>,
}

impl<'de> Deserialize<'de> for Worker {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let members = WorkerMembers::deserialize(deserializer)?;
        if members.kind == Some(WorkerKind::Remote) {
            let others = [
                ("command", members.command.is_some()),
                ("handshake", members.handshake.is_some()),
                ("env", members.env.is_some()),
                ("provides", members.provides.is_some()),
            ];
            if let Some((member, _)) = others.iter().find(|(_, present)| *present) {
                return Err(de::Error::custom(format_args!(
                    "a remote worker has no member besides `kind`, but `{member}` is present"
                )));
            }
            return Ok(Worker::remote());
        }
        let command = members
            .command
            .ok_or_else(|| de::Error::missing_field("command"))?;
        Ok(Worker {
            kind: members.kind,
            command,
            handshake: members.handshake,
            env: members.env,
            provides: members.provides,
        })
    }
}

/// One rule of a static policy. A rule matches when every member it states matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    /// Tool name; `*` matches any run of characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Side-effect class the rule is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectClass>,
    /// Globs over workspace-relative paths. The rule matches when every path of the call matches
    /// one of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// What the rule decides.
    pub decision: PolicyDecisionKind,
    /// With `defer`: milliseconds after which the approval request expires.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub deadline_ms: Option<u64>,
}

/// A policy evaluated by the runtime (section 10.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticPolicy {
    /// Decision when no rule matches.
    pub default: PolicyDecisionKind,
    /// Evaluated in order; the first rule that matches an effect class decides for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<PolicyRule>>,
}

string_constant! {
    /// The `kind` of a host policy: `"host"`.
    HostPolicyKind = "host"
}

/// A policy served by the host as the adapter `policy:<name>`.
///
/// On the wire it is `{"kind":"host","name":...}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HostPolicy {
    /// Name of the policy the host provides.
    pub name: Name,
}

impl Serialize for HostPolicy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut policy = serializer.serialize_struct("HostPolicy", 2)?;
        policy.serialize_field("kind", HostPolicyKind::VALUE)?;
        policy.serialize_field("name", &self.name)?;
        policy.end()
    }
}

impl<'de> Deserialize<'de> for HostPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(rename = "kind")]
            _kind: HostPolicyKind,
            name: Name,
        }

        Wire::deserialize(deserializer).map(|wire| HostPolicy { name: wire.name })
    }
}

string_constant! {
    /// The `kind` of a worker policy: `"worker"`.
    WorkerPolicyKind = "worker"
}

/// A policy served by a configured worker as the adapter `policy:<name>` (revision 1.4).
///
/// It needs the host capability `worker_policies`
/// ([`HostCapability::WorkerPolicies`](crate::capability::HostCapability::WorkerPolicies)), and
/// the worker the worker capability `policies`
/// ([`WorkerCapability::Policies`](crate::capability::WorkerCapability::Policies)). On the wire
/// it is `{"kind":"worker","worker":...,"name":...}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WorkerPolicy {
    /// Key in `workers` of the worker that serves the policy.
    pub worker: Name,
    /// Name of the policy, as the worker lists it under `provides.policies`.
    pub name: Name,
}

impl Serialize for WorkerPolicy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut policy = serializer.serialize_struct("WorkerPolicy", 3)?;
        policy.serialize_field("kind", WorkerPolicyKind::VALUE)?;
        policy.serialize_field("worker", &self.worker)?;
        policy.serialize_field("name", &self.name)?;
        policy.end()
    }
}

impl<'de> Deserialize<'de> for WorkerPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(rename = "kind")]
            _kind: WorkerPolicyKind,
            worker: Name,
            name: Name,
        }

        Wire::deserialize(deserializer).map(|wire| WorkerPolicy {
            worker: wire.worker,
            name: wire.name,
        })
    }
}

/// The policy of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Rules evaluated by the runtime.
    Static(StaticPolicy),
    /// A policy the host serves.
    Host(HostPolicy),
    /// A policy a configured worker serves (revision 1.4).
    Worker(WorkerPolicy),
}

impl Serialize for Policy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Policy::Static(policy) => policy.serialize(serializer),
            Policy::Host(policy) => policy.serialize(serializer),
            Policy::Worker(policy) => policy.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Policy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A host or worker policy has `kind`, which says which; a static policy has `default`
        // and no `kind`.
        let value = Value::deserialize(deserializer)?;
        if value.get("kind").and_then(Value::as_str) == Some(WorkerPolicyKind::VALUE) {
            WorkerPolicy::deserialize(value)
                .map(Policy::Worker)
                .map_err(de::Error::custom)
        } else if value.get("kind").is_some() {
            HostPolicy::deserialize(value)
                .map(Policy::Host)
                .map_err(de::Error::custom)
        } else {
            StaticPolicy::deserialize(value)
                .map(Policy::Static)
                .map_err(de::Error::custom)
        }
    }
}

/// Evidence a `finish` needs before the runtime accepts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verify {
    /// Evidence names that each need a passing item for the candidate revision (section 10.9).
    pub require: Vec<Name>,
}

/// How context for model calls is assembled.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    /// Context builder to use. Absent means the runtime's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<Name>,
    /// Upper bound on the assembled context, in tokens.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<u64>,
    /// Upper bound on the assembled context, in bytes.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_bytes: Option<u64>,
    /// Settings for the builder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

/// Deadlines of single requests, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deadlines {
    /// Deadline of a `decide` request, over all attempts. Absent means 30000.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub decide_ms: Option<u64>,
    /// Deadline of a model call. Absent means 300000.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_ms: Option<u64>,
    /// Deadline of a tool call. Absent means 120000.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_ms: Option<u64>,
}

/// The run configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunConfig {
    /// Version of the configuration format: `1`.
    pub version: ConfigVersion,
    /// The controller of the run.
    pub controller: Controller,
    /// Model roles, by role name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<BTreeMap<Name, ModelBinding>>,
    /// Tools the run may use. Absent means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Name>>,
    /// Worker processes, by worker name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workers: Option<BTreeMap<Name, Worker>>,
    /// The policy. Absent means `{"default": "deny"}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    /// The verification gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
    /// How context is assembled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Context>,
    /// Limits of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    /// Side-effect classes the task may cause at all. Absent means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<EffectClasses>,
    /// Deadlines of single requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadlines: Option<Deadlines>,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl RunConfig {
    /// A configuration that names a controller and leaves everything else to the defaults.
    pub fn new(controller: Controller) -> Self {
        Self {
            version: ConfigVersion,
            controller,
            models: None,
            tools: None,
            workers: None,
            policy: None,
            verify: None,
            context: None,
            budget: None,
            grants: None,
            deadlines: None,
            extensions: Extensions::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_configuration_round_trips() {
        let text = json!({
            "version": 1,
            "controller": {"kind": "worker", "name": "repair", "worker": "py"},
            "models": {"coder": {"provider": "scripted", "fallback": [{"provider": "other", "model": "m"}]}},
            "tools": ["run_tests"],
            "workers": {
                "py": {
                    "command": ["python3", "worker.py"],
                    "env": {"API_KEY": {"from": "PROVIDER_API_KEY"}, "MODE": "test"}
                }
            },
            "policy": {"default": "defer", "rules": [{"effect": "fs.read", "decision": "allow"}]},
            "verify": {"require": ["tests"]},
            "budget": {"max_steps": 24, "max_cost_usd": 5},
            "grants": ["fs.read", "exec"],
            "deadlines": {"decide_ms": 1000},
            "x_owner": "team"
        });
        let config: RunConfig = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(config.controller.kind, ControllerKind::Worker);
        let worker = &config.workers.as_ref().unwrap()["py"];
        assert!(worker.handshake());
        assert_eq!(
            worker.env.as_ref().unwrap()["API_KEY"],
            EnvValue::FromEnvironment("PROVIDER_API_KEY".parse().unwrap())
        );
        assert!(matches!(config.policy, Some(Policy::Static(_))));
        assert_eq!(serde_json::to_value(&config).unwrap(), text);
    }

    #[test]
    fn policies_and_environment_values_are_closed() {
        let host: Policy =
            serde_json::from_value(json!({"kind": "host", "name": "review"})).unwrap();
        assert_eq!(
            host,
            Policy::Host(HostPolicy {
                name: "review".parse().unwrap()
            })
        );
        assert_eq!(
            serde_json::to_value(&host).unwrap(),
            json!({"kind": "host", "name": "review"})
        );
        let worker: Policy = serde_json::from_value(
            json!({"kind": "worker", "worker": "reviewer", "name": "review"}),
        )
        .unwrap();
        assert_eq!(
            worker,
            Policy::Worker(WorkerPolicy {
                worker: "reviewer".parse().unwrap(),
                name: "review".parse().unwrap(),
            })
        );
        assert_eq!(
            serde_json::to_value(&worker).unwrap(),
            json!({"kind": "worker", "worker": "reviewer", "name": "review"})
        );
        for bad in [
            json!({"kind": "host", "name": "review", "default": "allow"}),
            json!({"kind": "host", "worker": "reviewer", "name": "review"}),
            json!({"kind": "worker", "name": "review"}),
            json!({"kind": "worker", "worker": "reviewer"}),
            json!({"kind": "worker", "worker": "reviewer", "name": "review", "default": "deny"}),
            json!({"kind": "worker", "worker": ".bad", "name": "review"}),
            json!({"kind": "process", "name": "review"}),
            json!({"rules": []}),
            json!({"default": "maybe"}),
        ] {
            assert!(
                serde_json::from_value::<Policy>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        for bad in [
            json!({"from": "1BAD"}),
            json!({"from": "A", "extra": 1}),
            json!({}),
            json!(3),
            json!({"from": "A-B"}),
        ] {
            assert!(
                serde_json::from_value::<EnvValue>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        assert!(serde_json::from_value::<RunConfig>(
            json!({"version": 2, "controller": {"kind": "builtin", "name": "c"}})
        )
        .is_err());
        assert!(serde_json::from_value::<RunConfig>(
            json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "extra": 1})
        )
        .is_err());
    }

    #[test]
    fn workers_are_processes_or_remote() {
        let remote: Worker = serde_json::from_value(json!({"kind": "remote"})).unwrap();
        assert_eq!(remote, Worker::remote());
        assert!(remote.is_remote());
        assert!(remote.command.is_empty());
        assert_eq!(
            serde_json::to_value(&remote).unwrap(),
            json!({"kind": "remote"})
        );

        let process: Worker =
            serde_json::from_value(json!({"command": ["python3", "worker.py"]})).unwrap();
        assert_eq!(process.kind(), WorkerKind::Process);
        assert_eq!(
            process,
            Worker::process(vec!["python3".into(), "worker.py".into()])
        );
        let explicit: Worker =
            serde_json::from_value(json!({"kind": "process", "command": ["w"]})).unwrap();
        assert_eq!(explicit.kind, Some(WorkerKind::Process));
        assert!(!explicit.is_remote());
        assert_eq!(
            serde_json::to_value(&explicit).unwrap(),
            json!({"kind": "process", "command": ["w"]})
        );

        for bad in [
            json!({"kind": "remote", "command": ["w"]}),
            json!({"kind": "remote", "env": {}}),
            json!({"kind": "remote", "handshake": true}),
            json!({"kind": "remote", "provides": {}}),
            json!({"kind": "process"}),
            json!({}),
            json!({"kind": "container", "command": ["w"]}),
            json!({"kind": "remote", "url": "https://example.invalid"}),
        ] {
            assert!(
                serde_json::from_value::<Worker>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn new_builds_the_smallest_configuration() {
        let controller = Controller {
            kind: ControllerKind::Builtin,
            name: "one-pass".parse().unwrap(),
            worker: None,
            options: None,
        };
        assert_eq!(
            serde_json::to_value(RunConfig::new(controller)).unwrap(),
            json!({"version": 1, "controller": {"kind": "builtin", "name": "one-pass"}})
        );
    }
}
