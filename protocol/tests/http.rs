//! Ties the `http` module to `openapi.yaml`, and drives every HTTP fixture that
//! `fixtures/MANIFEST.json` lists (member `http`) through the Rust side of the binding: routing and
//! path decoding, the status of every error code, the `WWW-Authenticate` header of every 401, and
//! the typed layer for every body. `tools/validate.py` checks the same files against the schemas
//! alone; this test makes sure the crate agrees with them.

mod common;

use std::collections::BTreeSet;

use reins_protocol::http::{self, Method, Operation, Role, UnauthorizedReason};
use reins_protocol::schema::{Definition, SchemaFile};
use reins_protocol::{adapter, controller, envelope, events, host, ErrorCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};

use common::{manifest, read_json};

fn report(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// What a Reference Object of `openapi.yaml` names, or the object itself.
fn follow<'a>(openapi: &'a Value, node: &'a Value) -> &'a Value {
    match node.get("$ref").and_then(Value::as_str) {
        Some(target) if target.starts_with("#/") => {
            openapi.pointer(&target[1..]).unwrap_or(&Value::Null)
        }
        _ => node,
    }
}

/// The `$ref`s of a body schema: one, or the members of a `oneOf`.
fn refs(schema: &Value) -> Vec<String> {
    let members = match schema.get("oneOf").and_then(Value::as_array) {
        Some(members) => members.iter().collect(),
        None => vec![schema],
    };
    members
        .into_iter()
        .filter_map(|member| member.get("$ref").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn reference(definition: Definition) -> String {
    format!(
        "schema/{}#/$defs/{}",
        definition.schema().file_name(),
        definition.name()
    )
}

#[test]
fn operations_are_those_of_openapi_yaml() {
    let openapi = read_json("openapi.yaml");
    let paths = openapi["paths"].as_object().expect("`paths` is an object");
    let mut failures = Vec::new();
    let mut carried = BTreeSet::new();
    for (path, item) in paths {
        for (method, entry) in item.as_object().expect("a Path Item is an object") {
            let names: Vec<&str> = match entry.get("x-reins-ops").and_then(Value::as_array) {
                Some(names) => names.iter().filter_map(Value::as_str).collect(),
                None => entry["x-reins-operation"].as_str().into_iter().collect(),
            };
            for name in names {
                carried.insert(name.to_owned());
                let Some(operation) = Operation::find(name) else {
                    failures.push(format!(
                        "openapi.yaml has {name}, which http::Operation::ALL lacks"
                    ));
                    continue;
                };
                if operation.path != path || operation.method.as_str() != method.to_uppercase() {
                    failures.push(format!(
                        "{name}: openapi.yaml says {} {path}, the crate {} {}",
                        method.to_uppercase(),
                        operation.method,
                        operation.path
                    ));
                }
                let tag = match operation.role {
                    Role::Host => "host",
                    Role::Worker => "worker",
                };
                if entry["tags"] != Value::from(vec![tag]) {
                    failures.push(format!("{name}: tags must be [{tag:?}] for its role"));
                }
                let body = follow(&openapi, &entry["requestBody"]);
                let expected: Vec<String> = operation.body.iter().copied().map(reference).collect();
                if refs(&body["content"]["application/json"]["schema"]) != expected {
                    failures.push(format!(
                        "{name}: the request body of openapi.yaml is not {expected:?}"
                    ));
                }
                let ok = follow(&openapi, &entry["responses"]["200"]);
                match operation.response {
                    Some(response) => {
                        if refs(&ok["content"]["application/json"]["schema"])
                            != [reference(response)]
                        {
                            failures.push(format!(
                                "{name}: the 200 response of openapi.yaml is not {}",
                                response.name()
                            ));
                        }
                    }
                    None => {
                        if ok["content"].get("text/event-stream").is_none() {
                            failures.push(format!("{name}: openapi.yaml offers no event stream"));
                        }
                    }
                }
                let declared: BTreeSet<&str> = entry["parameters"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|parameter| follow(&openapi, parameter))
                    .filter(|parameter| parameter["in"] == "query")
                    .filter_map(|parameter| parameter["name"].as_str())
                    .collect();
                for query in operation.query {
                    if !declared.contains(query) {
                        failures.push(format!(
                            "{name}: openapi.yaml does not declare the query parameter {query}"
                        ));
                    }
                }
                let lease_without_work = follow(&openapi, &entry["responses"]["204"]);
                if (operation.name == "lease") != lease_without_work.is_object() {
                    failures.push(format!("{name}: only lease answers 204"));
                }
            }
        }
    }
    for operation in Operation::ALL {
        if !carried.contains(operation.name) {
            failures.push(format!("openapi.yaml lacks {}", operation.name));
        }
    }
    report(failures);
}

#[test]
fn every_error_code_has_the_status_of_openapi_yaml() {
    let openapi = read_json("openapi.yaml");
    let table = openapi["x-reins-status"]
        .as_object()
        .expect("`x-reins-status` is an object");
    let mut failures = Vec::new();
    let mut listed = Vec::new();
    for (status, codes) in table {
        let status: u16 = status.parse().expect("a status is a number");
        if !http::STATUSES.contains(&status) {
            failures.push(format!("http::STATUSES lacks {status}"));
        }
        for code in codes.as_array().expect("a list of codes") {
            let code: ErrorCode = code.as_str().unwrap().parse().expect("a registry code");
            if code.http_status() != status {
                failures.push(format!(
                    "{code}: openapi.yaml says {status}, the crate {}",
                    code.http_status()
                ));
            }
            listed.push(code);
        }
    }
    for code in ErrorCode::REGISTRY {
        if listed.iter().filter(|listed| *listed == code).count() != 1 {
            failures.push(format!(
                "{code} is not listed exactly once in x-reins-status"
            ));
        }
    }
    report(failures);
}

fn through<T: DeserializeOwned + Serialize>(value: &Value) -> Result<Value, String> {
    let typed: T = serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    serde_json::to_value(&typed).map_err(|error| error.to_string())
}

/// The value through the Rust type of a definition that an HTTP body can have.
fn typed(definition: &str, value: &Value) -> Result<Value, String> {
    match definition {
        "StartParams" => through::<host::StartParams>(value),
        "EventsParams" => through::<host::EventsParams>(value),
        "SubscribeParams" => through::<host::SubscribeParams>(value),
        "SignalParams" => through::<host::SignalParams>(value),
        "ResolveParams" => through::<host::ResolveParams>(value),
        "CancelParams" => through::<host::CancelParams>(value),
        "ResumeParams" => through::<host::ResumeParams>(value),
        "ResultParams" => through::<host::ResultParams>(value),
        "ArtifactParams" => through::<host::ArtifactParams>(value),
        "SignalBody" => through::<host::SignalBody>(value),
        "ResolveBody" => through::<host::ResolveBody>(value),
        "CancelBody" => through::<host::CancelBody>(value),
        "StartResult" => through::<host::StartResult>(value),
        "EventsResult" => through::<host::EventsResult>(value),
        "SignalResult" => through::<host::SignalResult>(value),
        "ResolveResult" => through::<host::ResolveResult>(value),
        "CancelResult" => through::<host::CancelResult>(value),
        "ResumeResult" => through::<host::ResumeResult>(value),
        "ResultResult" => through::<host::ResultResult>(value),
        "ArtifactResult" => through::<host::ArtifactResult>(value),
        "ArtifactPut" => through::<reins_protocol::common::ArtifactPut>(value),
        "ArtifactRef" => through::<reins_protocol::common::ArtifactRef>(value),
        "HostHelloResult" => through::<host::HostHelloResult>(value),
        "WorkerAnnouncement" => through::<adapter::WorkerAnnouncement>(value),
        "LeaseParams" => through::<adapter::LeaseParams>(value),
        "Lease" => through::<adapter::Lease>(value),
        "LeaseRenewal" => through::<adapter::LeaseRenewal>(value),
        "InvokeDelta" => through::<adapter::InvokeDelta>(value),
        "InvokeReply" => through::<adapter::InvokeReply>(value),
        "DecideReply" => through::<controller::DecideReply>(value),
        "ErrorReply" => through::<envelope::ErrorReply>(value),
        "ErrorBody" => through::<envelope::ErrorBody>(value),
        "AnyEvent" => through::<events::AnyEvent>(value),
        // `Empty` has no type: it is `{}`, which is what serializing `()`-like bodies gives.
        "Empty" => match value.as_object() {
            Some(members) if members.is_empty() => Ok(value.clone()),
            _ => Err("not {}".to_owned()),
        },
        other => Err(format!("no Rust type is mapped to {other}")),
    }
}

/// Validate a value against a definition and send it through its Rust type; the result must
/// equal the input.
fn check_typed(failures: &mut Vec<String>, at: &str, definition: Definition, value: &Value) {
    if let Err(issues) = definition.validate(value) {
        failures.push(format!("{at}: not a {}: {issues:?}", definition.name()));
        return;
    }
    match typed(definition.name(), value) {
        Ok(again) if again == *value => {}
        Ok(again) => failures.push(format!(
            "{at}: {} changes the value into {again}",
            definition.name()
        )),
        Err(error) => failures.push(format!("{at}: {} refuses it: {error}", definition.name())),
    }
}

fn id(value: &str) -> Result<reins_protocol::Id, String> {
    reins_protocol::Id::new(value).map_err(|error| error.to_string())
}

/// A request body (absent means `{}`) as a Rust type.
fn decode<T: DeserializeOwned>(body: Option<&Value>) -> Result<T, String> {
    let body = body.cloned().unwrap_or_else(|| Value::Object(Map::new()));
    serde_json::from_value(body).map_err(|error| error.to_string())
}

fn encode<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

/// The definition among `candidates` that `value` satisfies.
fn which(candidates: &[Definition], value: &Value) -> Option<Definition> {
    candidates
        .iter()
        .copied()
        .find(|definition| definition.is_valid(value))
}

/// The params of a successful host operation: decoded path parameters, query integers (with
/// `Last-Event-ID` as `after` for `subscribe`), and the body members.
fn params_of(
    parameters: &[(&'static str, String)],
    query: &str,
    last_event_id: Option<&str>,
    body: Option<&Value>,
) -> Value {
    let mut params = Map::new();
    for (name, value) in parameters {
        params.insert((*name).to_owned(), Value::from(value.as_str()));
    }
    for part in query.split('&').filter(|part| !part.is_empty()) {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        let number: u64 = value
            .parse()
            .expect("a successful request has integer query parameters");
        params.insert(name.to_owned(), Value::from(number));
    }
    if let Some(cursor) = last_event_id {
        params.insert(
            "after".to_owned(),
            Value::from(cursor.parse::<u64>().expect("an integer cursor")),
        );
    }
    if let Some(Value::Object(members)) = body {
        params.extend(members.clone());
    }
    Value::Object(params)
}

#[test]
fn http_fixtures_agree_with_the_crate() {
    let manifest = manifest();
    let entries = manifest["http"]
        .as_object()
        .expect("the manifest lists the HTTP fixtures under `http`");
    assert!(
        entries.len() >= 14,
        "at least one HTTP fixture per operation"
    );
    let any_event = Definition::find(SchemaFile::Events, "AnyEvent").expect("AnyEvent");
    let error_body = Definition::find(SchemaFile::Common, "ErrorBody").expect("ErrorBody");
    let mut failures = Vec::new();
    for (path, entry) in entries {
        let fixture = read_json(path);
        let request = &fixture["request"];
        let response = &fixture["response"];
        let status = response["status"].as_u64().expect("a status") as u16;
        if entry["status"] != response["status"] || entry["operation"] != fixture["operation"] {
            failures.push(format!(
                "{path}: the manifest entry does not match the file"
            ));
        }
        let headers = &request["headers"];
        if let Some(authorization) = headers["authorization"].as_str() {
            let token = authorization.strip_prefix("Bearer ").unwrap_or("");
            if !http::is_valid_token(token) {
                failures.push(format!("{path}: the fixture's token is not a valid token"));
            }
        }

        // Routing.
        let target = request["target"].as_str().expect("a target");
        let (route_path, query) = target.split_once('?').unwrap_or((target, ""));
        let stream = headers["accept"]
            .as_str()
            .is_some_and(|accept| accept.contains("text/event-stream"));
        let routed = Method::from_wire(request["method"].as_str().unwrap_or(""))
            .and_then(|method| http::route(method, route_path))
            .map(|(operation, parameters)| match operation.name {
                "events" if stream => (Operation::SUBSCRIBE, parameters),
                _ => (operation, parameters),
            });
        let named = fixture["operation"].as_str();
        if routed.as_ref().map(|(operation, _)| operation.name) != named {
            failures.push(format!(
                "{path}: the crate routes it to {:?}, the fixture says {named:?}",
                routed.as_ref().map(|(operation, _)| operation.name)
            ));
            continue;
        }

        // The response.
        if status >= 400 {
            let body = &response["body"];
            check_typed(&mut failures, &format!("{path} response"), error_body, body);
            let code: Result<ErrorCode, _> = body["error"]["code"].as_str().unwrap_or("").parse();
            match code {
                Ok(code) if code.http_status() == status => {}
                Ok(code) => failures.push(format!(
                    "{path}: {code} is {} in the crate",
                    code.http_status()
                )),
                Err(error) => failures.push(format!("{path}: {error}")),
            }
            if status == 401 {
                let reason = body["error"]["data"]["reason"]
                    .as_str()
                    .and_then(UnauthorizedReason::from_wire);
                let challenge = response["headers"]["www-authenticate"].as_str();
                if reason.map(UnauthorizedReason::www_authenticate).as_deref() != challenge {
                    failures.push(format!("{path}: WWW-Authenticate differs from UnauthorizedReason::www_authenticate"));
                }
            }
            continue;
        }
        let Some((operation, parameters)) = routed else {
            failures.push(format!(
                "{path}: a request that matches no operation cannot succeed"
            ));
            continue;
        };
        let values: Vec<&str> = parameters.iter().map(|(_, value)| value.as_str()).collect();
        if operation.path_for(&values) != route_path {
            failures.push(format!(
                "{path}: Operation::path_for encodes the path differently"
            ));
        }
        if let Some(stream) = response["stream"].as_array() {
            for (index, item) in stream.iter().enumerate() {
                if let Some(data) = item.get("data") {
                    check_typed(
                        &mut failures,
                        &format!("{path} stream[{index}]"),
                        any_event,
                        data,
                    );
                }
            }
        } else if let Some(body) = response.get("body") {
            match operation.response {
                Some(definition) => {
                    check_typed(&mut failures, &format!("{path} response"), definition, body)
                }
                None => failures.push(format!(
                    "{path}: {} answers with an event stream",
                    operation.name
                )),
            }
        } else if status != 204 {
            failures.push(format!("{path}: a 200 response without a body"));
        }

        // The request: its body, and for a host operation the params it forms with path and query.
        let body = request.get("body");
        if let Some(body) = body {
            match which(operation.body, body) {
                Some(definition) => {
                    check_typed(&mut failures, &format!("{path} request"), definition, body)
                }
                None => failures.push(format!(
                    "{path}: the body satisfies none of the body definitions of {}",
                    operation.name
                )),
            }
        }
        if let Some(definition) = operation.params {
            let params = params_of(&parameters, query, headers["last-event-id"].as_str(), body);
            check_typed(
                &mut failures,
                &format!("{path} params"),
                definition,
                &params,
            );
            let converted = match (operation.name, &parameters[..]) {
                ("signal", [(_, run)]) => decode::<host::SignalBody>(body)
                    .and_then(|body| encode(body.into_params(id(run)?))),
                ("resolve", [(_, run), (_, request_id)]) => decode::<host::ResolveBody>(body)
                    .and_then(|body| encode(body.into_params(id(run)?, id(request_id)?))),
                ("cancel", [(_, run)]) => decode::<host::CancelBody>(body)
                    .and_then(|body| encode(body.into_params(id(run)?))),
                _ => Ok(params.clone()),
            };
            match converted {
                Ok(converted) if converted == params => {}
                Ok(converted) => failures.push(format!(
                    "{path}: into_params gives {converted}, the request means {params}"
                )),
                Err(error) => failures.push(format!("{path}: into_params: {error}")),
            }
        }
    }
    report(failures);
}
