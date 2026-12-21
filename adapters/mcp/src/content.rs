//! From an MCP `CallToolResult` to a Reins tool value or error.
//!
//! | MCP content block | In the value |
//! |---|---|
//! | `text` | `{"type": "text", "text"}` |
//! | `image`, `audio` | `{"type", "media_type", "data"}` (base64, as the server sent it) |
//! | `resource_link` | `{"type": "resource_link", "uri", "name", "title"?, "description"?, "media_type"?, "size"?}` |
//! | `resource` | `{"type": "resource", "uri", "media_type"?, "text"}` or `... "data"}` (base64) |
//! | any other type | the block as the server sent it |
//!
//! Annotations become `"annotations": {"audience"?, "priority"?, "last_modified"?}`. The inline
//! budget counts serialized bytes (members, annotations and all), so that no number or shape of
//! blocks makes the value larger than about the budget. With a store, content beyond it is stored
//! as an artifact of the run: text then appears as its first [`PREVIEW_BYTES`] with
//! `"truncated": true`, `"bytes"` and `"artifact"`; base64 data is decoded and appears as
//! `"bytes"` and `"artifact"`; another block as `"artifact"`. At most [`MAX_BLOCK_ARTIFACTS`]
//! blocks get an artifact of their own; the blocks after those go, converted, to one JSON
//! artifact named by `"more_content": {"blocks", "artifact"}`. `structuredContent` is the
//! value's `structured`, or `structured_artifact` when it does not fit. Artifacts are created
//! through the call's artifacts handle (`ToolCall::artifacts`, with its bounds), else in the
//! deprecated `McpOptions::artifacts` store; with neither everything stays inline.

use std::sync::Arc;

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;
use reins_core::artifacts::Artifacts;
use reins_core::store::{ArtifactRecord, Store};
use reins_protocol::common::PutKind;
use reins_protocol::ident::RunId;
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::jsonrpc::{self, RpcError};

/// How much of a text that went to an artifact stays inline.
pub(crate) const PREVIEW_BYTES: usize = 1024;
/// How much of the server's text the message of a `tool_failed` error holds.
pub(crate) const ERROR_TEXT_BYTES: usize = 2 * 1024;

/// Base64 as MCP uses it: the standard alphabet; padding is accepted with or without.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The first `max` bytes of `text`, cut at a character boundary.
pub(crate) fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What the conversion needs to know.
pub(crate) struct Context<'a> {
    pub server: &'a str,
    pub tool: &'a str,
    pub run: &'a RunId,
    /// The call's artifacts handle, preferred.
    pub artifacts: Option<&'a Artifacts>,
    /// The deprecated store of `McpOptions::artifacts`, for a call without a handle.
    pub store: Option<&'a Arc<dyn Store>>,
    pub inline_bytes: usize,
    pub output_schema: Option<&'a CompiledSchema>,
    pub say: &'a (dyn Fn(&str) + Send + Sync),
}

impl Context<'_> {
    fn malformed(&self, path: &str, reason: impl Into<String>) -> ErrorObject {
        let reason = reason.into();
        ErrorObject::new(
            ErrorCode::ToolFailed,
            format!(
                "the MCP server {} answered a call of {} with a malformed result: {reason}",
                self.server, self.tool
            ),
        )
        .with_data("server", self.server)
        .with_data("tool", self.tool)
        .with_cause(&ErrorObject::invalid_message(reason, Some(path)))
    }

    /// Whether content can go to artifacts: through the call's handle, or the store.
    fn can_store(&self) -> bool {
        self.artifacts.is_some() || self.store.is_some()
    }

    /// Store `content` as an artifact of the run: through the call's artifacts handle when there
    /// is one (its bounds apply), else in the store. `None` without either, or when storing fails
    /// (the content then stays inline, and a diagnostic line says why).
    async fn put(&self, kind: PutKind, media_type: &str, content: Vec<u8>) -> Option<Value> {
        let stored = if let Some(artifacts) = self.artifacts {
            artifacts
                .put(kind, Some(media_type), content)
                .await
                .map_err(|error| error.message)
        } else {
            let store = self.store?;
            let record = ArtifactRecord::new(kind.artifact_kind(), Some(media_type), content);
            let descriptor = record.descriptor.clone();
            store
                .put_artifact(self.run, record)
                .await
                .map(|()| descriptor)
                .map_err(|error| error.to_string())
        };
        match stored {
            Ok(descriptor) => serde_json::to_value(descriptor).ok(),
            Err(error) => {
                (self.say)(&format!(
                    "content of {} stays inline: it could not be stored as an artifact ({error})",
                    self.tool
                ));
                None
            }
        }
    }
}

/// The inline bytes left.
struct Budget(usize);

impl Budget {
    fn take(&mut self, bytes: usize) -> bool {
        if bytes <= self.0 {
            self.0 -= bytes;
            true
        } else {
            false
        }
    }

    fn spend(&mut self, bytes: usize) {
        self.0 = self.0.saturating_sub(bytes);
    }
}

/// How many blocks of one result may each go to an artifact of their own. The blocks from the
/// next one that does not fit on go to one artifact together (`more_content`).
pub(crate) const MAX_BLOCK_ARTIFACTS: usize = 16;

/// Convert the result of `tools/call`. An `isError` result, a result that is not a complete
/// `CallToolResult`, and structured content that fails the tool's output schema are errors.
/// (An `InputRequiredResult` is handled by the server before it gets here.)
pub(crate) async fn convert(result: Value, context: &Context<'_>) -> Result<Value, ErrorObject> {
    let Value::Object(mut result) = result else {
        return Err(context.malformed("", "the result is not an object"));
    };
    match result.get("resultType") {
        None => {}
        Some(Value::String(kind)) if kind == "complete" => {}
        Some(other) => {
            return Err(context.malformed(
                "/resultType",
                format!(
                    "the result type {} is not one this client knows",
                    cut(&other.to_string(), ERROR_TEXT_BYTES)
                ),
            ))
        }
    }
    let is_error = match result.get("isError") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(is_error)) => *is_error,
        Some(_) => return Err(context.malformed("/isError", "isError is not a boolean")),
    };
    let blocks = match result.remove("content") {
        None => Vec::new(),
        Some(Value::Array(blocks)) => blocks,
        Some(_) => return Err(context.malformed("/content", "content is not an array")),
    };
    let structured = result.remove("structuredContent");
    if !is_error {
        if let Some(schema) = context.output_schema {
            check_output(structured.as_ref(), schema, context)?;
        }
    }
    let error_text = is_error.then(|| error_text(&blocks));
    // Every block is checked and converted first; then each is placed inline or behind an
    // artifact, in order, while the budget lasts.
    let mut converted = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.into_iter().enumerate() {
        converted.push(convert_block(block, index, context)?);
    }
    let mut budget = Budget(context.inline_bytes);
    let mut value = Map::new();
    // Structured content first: it is what a program reads.
    let structured = match structured {
        Some(structured) => Some(convert_structured(structured, &mut budget, context).await),
        None => None,
    };
    let (content, more) = place(converted, &mut budget, context).await;
    value.insert("content".to_owned(), Value::Array(content));
    if let Some(more) = more {
        value.insert("more_content".to_owned(), more);
    }
    if let Some((member, structured)) = structured {
        value.insert(member.to_owned(), structured);
    }
    match error_text {
        None => Ok(Value::Object(value)),
        Some(text) => {
            let mut error = ErrorObject::new(
                ErrorCode::ToolFailed,
                format!(
                    "the MCP tool {} of the server {} reported an error: {text}",
                    context.tool, context.server
                ),
            )
            .with_data("server", context.server)
            .with_data("tool", context.tool);
            for (member, part) in value {
                error = error.with_data(member, part);
            }
            Err(error)
        }
    }
}

/// The JSON-RPC error a server answered a call with, as a Reins error: `validation_failed`
/// (stage `input`) for invalid parameters (MCP's answer to an unknown tool and to arguments the
/// server refuses), `tool_failed` otherwise. `data.rpc_error` holds the code, the message (cut
/// at [`ERROR_TEXT_BYTES`]) and the error's data, inline when it fits the inline budget, else
/// behind an artifact (`data_artifact`).
pub(crate) async fn refused(error: &RpcError, context: &Context<'_>) -> ErrorObject {
    let message = cut(&error.message, ERROR_TEXT_BYTES);
    let label = format!("the MCP server {}", context.server);
    let failure = if error.code == jsonrpc::INVALID_PARAMS {
        reins_core::error::errors::validation_failed_at(
            "input",
            "",
            format!("{label} refused the call of {}: {message}", context.tool),
        )
    } else {
        ErrorObject::new(
            ErrorCode::ToolFailed,
            format!(
                "{label} answered the call of {} with error {}: {message}",
                context.tool, error.code
            ),
        )
    };
    let mut rpc_error = json!({"code": error.code, "message": message});
    if let Some(data) = &error.data {
        let text = data.to_string();
        if text.len() <= context.inline_bytes {
            rpc_error["data"] = data.clone();
        } else {
            match context
                .put(PutKind::Json, "application/json", text.into_bytes())
                .await
            {
                Some(reference) => rpc_error["data_artifact"] = reference,
                None => rpc_error["data"] = data.clone(),
            }
        }
    }
    failure
        .with_data("server", context.server)
        .with_data("tool", context.tool)
        .with_data("rpc_error", rpc_error)
}

fn check_output(
    structured: Option<&Value>,
    schema: &CompiledSchema,
    context: &Context<'_>,
) -> Result<(), ErrorObject> {
    let output_failed = |path: &str, reason: String| {
        reins_core::error::errors::validation_failed_at("output", path, reason)
            .with_data("server", context.server)
            .with_data("tool", context.tool)
    };
    let Some(structured) = structured else {
        return Err(output_failed(
            "",
            format!(
                "the MCP tool {} declares an output schema but returned no structured content",
                context.tool
            ),
        ));
    };
    if schema.is_valid(structured) {
        return Ok(());
    }
    match schema.validate(structured) {
        Ok(()) => Ok(()),
        Err(issues) => {
            let issue = &issues[0];
            Err(output_failed(
                &issue.path,
                format!(
                    "the structured content of {} does not satisfy its output schema: {}",
                    context.tool,
                    cut(&issue.message, ERROR_TEXT_BYTES)
                ),
            ))
        }
    }
}

/// The text of an error result: its text blocks and embedded text resources, joined.
fn error_text(blocks: &[Value]) -> String {
    let mut text = String::new();
    for block in blocks {
        let part = match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").and_then(Value::as_str),
            Some("resource") => block
                .get("resource")
                .and_then(|resource| resource.get("text"))
                .and_then(Value::as_str),
            _ => None,
        };
        if let Some(part) = part {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(cut(part, ERROR_TEXT_BYTES + 1));
            if text.len() > ERROR_TEXT_BYTES {
                break;
            }
        }
    }
    if text.is_empty() {
        return "(the result holds no text)".to_owned();
    }
    let shown = cut(&text, ERROR_TEXT_BYTES);
    if shown.len() < text.len() {
        format!("{shown} ...")
    } else {
        text
    }
}

async fn convert_structured(
    structured: Value,
    budget: &mut Budget,
    context: &Context<'_>,
) -> (&'static str, Value) {
    let text = structured.to_string();
    if budget.take(text.len()) {
        return ("structured", structured);
    }
    match context
        .put(PutKind::Json, "application/json", text.into_bytes())
        .await
    {
        Some(reference) => ("structured_artifact", reference),
        None => {
            budget.spend(usize::MAX);
            ("structured", structured)
        }
    }
}

fn string_member<'a>(
    block: &'a Map<String, Value>,
    member: &str,
    path: &str,
    context: &Context<'_>,
) -> Result<&'a str, ErrorObject> {
    match block.get(member) {
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(context.malformed(
            &format!("{path}/{member}"),
            format!("{member} is not a string"),
        )),
        None => Err(context.malformed(&format!("{path}/{member}"), format!("{member} is missing"))),
    }
}

fn optional_string(block: &Map<String, Value>, member: &str) -> Option<Value> {
    block
        .get(member)
        .and_then(Value::as_str)
        .map(|text| Value::String(text.to_owned()))
}

fn annotations(block: &Map<String, Value>) -> Option<Value> {
    let annotations = block.get("annotations")?.as_object()?;
    let mut converted = Map::new();
    if let Some(audience) = annotations.get("audience").filter(|value| value.is_array()) {
        converted.insert("audience".to_owned(), audience.clone());
    }
    if let Some(priority) = annotations
        .get("priority")
        .filter(|value| value.is_number())
    {
        converted.insert("priority".to_owned(), priority.clone());
    }
    if let Some(modified) = optional_string(annotations, "lastModified") {
        converted.insert("last_modified".to_owned(), modified);
    }
    (!converted.is_empty()).then_some(Value::Object(converted))
}

/// What of a converted block can go to an artifact when it does not fit inline.
enum Payload {
    /// Its `text`, of this media type: a preview stays inline.
    Text(String),
    /// Its `data` (base64), decoded, of this media type.
    Data(String, Vec<u8>),
    /// The whole block.
    Whole,
}

/// A block, converted, with what can go to an artifact.
struct Converted {
    block: Map<String, Value>,
    payload: Payload,
}

/// Check and convert one content block, entirely inline.
fn convert_block(
    block: Value,
    index: usize,
    context: &Context<'_>,
) -> Result<Converted, ErrorObject> {
    let path = format!("/content/{index}");
    let Value::Object(block) = block else {
        return Err(context.malformed(&path, "a content block is not an object"));
    };
    let kind = string_member(&block, "type", &path, context)?.to_owned();
    let mut converted = Map::new();
    converted.insert("type".to_owned(), Value::String(kind.clone()));
    let payload = match kind.as_str() {
        "text" => {
            let text = string_member(&block, "text", &path, context)?;
            converted.insert("text".to_owned(), Value::String(text.to_owned()));
            Payload::Text("text/plain; charset=utf-8".to_owned())
        }
        "image" | "audio" => {
            let data = string_member(&block, "data", &path, context)?;
            let media_type = string_member(&block, "mimeType", &path, context)?;
            converted.insert(
                "media_type".to_owned(),
                Value::String(media_type.to_owned()),
            );
            let bytes = decode(data, &format!("{path}/data"), context)?;
            converted.insert("data".to_owned(), Value::String(data.to_owned()));
            Payload::Data(media_type.to_owned(), bytes)
        }
        "resource_link" => {
            converted.insert(
                "uri".to_owned(),
                Value::String(string_member(&block, "uri", &path, context)?.to_owned()),
            );
            converted.insert(
                "name".to_owned(),
                Value::String(string_member(&block, "name", &path, context)?.to_owned()),
            );
            for (member, name) in [
                ("title", "title"),
                ("description", "description"),
                ("mimeType", "media_type"),
            ] {
                if let Some(value) = optional_string(&block, member) {
                    converted.insert(name.to_owned(), value);
                }
            }
            if let Some(size) = block.get("size").filter(|size| size.is_u64()) {
                converted.insert("size".to_owned(), size.clone());
            }
            Payload::Whole
        }
        "resource" => {
            let resource_path = format!("{path}/resource");
            let Some(Value::Object(resource)) = block.get("resource") else {
                return Err(
                    context.malformed(&resource_path, "the embedded resource is not an object")
                );
            };
            converted.insert(
                "uri".to_owned(),
                Value::String(string_member(resource, "uri", &resource_path, context)?.to_owned()),
            );
            let media_type = resource.get("mimeType").and_then(Value::as_str);
            if let Some(media_type) = media_type {
                converted.insert(
                    "media_type".to_owned(),
                    Value::String(media_type.to_owned()),
                );
            }
            match (resource.get("text"), resource.get("blob")) {
                (Some(Value::String(text)), None) => {
                    converted.insert("text".to_owned(), Value::String(text.clone()));
                    Payload::Text(media_type.unwrap_or("text/plain; charset=utf-8").to_owned())
                }
                (None, Some(Value::String(blob))) => {
                    let bytes = decode(blob, &format!("{resource_path}/blob"), context)?;
                    converted.insert("data".to_owned(), Value::String(blob.clone()));
                    Payload::Data(
                        media_type.unwrap_or("application/octet-stream").to_owned(),
                        bytes,
                    )
                }
                _ => {
                    return Err(context.malformed(
                        &resource_path,
                        "the embedded resource has neither a text nor a blob string, or both",
                    ))
                }
            }
        }
        // A block type this client does not know: kept as the server sent it.
        _ => {
            return Ok(Converted {
                block,
                payload: Payload::Whole,
            })
        }
    };
    if let Some(annotations) = annotations(&block) {
        converted.insert("annotations".to_owned(), annotations);
    }
    Ok(Converted {
        block: converted,
        payload,
    })
}

fn decode(data: &str, path: &str, context: &Context<'_>) -> Result<Vec<u8>, ErrorObject> {
    BASE64
        .decode(data)
        .map_err(|error| context.malformed(path, format!("the data is not base64: {error}")))
}

/// The serialized length of a block.
fn length(block: &Map<String, Value>) -> usize {
    serde_json::to_string(block).map_or(usize::MAX, |text| text.len())
}

/// Place the converted blocks in order: inline while they fit the budget (whole blocks,
/// serialized); a block that does not fit goes to an artifact of its own (at most
/// [`MAX_BLOCK_ARTIFACTS`]); from the next one that does not fit on, the rest go to one artifact
/// together, described by the second value (`{"blocks", "artifact"}`). Without a store, or when
/// the store refuses, blocks stay inline.
async fn place(
    blocks: Vec<Converted>,
    budget: &mut Budget,
    context: &Context<'_>,
) -> (Vec<Value>, Option<Value>) {
    let mut placed = Vec::with_capacity(blocks.len().min(1024));
    let mut referenced = 0usize;
    let mut blocks = blocks.into_iter();
    while let Some(Converted { mut block, payload }) = blocks.next() {
        let bytes = length(&block);
        if !context.can_store() || budget.take(bytes) {
            placed.push(Value::Object(block));
            continue;
        }
        if referenced == MAX_BLOCK_ARTIFACTS {
            let rest: Vec<Value> = std::iter::once(Value::Object(block))
                .chain(blocks.map(|converted| Value::Object(converted.block)))
                .collect();
            let count = rest.len();
            let rest = Value::Array(rest);
            match context
                .put(
                    PutKind::Json,
                    "application/json",
                    rest.to_string().into_bytes(),
                )
                .await
            {
                Some(reference) => {
                    return (
                        placed,
                        Some(json!({"blocks": count, "artifact": reference})),
                    );
                }
                None => {
                    if let Value::Array(rest) = rest {
                        placed.extend(rest);
                    }
                    budget.spend(usize::MAX);
                    return (placed, None);
                }
            }
        }
        referenced += 1;
        let reference = match &payload {
            Payload::Text(media_type) => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match context
                    .put(PutKind::Text, media_type, text.clone().into_bytes())
                    .await
                {
                    Some(reference) => {
                        let preview = cut(&text, PREVIEW_BYTES.min(budget.0));
                        block.insert("text".to_owned(), Value::String(preview.to_owned()));
                        block.insert("truncated".to_owned(), Value::Bool(true));
                        block.insert("bytes".to_owned(), json!(text.len()));
                        Some(reference)
                    }
                    None => None,
                }
            }
            Payload::Data(media_type, bytes) => {
                match context
                    .put(PutKind::Binary, media_type, bytes.clone())
                    .await
                {
                    Some(reference) => {
                        block.remove("data");
                        block.insert("bytes".to_owned(), json!(bytes.len()));
                        Some(reference)
                    }
                    None => None,
                }
            }
            Payload::Whole => {
                let text = Value::Object(block.clone()).to_string();
                match context
                    .put(PutKind::Json, "application/json", text.into_bytes())
                    .await
                {
                    Some(reference) => {
                        let kind = block.get("type").cloned().unwrap_or(Value::Null);
                        block = Map::new();
                        block.insert("type".to_owned(), kind);
                        Some(reference)
                    }
                    None => None,
                }
            }
        };
        match reference {
            Some(reference) => {
                block.insert("artifact".to_owned(), reference);
                budget.spend(length(&block));
            }
            None => budget.spend(usize::MAX),
        }
        placed.push(Value::Object(block));
    }
    (placed, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_keeps_whole_characters() {
        assert_eq!(cut("héllo", 2), "h");
        assert_eq!(cut("héllo", 3), "hé");
        assert_eq!(cut("abc", 10), "abc");
    }

    #[test]
    fn error_text_joins_text_and_cuts_it() {
        let blocks = vec![
            json!({"type": "text", "text": "first"}),
            json!({"type": "image", "data": "", "mimeType": "image/png"}),
            json!({"type": "resource", "resource": {"uri": "x:y", "text": "second"}}),
        ];
        assert_eq!(error_text(&blocks), "first\nsecond");
        assert_eq!(error_text(&[]), "(the result holds no text)");
        let long = vec![json!({"type": "text", "text": "x".repeat(10_000)})];
        let text = error_text(&long);
        assert_eq!(text.len(), ERROR_TEXT_BYTES + 4);
        assert!(text.ends_with(" ..."));
    }

    #[test]
    fn base64_with_or_without_padding() {
        assert_eq!(BASE64.decode("aGk=").unwrap(), b"hi");
        assert_eq!(BASE64.decode("aGk").unwrap(), b"hi");
        assert!(BASE64.decode("a*k=").is_err());
    }
}
