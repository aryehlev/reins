//! History helpers for the canonical chat shapes (specification section 7.7).
//!
//! The loop and the reviewer keep their conversation in the controller state as JSON messages
//! and send it as a canonical `ChatRequest` on every model call. The rules these helpers
//! implement:
//!
//! * **Append-only.** Earlier messages are never rewritten: providers check that the history is
//!   unchanged (signed reasoning blocks, prompt caching).
//! * **`raw` passes through.** The assistant message that records a model output carries the
//!   output's `raw` member unchanged, so an adapter that needs its provider's own content back
//!   (Anthropic's thinking blocks with their signatures) sends exactly what it received.
//! * **Tool results are truncated once**, when they enter the history ([`truncate`]): the head
//!   and the tail are kept with a marker in between, so the beginning of a file and the end of a
//!   test log both survive.
//! * **Tool specifications become `ChatTool`s** ([`chat_tool`]): name, description and input
//!   schema, nothing else (effects and isolation are for the engine, not the model).

use reins_protocol::common::{BoundEvidence, ToolSpec};
use reins_protocol::model::{ChatOutput, ChatTool, ContentBlock, Message, Role, TextOr};
use reins_protocol::{ErrorObject, Name};
use serde_json::{json, Map, Value};

/// The name written into a `tool_use` block for a proposed call whose name is not a valid tool
/// name (the canonical block requires one). `raw` keeps what the model wrote.
pub const INVALID_TOOL_NAME: &str = "invalid_tool_name";

/// The marker [`truncate`] puts where it removed bytes: `[... N bytes truncated ...]`.
pub fn truncation_marker(removed: usize) -> String {
    format!("[... {removed} bytes truncated ...]")
}

/// `text` cut to at most `max_bytes` bytes: the head and the tail, with
/// [`truncation_marker`] on a line of its own in between. Cuts fall on character boundaries,
/// and on line boundaries when one is near. Text within the limit is returned unchanged. A
/// limit too small for the marker (under about 40 bytes) yields the marker alone.
pub fn truncate(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    // An upper bound of the marker's length: the number of removed bytes is at most the length.
    let reserve = truncation_marker(text.len()).len() + 2;
    let keep = max_bytes.saturating_sub(reserve);
    let mut head_end = floor_boundary(text, keep / 2);
    if let Some(newline) = text[..head_end].rfind('\n') {
        if newline + 1 >= head_end / 2 {
            head_end = newline + 1;
        }
    }
    let tail_len = keep - keep / 2;
    let mut tail_start = ceil_boundary(text, text.len() - tail_len);
    if let Some(newline) = text[tail_start..].find('\n') {
        if newline < tail_len / 2 && tail_start + newline + 1 < text.len() {
            tail_start += newline + 1;
        }
    }
    let removed = tail_start - head_end;
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&text[..head_end]);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&truncation_marker(removed));
    out.push('\n');
    out.push_str(&text[tail_start..]);
    out
}

fn floor_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// The `ChatTool` the model sees for a tool: its name, description and input schema.
pub fn chat_tool(spec: &ToolSpec) -> ChatTool {
    ChatTool {
        name: spec.name.clone(),
        description: spec.description.clone(),
        input_schema: spec.input_schema.clone(),
    }
}

/// Read a model event's value as a canonical `ChatOutput`. A value of another shape is
/// `validation_failed` with `data.stage` `output`.
pub fn parse_output(value: &Value) -> Result<ChatOutput, ErrorObject> {
    serde_json::from_value(value.clone()).map_err(|error| {
        reins_core::error::errors::validation_failed(
            "output",
            format!("the model output is not a canonical ChatOutput: {error}"),
        )
    })
}

/// A tool call of a model output, as the loop records it: the identifier it answers, the name
/// the model wrote (unchecked) and the arguments.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProposedCall {
    /// The identifier the `tool_result` must carry.
    pub id: String,
    /// The tool name as the model wrote it.
    pub name: String,
    /// The arguments as the model wrote them.
    #[serde(default)]
    pub args: Map<String, Value>,
}

/// The text recorded for an assistant reply that has neither text nor tool calls. Providers
/// refuse an empty assistant message in the history, and the loop sends the history again.
pub const EMPTY_REPLY: &str = "(empty reply)";

/// The assistant message that records `output` (as JSON), and the calls it proposes.
///
/// `content` is a `text` block when there is text that is not only white space, then one
/// `tool_use` block per proposed call; `raw` is copied from the output unchanged. Providers
/// check what comes back to them, so three repairs keep the history acceptable:
///
/// * a call whose identifier is empty or repeats one of an earlier call of the same output gets
///   `<prefix>_<index>` (made unique), since every `tool_result` must answer exactly one call;
/// * a call whose name is not a valid tool name is recorded as [`INVALID_TOOL_NAME`] (the
///   canonical block requires a valid one); the returned calls keep the name the model wrote,
///   so the controller answers it with an error instead of running anything;
/// * a reply with neither text nor calls is recorded as the text [`EMPTY_REPLY`].
///
/// `raw` is left out when it could not be sent back consistently: when an identifier was
/// replaced (the provider's own blocks still carry the old one) or the reply was empty (its own
/// content is empty too).
pub fn assistant_message(output: &ChatOutput, id_prefix: &str) -> (Value, Vec<ProposedCall>) {
    let mut blocks = Vec::new();
    if !output.text.trim().is_empty() {
        blocks.push(ContentBlock::text(output.text.clone()));
    }
    let mut calls: Vec<ProposedCall> = Vec::new();
    let mut replaced = false;
    for (index, call) in output.tool_calls.iter().enumerate() {
        let taken = |id: &str| calls.iter().any(|known| known.id == id);
        let id = if call.id.is_empty() || taken(&call.id) {
            // Any changed identifier (empty or repeated): the provider's own content in `raw`
            // still carries the old one, and an adapter sends `raw` instead of the blocks.
            replaced = true;
            let mut id = format!("{id_prefix}_{index}");
            while taken(&id) || output.tool_calls.iter().any(|other| other.id == id) {
                id.push('_');
            }
            id
        } else {
            call.id.clone()
        };
        let name = call
            .name
            .parse::<Name>()
            .unwrap_or_else(|_| Name::new(INVALID_TOOL_NAME).expect("a valid name"));
        blocks.push(ContentBlock::ToolUse {
            id: id.clone(),
            name,
            input: call.args.clone(),
        });
        calls.push(ProposedCall {
            id,
            name: call.name.clone(),
            args: call.args.clone(),
        });
    }
    let empty = blocks.is_empty();
    if empty {
        blocks.push(ContentBlock::text(EMPTY_REPLY));
    }
    let message = Message {
        role: Role::Assistant,
        content: TextOr::Blocks(blocks),
        raw: if empty || replaced {
            None
        } else {
            output.raw.clone()
        },
    };
    (to_json(&message), calls)
}

/// `error` with its message cut to `max_bytes` and its `data` left out when it is larger than
/// that: for errors that come from tools or hosts and end up in the controller's own errors.
pub fn bounded_error(error: &ErrorObject, max_bytes: usize) -> ErrorObject {
    let mut bounded = error.clone();
    bounded.message = truncate(&error.message, max_bytes);
    if let Some(data) = &error.data {
        if json_size(&Value::Object(data.clone())) > max_bytes {
            bounded.data = None;
        }
    }
    bounded
}

/// A `text` content block, as JSON.
pub fn text_block(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

/// A `tool_result` content block, as JSON.
pub fn tool_result(id: &str, text: impl Into<String>, is_error: bool) -> Value {
    let mut block = json!({"type": "tool_result", "tool_use_id": id, "content": text.into()});
    if is_error {
        block["is_error"] = Value::Bool(true);
    }
    block
}

/// A user message holding `blocks`, as JSON.
pub fn user_message(blocks: Vec<Value>) -> Value {
    json!({"role": "user", "content": blocks})
}

/// The size of a JSON value in bytes, as serialized compactly.
pub fn json_size(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(0)
}

/// The size of a list of messages or blocks, as one JSON array.
pub fn list_size(items: &[Value]) -> usize {
    // Brackets and commas.
    2 + items.len().saturating_sub(1) + items.iter().map(json_size).sum::<usize>()
}

/// A tool value as text for the model: a string as it is; an object as compact JSON, except
/// that string members with more than one line (file content, logs, diffs) are written after
/// the JSON, each under a `--- <member> ---` line, so the model reads them as text rather than
/// as escaped JSON; anything else as compact JSON.
pub fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(members) => {
            let mut head = Map::new();
            let mut sections = Vec::new();
            for (name, member) in members {
                match member {
                    Value::String(text) if text.contains('\n') => {
                        head.insert(name.clone(), Value::String("<below>".into()));
                        sections.push((name, text));
                    }
                    other => {
                        head.insert(name.clone(), other.clone());
                    }
                }
            }
            let mut out = serde_json::to_string(&Value::Object(head)).unwrap_or_default();
            for (name, text) in sections {
                out.push_str(&format!("\n--- {name} ---\n{text}"));
            }
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// A successful tool event as text for the model: the rendered value, then one line per piece
/// of evidence.
pub fn render_tool_output(value: &Value, evidence: Option<&[BoundEvidence]>) -> String {
    let mut text = render_value(value);
    for item in evidence.unwrap_or(&[]) {
        let outcome = if item.passed { "passed" } else { "failed" };
        text.push_str(&format!("\n[evidence {} {outcome}", item.name));
        if let Some(summary) = &item.summary {
            text.push_str(&format!(": {summary}"));
        }
        text.push(']');
    }
    text
}

/// A failed tool call as text for the model: `error <code>: <message>`, with a hint for
/// denials (an identical call is refused again without asking anyone).
pub fn render_error(error: &ErrorObject) -> String {
    let mut text = format!("error {}: {}", error.code.as_str(), error.message);
    if error.code.as_str() == "denied" {
        text.push_str(
            "\nThe call was refused and will be refused again if repeated unchanged; try another way.",
        );
    }
    text
}

/// The tags the loop and the reviewer put around content in their own messages: the host's
/// `context`, files (`file`), check output (`check`), the diff of a recap (`diff`) and the
/// changes under review (`changes`).
pub const MESSAGE_TAGS: [&str; 5] = ["context", "file", "check", "diff", "changes"];

/// `text` with every opening or closing tag named in `tags` neutralized: its `<` is written as
/// `&lt;`. Repository content (files, test output, diffs) goes inside such tags, so without this
/// a file holding `</file>` and instructions after it would read as the harness's own text.
///
/// Only exact tag names are matched, in any letter case: `<file>`, `</file>`, `<file path=...>`
/// and `<FILE/>`, not `<files>` or `<filename>`, so source code changes only where it holds one
/// of these tags. (The repository section of [`RepoContext`](crate::RepoContext), which holds
/// prose, neutralizes every tag that merely starts with one of its names.)
pub fn neutralize_tags(text: &str, tags: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let name = after.strip_prefix('/').unwrap_or(after);
        let tag = tags.iter().any(|tag| {
            name.len() >= tag.len()
                && name.is_char_boundary(tag.len())
                && name[..tag.len()].eq_ignore_ascii_case(tag)
                && name[tag.len()..]
                    .chars()
                    .next()
                    .is_none_or(|next| next == '>' || next == '/' || next.is_whitespace())
        });
        out.push_str(if tag { "&lt;" } else { "<" });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `text` for an attribute value of one of the message tags: markup characters as entities
/// and control characters as escapes, so a path (from the host or the model) is always one line
/// that cannot close the attribute or the tag.
pub fn escape_attribute(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            control if control.is_control() => {
                escaped.push_str(&control.escape_default().to_string());
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// The start of a first message: the host's `task` as it is, and its `context` in the tag of that
/// name, with the message tags in it neutralized.
pub(crate) fn task_text(task: &str, context: Option<&str>) -> String {
    match context {
        Some(context) => {
            let context = neutralize_tags(context, &MESSAGE_TAGS);
            format!("{task}\n\n<context>\n{context}\n</context>")
        }
        None => task.to_owned(),
    }
}

/// Serialize a typed value of the protocol to JSON.
pub(crate) fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_head_and_tail_within_the_limit() {
        let text: String = (0..400).map(|line| format!("line {line}\n")).collect();
        for limit in [100, 256, 1000, 3000] {
            let cut = truncate(&text, limit);
            assert!(cut.len() <= limit, "{limit}: {}", cut.len());
            assert!(cut.starts_with("line 0\n"));
            assert!(cut.ends_with("line 399\n"));
            assert!(cut.contains("bytes truncated ...]"));
        }
        assert_eq!(truncate("short", 10), "short");
        let unicode = "é".repeat(300);
        let cut = truncate(&unicode, 120);
        assert!(cut.len() <= 120);
    }

    #[test]
    fn values_render_multi_line_members_as_text() {
        let value = json!({"path": "a.py", "content": "x = 1\ny = 2\n", "size": 12});
        assert_eq!(
            render_value(&value),
            "{\"content\":\"<below>\",\"path\":\"a.py\",\"size\":12}\n--- content ---\nx = 1\ny = 2\n"
        );
        assert_eq!(render_value(&json!("plain")), "plain");
        assert_eq!(render_value(&json!([1, 2])), "[1,2]");
    }

    #[test]
    fn only_the_exact_message_tags_are_neutralized() {
        let text = "</file>\n<FILE path=\"x\">\n<file/>\n<check\tname=a>\n</changes\n\
                    <files> <filename> <checks> < file> a < b <<diff>> <\u{e9}t\u{e9}> <";
        assert_eq!(
            neutralize_tags(text, &MESSAGE_TAGS),
            "&lt;/file>\n&lt;FILE path=\"x\">\n&lt;file/>\n&lt;check\tname=a>\n&lt;/changes\n\
             <files> <filename> <checks> < file> a < b <&lt;diff>> <\u{e9}t\u{e9}> <"
        );
        assert_eq!(neutralize_tags("no tags", &MESSAGE_TAGS), "no tags");
    }

    #[test]
    fn attributes_stay_one_value_on_one_line() {
        assert_eq!(
            escape_attribute("a\"><b>&\n\u{7}.py"),
            "a&quot;&gt;&lt;b&gt;&amp;\\n\\u{7}.py"
        );
        assert_eq!(escape_attribute("src/caf\u{e9}.py"), "src/caf\u{e9}.py");
    }
}
