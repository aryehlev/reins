//! Shared by the integration tests: reading `fixtures/MANIFEST.json`, and the table that says
//! which Rust type corresponds to which schema definition.

// Each test binary uses a different part of this module.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use reins_protocol::schema::{Definition, SchemaFile};
use reins_protocol::{
    adapter, common, config, controller, envelope, error, events, host, journal, model,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

/// The directory `protocol/`, which every path of the manifest is relative to.
pub fn protocol_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn read_bytes(path: &str) -> Vec<u8> {
    let full = protocol_dir().join(path);
    fs::read(&full).unwrap_or_else(|error| panic!("cannot read {}: {error}", full.display()))
}

pub fn read_text(path: &str) -> String {
    String::from_utf8(read_bytes(path))
        .unwrap_or_else(|error| panic!("{path} is not UTF-8: {error}"))
}

pub fn read_json(path: &str) -> Value {
    serde_json::from_str(&read_text(path))
        .unwrap_or_else(|error| panic!("{path} is not JSON: {error}"))
}

pub fn manifest() -> Value {
    read_json("fixtures/MANIFEST.json")
}

/// One entry of `fixtures` in the manifest, with the file it names.
pub struct Fixture {
    pub path: String,
    pub definition: Definition,
    pub valid: bool,
    pub reason: Option<String>,
    pub text: String,
    pub value: Value,
}

fn definition_of(schema: &str, name: &str) -> Definition {
    let file = SchemaFile::from_name(schema)
        .unwrap_or_else(|| panic!("the manifest names an unknown schema {schema}"));
    Definition::find(file, name).unwrap_or_else(|| panic!("{schema} has no definition {name}"))
}

/// Every single-message fixture of the manifest, in path order.
pub fn fixtures() -> Vec<Fixture> {
    let manifest = manifest();
    let entries = manifest["fixtures"]
        .as_object()
        .expect("`fixtures` is an object");
    let sorted: BTreeMap<&String, &Value> = entries.iter().collect();
    sorted
        .into_iter()
        .map(|(path, entry)| {
            let schema = entry["schema"].as_str().expect("`schema` is a string");
            let name = entry["definition"]
                .as_str()
                .expect("`definition` is a string");
            let valid = match entry["expected"].as_str() {
                Some("valid") => true,
                Some("invalid") => false,
                other => panic!("{path}: `expected` is {other:?}"),
            };
            let text = read_text(path);
            let value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("{path} is not JSON: {error}"));
            Fixture {
                path: path.clone(),
                definition: definition_of(schema, name),
                valid,
                reason: entry
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                text,
                value,
            }
        })
        .collect()
}

/// The definitions the manifest lists, with their kind (`message` or `type`) and the fixture
/// counts it states.
pub fn manifest_definitions() -> Vec<(Definition, String, u64, u64)> {
    manifest()["definitions"]
        .as_array()
        .expect("`definitions` is an array")
        .iter()
        .map(|entry| {
            let definition = definition_of(
                entry["schema"].as_str().expect("`schema` is a string"),
                entry["definition"]
                    .as_str()
                    .expect("`definition` is a string"),
            );
            let kind = entry["kind"]
                .as_str()
                .expect("`kind` is a string")
                .to_owned();
            (
                definition,
                kind,
                entry["valid"].as_u64().unwrap(),
                entry["invalid"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn through<T: DeserializeOwned + Serialize>(value: &Value) -> Result<Value, String> {
    let typed: T = serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    serde_json::to_value(&typed).map_err(|error| error.to_string())
}

/// Deserialize `value` into the Rust type that corresponds to `definition` and serialize it
/// again. `None` when no type is mapped to the definition.
pub fn typed_round_trip(definition: Definition, value: &Value) -> Option<Result<Value, String>> {
    use SchemaFile::{Adapter, Common, Config, Controller, Events, Host, Model};

    Some(match (definition.schema(), definition.name()) {
        (Common, "Error") => through::<error::ErrorObject>(value),
        (Common, "ErrorReply") => through::<envelope::ErrorReply>(value),
        (Common, "ErrorBody") => through::<envelope::ErrorBody>(value),
        (Common, "Usage") => through::<common::Usage>(value),
        (Common, "Evidence") => through::<common::Evidence>(value),
        (Common, "BoundEvidence") => through::<common::BoundEvidence>(value),
        (Common, "ArtifactRef") => through::<common::ArtifactRef>(value),
        (Common, "DiffRef") => through::<common::DiffRef>(value),
        (Common, "ToolSpec") => through::<common::ToolSpec>(value),
        (Common, "WorkspaceSpec") => through::<common::WorkspaceSpec>(value),
        (Common, "WorkspaceHandle") => through::<common::WorkspaceHandle>(value),
        (Common, "ProvidedController") => through::<common::ProvidedController>(value),
        (Common, "ProvidedModel") => through::<common::ProvidedModel>(value),
        (Common, "ArtifactPut") => through::<common::ArtifactPut>(value),

        (Controller, "DecideRequest" | "DecideRequestBase") => {
            through::<controller::DecideRequest>(value)
        }
        (Controller, "DecideReply" | "DecideReplyBase") => {
            through::<controller::DecideReply>(value)
        }
        (Controller, "RunInfo") => through::<controller::RunInfo>(value),
        (Controller, "ScriptState") => through::<journal::ScriptState>(value),
        (Controller, "JournalEntry") => through::<journal::JournalEntry>(value),
        (Controller, "JournalPending") => through::<journal::JournalPending>(value),

        (Adapter, "WorkerHelloRequest") => through::<adapter::WorkerHelloRequest>(value),
        (Adapter, "WorkerHelloReply") => through::<adapter::WorkerHelloReply>(value),
        (Adapter, "InvokeRequest") => through::<adapter::InvokeRequest>(value),
        (Adapter, "InvokeReply") => through::<adapter::InvokeReply>(value),
        (Adapter, "InvokeDelta") => through::<adapter::InvokeDelta>(value),
        (Adapter, "CancelNotification") => through::<adapter::CancelNotification>(value),
        (Adapter, "ModelCallOptions") => through::<adapter::ModelCallOptions>(value),
        (Adapter, "PolicyQuery") => through::<adapter::PolicyQuery>(value),
        (Adapter, "PolicyDecision") => through::<adapter::PolicyDecision>(value),
        (Adapter, "WorkerAnnouncement") => through::<adapter::WorkerAnnouncement>(value),
        (Adapter, "LeaseParams") => through::<adapter::LeaseParams>(value),
        (Adapter, "Lease") => through::<adapter::Lease>(value),
        (Adapter, "LeaseRenewal") => through::<adapter::LeaseRenewal>(value),
        (Adapter, "ContextArgs") => through::<adapter::ContextArgs>(value),
        (Adapter, "ContextValue") => through::<adapter::ContextValue>(value),
        (Adapter, "ObserverArgs") => through::<adapter::ObserverArgs>(value),
        (Adapter, "WorkerArtifactRequest") => through::<adapter::WorkerArtifactRequest>(value),
        (Adapter, "WorkerArtifactReply") => through::<adapter::WorkerArtifactReply>(value),
        (Adapter, "WorkerPutArtifactRequest") => {
            through::<adapter::WorkerPutArtifactRequest>(value)
        }
        (Adapter, "WorkerPutArtifactReply") => through::<adapter::WorkerPutArtifactReply>(value),

        (Config, "RunConfig") => through::<config::RunConfig>(value),

        (Events, "RunStarted") => through::<events::RunStarted>(value),
        (Events, "RunStatusChanged") => through::<events::RunStatusChanged>(value),
        (Events, "RunResumed") => through::<events::RunResumed>(value),
        (Events, "RunCompleted") => through::<events::RunCompleted>(value),
        (Events, "RunFailed") => through::<events::RunFailed>(value),
        (Events, "RunCancelled") => through::<events::RunCancelled>(value),
        (Events, "StepDecided") => through::<events::StepDecided>(value),
        (Events, "ModelStarted") => through::<events::ModelStarted>(value),
        (Events, "ModelDelta") => through::<events::ModelDelta>(value),
        (Events, "ModelCompleted") => through::<events::ModelCompleted>(value),
        (Events, "ModelFailed") => through::<events::ModelFailed>(value),
        (Events, "ToolStarted") => through::<events::ToolStarted>(value),
        (Events, "ToolProgress") => through::<events::ToolProgress>(value),
        (Events, "ToolCompleted") => through::<events::ToolCompleted>(value),
        (Events, "ToolFailed") => through::<events::ToolFailed>(value),
        (Events, "PolicyDecided") => through::<events::PolicyDecided>(value),
        (Events, "ApprovalRequested") => through::<events::ApprovalRequested>(value),
        (Events, "ApprovalResolved") => through::<events::ApprovalResolved>(value),
        (Events, "ApprovalExpired") => through::<events::ApprovalExpired>(value),
        (Events, "ApprovalInvalidated") => through::<events::ApprovalInvalidated>(value),
        (Events, "InputRequested") => through::<events::InputRequested>(value),
        (Events, "InputResolved") => through::<events::InputResolved>(value),
        (Events, "InputExpired") => through::<events::InputExpired>(value),
        (Events, "SignalAccepted") => through::<events::SignalAccepted>(value),
        (Events, "SignalDelivered") => through::<events::SignalDelivered>(value),
        (Events, "CheckpointSaved") => through::<events::CheckpointSaved>(value),
        (Events, "EvidenceRecorded") => through::<events::EvidenceRecorded>(value),
        (Events, "ContextAssembled") => through::<events::ContextAssembled>(value),
        (Events, "EffectReconciled") => through::<events::EffectReconciled>(value),
        (Events, "BudgetExceeded") => through::<events::BudgetExceeded>(value),
        (Events, "ChildStarted") => through::<events::ChildStarted>(value),
        (Events, "ChildFinished") => through::<events::ChildFinished>(value),
        (Events, "Custom") => through::<events::Custom>(value),
        (Events, "Event") => through::<events::Event>(value),
        (Events, "UnknownEvent") => through::<events::UnknownEvent>(value),
        (Events, "AnyEvent") => through::<events::AnyEvent>(value),

        (Host, "HostHelloRequest") => through::<host::HostHelloRequest>(value),
        (Host, "HostHelloReply") => through::<host::HostHelloReply>(value),
        (Host, "StartRequest") => through::<host::StartRequest>(value),
        (Host, "StartReply") => through::<host::StartReply>(value),
        (Host, "EventsRequest") => through::<host::EventsRequest>(value),
        (Host, "EventsReply") => through::<host::EventsReply>(value),
        (Host, "SubscribeRequest") => through::<host::SubscribeRequest>(value),
        (Host, "SubscribeReply") => through::<host::SubscribeReply>(value),
        (Host, "UnsubscribeRequest") => through::<host::UnsubscribeRequest>(value),
        (Host, "UnsubscribeReply") => through::<host::UnsubscribeReply>(value),
        (Host, "SignalRequest") => through::<host::SignalRequest>(value),
        (Host, "SignalReply") => through::<host::SignalReply>(value),
        (Host, "ResolveRequest") => through::<host::ResolveRequest>(value),
        (Host, "ResolveReply") => through::<host::ResolveReply>(value),
        (Host, "CancelRequest") => through::<host::CancelRequest>(value),
        (Host, "CancelReply") => through::<host::CancelReply>(value),
        (Host, "ResumeRequest") => through::<host::ResumeRequest>(value),
        (Host, "ResumeReply") => through::<host::ResumeReply>(value),
        (Host, "ResultRequest") => through::<host::ResultRequest>(value),
        (Host, "ResultReply") => through::<host::ResultReply>(value),
        (Host, "ArtifactRequest") => through::<host::ArtifactRequest>(value),
        (Host, "ArtifactReply") => through::<host::ArtifactReply>(value),
        (Host, "ProvideRequest") => through::<host::ProvideRequest>(value),
        (Host, "ProvideReply") => through::<host::ProvideReply>(value),
        (Host, "PutArtifactRequest") => through::<host::PutArtifactRequest>(value),
        (Host, "PutArtifactReply") => through::<host::PutArtifactReply>(value),
        (Host, "EventNotification") => through::<host::EventNotification>(value),
        (Host, "EndNotification") => through::<host::EndNotification>(value),
        (Host, "SignalBody") => through::<host::SignalBody>(value),
        (Host, "ResolveBody") => through::<host::ResolveBody>(value),
        (Host, "CancelBody") => through::<host::CancelBody>(value),

        (Model, "ChatRequest") => through::<model::ChatRequest>(value),
        (Model, "ChatOutput") => through::<model::ChatOutput>(value),
        (Model, "ChatDelta") => through::<model::ChatDelta>(value),
        (Model, "MediaSource") => through::<model::MediaSource>(value),
        (Model, "ImageBlock") => through::<model::ImageBlock>(value),
        (Model, "DocumentBlock") => through::<model::DocumentBlock>(value),
        (Model, "StructuredRequest") => through::<model::StructuredRequest>(value),

        _ => return None,
    })
}

/// The same value through the wider type that also accepts it, where there is one: an event
/// through [`events::Event`] and [`events::AnyEvent`], a host request through
/// [`host::HostRequest`]. `None` when the definition has no wider type.
pub fn wider_round_trips(
    definition: Definition,
    value: &Value,
) -> Vec<(&'static str, Result<Value, String>)> {
    match (definition.schema(), definition.name()) {
        (SchemaFile::Events, "UnknownEvent") => {
            vec![("AnyEvent", through::<events::AnyEvent>(value))]
        }
        (SchemaFile::Events, _) => vec![
            ("Event", through::<events::Event>(value)),
            ("AnyEvent", through::<events::AnyEvent>(value)),
        ],
        (SchemaFile::Host, name) if name.ends_with("Request") => {
            vec![("HostRequest", through::<host::HostRequest>(value))]
        }
        (SchemaFile::Host, name) if name.ends_with("Reply") => vec![(
            "Response",
            through::<envelope::Response<envelope::Reply<Value>>>(value),
        )],
        _ => Vec::new(),
    }
}
