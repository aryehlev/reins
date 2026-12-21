//! Drives every fixture of `fixtures/MANIFEST.json`.
//!
//! A valid fixture must validate against its definition, deserialize into the Rust type of that
//! definition, and serialize back to a JSON value equal to the input. An invalid fixture must be
//! rejected by the validator.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use reins_protocol::schema::{Definition, SchemaFile, SCHEMA_BASE};
use reins_protocol::{codec, ErrorCode, PROTOCOL_VERSION};
use serde_json::{json, Value};

use common::{
    fixtures, manifest, manifest_definitions, protocol_dir, read_text, typed_round_trip,
    wider_round_trips,
};

fn report(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn the_manifest_describes_this_protocol() {
    let manifest = manifest();
    assert_eq!(manifest["manifest"], json!(1));
    assert_eq!(manifest["protocol"], json!(PROTOCOL_VERSION));
    assert_eq!(manifest["schema_base"], json!(SCHEMA_BASE));
    let schemas = manifest["schemas"].as_object().unwrap();
    assert_eq!(schemas.len(), SchemaFile::ALL.len());
    for file in SchemaFile::ALL {
        let path = schemas[file.name()].as_str().unwrap();
        assert_eq!(path, format!("schema/{}", file.file_name()));
        // The embedded text is the file of the specification, byte for byte.
        assert_eq!(read_text(path), file.text(), "{path}");
    }
}

#[test]
fn every_valid_fixture_validates_deserializes_and_round_trips() {
    let mut failures = Vec::new();
    let mut count = 0;
    for fixture in fixtures().into_iter().filter(|fixture| fixture.valid) {
        count += 1;
        if let Err(issues) = fixture.definition.validate(&fixture.value) {
            let issues: Vec<String> = issues.iter().map(ToString::to_string).collect();
            failures.push(format!(
                "{}: does not validate: {}",
                fixture.path,
                issues.join("; ")
            ));
            continue;
        }
        match typed_round_trip(fixture.definition, &fixture.value) {
            None => failures.push(format!(
                "{}: no Rust type is mapped to {}",
                fixture.path, fixture.definition
            )),
            Some(Err(error)) => {
                failures.push(format!("{}: does not deserialize: {error}", fixture.path))
            }
            Some(Ok(written)) if written != fixture.value => failures.push(format!(
                "{}: changed by a round trip:\n  read    {}\n  written {written}",
                fixture.path, fixture.value
            )),
            Some(Ok(_)) => {}
        }
        for (wider, result) in wider_round_trips(fixture.definition, &fixture.value) {
            match result {
                Err(error) => failures.push(format!(
                    "{}: does not deserialize as {wider}: {error}",
                    fixture.path
                )),
                Ok(written) if written != fixture.value => {
                    failures.push(format!(
                        "{}: changed by a round trip through {wider}",
                        fixture.path
                    ));
                }
                Ok(_) => {}
            }
        }
    }
    report(failures);
    println!("{count} valid fixtures validate, deserialize and round-trip");
    let stated: u64 = manifest_definitions()
        .iter()
        .map(|(_, _, valid, _)| valid)
        .sum();
    assert_eq!(count, stated);
    assert!(count > 0);
}

#[test]
fn every_invalid_fixture_is_rejected_by_the_validator() {
    let mut failures = Vec::new();
    let mut count = 0;
    for fixture in fixtures().into_iter().filter(|fixture| !fixture.valid) {
        count += 1;
        if fixture.reason.is_none() {
            failures.push(format!("{}: the manifest states no reason", fixture.path));
        }
        match fixture.definition.validate(&fixture.value) {
            Ok(()) => failures.push(format!(
                "{}: validates, but must be rejected: {}",
                fixture.path,
                fixture.reason.as_deref().unwrap_or("no reason stated")
            )),
            Err(issues) => {
                if issues.is_empty() {
                    failures.push(format!("{}: rejected without an issue", fixture.path));
                }
                for issue in &issues {
                    if !(issue.path.is_empty() || issue.path.starts_with('/')) {
                        failures.push(format!(
                            "{}: {:?} is not a JSON Pointer",
                            fixture.path, issue.path
                        ));
                    }
                }
                assert!(!fixture.definition.is_valid(&fixture.value));
            }
        }
    }
    report(failures);
    println!("{count} invalid fixtures are rejected by the validator");
    let stated: u64 = manifest_definitions()
        .iter()
        .map(|(_, _, _, invalid)| invalid)
        .sum();
    assert_eq!(count, stated);
    assert!(count > 0);
}

/// `Definition::decode` is what a receiver calls: it must turn every invalid fixture into the
/// structured error of the protocol, and every valid one into a typed value.
#[test]
fn decode_reports_invalid_fixtures_with_the_right_code() {
    let mut failures = Vec::new();
    for fixture in fixtures() {
        let result = fixture.definition.decode::<Value>(fixture.value.clone());
        if fixture.valid {
            if let Err(error) = result {
                failures.push(format!("{}: refused: {error}", fixture.path));
            }
            continue;
        }
        let Err(error) = result else {
            failures.push(format!("{}: accepted", fixture.path));
            continue;
        };
        // A message of another version is `unsupported_version`; everything else is
        // `invalid_message` with a JSON Pointer in `data.path`.
        let other_version = fixture.definition.is_message()
            && fixture
                .value
                .get("v")
                .and_then(Value::as_u64)
                .is_some_and(|v| v != 1);
        if other_version {
            if error.code != ErrorCode::UnsupportedVersion {
                failures.push(format!(
                    "{}: expected unsupported_version, got {error}",
                    fixture.path
                ));
            }
            if error.data_member("received") != fixture.value.get("v") {
                failures.push(format!(
                    "{}: data.received is not the `v` that was received",
                    fixture.path
                ));
            }
        } else {
            if error.code != ErrorCode::InvalidMessage {
                failures.push(format!(
                    "{}: expected invalid_message, got {error}",
                    fixture.path
                ));
            }
            match error.data_member("path").and_then(Value::as_str) {
                Some(path) if path.is_empty() || path.starts_with('/') => {}
                other => failures.push(format!("{}: data.path is {other:?}", fixture.path)),
            }
        }
        if error.message.is_empty() {
            failures.push(format!("{}: the error has no message", fixture.path));
        }
    }
    report(failures);
}

#[test]
fn every_definition_with_fixtures_has_a_rust_type_and_the_stated_counts() {
    let mut counted: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for fixture in fixtures() {
        let entry = counted.entry(fixture.definition.to_string()).or_default();
        if fixture.valid {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
    }
    let definitions = manifest_definitions();
    assert_eq!(
        definitions.len(),
        counted.len(),
        "definitions with fixtures and definitions listed differ"
    );
    for (definition, kind, valid, invalid) in definitions {
        assert!(
            kind == "message" || kind == "type",
            "{definition}: kind {kind}"
        );
        assert!(
            typed_round_trip(definition, &Value::Null).is_some(),
            "no Rust type is mapped to {definition}"
        );
        assert_eq!(
            counted.get(&definition.to_string()),
            Some(&(valid, invalid)),
            "{definition}"
        );
        assert!(
            valid > 0 && invalid > 0,
            "{definition} needs fixtures of both kinds"
        );
    }
}

fn json_files_under(directory: &Path, found: &mut BTreeSet<String>) {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("cannot list {}: {error}", directory.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            json_files_under(&path, found);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let relative = path.strip_prefix(protocol_dir()).unwrap();
            let parts: Vec<_> = relative.iter().map(|part| part.to_str().unwrap()).collect();
            found.insert(parts.join("/"));
        }
    }
}

#[test]
fn the_manifest_lists_exactly_the_fixture_files() {
    let mut on_disk = BTreeSet::new();
    json_files_under(&protocol_dir().join("fixtures/valid"), &mut on_disk);
    json_files_under(&protocol_dir().join("fixtures/invalid"), &mut on_disk);
    let listed: BTreeSet<String> = fixtures().into_iter().map(|fixture| fixture.path).collect();
    assert_eq!(on_disk, listed);

    for fixture in fixtures() {
        // fixtures/<valid|invalid>/<schema>/<definition>/<name>.json
        let parts: Vec<&str> = fixture.path.split('/').collect();
        assert_eq!(parts.len(), 5, "{}", fixture.path);
        assert_eq!(
            parts[1],
            if fixture.valid { "valid" } else { "invalid" },
            "{}",
            fixture.path
        );
        assert_eq!(
            parts[2],
            fixture.definition.schema().name(),
            "{}",
            fixture.path
        );
        assert_eq!(parts[3], fixture.definition.name(), "{}", fixture.path);
        if let Some(reason) = &fixture.reason {
            let note = read_text(&fixture.path.replace(".json", ".reason.txt"));
            assert_eq!(note.trim_end(), reason, "{}", fixture.path);
        }
    }
}

/// A valid message written as one line and read back through the line codec is the same
/// message, whether it is written from the JSON value or from the typed message.
#[test]
fn valid_messages_survive_the_line_codec() {
    let mut failures = Vec::new();
    let mut count = 0;
    for fixture in fixtures()
        .into_iter()
        .filter(|fixture| fixture.valid && fixture.definition.is_message())
    {
        count += 1;
        let line = codec::encode(&fixture.value).unwrap();
        assert_eq!(line.matches('\n').count(), 1, "{}", fixture.path);
        match fixture.definition.parse_line::<Value>(&line) {
            Ok(read) if read == fixture.value => {}
            Ok(_) => failures.push(format!("{}: changed by the line codec", fixture.path)),
            Err(error) => failures.push(format!("{}: refused as a line: {error}", fixture.path)),
        }
        // The file itself, which is pretty-printed, reads as a document.
        match fixture.definition.parse::<Value>(&fixture.text) {
            Ok(read) if read == fixture.value => {}
            Ok(_) => failures.push(format!("{}: changed by parse", fixture.path)),
            Err(error) => {
                failures.push(format!("{}: refused as a document: {error}", fixture.path))
            }
        }
    }
    report(failures);
    assert!(count > 100);
}

fn allows_extension_members(definition: Definition) -> bool {
    definition
        .json()
        .pointer("/patternProperties/^x_")
        .is_some()
}

fn is_closed(definition: Definition) -> bool {
    definition.json().get("additionalProperties") == Some(&Value::Bool(false))
}

/// Property: an `x_` member on the top-level object of anything that allows extension members
/// (every message, every event, the run configuration) validates, and survives a round trip
/// through the typed message.
#[test]
fn extension_members_survive_wherever_the_specification_allows_them() {
    let mut failures = Vec::new();
    let mut count = 0;
    for fixture in fixtures().into_iter().filter(|fixture| fixture.valid) {
        if !allows_extension_members(fixture.definition) {
            continue;
        }
        count += 1;
        let mut extended = fixture.value.clone();
        let extension = json!({"nested": [1, null, {"deep": "värde"}], "flag": true});
        extended["x_reins_test"] = extension.clone();
        extended["x_"] = Value::Null;
        if let Err(issues) = fixture.definition.validate(&extended) {
            failures.push(format!(
                "{}: an extension member is refused: {}",
                fixture.path, issues[0]
            ));
            continue;
        }
        match typed_round_trip(fixture.definition, &extended) {
            Some(Ok(written)) if written == extended => {}
            Some(Ok(written)) => failures.push(format!(
                "{}: extension members were lost: {written}",
                fixture.path
            )),
            Some(Err(error)) => failures.push(format!(
                "{}: an extension member breaks the type: {error}",
                fixture.path
            )),
            None => failures.push(format!("{}: no Rust type", fixture.path)),
        }
        for (wider, result) in wider_round_trips(fixture.definition, &extended) {
            if result.as_ref().ok() != Some(&extended) {
                failures.push(format!(
                    "{}: extension members do not survive {wider}: {result:?}",
                    fixture.path
                ));
            }
        }
    }
    report(failures);
    assert!(count > 100);
}

/// Property: a member the schema does not define is refused on every closed top-level object,
/// by the validator and by the typed message alike.
#[test]
fn unknown_members_are_refused() {
    let mut failures = Vec::new();
    let mut count = 0;
    for fixture in fixtures().into_iter().filter(|fixture| fixture.valid) {
        if !is_closed(fixture.definition) {
            continue;
        }
        count += 1;
        let mut extended = fixture.value.clone();
        extended["not_in_the_schema"] = json!(1);
        match fixture.definition.validate(&extended) {
            Ok(()) => failures.push(format!("{}: an unknown member validates", fixture.path)),
            Err(issues) => {
                let pointed = issues.iter().any(|issue| {
                    issue.path == "/not_in_the_schema" && issue.keyword == "additionalProperties"
                });
                if !pointed {
                    failures.push(format!(
                        "{}: no issue points at the unknown member: {issues:?}",
                        fixture.path
                    ));
                }
            }
        }
        if let Some(Ok(written)) = typed_round_trip(fixture.definition, &extended) {
            failures.push(format!(
                "{}: the type accepts an unknown member: {written}",
                fixture.path
            ));
        }
    }
    report(failures);
    assert!(count > 200);
}

/// Property: without any one of its required members a valid fixture is refused, by the
/// validator (with an issue that points at the missing member) and by the typed message.
#[test]
fn required_members_are_required() {
    let mut failures = Vec::new();
    let mut count = 0;
    for fixture in fixtures().into_iter().filter(|fixture| fixture.valid) {
        let Some(required) = fixture
            .definition
            .json()
            .get("required")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for member in required.iter().filter_map(Value::as_str) {
            count += 1;
            let mut reduced = fixture.value.clone();
            reduced.as_object_mut().unwrap().remove(member);
            match fixture.definition.validate(&reduced) {
                Ok(()) => failures.push(format!("{}: validates without `{member}`", fixture.path)),
                Err(issues) => {
                    let expected = format!("/{member}");
                    if !issues
                        .iter()
                        .any(|issue| issue.path == expected && issue.keyword == "required")
                    {
                        failures.push(format!(
                            "{}: no issue points at the missing `{member}`: {issues:?}",
                            fixture.path
                        ));
                    }
                }
            }
            if let Some(Ok(written)) = typed_round_trip(fixture.definition, &reduced) {
                failures.push(format!(
                    "{}: the type accepts a message without `{member}`: {written}",
                    fixture.path
                ));
            }
        }
    }
    report(failures);
    assert!(count > 500);
}

/// The typed messages are strict on their own: without the validator they still refuse most
/// invalid fixtures. What they leave to the schema is a short, documented list of rule kinds:
/// numeric bounds, array and string lengths, uniqueness, and rules that relate several members
/// to each other (`not`, and `required` under a condition). This test pins that list.
#[test]
fn the_typed_layer_alone_refuses_what_it_can() {
    const LEFT_TO_THE_SCHEMA: [&str; 9] = [
        "minimum",
        "maximum",
        "minItems",
        "uniqueItems",
        "minLength",
        "maxLength",
        "minProperties",
        "not",
        "required",
    ];
    let mut failures = Vec::new();
    let mut refused = 0;
    let mut total = 0;
    for fixture in fixtures().into_iter().filter(|fixture| !fixture.valid) {
        total += 1;
        let Some(Ok(_)) = typed_round_trip(fixture.definition, &fixture.value) else {
            refused += 1;
            continue;
        };
        // The base profiles restrict what is legal without negotiated capabilities. That is the
        // job of `CapabilitySet`, and `tests/capabilities.rs` checks it against these fixtures.
        if fixture.definition.name().ends_with("Base") {
            continue;
        }
        let issues = fixture.definition.validate(&fixture.value).unwrap_err();
        for issue in issues {
            // The values of `options` in a chat request are free-form objects for the typed
            // layer; that each is an object is a schema rule.
            let free_form = issue.keyword == "type" && issue.path.starts_with("/options/");
            // A member that a worker capability permits relates two members (`capabilities`
            // and `provides`), which the typed layer leaves to the schema (revision 1.4): the
            // policies of `policies`, and the controller capabilities, model features, context
            // builders and observers of `provide`.
            let gated = issue.keyword == "falseSchema" && issue.path.contains("/provides/");
            // A binary artifact put is base64 (`kind` decides `encoding`), and an image or
            // document block takes the media types and sources of its feature (section 7.7):
            // rules between members, or between a block and its source, that the typed layer
            // leaves to the schema. `MediaSource::accepted_by` states the second.
            let related = matches!(issue.keyword.as_str(), "const" | "enum")
                && (issue.path.ends_with("/source/media_type")
                    || issue.path.ends_with("/source/type")
                    || (issue.path.ends_with("/encoding")
                        && fixture.definition.name().contains("PutArtifact")));
            if !(free_form
                || gated
                || related
                || LEFT_TO_THE_SCHEMA.contains(&issue.keyword.as_str()))
            {
                failures.push(format!(
                    "{}: the type accepts what the schema refuses with `{}` at {:?}",
                    fixture.path, issue.keyword, issue.path
                ));
            }
        }
    }
    report(failures);
    println!("the typed layer alone refuses {refused} of {total} invalid fixtures");
    assert!(
        refused * 5 > total * 4,
        "the typed layer refuses only {refused} of {total} invalid fixtures"
    );
}

/// The enumerations of the typed layer are the enumerations of the schemas.
#[test]
fn typed_enumerations_match_the_schemas() {
    use reins_protocol::common::{
        ActionType, AdapterKind, ApprovalDecision, ArtifactKind, ChangeKind, ChatFeature,
        EffectClass, IsolationLevel, PolicyDecisionKind, PutKind, RunStatus, TerminalStatus,
    };
    use reins_protocol::config::{ControllerKind, WorkerKind};
    use reins_protocol::events::{ActiveStatus, BudgetLimit, Event, ReconcileOutcome};
    use reins_protocol::host::{ArtifactEncoding, HostRequest};
    use reins_protocol::journal::JournalEntryType;
    use reins_protocol::model::{Role, StopReason};
    use reins_protocol::{HostCapability, WorkerCapability};

    fn names<T: ToString>(values: &[T]) -> Value {
        Value::Array(
            values
                .iter()
                .map(|value| Value::String(value.to_string()))
                .collect(),
        )
    }
    fn schema(file: SchemaFile, pointer: &str) -> &'static Value {
        file.json()
            .pointer(pointer)
            .unwrap_or_else(|| panic!("{file} has no {pointer}"))
    }

    let common = SchemaFile::Common;
    assert_eq!(
        &names(EffectClass::ALL),
        schema(common, "/$defs/EffectClass/enum")
    );
    assert_eq!(
        &names(IsolationLevel::ALL),
        schema(common, "/$defs/IsolationLevel/enum")
    );
    assert_eq!(
        &names(RunStatus::ALL),
        schema(common, "/$defs/RunStatus/enum")
    );
    assert_eq!(
        &names(TerminalStatus::ALL),
        schema(common, "/$defs/TerminalStatus/enum")
    );
    assert_eq!(
        &names(ActionType::ALL),
        schema(common, "/$defs/ActionType/enum")
    );
    assert_eq!(
        &names(ApprovalDecision::ALL),
        schema(common, "/$defs/ApprovalDecision/enum")
    );
    assert_eq!(
        &names(PolicyDecisionKind::ALL),
        schema(common, "/$defs/PolicyDecisionKind/enum")
    );
    assert_eq!(
        &names(ArtifactKind::ALL),
        schema(common, "/$defs/ArtifactRef/properties/kind/enum")
    );
    assert_eq!(
        &names(PutKind::ALL),
        schema(common, "/$defs/ArtifactPut/properties/kind/enum")
    );
    assert_eq!(
        &names(ChatFeature::ALL),
        schema(common, "/$defs/ChatFeature/enum")
    );
    assert_eq!(
        &names(ChangeKind::ALL),
        schema(common, "/$defs/FileChange/properties/change/enum")
    );
    assert_eq!(
        &names(ErrorCode::REGISTRY),
        schema(common, "/$defs/ErrorCode/anyOf/0/enum")
    );

    let kinds: Vec<String> = AdapterKind::ALL.iter().map(ToString::to_string).collect();
    let pattern = schema(common, "/$defs/AdapterCapability/pattern")
        .as_str()
        .unwrap();
    assert!(
        pattern.starts_with(&format!("^({}):", kinds.join("|"))),
        "{pattern}"
    );

    assert_eq!(
        &names(ControllerKind::ALL),
        schema(SchemaFile::Config, "/$defs/Controller/properties/kind/enum")
    );
    assert_eq!(
        &names(WorkerKind::ALL),
        schema(SchemaFile::Config, "/$defs/Worker/properties/kind/enum")
    );
    // The host capabilities are named in the description of a capability name, after the
    // capabilities of the decide contract.
    let described = schema(common, "/$defs/CapabilityName/description")
        .as_str()
        .unwrap();
    for capability in reins_protocol::Capability::ALL {
        assert!(described.contains(capability.as_str()), "{capability}");
    }
    for capability in HostCapability::ALL {
        assert!(
            described.contains(&format!("host capability {capability}")),
            "{capability}"
        );
    }
    for capability in WorkerCapability::ALL {
        assert!(
            described.contains(&format!("worker capability {capability}")),
            "{capability}"
        );
    }
    for definition in ["JournalEntry", "JournalPending"] {
        assert_eq!(
            &names(JournalEntryType::ALL),
            schema(
                SchemaFile::Controller,
                &format!("/$defs/{definition}/properties/type/enum")
            )
        );
    }
    assert_eq!(
        &names(Role::ALL),
        schema(SchemaFile::Model, "/$defs/Message/properties/role/enum")
    );
    assert_eq!(
        &names(StopReason::ALL),
        schema(SchemaFile::Model, "/$defs/ChatOutput/properties/stop/enum")
    );
    assert_eq!(
        &names(ArtifactEncoding::ALL),
        schema(
            SchemaFile::Host,
            "/$defs/ArtifactResult/properties/encoding/enum"
        )
    );

    let events = SchemaFile::Events;
    assert_eq!(
        &names(ActiveStatus::ALL),
        schema(events, "/$defs/RunStatusChanged/properties/status/enum")
    );
    assert_eq!(
        &names(ActiveStatus::ALL),
        schema(events, "/$defs/RunStatusChanged/properties/previous/enum")
    );
    assert_eq!(
        &names(ReconcileOutcome::ALL),
        schema(events, "/$defs/EffectReconciled/properties/outcome/enum")
    );
    assert_eq!(
        &names(BudgetLimit::ALL),
        schema(events, "/$defs/BudgetExceeded/properties/limit/enum")
    );
    assert_eq!(
        &names(Event::TYPES),
        schema(events, "/$defs/UnknownEvent/properties/type/not/enum")
    );

    // Every event type has a definition, in the order of `Event`, and every one is a variant.
    let defined: Vec<Value> = schema(events, "/$defs/Event/oneOf")
        .as_array()
        .unwrap()
        .iter()
        .map(|branch| {
            let name = branch["$ref"]
                .as_str()
                .unwrap()
                .trim_start_matches("#/$defs/");
            events.json()["$defs"][name]["properties"]["type"]["const"].clone()
        })
        .collect();
    assert_eq!(Value::Array(defined), names(Event::TYPES));

    // Every host operation has a request definition, and the root of the host schema lists it.
    for op in HostRequest::OPS {
        let request = Definition::host_request(op).unwrap();
        assert_eq!(request.json()["properties"]["op"]["const"], json!(op));
        assert!(Definition::host_reply(op).is_some());
    }
    let controller_events: Vec<Value> =
        schema(SchemaFile::Controller, "/$defs/ControllerEvent/oneOf")
            .as_array()
            .unwrap()
            .iter()
            .map(|branch| {
                let name = branch["$ref"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("#/$defs/");
                SchemaFile::Controller.json()["$defs"][name]["properties"]["type"]["const"].clone()
            })
            .collect();
    assert_eq!(
        Value::Array(controller_events),
        names(reins_protocol::ControllerEvent::TYPES)
    );
}
