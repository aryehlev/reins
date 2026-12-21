//! Helpers for the canonical chat shapes (specification section 7.7, `model.schema.json`).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use reins_core::artifacts::decode_base64;
use reins_core::hash::sha256_hex;
use reins_protocol::common::{ChatFeature, ChatFeatureSet, JsonSchema, ModelUsage};
use reins_protocol::model::{
    ChatOutput, ChatRequest, ContentBlock, MediaSource, Message, Role, StopReason, TextOr,
};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorObject, Name};
use serde_json::{Map, Value};

use crate::transport::{invalid, Failure};

/// Read the canonical chat request from the arguments of a model call.
///
/// The arguments are validated against `model.schema.json#/$defs/ChatRequest` first; a
/// violation is `validation_failed` with `data.stage` `input` and `data.path` pointing at the
/// offending member.
pub fn parse_request(args: &Map<String, Value>) -> Result<ChatRequest, ErrorObject> {
    let value = Value::Object(args.clone());
    if let Err(issues) = Definition::CHAT_REQUEST.validate(&value) {
        let first = issues.into_iter().next();
        let (path, reason) = first
            .map(|issue| (issue.path, issue.message))
            .unwrap_or_default();
        return Err(invalid(
            "input",
            &path,
            format!("the arguments are not a canonical chat request: {reason}"),
        ));
    }
    serde_json::from_value(value).map_err(|error| {
        invalid(
            "input",
            "",
            format!("the arguments are not a canonical chat request: {error}"),
        )
    })
}

/// The input schema of `tool` as a provider takes it: both APIs need a JSON object.
///
/// The protocol allows boolean schemas (`model.schema.json#/$defs/ToolSpec`). `true` accepts any
/// arguments and becomes `{"type": "object"}` (the arguments of a call are always an object).
/// `false` accepts nothing, so the tool could never be called correctly: the request is refused
/// with `validation_failed` (`data.stage` `input`, `data.path` `/tools/<index>/input_schema`).
pub fn provider_input_schema(index: usize, schema: &JsonSchema) -> Result<Value, ErrorObject> {
    match schema.as_value() {
        Value::Object(schema) => Ok(Value::Object(schema.clone())),
        Value::Bool(true) => Ok(serde_json::json!({"type": "object"})),
        _ => Err(invalid(
            "input",
            &format!("/tools/{index}/input_schema"),
            "the input schema of this tool accepts no arguments (false), so it can never be \
             called; give a schema that accepts an object, or leave the tool out",
        )),
    }
}

/// The chat features (section 7.7) both reference adapters declare: `structured`, `image` and
/// `document`.
pub const FEATURES: ChatFeatureSet = ChatFeatureSet::empty()
    .with(ChatFeature::Structured)
    .with(ChatFeature::Image)
    .with(ChatFeature::Document);

/// The bytes of an image or document block as a provider takes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Media<'a> {
    /// Base64 bytes (RFC 4648) and their media type: an image, or a PDF document.
    Base64 {
        /// The media type.
        media_type: &'a str,
        /// The base64 text.
        data: &'a str,
    },
    /// A plain-text document: a `text` source, or a `base64` source of `text/plain`, decoded.
    Text(Cow<'a, str>),
}

/// The source of the image or document block at `path` (in a message of `role`) as a provider
/// takes it, for a block that uses `feature`.
///
/// Refused with `validation_failed`, stage `input`:
/// * a block in an `assistant` message (section 7.7: only `user` messages and tool results carry
///   them; `data.path` the block);
/// * an `artifact` source, which the runtime replaces with a `base64` source before the call, so
///   it reaches an adapter only when the adapter is called directly (`data.path` the source);
/// * a source the block does not accept, and a `base64` `text/plain` document that is not
///   base64 of UTF-8 text (`data.path` the source).
pub fn media<'a>(
    role: Role,
    feature: ChatFeature,
    source: &'a MediaSource,
    path: &str,
) -> Result<Media<'a>, ErrorObject> {
    if role == Role::Assistant {
        return Err(invalid(
            "input",
            path,
            format!(
                "an assistant message never carries {} blocks; only user messages and tool \
                 results do",
                feature.as_str()
            ),
        ));
    }
    let at = format!("{path}/source");
    if !source.accepted_by(feature) {
        return Err(invalid(
            "input",
            &at,
            format!("a {} block does not accept this source", feature.as_str()),
        ));
    }
    match source {
        MediaSource::Base64 { media_type, data } if media_type == "text/plain" => {
            let text = decode_base64(data)
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| {
                    invalid(
                        "input",
                        &at,
                        "a text/plain document must be RFC 4648 base64 of UTF-8 text",
                    )
                })?;
            Ok(Media::Text(Cow::Owned(text)))
        }
        MediaSource::Base64 { media_type, data } => Ok(Media::Base64 { media_type, data }),
        MediaSource::Text { data, .. } => Ok(Media::Text(Cow::Borrowed(data))),
        MediaSource::Artifact { .. } => Err(invalid(
            "input",
            &at,
            "an artifact source must be resolved before the call: the runtime replaces it with \
             a base64 source, an adapter called directly does not",
        )),
    }
}

/// The member of the object a structured answer is wrapped in when its schema's root is not an
/// object type (see [`structured_schema`]).
pub const WRAPPED_MEMBER: &str = "value";

/// The schema a provider is asked to answer with for `ChatRequest.structured`, and whether it
/// wraps the canonical schema.
///
/// Both APIs need a JSON object as the answer. A schema whose root declares `"type": "object"`
/// is sent as it is. Any other schema `S` (another type, a type list, `anyOf` at the root, no
/// `type`, a boolean) is wrapped as
/// `{"type": "object", "properties": {"value": S}, "required": ["value"],
/// "additionalProperties": false}`, and [`unwrap_structured`] takes the answer out of `value`.
/// The `$defs` and `definitions` of `S` move to the root of the wrapper, so that its local
/// references (`#/$defs/...`) still resolve; so does its `$schema`. A schema with its own `$id`
/// is wrapped whole (its references resolve against that `$id`).
pub fn structured_schema(schema: &JsonSchema) -> (Value, bool) {
    if let Value::Object(root) = schema.as_value() {
        if root.get("type").and_then(Value::as_str) == Some("object") {
            return (Value::Object(root.clone()), false);
        }
    }
    let mut inner = schema.as_value().clone();
    let mut wrapper = Map::new();
    wrapper.insert("type".into(), Value::from("object"));
    if let Value::Object(members) = &mut inner {
        if !members.contains_key("$id") {
            for hoisted in ["$schema", "$defs", "definitions"] {
                if let Some(value) = members.remove(hoisted) {
                    wrapper.insert(hoisted.into(), value);
                }
            }
        }
    }
    let mut properties = Map::new();
    properties.insert(WRAPPED_MEMBER.into(), inner);
    wrapper.insert("properties".into(), Value::Object(properties));
    wrapper.insert("required".into(), serde_json::json!([WRAPPED_MEMBER]));
    wrapper.insert("additionalProperties".into(), Value::Bool(false));
    (Value::Object(wrapper), true)
}

/// The structured answer in a provider's answer `value`: `value` itself, or, when the schema was
/// wrapped, its member `value` (`None` when it has none).
pub fn unwrap_structured(value: Value, wrapped: bool) -> Option<Value> {
    if !wrapped {
        return Some(value);
    }
    match value {
        Value::Object(mut members) => members.remove(WRAPPED_MEMBER),
        _ => None,
    }
}

/// The failure of a call that asked for `structured` and whose answer is not a JSON value of
/// the requested shape (not JSON, or no member `value` in a wrapped answer): `model_failed`,
/// `data.reason` `no_structured_output`, not retryable (fallback bindings still retry it),
/// with `data.stop` the canonical stop reason, `data.provider_stop` the provider's, and
/// `data.usage` the tokens the answer took.
pub(crate) fn no_structured_output(
    stop: StopReason,
    provider_stop: Option<&str>,
    usage: &ModelUsage,
) -> Failure {
    let mut failure = Failure::new(
        "no_structured_output",
        format!(
            "the request asked for a structured answer and the provider's answer is not one \
             (stop {})",
            stop.as_str()
        ),
    );
    failure
        .data
        .insert("stop".into(), Value::from(stop.as_str()));
    if let Some(provider_stop) = provider_stop {
        failure
            .data
            .insert("provider_stop".into(), Value::from(provider_stop));
    }
    if let Ok(usage) = serde_json::to_value(usage) {
        failure.data.insert("usage".into(), usage);
    }
    failure
}

/// The assistant message that records `output` in the conversation: a `text` block when there
/// is text, a `tool_use` block for each proposed call, and `raw` copied from the output.
///
/// A controller appends it to `messages`, then a user message with the `tool_result` blocks of
/// the calls it ran, and sends the conversation again: adapters that need their provider's own
/// content back (Anthropic's signed thinking blocks) find it in `raw`. Fails with
/// `validation_failed` when the model proposed a call whose name is not a valid tool name (the
/// conversation cannot record it; the controller should not run it either).
pub fn assistant_message(output: &ChatOutput) -> Result<Message, ErrorObject> {
    let mut blocks = Vec::new();
    if !output.text.is_empty() {
        blocks.push(ContentBlock::text(output.text.clone()));
    }
    for (index, call) in output.tool_calls.iter().enumerate() {
        let name: Name = call.name.parse().map_err(|_| {
            invalid(
                "output",
                &format!("/tool_calls/{index}/name"),
                "the model proposed a call with a name that is not a valid tool name",
            )
        })?;
        blocks.push(ContentBlock::ToolUse {
            id: call.id.clone(),
            name,
            input: call.args.clone(),
        });
    }
    Ok(Message {
        role: Role::Assistant,
        content: if blocks.is_empty() {
            TextOr::Text(String::new())
        } else {
            TextOr::Blocks(blocks)
        },
        raw: output.raw.clone(),
    })
}

/// Tool names as the protocol writes them and as a provider accepts them.
///
/// Protocol tool names may contain `.` (`workspace.read`) and have up to 128 characters; the
/// Anthropic and OpenAI APIs accept only `A-Z a-z 0-9 _ -` and (OpenAI) at most 64 characters.
/// A name that the providers accept is sent as it is. Any other name is sent with each `.`
/// replaced by `_`; when that is longer than 64 characters or equal to another name of the
/// request, it is shortened and given a suffix from its SHA-256 digest instead
/// (`<first 55 characters>_<8 hex digits>`). The table is built from the request's tools and
/// the `tool_use` blocks of its messages, so the same set of names always maps the same way,
/// and tool calls in the response are mapped back. A name the table does not know (one the model
/// made up) is returned unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolNames {
    to_api: BTreeMap<String, String>,
    to_canonical: BTreeMap<String, String>,
}

impl ToolNames {
    /// The longest name sent to a provider.
    pub const MAX_LENGTH: usize = 64;

    /// The table for the tools and the tool calls of a request.
    pub fn for_request(request: &ChatRequest) -> Self {
        let mut names: Vec<&str> = Vec::new();
        for tool in request.tools.iter().flatten() {
            names.push(tool.name.as_str());
        }
        if let Some(structured) = &request.structured {
            names.push(structured.name.as_str());
        }
        for message in &request.messages {
            if let TextOr::Blocks(blocks) = &message.content {
                for block in blocks {
                    if let ContentBlock::ToolUse { name, .. } = block {
                        names.push(name.as_str());
                    }
                }
            }
        }
        Self::new(names)
    }

    /// The table for a set of protocol names.
    pub fn new<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let names: BTreeSet<&str> = names.into_iter().collect();
        let mut table = Self::default();
        let mut taken: BTreeSet<String> = BTreeSet::new();
        for name in &names {
            if Self::accepted(name) {
                taken.insert((*name).to_owned());
                table.insert(name, name.to_string());
            }
        }
        for name in names.iter().filter(|name| !Self::accepted(name)) {
            let plain = name.replace('.', "_");
            let api = if plain.len() <= Self::MAX_LENGTH && !taken.contains(&plain) {
                plain
            } else {
                let digest = sha256_hex(name.as_bytes());
                let prefix: String = plain.chars().take(Self::MAX_LENGTH - 9).collect();
                format!("{prefix}_{}", &digest[..8])
            };
            taken.insert(api.clone());
            table.insert(name, api);
        }
        table
    }

    fn insert(&mut self, name: &str, api: String) {
        self.to_canonical.insert(api.clone(), name.to_owned());
        self.to_api.insert(name.to_owned(), api);
    }

    /// Whether a provider accepts `name` as it is.
    pub fn accepted(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= Self::MAX_LENGTH
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    }

    /// The name to send for a protocol name.
    pub fn api<'a>(&'a self, name: &'a str) -> &'a str {
        self.to_api.get(name).map_or(name, String::as_str)
    }

    /// The protocol name for a name the provider returned.
    pub fn canonical<'a>(&'a self, api: &'a str) -> &'a str {
        self.to_canonical.get(api).map_or(api, String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::model::StopReason;
    use reins_protocol::ErrorCode;
    use serde_json::json;

    use super::*;

    #[test]
    fn requests_are_validated_with_a_path() {
        let args = json!({"messages": [{"role": "user", "content": "hi"}], "temperature": 0.5});
        let request = parse_request(args.as_object().unwrap()).unwrap();
        assert_eq!(request.temperature, Some(0.5));

        let args = json!({"messages": [{"role": "system", "content": "hi"}]});
        let error = parse_request(args.as_object().unwrap()).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(error.data_member("stage").unwrap(), "input");
        assert_eq!(error.data_member("path").unwrap(), "/messages/0/role");

        let args = json!({"messages": [{"role": "user", "content": "hi"}], "context": []});
        let error = parse_request(args.as_object().unwrap()).unwrap_err();
        assert_eq!(error.data_member("path").unwrap(), "/context");
    }

    #[test]
    fn outputs_become_assistant_messages() {
        let output: ChatOutput = serde_json::from_value(json!({
            "text": "Reading.",
            "tool_calls": [{"id": "toolu_1", "name": "workspace.read", "args": {"path": "a.py"}}],
            "stop": "tool_calls",
            "usage": {"input_tokens": 1, "output_tokens": 2},
            "raw": {"anthropic": {"content": [{"type": "thinking", "thinking": "", "signature": "s"}, {"type": "text", "text": "Reading."}, {"type": "tool_use", "id": "toolu_1", "name": "workspace_read", "input": {"path": "a.py"}}]}}
        }))
        .unwrap();
        assert_eq!(output.stop, StopReason::ToolCalls);
        let message = assistant_message(&output).unwrap();
        assert_eq!(
            serde_json::to_value(&message).unwrap(),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Reading."},
                    {"type": "tool_use", "id": "toolu_1", "name": "workspace.read", "input": {"path": "a.py"}}
                ],
                "raw": {"anthropic": {"content": [{"type": "thinking", "thinking": "", "signature": "s"}, {"type": "text", "text": "Reading."}, {"type": "tool_use", "id": "toolu_1", "name": "workspace_read", "input": {"path": "a.py"}}]}}
            })
        );
        let request = json!({"messages": [{"role": "user", "content": "go"}, message]});
        assert!(parse_request(request.as_object().unwrap()).is_ok());

        let mut odd = output.clone();
        odd.tool_calls[0].name = "rm -rf /".into();
        let error = assistant_message(&odd).unwrap_err();
        assert_eq!(error.data_member("path").unwrap(), "/tool_calls/0/name");

        let mut empty = output;
        empty.text.clear();
        empty.tool_calls.clear();
        empty.raw = None;
        assert_eq!(
            serde_json::to_value(assistant_message(&empty).unwrap()).unwrap(),
            json!({"role": "assistant", "content": ""})
        );
    }

    #[test]
    fn tool_names_round_trip() {
        let long = format!("a.{}", "b".repeat(80));
        let names = ToolNames::new([
            "workspace.read",
            "workspace_read",
            "exec.run",
            "plain-name",
            long.as_str(),
        ]);
        assert_eq!(names.api("plain-name"), "plain-name");
        assert_eq!(names.api("workspace_read"), "workspace_read");
        assert_eq!(names.api("exec.run"), "exec_run");
        let collided = names.api("workspace.read");
        assert!(
            collided.starts_with("workspace_read_") && collided.len() == 23,
            "{collided}"
        );
        let shortened = names.api(&long);
        assert_eq!(shortened.len(), ToolNames::MAX_LENGTH);
        for name in [
            "workspace.read",
            "workspace_read",
            "exec.run",
            "plain-name",
            long.as_str(),
        ] {
            let api = names.api(name);
            assert!(ToolNames::accepted(api), "{api}");
            assert_eq!(names.canonical(api), name);
        }
        assert_eq!(names.canonical("made_up"), "made_up");
        assert_eq!(
            ToolNames::new(["exec.run", "workspace.read"]),
            ToolNames::new(["workspace.read", "exec.run"])
        );
    }

    /// Revision 1.4: `parse_request` accepts `structured` and image and document blocks (also
    /// images in a tool result), and refuses what `model.schema.json` refuses: `structured`
    /// with `tools`, an image with a `text` source.
    #[test]
    fn structured_and_media_requests_are_accepted() {
        let png = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="});
        let args = json!({
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Describe."},
                {"type": "image", "source": png},
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "notes"}, "title": "Notes"},
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}},
                {"type": "tool_result", "tool_use_id": "call_1", "content": [
                    {"type": "text", "text": "the screenshot"},
                    {"type": "image", "source": png}
                ]}
            ]}],
            "structured": {"name": "answer", "description": "The answer.", "schema": {"type": "string"}}
        });
        let request = parse_request(args.as_object().unwrap()).unwrap();
        let structured = request.structured.as_ref().unwrap();
        assert_eq!(structured.name.as_str(), "answer");
        assert_eq!(request.media().len(), 4);

        let mut with_tools = args.clone();
        with_tools["tools"] =
            json!([{"name": "t", "description": "", "input_schema": {"type": "object"}}]);
        let error = parse_request(with_tools.as_object().unwrap()).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);

        let mut text_image = args;
        text_image["messages"][0]["content"][1]["source"] =
            json!({"type": "text", "media_type": "text/plain", "data": "x"});
        let error = parse_request(text_image.as_object().unwrap()).unwrap_err();
        assert!(
            error
                .data_member("path")
                .unwrap()
                .as_str()
                .unwrap()
                .starts_with("/messages/0/content"),
            "{error:?}"
        );
    }

    #[test]
    fn structured_schemas_are_wrapped_unless_their_root_is_an_object() {
        let schema = |value: Value| JsonSchema::new(value).unwrap();
        let object = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        assert_eq!(structured_schema(&schema(object.clone())), (object, false));
        let (wrapped, true) = structured_schema(&schema(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "array",
            "items": {"$ref": "#/$defs/item"},
            "$defs": {"item": {"type": "integer"}}
        }))) else {
            panic!("an array schema is wrapped");
        };
        assert_eq!(
            wrapped,
            json!({
                "type": "object",
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$defs": {"item": {"type": "integer"}},
                "properties": {"value": {"type": "array", "items": {"$ref": "#/$defs/item"}}},
                "required": ["value"],
                "additionalProperties": false
            })
        );
        let (wrapped, true) = structured_schema(&schema(json!(true))) else {
            panic!("a boolean schema is wrapped");
        };
        assert_eq!(wrapped["properties"]["value"], json!(true));
        assert_eq!(
            unwrap_structured(json!({"value": [1, 2]}), true),
            Some(json!([1, 2]))
        );
        assert_eq!(unwrap_structured(json!({"other": 1}), true), None);
        assert_eq!(unwrap_structured(json!([1]), true), None);
        assert_eq!(
            unwrap_structured(json!({"a": 1}), false),
            Some(json!({"a": 1}))
        );
    }
}
