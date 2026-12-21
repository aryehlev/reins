//! The JSON Schemas of the protocol, embedded in the crate, and validation against them.
//!
//! The seven schema files of `protocol/schema/` are compiled into the crate as text. They refer
//! to each other with relative `$ref`s; all of them are registered under their `$id` before a
//! validator is built, so validation never touches the network or the file system.
//!
//! A [`Definition`] names one entry of a file's `$defs`, for example
//! [`Definition::DECIDE_REPLY`]. [`validate`] checks a JSON value against it and reports every
//! violation as a [`ValidationIssue`]. [`Definition::parse`] and the `parse_*` functions do the
//! whole job for one message: read the text, check the version, validate, and build the typed
//! message.
//!
//! The schemas are the authority on what is valid. The typed messages are deliberately a little
//! less strict in a few places where a rule relates several members (for example "exactly one of
//! `value` and `value_ref`"), so always validate what arrives from a peer before trusting it.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use jsonschema::error::ValidationErrorKind;
use jsonschema::{Draft, Registry, ValidationError, Validator};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::adapter::{
    CancelNotification, InvokeDelta, InvokeReply, InvokeRequest, WorkerHelloRequest,
};
use crate::codec::{self, LineError};
use crate::common::ProtocolRange;
use crate::config::RunConfig;
use crate::controller::{DecideReply, DecideRequest};
use crate::envelope::{ErrorReply, Response};
use crate::error::ErrorObject;
use crate::events::AnyEvent;
use crate::host::HostRequest;
use crate::PROTOCOL_VERSION;

pub use crate::schema_cost::{check_cost, MAX_SCHEMA_VISITS};

/// The URI every schema `$id` starts with.
pub const SCHEMA_BASE: &str = "https://github.com/aryehlev/reins/protocol/v1/schema/";

/// One of the schema files of the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaFile {
    /// `common.schema.json`: data types shared by the three contracts, and the error reply.
    Common,
    /// `controller.schema.json`: contract 2, runtime and controller.
    Controller,
    /// `adapter.schema.json`: contract 3, runtime and adapter.
    Adapter,
    /// `host.schema.json`: contract 1, host and runtime.
    Host,
    /// `events.schema.json`: host-facing events.
    Events,
    /// `config.schema.json`: the run configuration.
    Config,
    /// `model.schema.json`: the canonical chat shapes.
    Model,
}

impl SchemaFile {
    /// Every schema file.
    pub const ALL: [SchemaFile; 7] = [
        SchemaFile::Common,
        SchemaFile::Controller,
        SchemaFile::Adapter,
        SchemaFile::Host,
        SchemaFile::Events,
        SchemaFile::Config,
        SchemaFile::Model,
    ];

    /// The short name: `common`, `controller`, `adapter`, `host`, `events`, `config` or `model`.
    pub const fn name(self) -> &'static str {
        match self {
            SchemaFile::Common => "common",
            SchemaFile::Controller => "controller",
            SchemaFile::Adapter => "adapter",
            SchemaFile::Host => "host",
            SchemaFile::Events => "events",
            SchemaFile::Config => "config",
            SchemaFile::Model => "model",
        }
    }

    /// The file name, for example `common.schema.json`.
    pub const fn file_name(self) -> &'static str {
        match self {
            SchemaFile::Common => "common.schema.json",
            SchemaFile::Controller => "controller.schema.json",
            SchemaFile::Adapter => "adapter.schema.json",
            SchemaFile::Host => "host.schema.json",
            SchemaFile::Events => "events.schema.json",
            SchemaFile::Config => "config.schema.json",
            SchemaFile::Model => "model.schema.json",
        }
    }

    /// The file with the given short name or file name. A path in front of the file name is
    /// ignored, so `schema/common.schema.json` is found too.
    pub fn from_name(name: &str) -> Option<SchemaFile> {
        let name = name.rsplit('/').next().unwrap_or(name);
        SchemaFile::ALL
            .into_iter()
            .find(|file| file.name() == name || file.file_name() == name)
    }

    /// The `$id` of the schema: [`SCHEMA_BASE`] followed by the file name.
    pub fn id(self) -> String {
        format!("{SCHEMA_BASE}{}", self.file_name())
    }

    /// The schema as the text that is embedded in the crate: the file under `protocol/schema/`,
    /// byte for byte.
    pub const fn text(self) -> &'static str {
        match self {
            SchemaFile::Common => include_str!("../schema/common.schema.json"),
            SchemaFile::Controller => include_str!("../schema/controller.schema.json"),
            SchemaFile::Adapter => include_str!("../schema/adapter.schema.json"),
            SchemaFile::Host => include_str!("../schema/host.schema.json"),
            SchemaFile::Events => include_str!("../schema/events.schema.json"),
            SchemaFile::Config => include_str!("../schema/config.schema.json"),
            SchemaFile::Model => include_str!("../schema/model.schema.json"),
        }
    }

    /// The schema as a JSON value.
    pub fn json(self) -> &'static Value {
        &DOCUMENTS[self as usize]
    }

    /// The definitions (`$defs`) of the file.
    pub fn definitions(self) -> impl Iterator<Item = Definition> {
        self.json()
            .get("$defs")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|definitions| definitions.keys())
            .map(move |name| Definition { schema: self, name })
    }
}

impl fmt::Display for SchemaFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.file_name())
    }
}

static DOCUMENTS: LazyLock<[Value; 7]> = LazyLock::new(|| {
    SchemaFile::ALL
        .map(|file| serde_json::from_str(file.text()).expect("an embedded schema is valid JSON"))
});

static REGISTRY: LazyLock<Registry<'static>> = LazyLock::new(|| {
    let resources = SchemaFile::ALL
        .into_iter()
        .map(|file| (file.id(), file.json()));
    Registry::new()
        .draft(Draft::Draft202012)
        .extend(resources)
        .and_then(|builder| builder.prepare())
        .expect("the embedded schemas refer only to each other")
});

type ValidatorCache = RwLock<HashMap<Definition, Arc<Validator>>>;

static VALIDATORS: LazyLock<ValidatorCache> = LazyLock::new(ValidatorCache::default);

/// One definition (an entry of `$defs`) of a schema file.
///
/// The constants name the definitions a program validates against most often: every message,
/// and the data types that travel inside free-form slots. [`Definition::find`] gives access to
/// any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Definition {
    schema: SchemaFile,
    name: &'static str,
}

macro_rules! definitions {
    ($( $(#[$meta:meta])* $constant:ident = $schema:ident / $name:literal, )+) => {
        impl Definition {
            $(
                $(#[$meta])*
                pub const $constant: Definition = Definition { schema: SchemaFile::$schema, name: $name };
            )+

            /// Every definition that has a constant here.
            pub const NAMED: &'static [Definition] = &[$( Definition::$constant, )+];
        }
    };
}

definitions! {
    /// The structured error object.
    ERROR = Common / "Error",
    /// A reply that reports the failure of a request.
    ERROR_REPLY = Common / "ErrorReply",
    /// Resources consumed by a run.
    USAGE = Common / "Usage",
    /// Evidence as a tool returns it.
    EVIDENCE = Common / "Evidence",
    /// Evidence bound to a call and a workspace revision.
    BOUND_EVIDENCE = Common / "BoundEvidence",
    /// Descriptor of an artifact.
    ARTIFACT_REF = Common / "ArtifactRef",
    /// Reference to a diff artifact.
    DIFF_REF = Common / "DiffRef",
    /// Declaration of a tool.
    TOOL_SPEC = Common / "ToolSpec",
    /// An artifact a host or a worker creates during a call (section 7.10). Revision 1.4.
    ARTIFACT_PUT = Common / "ArtifactPut",
    /// Workspace a host attaches to a task.
    WORKSPACE_SPEC = Common / "WorkspaceSpec",
    /// Scoped handle to a workspace.
    WORKSPACE_HANDLE = Common / "WorkspaceHandle",

    /// Request for one decision.
    DECIDE_REQUEST = Controller / "DecideRequest",
    /// A decision.
    DECIDE_REPLY = Controller / "DecideReply",
    /// A decide request as it is legal when only the base capabilities are negotiated.
    DECIDE_REQUEST_BASE = Controller / "DecideRequestBase",
    /// A decide reply as it is legal when only the base capabilities are negotiated.
    DECIDE_REPLY_BASE = Controller / "DecideReplyBase",
    /// Event delivered to a controller.
    CONTROLLER_EVENT = Controller / "ControllerEvent",
    /// Action a controller proposes.
    ACTION = Controller / "Action",
    /// The `state` of a script controller (section 6.8.2). Revision 1.4.
    SCRIPT_STATE = Controller / "ScriptState",
    /// One entry of a script journal (section 6.8.3). Revision 1.4.
    JOURNAL_ENTRY = Controller / "JournalEntry",
    /// The action a script controller's reply proposes (section 6.8.3). Revision 1.4.
    JOURNAL_PENDING = Controller / "JournalPending",
    /// A child run to create with a `spawn` action (section 6.4). Revision 1.4.
    CHILD_SPEC = Controller / "ChildSpec",
    /// The member `run_info` of a decide request (section 6.1). Revision 1.4.
    RUN_INFO = Controller / "RunInfo",

    /// Handshake sent to a worker.
    WORKER_HELLO_REQUEST = Adapter / "WorkerHelloRequest",
    /// A worker's answer to the handshake.
    WORKER_HELLO_REPLY = Adapter / "WorkerHelloReply",
    /// Invoke a named adapter capability.
    INVOKE_REQUEST = Adapter / "InvokeRequest",
    /// Successful final reply to an `invoke`.
    INVOKE_REPLY = Adapter / "InvokeReply",
    /// Stream item of an `invoke`.
    INVOKE_DELTA = Adapter / "InvokeDelta",
    /// The notification that stops a request.
    CANCEL_NOTIFICATION = Adapter / "CancelNotification",
    /// `options` of an `invoke` that targets a model.
    MODEL_CALL_OPTIONS = Adapter / "ModelCallOptions",
    /// `args` of an `invoke` that targets a policy.
    POLICY_QUERY = Adapter / "PolicyQuery",
    /// `value` of a reply from a policy.
    POLICY_DECISION = Adapter / "PolicyDecision",
    /// `args` of an `invoke` that targets a context builder (section 7.9). Revision 1.4.
    CONTEXT_ARGS = Adapter / "ContextArgs",
    /// `value` of a reply from a context builder (section 7.9). Revision 1.4.
    CONTEXT_VALUE = Adapter / "ContextValue",
    /// `args` of an `invoke` that targets an observer (section 7.9). Revision 1.4.
    OBSERVER_ARGS = Adapter / "ObserverArgs",
    /// A worker's `artifact` request (section 7.10). Revision 1.4.
    WORKER_ARTIFACT_REQUEST = Adapter / "WorkerArtifactRequest",
    /// Successful reply to a worker's `artifact`. Revision 1.4.
    WORKER_ARTIFACT_REPLY = Adapter / "WorkerArtifactReply",
    /// A worker's `put_artifact` request (section 7.10). Revision 1.4.
    WORKER_PUT_ARTIFACT_REQUEST = Adapter / "WorkerPutArtifactRequest",
    /// Successful reply to a worker's `put_artifact`. Revision 1.4.
    WORKER_PUT_ARTIFACT_REPLY = Adapter / "WorkerPutArtifactReply",

    /// `hello` from a host.
    HOST_HELLO_REQUEST = Host / "HostHelloRequest",
    /// Successful reply to `hello` from a host.
    HOST_HELLO_REPLY = Host / "HostHelloReply",
    /// `start`.
    START_REQUEST = Host / "StartRequest",
    /// Successful reply to `start`.
    START_REPLY = Host / "StartReply",
    /// `events`.
    EVENTS_REQUEST = Host / "EventsRequest",
    /// Successful reply to `events`.
    EVENTS_REPLY = Host / "EventsReply",
    /// `subscribe`.
    SUBSCRIBE_REQUEST = Host / "SubscribeRequest",
    /// Successful reply to `subscribe`.
    SUBSCRIBE_REPLY = Host / "SubscribeReply",
    /// `unsubscribe`.
    UNSUBSCRIBE_REQUEST = Host / "UnsubscribeRequest",
    /// Successful reply to `unsubscribe`.
    UNSUBSCRIBE_REPLY = Host / "UnsubscribeReply",
    /// `signal`.
    SIGNAL_REQUEST = Host / "SignalRequest",
    /// Successful reply to `signal`.
    SIGNAL_REPLY = Host / "SignalReply",
    /// `resolve`.
    RESOLVE_REQUEST = Host / "ResolveRequest",
    /// Successful reply to `resolve`.
    RESOLVE_REPLY = Host / "ResolveReply",
    /// `cancel`, the host operation.
    CANCEL_REQUEST = Host / "CancelRequest",
    /// Successful reply to `cancel`.
    CANCEL_REPLY = Host / "CancelReply",
    /// `resume`.
    RESUME_REQUEST = Host / "ResumeRequest",
    /// Successful reply to `resume`.
    RESUME_REPLY = Host / "ResumeReply",
    /// `result`.
    RESULT_REQUEST = Host / "ResultRequest",
    /// Successful reply to `result`.
    RESULT_REPLY = Host / "ResultReply",
    /// `artifact`.
    ARTIFACT_REQUEST = Host / "ArtifactRequest",
    /// Successful reply to `artifact`.
    ARTIFACT_REPLY = Host / "ArtifactReply",
    /// `provide` (section 8.15). Revision 1.4.
    PROVIDE_REQUEST = Host / "ProvideRequest",
    /// Successful reply to `provide`. Revision 1.4.
    PROVIDE_REPLY = Host / "ProvideReply",
    /// `put_artifact` (section 8.16). Revision 1.4.
    PUT_ARTIFACT_REQUEST = Host / "PutArtifactRequest",
    /// Successful reply to `put_artifact`. Revision 1.4.
    PUT_ARTIFACT_REPLY = Host / "PutArtifactReply",
    /// The notification that delivers one event of a subscription.
    EVENT_NOTIFICATION = Host / "EventNotification",
    /// The notification that ends a subscription.
    END_NOTIFICATION = Host / "EndNotification",

    /// Any host-facing event type defined by version 1.
    EVENT = Events / "Event",
    /// An event whose type version 1 does not define.
    UNKNOWN_EVENT = Events / "UnknownEvent",
    /// What a host accepts where an event is expected.
    ANY_EVENT = Events / "AnyEvent",

    /// The run configuration.
    RUN_CONFIG = Config / "RunConfig",

    /// The body of a failed HTTP response (section 11.1).
    ERROR_BODY = Common / "ErrorBody",
    /// An object without members: an HTTP body with nothing to say.
    EMPTY = Common / "Empty",
    /// The body of the remote-worker step `announce` (section 11.6).
    WORKER_ANNOUNCEMENT = Adapter / "WorkerAnnouncement",
    /// The body of the remote-worker step `lease`.
    LEASE_PARAMS = Adapter / "LeaseParams",
    /// The response of the remote-worker step `lease` when there is work.
    LEASE = Adapter / "Lease",
    /// The response of the remote-worker step `renew`.
    LEASE_RENEWAL = Adapter / "LeaseRenewal",
    /// The HTTP request body of `signal` (section 11.4).
    SIGNAL_BODY = Host / "SignalBody",
    /// The HTTP request body of `resolve`.
    RESOLVE_BODY = Host / "ResolveBody",
    /// The HTTP request body of `cancel`.
    CANCEL_BODY = Host / "CancelBody",

    /// Canonical `args` of a `model` action.
    CHAT_REQUEST = Model / "ChatRequest",
    /// Canonical `value` of a model reply.
    CHAT_OUTPUT = Model / "ChatOutput",
    /// Canonical `delta` of a model stream item.
    CHAT_DELTA = Model / "ChatDelta",
    /// The member `structured` of a chat request (section 7.7). Revision 1.4.
    STRUCTURED_REQUEST = Model / "StructuredRequest",
}

impl Definition {
    /// A definition by its file and name, for the constants of this crate. The name is checked by
    /// the tests, not here.
    pub(crate) const fn new_unchecked(schema: SchemaFile, name: &'static str) -> Definition {
        Definition { schema, name }
    }

    /// The definition `name` of `schema`, if the file has one.
    pub fn find(schema: SchemaFile, name: &str) -> Option<Definition> {
        let (name, _) = schema
            .json()
            .get("$defs")?
            .as_object()?
            .get_key_value(name)?;
        Some(Definition { schema, name })
    }

    /// The definition of a host request, by its `op`.
    pub fn host_request(op: &str) -> Option<Definition> {
        Some(match op {
            "hello" => Definition::HOST_HELLO_REQUEST,
            "start" => Definition::START_REQUEST,
            "events" => Definition::EVENTS_REQUEST,
            "subscribe" => Definition::SUBSCRIBE_REQUEST,
            "unsubscribe" => Definition::UNSUBSCRIBE_REQUEST,
            "signal" => Definition::SIGNAL_REQUEST,
            "resolve" => Definition::RESOLVE_REQUEST,
            "cancel" => Definition::CANCEL_REQUEST,
            "resume" => Definition::RESUME_REQUEST,
            "result" => Definition::RESULT_REQUEST,
            "artifact" => Definition::ARTIFACT_REQUEST,
            "provide" => Definition::PROVIDE_REQUEST,
            "put_artifact" => Definition::PUT_ARTIFACT_REQUEST,
            _ => return None,
        })
    }

    /// The definition of the successful reply to a host request, by the `op` of the request.
    pub fn host_reply(op: &str) -> Option<Definition> {
        Some(match op {
            "hello" => Definition::HOST_HELLO_REPLY,
            "start" => Definition::START_REPLY,
            "events" => Definition::EVENTS_REPLY,
            "subscribe" => Definition::SUBSCRIBE_REPLY,
            "unsubscribe" => Definition::UNSUBSCRIBE_REPLY,
            "signal" => Definition::SIGNAL_REPLY,
            "resolve" => Definition::RESOLVE_REPLY,
            "cancel" => Definition::CANCEL_REPLY,
            "resume" => Definition::RESUME_REPLY,
            "result" => Definition::RESULT_REPLY,
            "artifact" => Definition::ARTIFACT_REPLY,
            "provide" => Definition::PROVIDE_REPLY,
            "put_artifact" => Definition::PUT_ARTIFACT_REPLY,
            _ => return None,
        })
    }

    /// The schema file the definition is in.
    pub const fn schema(&self) -> SchemaFile {
        self.schema
    }

    /// The name of the definition, for example `DecideReply`.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The absolute URI of the definition: the `$id` of its file and a JSON Pointer fragment.
    pub fn uri(&self) -> String {
        format!(
            "{SCHEMA_BASE}{}#/$defs/{}",
            self.schema.file_name(),
            self.name
        )
    }

    /// The definition itself, as a JSON value.
    pub fn json(&self) -> &'static Value {
        &self.schema.json()["$defs"][self.name]
    }

    /// Whether the definition describes a message: an object with the member `v`.
    pub fn is_message(&self) -> bool {
        self.json().pointer("/properties/v").is_some()
    }

    fn validator(&self) -> Arc<Validator> {
        let cached = VALIDATORS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(self)
            .cloned();
        if let Some(validator) = cached {
            return validator;
        }
        // Compiled outside the lock: compiling the same definition twice is harmless, holding a
        // write lock while compiling would stall every other validation.
        let validator = jsonschema::options()
            .with_draft(Draft::Draft202012)
            .with_registry(&REGISTRY)
            .offline()
            .build(&json!({ "$ref": self.uri() }))
            .map(Arc::new)
            .unwrap_or_else(|error| {
                panic!("the embedded definition {self} does not compile: {error}")
            });
        VALIDATORS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(*self)
            .or_insert(validator)
            .clone()
    }

    /// Validate a JSON value against the definition. On failure every violation is reported.
    pub fn validate(&self, instance: &Value) -> Result<(), Vec<ValidationIssue>> {
        let validator = self.validator();
        let mut issues = Vec::new();
        for error in validator.iter_errors(instance) {
            collect_issues(&error, &mut issues);
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    /// Whether a JSON value is valid against the definition.
    pub fn is_valid(&self, instance: &Value) -> bool {
        self.validator().is_valid(instance)
    }

    /// What a receiver checks on a parsed message, in the order of section 2.7: the version
    /// (step 3), then the schema (step 7). The capability checks of step 6 belong between the
    /// two when a set was negotiated; see [`CapabilitySet`](crate::capability::CapabilitySet).
    ///
    /// The version is checked only for a definition that describes a message. A `v` that is an
    /// integer other than 1 is `unsupported_version`. Everything else, including a `v` that is
    /// missing or not an integer, is `invalid_message` with `data.path` pointing at the first
    /// offending member.
    pub fn check(&self, message: &Value) -> Result<(), ErrorObject> {
        if self.is_message() {
            check_version(message)?;
        }
        self.validate(message)
            .map_err(|issues| invalid_message(&issues))
    }

    /// Check a parsed message ([`check`](Self::check)) and build the typed message from it.
    ///
    /// `T` must be the type that corresponds to the definition, for example
    /// [`DecideReply`] for [`Definition::DECIDE_REPLY`].
    pub fn decode<T: DeserializeOwned>(&self, message: Value) -> Result<T, ErrorObject> {
        self.check(&message)?;
        T::deserialize(message)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))
    }

    /// Read a JSON text that holds one object, check it and build the typed message.
    ///
    /// The text may span several lines, as a file does. Use [`parse_line`](Self::parse_line) for
    /// a line that arrived on a pipe. An object with two members of the same name is refused.
    pub fn parse<T: DeserializeOwned>(&self, text: &str) -> Result<T, ErrorObject> {
        let object = codec::parse_text(text).map_err(|error| error.to_error())?;
        self.decode(Value::Object(object))
    }

    /// Read one line as it arrives on a pipe, with or without its line terminator, check it and
    /// build the typed message. The rules of section 2.1 apply: the line is UTF-8 without a byte
    /// order mark and holds one JSON object without a raw line feed or carriage return.
    pub fn parse_line<T: DeserializeOwned>(
        &self,
        line: impl AsRef<[u8]>,
    ) -> Result<T, ErrorObject> {
        match codec::parse_line(line.as_ref()) {
            Ok(Some(object)) => self.decode(Value::Object(object)),
            Ok(None) => Err(LineError::Blank.to_error()),
            Err(error) => Err(error.to_error()),
        }
    }
}

impl fmt::Display for Definition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}#/$defs/{}",
            self.schema.file_name(),
            self.name
        )
    }
}

/// One violation of a schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    /// JSON Pointer to the offending member of the validated value. For a member that is missing
    /// it points at where the member belongs; for a member that is not allowed, at that member.
    /// The empty string is the value itself.
    pub path: String,
    /// JSON Pointer to the keyword that failed, through `$ref`s, starting at the definition.
    pub schema_path: String,
    /// The schema keyword that failed, for example `required` or `additionalProperties`. Empty
    /// for the one issue of a [`CompiledSchema`] that does not report where a value fails it.
    pub keyword: String,
    /// What is wrong, for people. It does not quote the offending value, so that content of a
    /// message does not leak into logs and error replies.
    pub message: String,
}

impl fmt::Display for ValidationIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            write!(formatter, "the message: {}", self.message)
        } else {
            write!(formatter, "{}: {}", self.path, self.message)
        }
    }
}

impl std::error::Error for ValidationIssue {}

/// Validate a JSON value against a definition. On failure every violation is reported.
///
/// This is [`Definition::validate`] as a function.
pub fn validate(definition: Definition, instance: &Value) -> Result<(), Vec<ValidationIssue>> {
    definition.validate(instance)
}

/// The `invalid_message` error that reports schema violations: the message describes the first
/// one and `data.path` points at it.
pub fn invalid_message(issues: &[ValidationIssue]) -> ErrorObject {
    match issues {
        [] => ErrorObject::invalid_message("the message does not follow its schema", None),
        [only] => ErrorObject::invalid_message(only.to_string(), Some(&only.path)),
        [first, rest @ ..] => ErrorObject::invalid_message(
            format!("{first} (and {} more violations)", rest.len()),
            Some(&first.path),
        ),
    }
}

/// Step 3 of section 2.7 on a parsed message: `v` is a version this crate speaks.
///
/// A `v` that is an integer other than 1 is `unsupported_version` with `data.received` and
/// `data.supported`. A `v` that is missing or is not a non-negative integer is `invalid_message`
/// with `data.path` set to `/v`.
pub fn check_version(message: &Value) -> Result<(), ErrorObject> {
    check_version_member(message.get("v"))
}

/// [`check_version`] on the member `v` itself.
pub(crate) fn check_version_member(version: Option<&Value>) -> Result<(), ErrorObject> {
    let Some(version) = version else {
        return Err(ErrorObject::invalid_message(
            "the member `v` is missing",
            Some("/v"),
        ));
    };
    let received = match version {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|float| {
                    float.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(float)
                })
                .map(|float| float as u64)
        }),
        _ => None,
    };
    match received {
        Some(received) if received == u64::from(PROTOCOL_VERSION) => Ok(()),
        Some(received) => Err(ErrorObject::unsupported_version(
            received,
            ProtocolRange::SUPPORTED,
        )),
        None => Err(ErrorObject::invalid_message(
            "the member `v` is not a protocol version: it must be a non-negative integer",
            Some("/v"),
        )),
    }
}

fn escape_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Members that tell the branches of a `oneOf` or `anyOf` apart in these schemas.
const DISCRIMINATORS: [&str; 4] = ["type", "kind", "op", "role"];

/// The branch of a `oneOf`/`anyOf` that the instance was meant to match: the only one whose
/// discriminating member (a `const` or `enum` on `type`, `kind`, `op` or `role`) accepted the
/// instance. Reporting the violations of that branch says what is wrong with an `input` action;
/// reporting the `oneOf` itself only says that it matched none of eight.
fn selected_branch<'a>(
    base: &str,
    branches: &'a [Vec<ValidationError<'static>>],
) -> Option<&'a [ValidationError<'static>]> {
    let rejects_discriminator = |error: &ValidationError<'static>| {
        matches!(
            error.kind(),
            ValidationErrorKind::Constant { .. } | ValidationErrorKind::Enum { .. }
        ) && error
            .instance_path()
            .as_str()
            .strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|member| DISCRIMINATORS.contains(&member))
    };
    let mut candidates = branches
        .iter()
        .filter(|branch| !branch.is_empty() && !branch.iter().any(rejects_discriminator));
    match (candidates.next(), candidates.next()) {
        (Some(only), None) => Some(only.as_slice()),
        _ => None,
    }
}

fn collect_issues(error: &ValidationError<'_>, issues: &mut Vec<ValidationIssue>) {
    if let ValidationErrorKind::OneOfNotValid { context } | ValidationErrorKind::AnyOf { context } =
        error.kind()
    {
        if let Some(branch) = selected_branch(error.instance_path().as_str(), context) {
            for nested in branch {
                collect_issues(nested, issues);
            }
            return;
        }
    }
    let mut path = error.instance_path().as_str().to_owned();
    match error.kind() {
        ValidationErrorKind::Required { property } => {
            if let Some(property) = property.as_str() {
                path.push('/');
                path.push_str(&escape_pointer_token(property));
            }
        }
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            if let Some(member) = unexpected.first() {
                path.push('/');
                path.push_str(&escape_pointer_token(member));
            }
        }
        _ => {}
    }
    issues.push(ValidationIssue {
        path,
        schema_path: error.schema_path().as_str().to_owned(),
        keyword: error.kind().keyword().to_owned(),
        message: error.masked().to_string(),
    });
}

/// Read a `decide` request from a line: what a controller worker does with its input.
///
/// Both forms are accepted: with `"op":"decide"` and without `op`.
pub fn parse_decide_request(line: &str) -> Result<DecideRequest, ErrorObject> {
    Definition::DECIDE_REQUEST.parse_line(line)
}

/// Read a decision from a line: the successful reply to a `decide` request.
///
/// An error reply is not a decision; use [`parse_decide_response`] where either may arrive.
/// The capability checks of section 3.3 are not part of this function; see
/// [`CapabilitySet::check_decide_reply`](crate::capability::CapabilitySet::check_decide_reply).
pub fn parse_decide_reply(line: &str) -> Result<DecideReply, ErrorObject> {
    Definition::DECIDE_REPLY.parse_line(line)
}

/// Read what answers a `decide` request from a line: a decision or an error reply.
pub fn parse_decide_response(line: &str) -> Result<Response<DecideReply>, ErrorObject> {
    parse_response(Definition::DECIDE_REPLY, line)
}

/// Read an `invoke` request from a line: what an adapter worker does with its input.
pub fn parse_invoke_request(line: &str) -> Result<InvokeRequest, ErrorObject> {
    Definition::INVOKE_REQUEST.parse_line(line)
}

/// Read the successful final reply to an `invoke` from a line.
pub fn parse_invoke_reply(line: &str) -> Result<InvokeReply, ErrorObject> {
    Definition::INVOKE_REPLY.parse_line(line)
}

/// Read what closes an `invoke` request from a line: the final reply or an error reply.
pub fn parse_invoke_response(line: &str) -> Result<Response<InvokeReply>, ErrorObject> {
    parse_response(Definition::INVOKE_REPLY, line)
}

/// Read a stream item of an `invoke` from a line.
pub fn parse_invoke_delta(line: &str) -> Result<InvokeDelta, ErrorObject> {
    Definition::INVOKE_DELTA.parse_line(line)
}

/// Read the handshake a runtime sends to a worker from a line.
pub fn parse_worker_hello_request(line: &str) -> Result<WorkerHelloRequest, ErrorObject> {
    Definition::WORKER_HELLO_REQUEST.parse_line(line)
}

/// Read the notification that stops a request from a line.
pub fn parse_cancel_notification(line: &str) -> Result<CancelNotification, ErrorObject> {
    Definition::CANCEL_NOTIFICATION.parse_line(line)
}

/// Read an error reply from a line.
pub fn parse_error_reply(line: &str) -> Result<ErrorReply, ErrorObject> {
    Definition::ERROR_REPLY.parse_line(line)
}

/// Read a request of a host from a line. The `op` selects the definition; an `op` that is not a
/// host operation is `unsupported_op`.
pub fn parse_host_request(line: &str) -> Result<HostRequest, ErrorObject> {
    let message = match codec::parse_line(line.as_bytes()) {
        Ok(Some(object)) => Value::Object(object),
        Ok(None) => return Err(LineError::Blank.to_error()),
        Err(error) => return Err(error.to_error()),
    };
    check_version(&message)?;
    let definition = match message.get("op") {
        Some(Value::String(op)) => {
            Definition::host_request(op).ok_or_else(|| ErrorObject::unsupported_op(op))?
        }
        Some(_) => {
            return Err(ErrorObject::invalid_message(
                "the member `op` is not a string",
                Some("/op"),
            ))
        }
        None => {
            return Err(ErrorObject::invalid_message(
                "the member `op` is missing",
                Some("/op"),
            ))
        }
    };
    definition.decode(message)
}

/// Read an event from a JSON text: a defined event, or an event of an unknown type.
pub fn parse_event(text: &str) -> Result<AnyEvent, ErrorObject> {
    Definition::ANY_EVENT.parse(text)
}

/// Read a run configuration from a JSON text, which may span several lines.
pub fn parse_run_config(text: &str) -> Result<RunConfig, ErrorObject> {
    Definition::RUN_CONFIG.parse(text)
}

/// Read what answers a request from a line: the successful reply described by `definition`, or
/// an error reply. A message with the member `error` is checked as an error reply.
pub fn parse_response<T: DeserializeOwned>(
    definition: Definition,
    line: &str,
) -> Result<Response<T>, ErrorObject> {
    let message = match codec::parse_line(line.as_bytes()) {
        Ok(Some(object)) => Value::Object(object),
        Ok(None) => return Err(LineError::Blank.to_error()),
        Err(error) => return Err(error.to_error()),
    };
    if message.get("error").is_some() {
        Definition::ERROR_REPLY.decode(message).map(Response::Error)
    } else {
        definition.decode(message).map(Response::Ok)
    }
}

/// A JSON Schema supplied by a party of the protocol rather than by this crate: a tool's
/// `input_schema` or `output_schema` (section 5.2), or the `schema` of an `input` action
/// (section 6.4).
///
/// It is compiled once, as JSON Schema draft 2020-12 unless the document says otherwise, and
/// strictly offline: such a schema must be self-contained (section 5.2), so a reference to
/// anything outside the document fails to compile instead of being fetched. Validation reports
/// [`ValidationIssue`]s in the same form as [`Definition::validate`].
///
/// Whether a value satisfies the schema is always decided exactly, and cheaply. Saying where
/// it does not can cost time exponential in the size of the schema (see [`check_cost`]), with
/// values another party chooses: a schema that does not pass [`check_cost`] is still compiled
/// and used, but [`validate`](CompiledSchema::validate) reports a value that fails it as one
/// issue about the whole value, without the branch-by-branch detail.
#[derive(Clone)]
pub struct CompiledSchema {
    validator: Arc<Validator>,
    /// `None` when reporting where a value fails stays within [`check_cost`]'s bound; otherwise
    /// why it does not.
    costly: Option<Arc<str>>,
}

impl CompiledSchema {
    /// Compile `schema`. Fails with a description when it is not a usable JSON Schema.
    pub fn compile(schema: &Value) -> Result<CompiledSchema, String> {
        let validator = jsonschema::options()
            .with_draft(Draft::Draft202012)
            .offline()
            .build(schema)
            .map_err(|error| error.to_string())?;
        Ok(CompiledSchema {
            validator: Arc::new(validator),
            costly: check_cost(schema).err().map(Arc::from),
        })
    }

    /// Check `instance` against the schema.
    ///
    /// When the schema does not pass [`check_cost`], a value that fails it gets one issue with
    /// the empty `path`, `schema_path` and `keyword`, whose message says why where is not
    /// reported.
    pub fn validate(&self, instance: &Value) -> Result<(), Vec<ValidationIssue>> {
        if self.validator.is_valid(instance) {
            return Ok(());
        }
        if let Some(reason) = &self.costly {
            return Err(vec![ValidationIssue {
                path: String::new(),
                schema_path: String::new(),
                keyword: String::new(),
                message: format!(
                    "the value does not satisfy the schema; where is not reported, because {reason}"
                ),
            }]);
        }
        let mut issues = Vec::new();
        for error in self.validator.iter_errors(instance) {
            collect_issues(&error, &mut issues);
        }
        if issues.is_empty() {
            // The validator reports at least one error for a value it finds invalid; this keeps
            // the outcome invalid if it ever did not.
            issues.push(ValidationIssue {
                path: String::new(),
                schema_path: String::new(),
                keyword: String::new(),
                message: "the value does not satisfy the schema".to_owned(),
            });
        }
        Err(issues)
    }

    /// Whether [`validate`](CompiledSchema::validate) reports where a value fails the schema
    /// (the schema passes [`check_cost`]), rather than one issue about the whole value.
    pub fn reports_details(&self) -> bool {
        self.costly.is_none()
    }

    /// Whether `instance` satisfies the schema.
    pub fn is_valid(&self, instance: &Value) -> bool {
        self.validator.is_valid(instance)
    }
}

impl fmt::Debug for CompiledSchema {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CompiledSchema")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn every_schema_is_registered_under_its_id() {
        for file in SchemaFile::ALL {
            assert_eq!(file.json()["$id"], json!(file.id()), "{file}");
            assert_eq!(SchemaFile::from_name(file.name()), Some(file));
            assert_eq!(SchemaFile::from_name(file.file_name()), Some(file));
            assert_eq!(
                SchemaFile::from_name(&format!("schema/{}", file.file_name())),
                Some(file)
            );
            assert!(REGISTRY.contains_resource(&file.id()), "{file}");
        }
        assert_eq!(SchemaFile::from_name("other"), None);
    }

    #[test]
    fn every_named_definition_exists_and_every_definition_compiles() {
        for definition in Definition::NAMED {
            assert_eq!(
                Definition::find(definition.schema(), definition.name()),
                Some(*definition),
                "{definition}"
            );
        }
        let mut count = 0;
        for file in SchemaFile::ALL {
            for definition in file.definitions() {
                // Building the validator resolves every `$ref` the definition reaches.
                let _ = definition.is_valid(&Value::Null);
                count += 1;
            }
        }
        assert!(count > Definition::NAMED.len());
        assert_eq!(
            Definition::find(SchemaFile::Common, "NoSuchDefinition"),
            None
        );
        assert_eq!(
            Definition::DECIDE_REPLY.to_string(),
            "controller.schema.json#/$defs/DecideReply"
        );
        assert!(Definition::DECIDE_REPLY.is_message());
        assert!(!Definition::ERROR.is_message());
    }

    #[test]
    fn issues_point_at_the_offending_member() {
        let missing =
            json!({"v": 1, "id": "r/0", "state": {}, "action": {"type": "model", "args": {}}});
        let issues = validate(Definition::DECIDE_REPLY, &missing).unwrap_err();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].path, "/action/name");
        assert_eq!(issues[0].keyword, "required");

        let unknown = json!({"v": 1, "id": "r/0", "state": {}, "action": {"type": "fail", "error": {"code": "blocked", "message": "m", "a/b": 1}}});
        let issues = validate(Definition::DECIDE_REPLY, &unknown).unwrap_err();
        assert_eq!(issues[0].path, "/action/error/a~1b");
        assert_eq!(issues[0].keyword, "additionalProperties");

        let error = Definition::DECIDE_REPLY.check(&missing).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidMessage);
        assert_eq!(error.data_member("path"), Some(&json!("/action/name")));
    }

    #[test]
    fn messages_do_not_quote_the_instance() {
        let secret = json!({"v": 1, "id": "r/0", "state": "hunter2-not-an-object", "action": {"type": "finish"}});
        let issues = validate(Definition::DECIDE_REPLY, &secret).unwrap_err();
        assert_eq!(issues[0].path, "/state");
        assert!(
            !issues[0].message.contains("hunter2"),
            "{}",
            issues[0].message
        );
    }

    #[test]
    fn the_version_is_checked_before_the_schema() {
        let newer = json!({"v": 2, "id": "r/0", "state": {}, "action": {"type": "teleport"}});
        let error = Definition::DECIDE_REPLY.check(&newer).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsupportedVersion);
        assert_eq!(error.data_member("received"), Some(&json!(2)));
        assert_eq!(
            error.data_member("supported"),
            Some(&json!({"min": 1, "max": 1}))
        );

        for bad in [json!("1"), json!(1.5), json!(-1), json!(null), json!([1])] {
            let message = json!({"v": bad, "id": "r/0", "state": {}, "action": {"type": "finish"}});
            let error = Definition::DECIDE_REPLY.check(&message).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidMessage, "{message}");
            assert_eq!(error.data_member("path"), Some(&json!("/v")), "{message}");
        }
        let missing = json!({"id": "r/0", "state": {}, "action": {"type": "finish"}});
        let error = Definition::DECIDE_REPLY.check(&missing).unwrap_err();
        assert_eq!(error.data_member("path"), Some(&json!("/v")));

        // A data type has no `v`: nothing to check.
        assert!(Definition::ERROR
            .check(&json!({"code": "internal", "message": "m"}))
            .is_ok());
    }

    #[test]
    fn compiled_schemas_validate_offline() {
        let schema = CompiledSchema::compile(&json!({
            "type": "object",
            "properties": {"patch": {"type": "string"}},
            "required": ["patch"],
            "additionalProperties": false
        }))
        .unwrap();
        assert!(schema.is_valid(&json!({"patch": "x"})));
        let issues = schema.validate(&json!({"patch": 1})).unwrap_err();
        assert_eq!(issues[0].path, "/patch");
        assert!(schema.validate(&json!({})).is_err());
        assert!(CompiledSchema::compile(&json!({"type": 7})).is_err());
        assert!(
            CompiledSchema::compile(&json!({"$ref": "https://example.com/remote.json"})).is_err()
        );
    }

    /// `levels` definitions, each an `anyOf` of two references to the next: reporting where a
    /// value fails it collects 2^levels branch errors.
    fn doubling(levels: usize) -> Value {
        let mut defs = serde_json::Map::new();
        for level in 0..levels {
            let next = format!("#/$defs/a{}", level + 1);
            defs.insert(
                format!("a{level}"),
                json!({"anyOf": [{"$ref": next}, {"$ref": next}]}),
            );
        }
        defs.insert(
            format!("a{levels}"),
            json!({"type": "string", "minLength": 5}),
        );
        json!({"type": "object", "$defs": defs, "properties": {"x": {"$ref": "#/$defs/a0"}}})
    }

    #[test]
    fn a_schema_whose_report_would_be_exponential_is_still_checked_exactly_and_answered_at_once() {
        // 2^40 branch errors: collecting them would never end.
        let costly = CompiledSchema::compile(&doubling(40)).unwrap();
        assert!(!costly.reports_details());
        let started = std::time::Instant::now();
        assert_eq!(costly.validate(&json!({"x": "hello"})), Ok(()));
        for wrong in [json!({"x": 1}), json!({"x": "hi"}), json!({"x": null})] {
            let issues = costly.validate(&wrong).unwrap_err();
            assert_eq!(issues.len(), 1, "{issues:?}");
            assert_eq!(issues[0].path, "");
            assert_eq!(issues[0].keyword, "");
            assert!(
                issues[0].message.starts_with(
                    "the value does not satisfy the schema; where is not reported, because checking a value against it can apply its subschemas more than 4096 times"
                ),
                "{}",
                issues[0].message
            );
            assert!(!costly.is_valid(&wrong));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // Below the bound, the report says where.
        let ordinary = CompiledSchema::compile(&doubling(8)).unwrap();
        assert!(ordinary.reports_details());
        let issues = ordinary.validate(&json!({"x": 1})).unwrap_err();
        assert!(issues.iter().all(|issue| issue.path == "/x"), "{issues:?}");
        // A schema the check cannot follow is used the same way as a costly one.
        let own_id = CompiledSchema::compile(
            &json!({"type": "object", "properties": {"x": {"$id": "urn:x", "type": "string"}}}),
        )
        .unwrap();
        assert!(!own_id.reports_details());
        assert!(own_id.validate(&json!({"x": "y"})).is_ok());
        let issues = own_id.validate(&json!({"x": 1})).unwrap_err();
        assert!(
            issues[0].message.contains("an $id of its own"),
            "{issues:?}"
        );
    }

    #[test]
    fn identifiers_do_not_tolerate_a_trailing_line_feed() {
        let message = json!({"v": 1, "id": "r/0\n", "state": {}, "action": {"type": "finish"}});
        let issues = validate(Definition::DECIDE_REPLY, &message).unwrap_err();
        assert_eq!(issues[0].path, "/id");
        assert_eq!(issues[0].keyword, "pattern");
        let name = json!({"v": 1, "id": "r/0", "state": {}, "action": {"type": "tool", "name": "t\n", "args": {}}});
        assert!(!Definition::DECIDE_REPLY.is_valid(&name));
    }
}
