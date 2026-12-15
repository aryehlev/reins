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
//! Annotations become `"annotations": {"audience"?, "priority"?, "last_modified"?}`. Content
//! beyond the inline budget is stored as an artifact of the run when a store is configured:
//! text then appears as its first [`PREVIEW_BYTES`] with `"truncated": true`, `"bytes"` and
//! `"artifact"`; base64 data is decoded and appears as `"bytes"` and `"artifact"`; another block
//! as `"artifact"`. `structuredContent` is the value's `structured`, or `structured_artifact`
//! when it does not fit.

use std::sync::Arc;

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;
use reins_core::store::{ArtifactRecord, Store};
use reins_protocol::common::ArtifactKind;
use reins_protocol::ident::RunId;
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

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

    /// Store `content` as an artifact of the run. `None` without a store, or when storing fails
    /// (the content then stays inline).
    async fn put(&self, kind: ArtifactKind, media_type: &str, content: Vec<u8>) -> Option<Value> {
        let store = self.store?;
        let record = ArtifactRecord::new(kind, Some(media_type), content);
        let descriptor = record.descriptor.clone();
        match store.put_artifact(self.run, record).await {
            Ok(()) => serde_json::to_value(descriptor).ok(),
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

/// Convert the result of `tools/call`. An `isError` result, a result that is not a complete
/// `CallToolResult`, and structured content that fails the tool's output schema are errors.
pub(crate) async fn convert(result: Value, context: &Context<'_>) -> Result<Value, ErrorObject> {
    let Value::Object(mut result) = result else {
        return Err(context.malformed("", "the result is not an object"));
    };
    match result.get("resultType") {
        None => {}
        Some(Value::String(kind)) if kind == "complete" => {}
        Some(Value::String(kind)) if kind == "input_required" => {
            return Err(ErrorObject::new(
                ErrorCode::ToolFailed,
                format!(
                    "the MCP tool {} of the server {} asked the client for input, which this client does not provide",
                    context.tool, context.server
                ),
            )
            .with_data("server", context.server)
            .with_data("tool", context.tool)
            .with_data("reason", "input_required"));
        }
        Some(other) => {
            return Err(context.malformed(
                "/resultType",
                format!("the result type {other} is not one this client knows"),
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
    let mut budget = Budget(context.inline_bytes);
    let mut value = Map::new();
    let mut content = Vec::with_capacity(blocks.len());
    // Structured content first: it is what a program reads.
    let structured = match structured {
        Some(structured) => Some(convert_structured(structured, &mut budget, context).await),
        None => None,
    };
    for (index, block) in blocks.into_iter().enumerate() {
        content.push(convert_block(block, index, &mut budget, context).await?);
    }
    value.insert("content".to_owned(), Value::Array(content));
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
    match schema.validate(structured) {
        Ok(()) => Ok(()),
        Err(issues) => {
            let issue = &issues[0];
            Err(output_failed(
                &issue.path,
                format!(
                    "the structured content of {} does not satisfy its output schema: {}",
                    context.tool, issue.message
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
            text.push_str(part);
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
        .put(ArtifactKind::Json, "application/json", text.into_bytes())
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

async fn convert_block(
    block: Value,
    index: usize,
    budget: &mut Budget,
    context: &Context<'_>,
) -> Result<Value, ErrorObject> {
    let path = format!("/content/{index}");
    let Value::Object(block) = block else {
        return Err(context.malformed(&path, "a content block is not an object"));
    };
    let kind = string_member(&block, "type", &path, context)?.to_owned();
    let mut converted = Map::new();
    converted.insert("type".to_owned(), Value::String(kind.clone()));
    match kind.as_str() {
        "text" => {
            let text = string_member(&block, "text", &path, context)?;
            text_body(
                text,
                "text/plain; charset=utf-8",
                &mut converted,
                budget,
                context,
            )
            .await;
        }
        "image" | "audio" => {
            let data = string_member(&block, "data", &path, context)?;
            let media_type = string_member(&block, "mimeType", &path, context)?;
            converted.insert(
                "media_type".to_owned(),
                Value::String(media_type.to_owned()),
            );
            data_body(
                data,
                media_type,
                &format!("{path}/data"),
                &mut converted,
                budget,
                context,
            )
            .await?;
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
            let length = Value::Object(converted.clone()).to_string().len();
            budget.spend(length);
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
                    let media_type = media_type.unwrap_or("text/plain; charset=utf-8");
                    text_body(text, media_type, &mut converted, budget, context).await;
                }
                (None, Some(Value::String(blob))) => {
                    let media_type = media_type.unwrap_or("application/octet-stream");
                    data_body(
                        blob,
                        media_type,
                        &format!("{resource_path}/blob"),
                        &mut converted,
                        budget,
                        context,
                    )
                    .await?;
                }
                _ => {
                    return Err(context.malformed(
                        &resource_path,
                        "the embedded resource has neither a text nor a blob string, or both",
                    ))
                }
            }
        }
        _ => {
            // A block type this client does not know: kept as the server sent it.
            let whole = Value::Object(block.clone());
            let text = whole.to_string();
            if budget.take(text.len()) {
                return Ok(whole);
            }
            match context
                .put(ArtifactKind::Json, "application/json", text.into_bytes())
                .await
            {
                Some(reference) => {
                    converted.insert("artifact".to_owned(), reference);
                }
                None => {
                    budget.spend(usize::MAX);
                    return Ok(whole);
                }
            }
        }
    }
    if let Some(annotations) = annotations(&block) {
        converted.insert("annotations".to_owned(), annotations);
    }
    Ok(Value::Object(converted))
}

async fn text_body(
    text: &str,
    media_type: &str,
    converted: &mut Map<String, Value>,
    budget: &mut Budget,
    context: &Context<'_>,
) {
    if !budget.take(text.len()) {
        if let Some(reference) = context
            .put(ArtifactKind::Text, media_type, text.as_bytes().to_vec())
            .await
        {
            let preview = cut(text, PREVIEW_BYTES.min(budget.0));
            budget.spend(preview.len());
            converted.insert("text".to_owned(), Value::String(preview.to_owned()));
            converted.insert("truncated".to_owned(), Value::Bool(true));
            converted.insert("bytes".to_owned(), json!(text.len()));
            converted.insert("artifact".to_owned(), reference);
            return;
        }
        budget.spend(usize::MAX);
    }
    converted.insert("text".to_owned(), Value::String(text.to_owned()));
}

async fn data_body(
    data: &str,
    media_type: &str,
    path: &str,
    converted: &mut Map<String, Value>,
    budget: &mut Budget,
    context: &Context<'_>,
) -> Result<(), ErrorObject> {
    let bytes = BASE64
        .decode(data)
        .map_err(|error| context.malformed(path, format!("the data is not base64: {error}")))?;
    if !budget.take(data.len()) {
        if let Some(reference) = context
            .put(ArtifactKind::Binary, media_type, bytes.clone())
            .await
        {
            converted.insert("bytes".to_owned(), json!(bytes.len()));
            converted.insert("artifact".to_owned(), reference);
            return Ok(());
        }
        budget.spend(usize::MAX);
    }
    converted.insert("data".to_owned(), Value::String(data.to_owned()));
    Ok(())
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
