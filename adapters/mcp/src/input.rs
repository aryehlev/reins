//! Input requests of modern servers (MCP 2026-07-28, multi round-trip requests): a tool answers
//! with an `InputRequiredResult`, the client gathers the inputs and calls the tool again with
//! `inputResponses` and the exact `requestState`.
//!
//! | Request | Who answers |
//! |---|---|
//! | `roots/list` | the adapter: the root of the call's workspace as a `file://` URI ([`ServerConfig::roots`]) |
//! | `elicitation/create`, form | the run's host, through an `input` action whose schema is the `ElicitResult` envelope over the server's `requestedSchema` |
//! | `elicitation/create`, URL | the run's host, through an `input` action that shows the URL; the schema allows `{action}` only |
//! | `sampling/createMessage` | the run's controller, through a `model` action on the configured role with the request mapped to a canonical chat request |
//!
//! A request of a kind the client did not declare is a protocol violation (MRTR server rule 7):
//! the call fails with `data.reason` `undeclared_input`. An elicitation whose schema is not a
//! flat object of primitives, or whose URL is not acceptable, is declined by the adapter itself.

use std::collections::BTreeMap;

use reins_core::artifacts::decode_base64;
use reins_protocol::ident::Name;
use reins_protocol::model::{
    ChatRequest, ContentBlock, MediaSource, Message, Role, StopReason, TextOr, IMAGE_MEDIA_TYPES,
};
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::config::{pointer_escape, ServerConfig};
use crate::content::cut;
use crate::jsonrpc::kind_of;

/// The most input requests of one round.
pub(crate) const MAX_INPUT_REQUESTS: usize = 16;
/// The longest key of an input request, in bytes.
pub(crate) const MAX_INPUT_KEY_BYTES: usize = 256;
/// The longest `requestState`, in bytes.
pub(crate) const MAX_REQUEST_STATE_BYTES: usize = 1024 * 1024;
/// How much of a server's elicitation message a prompt holds.
pub(crate) const PROMPT_MESSAGE_BYTES: usize = 8 * 1024;
/// The largest `requestedSchema` of a form elicitation, serialized.
pub(crate) const MAX_REQUESTED_SCHEMA_BYTES: usize = 64 * 1024;
/// The most properties of a `requestedSchema`.
pub(crate) const MAX_REQUESTED_PROPERTIES: usize = 64;
/// The most stop sequences of a sampling request.
pub(crate) const MAX_STOP_SEQUENCES: usize = 16;

/// The members of a `requestedSchema` itself.
const SCHEMA_MEMBERS: &[&str] = &[
    "type",
    "properties",
    "required",
    "title",
    "description",
    "$schema",
];
/// The members of one property of a `requestedSchema` (string, number, integer, boolean, enum
/// and multi-select enum schemas of the specification).
const PROPERTY_MEMBERS: &[&str] = &[
    "type",
    "title",
    "description",
    "default",
    "minLength",
    "maxLength",
    "format",
    "minimum",
    "maximum",
    "enum",
    "enumNames",
    "oneOf",
    "minItems",
    "maxItems",
    "items",
];

/// The outcome of a tool call that needs input: the error the call fails with, as the caller
/// builds it.
#[derive(Debug)]
pub(crate) struct Failure {
    pub reason: &'static str,
    pub message: String,
    /// The JSON Pointer of what is malformed in the result (`invalid_message` cause).
    pub malformed: Option<String>,
}

impl Failure {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            malformed: None,
        }
    }

    fn malformed(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            reason: "",
            message: message.into(),
            malformed: Some(path.into()),
        }
    }

    /// The Reins error.
    pub fn into_error(self, server: &str, tool: &str) -> ErrorObject {
        match self.malformed {
            Some(path) => ErrorObject::new(
                ErrorCode::ToolFailed,
                format!(
                    "the MCP server {server} answered a call of {tool} with a malformed result: {}",
                    self.message
                ),
            )
            .with_data("server", server)
            .with_data("tool", tool)
            .with_cause(&ErrorObject::invalid_message(self.message, Some(&path))),
            None => ErrorObject::new(
                ErrorCode::ToolFailed,
                format!(
                    "the MCP tool {tool} of the server {server} asked for input: {}",
                    self.message
                ),
            )
            .with_data("server", server)
            .with_data("tool", tool)
            .with_data("reason", self.reason),
        }
    }
}

/// What the controller (or the host) answers.
#[derive(Clone, Debug)]
pub(crate) enum Pending {
    /// An elicitation: the response must satisfy `schema`, the envelope.
    Elicitation { schema: CompiledSchema, url: bool },
    /// A sampling request answered by the model role `role`.
    Sampling { role: Name },
}

/// A request the controller answers: what the `input_required` data shows of it, and how its
/// response is checked and mapped.
#[derive(Clone, Debug)]
pub(crate) struct Asked {
    pub data: Value,
    pub pending: Pending,
}

/// One round of input requests, sorted out.
#[derive(Debug, Default)]
pub(crate) struct Round {
    /// The responses the adapter gives itself: roots, and the elicitations it declines.
    pub answered: Map<String, Value>,
    /// The requests the controller answers.
    pub asked: BTreeMap<String, Asked>,
    /// The `requestState` to echo, exactly as the server sent it.
    pub state: Option<String>,
}

/// The roots answer of a call whose workspace root is `root` (an absolute path).
pub(crate) fn roots_of(root: Option<&str>) -> Vec<Value> {
    root.and_then(|root| url::Url::from_file_path(root).ok())
        .map(|uri| vec![json!({"uri": uri.as_str(), "name": "workspace"})])
        .unwrap_or_default()
}

/// Sort out an `InputRequiredResult`. `roots` is the roots answer of the call.
pub(crate) fn round(
    mut result: Map<String, Value>,
    server: &str,
    config: &ServerConfig,
    roots: &[Value],
    say: &(dyn Fn(&str) + Send + Sync),
) -> Result<Round, Failure> {
    let state = match result.remove("requestState") {
        None | Some(Value::Null) => None,
        Some(Value::String(state)) => {
            if state.len() > MAX_REQUEST_STATE_BYTES {
                return Err(Failure::new(
                    "input_requests_too_large",
                    format!(
                        "its requestState is {} bytes long; at most {MAX_REQUEST_STATE_BYTES} are accepted",
                        state.len()
                    ),
                ));
            }
            Some(state)
        }
        Some(other) => {
            return Err(Failure::malformed(
                "/requestState",
                format!("requestState is a JSON {}, not a string", kind_of(&other)),
            ))
        }
    };
    let requests = match result.remove("inputRequests") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(requests)) => requests,
        Some(other) => {
            return Err(Failure::malformed(
                "/inputRequests",
                format!("inputRequests is a JSON {}, not an object", kind_of(&other)),
            ))
        }
    };
    if requests.is_empty() && state.is_none() {
        return Err(Failure::malformed(
            "",
            "an input_required result has neither inputRequests nor requestState",
        ));
    }
    if requests.len() > MAX_INPUT_REQUESTS {
        return Err(Failure::new(
            "input_requests_too_large",
            format!(
                "it made {} input requests at once; at most {MAX_INPUT_REQUESTS} are accepted",
                requests.len()
            ),
        ));
    }
    if let Some(key) = requests.keys().find(|key| key.len() > MAX_INPUT_KEY_BYTES) {
        return Err(Failure::new(
            "input_requests_too_large",
            format!(
                "the key of an input request is {} bytes long; at most {MAX_INPUT_KEY_BYTES} are accepted",
                key.len()
            ),
        ));
    }
    let mut round = Round {
        state,
        ..Round::default()
    };
    for (key, request) in requests {
        let path = format!("/inputRequests/{}", pointer_escape(&key));
        let Value::Object(mut request) = request else {
            return Err(Failure::malformed(
                path,
                "an input request is not an object",
            ));
        };
        let method = match request.remove("method") {
            Some(Value::String(method)) => method,
            _ => {
                return Err(Failure::malformed(
                    format!("{path}/method"),
                    "an input request has no method string",
                ))
            }
        };
        let params = match request.remove("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(params)) => params,
            Some(_) => {
                return Err(Failure::malformed(
                    format!("{path}/params"),
                    "the params of an input request are not an object",
                ))
            }
        };
        let declared = match method.as_str() {
            "roots/list" => config.roots,
            "elicitation/create" => config.elicitation,
            "sampling/createMessage" => config.sampling.is_some(),
            _ => false,
        };
        if !declared {
            return Err(Failure::new(
                "undeclared_input",
                format!(
                    "it sent the input request {:?}, which this client did not declare (a server must not send it)",
                    cut(&method, 256)
                ),
            ));
        }
        match method.as_str() {
            "roots/list" => {
                round.answered.insert(key, json!({"roots": roots}));
            }
            "elicitation/create" => match elicitation(&params, server, &path)? {
                Elicited::Asked(asked) => {
                    round.asked.insert(key, asked);
                }
                Elicited::Declined(why) => {
                    say(&format!(
                        "declined the elicitation {:?} without asking: {why}",
                        cut(&key, MAX_INPUT_KEY_BYTES)
                    ));
                    round.answered.insert(key, json!({"action": "decline"}));
                }
            },
            _ => {
                // `declared` holds only for the three methods above.
                let Some(sampling) = &config.sampling else {
                    unreachable!("sampling is declared");
                };
                let request = sampling_request(&params, sampling.max_tokens, &path)?;
                round.asked.insert(
                    key,
                    Asked {
                        data: json!({"kind": "sampling", "role": sampling.role.as_str(), "request": request}),
                        pending: Pending::Sampling {
                            role: sampling.role.clone(),
                        },
                    },
                );
            }
        }
    }
    Ok(round)
}

enum Elicited {
    Asked(Asked),
    Declined(String),
}

fn elicitation(params: &Map<String, Value>, server: &str, path: &str) -> Result<Elicited, Failure> {
    let message = match params.get("message") {
        Some(Value::String(message)) => message.as_str(),
        _ => {
            return Err(Failure::malformed(
                format!("{path}/params/message"),
                "an elicitation has no message string",
            ))
        }
    };
    let shown = cut(message, PROMPT_MESSAGE_BYTES);
    let shown = if shown.len() < message.len() {
        format!("{shown} ...")
    } else {
        shown.to_owned()
    };
    match params.get("mode").and_then(Value::as_str).unwrap_or("form") {
        "url" => {
            let Some(text) = params.get("url").and_then(Value::as_str) else {
                return Err(Failure::malformed(
                    format!("{path}/params/url"),
                    "a URL elicitation has no url string",
                ));
            };
            let url = match acceptable_url(text) {
                Ok(url) => url,
                Err(why) => return Ok(Elicited::Declined(why)),
            };
            let host = url.host_str().unwrap_or_default().to_owned();
            let schema = json!({
                "type": "object", "required": ["action"], "additionalProperties": false,
                "properties": {"action": {"enum": ["accept", "decline", "cancel"]}}
            });
            let compiled = CompiledSchema::compile(&schema)
                .map_err(|reason| Failure::new("input_required", reason))?;
            Ok(Elicited::Asked(Asked {
                data: json!({
                    "kind": "elicitation",
                    "mode": "url",
                    "url": url.as_str(),
                    "host": host,
                    "prompt": format!("The MCP server {server} asks you to open {} (host {host}): {shown}", url.as_str()),
                    "schema": schema,
                }),
                pending: Pending::Elicitation {
                    schema: compiled,
                    url: true,
                },
            }))
        }
        "form" => {
            let requested = match params.get("requestedSchema") {
                Some(Value::Object(requested)) => requested,
                _ => {
                    return Err(Failure::malformed(
                        format!("{path}/params/requestedSchema"),
                        "a form elicitation has no requestedSchema object",
                    ))
                }
            };
            let content = match flat_schema(requested) {
                Ok(content) => content,
                Err(why) => return Ok(Elicited::Declined(why)),
            };
            let schema = json!({"oneOf": [
                {"type": "object", "required": ["action", "content"], "additionalProperties": false,
                 "properties": {"action": {"const": "accept"}, "content": content}},
                {"type": "object", "required": ["action"], "additionalProperties": false,
                 "properties": {"action": {"enum": ["decline", "cancel"]}}}
            ]});
            let compiled = match CompiledSchema::compile(&schema).and_then(|compiled| {
                reins_protocol::schema::check_cost(&schema)?;
                Ok(compiled)
            }) {
                Ok(compiled) => compiled,
                Err(reason) => {
                    return Ok(Elicited::Declined(format!(
                        "its requestedSchema cannot be used: {}",
                        cut(&reason, 1024)
                    )))
                }
            };
            Ok(Elicited::Asked(Asked {
                data: json!({
                    "kind": "elicitation",
                    "mode": "form",
                    "prompt": format!("The MCP server {server} asks: {shown}"),
                    "schema": schema,
                }),
                pending: Pending::Elicitation {
                    schema: compiled,
                    url: false,
                },
            }))
        }
        other => Ok(Elicited::Declined(format!(
            "the mode {:?} is not one this client knows",
            cut(other, 256)
        ))),
    }
}

/// The URL of a URL elicitation, when it is acceptable: `https`, or `http` to a loopback host;
/// no user information; at most [`crate::MAX_URL_BYTES`] bytes.
fn acceptable_url(text: &str) -> Result<url::Url, String> {
    crate::config::check_url(text).map_err(|reason| format!("its url {reason}"))
}

/// The `requestedSchema` without `$schema`, when it is a flat object of primitive properties
/// within the bounds; otherwise why not.
fn flat_schema(requested: &Map<String, Value>) -> Result<Value, String> {
    let bytes = Value::Object(requested.clone()).to_string().len();
    if bytes > MAX_REQUESTED_SCHEMA_BYTES {
        return Err(format!(
            "its requestedSchema is {bytes} bytes long; at most {MAX_REQUESTED_SCHEMA_BYTES} are accepted"
        ));
    }
    if let Some(member) = requested
        .keys()
        .find(|member| !SCHEMA_MEMBERS.contains(&member.as_str()))
    {
        return Err(format!(
            "its requestedSchema has the member {:?}; a flat object schema has type, properties, required, title and description",
            cut(member, 256)
        ));
    }
    if requested.get("type").and_then(Value::as_str) != Some("object") {
        return Err("its requestedSchema is not of type object".to_owned());
    }
    let properties = match requested.get("properties") {
        None => Map::new(),
        Some(Value::Object(properties)) => properties.clone(),
        Some(_) => return Err("the properties of its requestedSchema are not an object".to_owned()),
    };
    if properties.len() > MAX_REQUESTED_PROPERTIES {
        return Err(format!(
            "its requestedSchema has {} properties; at most {MAX_REQUESTED_PROPERTIES} are accepted",
            properties.len()
        ));
    }
    for (name, property) in &properties {
        let shown = cut(name, 256);
        let Value::Object(property) = property else {
            return Err(format!("the property {shown:?} is not a schema object"));
        };
        if let Some(member) = property
            .keys()
            .find(|member| !PROPERTY_MEMBERS.contains(&member.as_str()))
        {
            return Err(format!(
                "the property {shown:?} has the member {:?}, which a primitive schema does not have",
                cut(member, 256)
            ));
        }
        match property.get("type").and_then(Value::as_str) {
            Some("string" | "number" | "integer" | "boolean") => {
                if property.contains_key("items") {
                    return Err(format!(
                        "the property {shown:?} has items but is not an array"
                    ));
                }
            }
            Some("array") => {
                // A multi-select enum: items of strings with enum, or anyOf of consts.
                let items = property.get("items").and_then(Value::as_object);
                let enum_items = items.is_some_and(|items| {
                    items
                        .keys()
                        .all(|key| matches!(key.as_str(), "type" | "enum" | "anyOf"))
                        && (items.get("enum").is_some_and(Value::is_array)
                            || items.get("anyOf").is_some_and(|any| {
                                any.as_array().is_some_and(|options| {
                                    options.iter().all(|option| {
                                        option.as_object().is_some_and(|option| {
                                            option.contains_key("const")
                                                && option.keys().all(|key| {
                                                    matches!(key.as_str(), "const" | "title")
                                                })
                                        })
                                    })
                                })
                            }))
                });
                if !enum_items {
                    return Err(format!(
                        "the property {shown:?} is an array that is not a multi-select enum"
                    ));
                }
            }
            _ => {
                let kinds = "string, number, integer, boolean or array";
                return Err(format!("the property {shown:?} is not of type {kinds}"));
            }
        }
        if let Some(Value::Array(options)) = property.get("oneOf") {
            let titled = options.iter().all(|option| {
                option.as_object().is_some_and(|option| {
                    option.contains_key("const")
                        && option
                            .keys()
                            .all(|key| matches!(key.as_str(), "const" | "title"))
                })
            });
            if !titled {
                return Err(format!(
                    "the property {shown:?} has a oneOf that is not a list of titled constants"
                ));
            }
        } else if property.contains_key("oneOf") {
            return Err(format!("the oneOf of the property {shown:?} is not a list"));
        }
    }
    let mut flat = requested.clone();
    flat.remove("$schema");
    Ok(Value::Object(flat))
}

/// A sampling request as a canonical chat request: text messages only; `maxTokens` lowered to
/// `max_tokens`; `metadata`, `modelPreferences` and `includeContext` dropped.
fn sampling_request(
    params: &Map<String, Value>,
    max_tokens: u64,
    path: &str,
) -> Result<Value, Failure> {
    let unsupported = |what: String| {
        Failure::new(
            "sampling_unsupported",
            format!("its sampling request {what}, which this client does not support"),
        )
    };
    for member in ["tools", "toolChoice"] {
        if params.get(member).is_some_and(|value| !value.is_null()) {
            return Err(unsupported(format!("has {member}")));
        }
    }
    let Some(Value::Array(messages)) = params.get("messages") else {
        return Err(Failure::malformed(
            format!("{path}/params/messages"),
            "a sampling request has no messages array",
        ));
    };
    if messages.is_empty() {
        return Err(Failure::malformed(
            format!("{path}/params/messages"),
            "a sampling request has no messages",
        ));
    }
    let mut canonical = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        let at = format!("{path}/params/messages/{index}");
        let role = match message.get("role").and_then(Value::as_str) {
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            _ => {
                return Err(Failure::malformed(
                    format!("{at}/role"),
                    "a sampling message has no role user or assistant",
                ))
            }
        };
        let blocks: Vec<&Value> = match message.get("content") {
            Some(Value::Array(blocks)) => blocks.iter().collect(),
            Some(block @ Value::Object(_)) => vec![block],
            _ => {
                return Err(Failure::malformed(
                    format!("{at}/content"),
                    "a sampling message has no content",
                ))
            }
        };
        let mut content = Vec::with_capacity(blocks.len());
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => match block.get("text").and_then(Value::as_str) {
                    Some(text) => content.push(ContentBlock::text(text)),
                    None => {
                        return Err(Failure::malformed(
                            format!("{at}/content"),
                            "a text block has no text string",
                        ))
                    }
                },
                // An image of a user message becomes an image block (chat feature `image`);
                // an assistant message carries text only (section 7.7).
                Some("image") if role == Role::User => {
                    content.push(sampling_image(block, &at, &unsupported)?)
                }
                Some(kind) => {
                    return Err(unsupported(format!(
                        "has a message with {} content",
                        cut(kind, 64)
                    )))
                }
                None => {
                    return Err(Failure::malformed(
                        format!("{at}/content"),
                        "a content block has no type",
                    ))
                }
            }
        }
        let content = match content.as_slice() {
            [ContentBlock::Text { text }] => TextOr::Text(text.clone()),
            _ => TextOr::Blocks(content),
        };
        canonical.push(Message {
            role,
            content,
            raw: None,
        });
    }
    let asked = match params.get("maxTokens") {
        Some(value) => value.as_u64().filter(|tokens| *tokens > 0),
        None => None,
    };
    let Some(asked) = asked else {
        return Err(Failure::malformed(
            format!("{path}/params/maxTokens"),
            "a sampling request has no positive integer maxTokens",
        ));
    };
    let mut request = ChatRequest::new(canonical);
    request.max_tokens = Some(asked.min(max_tokens));
    request.system = params
        .get("systemPrompt")
        .and_then(Value::as_str)
        .map(str::to_owned);
    request.temperature = params.get("temperature").and_then(Value::as_f64);
    if let Some(stops) = params.get("stopSequences").filter(|value| !value.is_null()) {
        let Some(stops) = stops.as_array() else {
            return Err(Failure::malformed(
                format!("{path}/params/stopSequences"),
                "stopSequences is not an array",
            ));
        };
        if stops.len() > MAX_STOP_SEQUENCES {
            return Err(unsupported(format!(
                "has {} stop sequences (at most {MAX_STOP_SEQUENCES})",
                stops.len()
            )));
        }
        let stops: Option<Vec<String>> = stops
            .iter()
            .map(|stop| stop.as_str().map(str::to_owned))
            .collect();
        let Some(stops) = stops else {
            return Err(Failure::malformed(
                format!("{path}/params/stopSequences"),
                "a stop sequence is not a string",
            ));
        };
        request.stop = Some(stops);
    }
    serde_json::to_value(&request)
        .map_err(|error| Failure::new("sampling_unsupported", error.to_string()))
}

/// The image block of the MCP `ImageContent` `block` of a user message at `at`: a `base64`
/// source with its `mimeType` and `data`. A media type a chat image does not accept
/// ([`IMAGE_MEDIA_TYPES`]) is `unsupported`; data that is not base64 is malformed.
fn sampling_image(
    block: &Value,
    at: &str,
    unsupported: &impl Fn(String) -> Failure,
) -> Result<ContentBlock, Failure> {
    let (Some(media_type), Some(data)) = (
        block.get("mimeType").and_then(Value::as_str),
        block.get("data").and_then(Value::as_str),
    ) else {
        return Err(Failure::malformed(
            format!("{at}/content"),
            "an image block has no mimeType or data string",
        ));
    };
    if !IMAGE_MEDIA_TYPES.contains(&media_type) {
        return Err(unsupported(format!(
            "has an image of the media type {}",
            cut(media_type, 64)
        )));
    }
    if decode_base64(data).is_none() {
        return Err(Failure::malformed(
            format!("{at}/content"),
            "the data of an image block is not base64",
        ));
    }
    Ok(ContentBlock::Image {
        source: MediaSource::Base64 {
            media_type: media_type.to_owned(),
            data: data.to_owned(),
        },
    })
}

/// Check a response of the controller against what was asked and map it to the MCP result:
/// `ElicitResult` or `CreateMessageResult`. `Err` is the JSON Pointer under the response and why
/// it is refused.
pub(crate) fn response(pending: &Pending, value: &Value) -> Result<Value, (String, String)> {
    match pending {
        Pending::Elicitation { schema, url } => {
            if let Err(issues) = schema.validate(value) {
                let issue = &issues[0];
                return Err((
                    issue.path.clone(),
                    format!(
                        "the answer to an elicitation is not {}: {}",
                        if *url {
                            "{\"action\": \"accept\" | \"decline\" | \"cancel\"}"
                        } else {
                            "{\"action\": \"accept\", \"content\"} or {\"action\": \"decline\" | \"cancel\"}"
                        },
                        cut(&issue.message, 1024)
                    ),
                ));
            }
            let action = value.get("action").cloned().unwrap_or(Value::Null);
            let mut result = json!({"action": action});
            if !*url && action == "accept" {
                result["content"] = value.get("content").cloned().unwrap_or(json!({}));
            }
            Ok(result)
        }
        Pending::Sampling { role } => {
            // The value of a `model` action (a canonical `ChatOutput`), or at least its `text`.
            let Value::Object(output) = value else {
                return Err((
                    String::new(),
                    "the answer to a sampling request is not the output of a model (an object with text)"
                        .to_owned(),
                ));
            };
            let Some(Value::String(text)) = output.get("text") else {
                return Err((
                    "/text".to_owned(),
                    "the answer to a sampling request has no text string".to_owned(),
                ));
            };
            match output.get("tool_calls") {
                None | Some(Value::Null) => {}
                Some(Value::Array(calls)) if calls.is_empty() => {}
                Some(_) => {
                    return Err((
                        "/tool_calls".to_owned(),
                        "the answer to a sampling request has tool calls; a sampling request offers no tools"
                            .to_owned(),
                    ))
                }
            }
            let stop = match output.get("stop") {
                None | Some(Value::Null) => StopReason::End,
                Some(stop) => serde_json::from_value::<StopReason>(stop.clone()).map_err(|_| {
                    (
                        "/stop".to_owned(),
                        "the stop of the answer to a sampling request is not a stop reason"
                            .to_owned(),
                    )
                })?,
            };
            let stop = match stop {
                StopReason::MaxTokens => "maxTokens",
                StopReason::StopSequence => "stopSequence",
                StopReason::Refusal => "refusal",
                StopReason::End | StopReason::ToolCalls => "endTurn",
            };
            Ok(json!({
                "role": "assistant",
                "content": {"type": "text", "text": text},
                "model": format!("reins:{role}"),
                "stopReason": stop,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: Value) -> ServerConfig {
        serde_json::from_value(value).unwrap()
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn quiet(_: &str) {}

    #[test]
    fn roots_are_file_uris_of_the_workspace_root() {
        #[cfg(unix)]
        {
            let roots = roots_of(Some("/work/space with spaces/ü"));
            assert_eq!(
                roots,
                vec![
                    json!({"uri": "file:///work/space%20with%20spaces/%C3%BC", "name": "workspace"})
                ]
            );
        }
        assert_eq!(roots_of(None), Vec::<Value>::new());
        assert_eq!(roots_of(Some("relative/path")), Vec::<Value>::new());
    }

    #[test]
    fn requests_of_undeclared_kinds_are_refused() {
        let result = object(
            json!({"inputRequests": {"a": {"method": "elicitation/create", "params": {"message": "m", "requestedSchema": {"type": "object"}}}}}),
        );
        let failure = round(
            result.clone(),
            "fx",
            &config(json!({"command": ["x"]})),
            &[],
            &quiet,
        )
        .unwrap_err();
        assert_eq!(failure.reason, "undeclared_input");
        assert!(round(
            result,
            "fx",
            &config(json!({"command": ["x"], "elicitation": true})),
            &[],
            &quiet
        )
        .is_ok());
        let roots = object(json!({"inputRequests": {"r": {"method": "roots/list"}}}));
        assert_eq!(
            round(roots, "fx", &config(json!({"command": ["x"]})), &[], &quiet)
                .unwrap_err()
                .reason,
            "undeclared_input"
        );
        let unknown = object(json!({"inputRequests": {"r": {"method": "other/thing"}}}));
        assert_eq!(
            round(
                unknown,
                "fx",
                &config(json!({"command": ["x"], "roots": true, "elicitation": true})),
                &[],
                &quiet
            )
            .unwrap_err()
            .reason,
            "undeclared_input"
        );
    }

    #[test]
    fn nested_or_exotic_schemas_are_not_flat() {
        let ok = [
            json!({"type": "object", "properties": {"name": {"type": "string", "minLength": 1}}, "required": ["name"]}),
            json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": {
                "n": {"type": "integer", "minimum": 0},
                "color": {"type": "string", "oneOf": [{"const": "r", "title": "Red"}]},
                "many": {"type": "array", "items": {"type": "string", "enum": ["a", "b"]}},
                "titled": {"type": "array", "items": {"anyOf": [{"const": "a", "title": "A"}]}}
            }}),
        ];
        for schema in ok {
            let flat = flat_schema(schema.as_object().unwrap()).unwrap();
            assert!(flat.get("$schema").is_none());
        }
        let bad = [
            json!({"type": "object", "properties": {"inner": {"type": "object", "properties": {}}}}),
            json!({"type": "object", "properties": {"list": {"type": "array", "items": {"type": "object"}}}}),
            json!({"type": "object", "properties": {"r": {"$ref": "#/x"}}}),
            json!({"type": "object", "allOf": []}),
            json!({"type": "string"}),
            json!({"type": "object", "properties": {"s": {"type": "string", "pattern": "a+"}}}),
        ];
        for schema in bad {
            assert!(
                flat_schema(schema.as_object().unwrap()).is_err(),
                "{schema}"
            );
        }
    }

    #[test]
    fn elicitation_answers_follow_the_envelope() {
        let requested = json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]});
        let result = object(
            json!({"inputRequests": {"who": {"method": "elicitation/create", "params": {"message": "Who?", "requestedSchema": requested}}}}),
        );
        let round = round(
            result,
            "fx",
            &config(json!({"command": ["x"], "elicitation": true})),
            &[],
            &quiet,
        )
        .unwrap();
        let asked = &round.asked["who"];
        assert_eq!(asked.data["prompt"], "The MCP server fx asks: Who?");
        assert_eq!(
            response(
                &asked.pending,
                &json!({"action": "accept", "content": {"name": "a"}})
            )
            .unwrap(),
            json!({"action": "accept", "content": {"name": "a"}})
        );
        assert_eq!(
            response(&asked.pending, &json!({"action": "decline"})).unwrap(),
            json!({"action": "decline"})
        );
        assert!(response(&asked.pending, &json!({"action": "accept", "content": {}})).is_err());
        assert!(response(
            &asked.pending,
            &json!({"action": "decline", "content": {"name": "a"}})
        )
        .is_err());
        assert!(response(&asked.pending, &json!("yes")).is_err());
    }
}
