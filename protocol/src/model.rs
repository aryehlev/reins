//! The canonical chat shapes (`schema/model.schema.json`, specification section 7.7).
//!
//! The protocol does not interpret the arguments, the value or the deltas of a model call. Model
//! adapters that front a chat-completion API use these shapes all the same, so that a controller
//! can change provider without changing code: the `args` of a `model` action are a
//! [`ChatRequest`], the `value` of the reply is a [`ChatOutput`], and each stream item carries a
//! [`ChatDelta`].

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::common::{string_enum, JsonSchema, ModelUsage};
use crate::ident::Name;
use crate::serde_util::{int, opt_float, opt_int, string_constant};

string_constant! {
    /// The `type` of a text block: `"text"`.
    TextType = "text"
}

/// A block of text. The only block a tool result can hold.
///
/// On the wire it is `{"type":"text","text":...}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextBlock {
    /// The text.
    pub text: String,
}

impl TextBlock {
    /// A block that holds `text`.
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

impl Serialize for TextBlock {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut block = serializer.serialize_struct("TextBlock", 2)?;
        block.serialize_field("type", TextType::VALUE)?;
        block.serialize_field("text", &self.text)?;
        block.end()
    }
}

impl<'de> Deserialize<'de> for TextBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(rename = "type")]
            _block_type: TextType,
            text: String,
        }

        Wire::deserialize(deserializer).map(|wire| TextBlock { text: wire.text })
    }
}

/// Content that is either one string or a list of blocks.
///
/// [`Content`] and [`ToolResultContent`] are the two uses.
#[derive(Clone, Debug, PartialEq)]
pub enum TextOr<B> {
    /// A string.
    Text(String),
    /// A list of blocks.
    Blocks(Vec<B>),
}

impl<B> TextOr<B> {
    /// The string, when the content is one.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            TextOr::Text(text) => Some(text),
            TextOr::Blocks(_) => None,
        }
    }

    /// The blocks, when the content is a list.
    pub fn as_blocks(&self) -> Option<&[B]> {
        match self {
            TextOr::Text(_) => None,
            TextOr::Blocks(blocks) => Some(blocks),
        }
    }
}

impl<B> From<String> for TextOr<B> {
    fn from(text: String) -> Self {
        TextOr::Text(text)
    }
}

impl<B> From<&str> for TextOr<B> {
    fn from(text: &str) -> Self {
        TextOr::Text(text.to_owned())
    }
}

impl<B> From<Vec<B>> for TextOr<B> {
    fn from(blocks: Vec<B>) -> Self {
        TextOr::Blocks(blocks)
    }
}

impl<B: Serialize> Serialize for TextOr<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            TextOr::Text(text) => serializer.serialize_str(text),
            TextOr::Blocks(blocks) => blocks.serialize(serializer),
        }
    }
}

impl<'de, B: Deserialize<'de>> Deserialize<'de> for TextOr<B> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextOrVisitor<B>(PhantomData<B>);

        impl<'de, B: Deserialize<'de>> Visitor<'de> for TextOrVisitor<B> {
            type Value = TextOr<B>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or an array of content blocks")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<TextOr<B>, E> {
                Ok(TextOr::Text(text.to_owned()))
            }

            fn visit_string<E: de::Error>(self, text: String) -> Result<TextOr<B>, E> {
                Ok(TextOr::Text(text))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<TextOr<B>, A::Error> {
                let mut blocks = Vec::new();
                while let Some(block) = sequence.next_element()? {
                    blocks.push(block);
                }
                Ok(TextOr::Blocks(blocks))
            }
        }

        deserializer.deserialize_any(TextOrVisitor(PhantomData))
    }
}

/// Content of a tool result: a string or text blocks.
pub type ToolResultContent = TextOr<TextBlock>;

/// Content of a message: a string or content blocks.
pub type Content = TextOr<ContentBlock>;

/// One block of message content.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentBlock {
    /// Text.
    Text {
        /// The text.
        text: String,
    },
    /// A tool call the assistant made in an earlier turn.
    ToolUse {
        /// Identifier of the call, chosen by the model provider.
        id: String,
        /// Name of the tool.
        name: Name,
        /// Arguments of the call.
        input: Map<String, Value>,
    },
    /// The result of a tool call, given back to the model.
    ToolResult {
        /// The `id` of the tool call this is the result of.
        tool_use_id: String,
        /// What the tool returned.
        content: ToolResultContent,
        /// True when the call failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
}

impl ContentBlock {
    /// A text block.
    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock::Text { text: text.into() }
    }
}

string_enum! {
    /// Who a message is from.
    Role, kind = "message role" {
        /// The user, which for a controller means the harness.
        User = "user",
        /// The model.
        Assistant = "assistant",
    }
}

/// One message of a conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    /// Who the message is from.
    pub role: Role,
    /// What it says.
    pub content: Content,
    /// Provider-specific content of this message, keyed by provider name. An adapter for that
    /// provider sends it instead of `content`; other adapters ignore it. A controller that
    /// continues a conversation copies [`ChatOutput::raw`] here, so that content the canonical
    /// blocks cannot express (signed reasoning, for example) reaches the provider unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Map<String, Value>>,
}

impl Message {
    /// A user message that holds one string.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: TextOr::Text(text.into()),
            raw: None,
        }
    }

    /// An assistant message that holds one string.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: TextOr::Text(text.into()),
            raw: None,
        }
    }

    /// The same message with provider-specific content (see [`Message::raw`]).
    #[must_use]
    pub fn with_raw(mut self, raw: Map<String, Value>) -> Self {
        self.raw = Some(raw);
        self
    }
}

/// A tool the model may call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatTool {
    /// Name of the tool.
    pub name: Name,
    /// What the tool does, for the model.
    pub description: String,
    /// Schema of the arguments.
    pub input_schema: JsonSchema,
}

/// A tool call the model asks for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// Identifier of the call, chosen by the model provider.
    pub id: String,
    /// Name of the tool, as the model wrote it. It is not checked: a model can invent one.
    pub name: String,
    /// Arguments of the call.
    pub args: Map<String, Value>,
}

/// Canonical `args` of a `model` action.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRequest {
    /// System prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The conversation, oldest message first. At least one.
    pub messages: Vec<Message>,
    /// Tools the model may call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ChatTool>>,
    /// Upper bound on output tokens.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<u64>,
    /// Sampling temperature.
    #[serde(
        default,
        serialize_with = "opt_float",
        skip_serializing_if = "Option::is_none"
    )]
    pub temperature: Option<f64>,
    /// Sequences that end the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    /// Provider-specific options, keyed by provider name. Each value is an object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

impl ChatRequest {
    /// A request that holds the given messages and nothing else.
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }
}

string_enum! {
    /// Why the model stopped.
    StopReason, kind = "stop reason" {
        /// The model finished its answer.
        End = "end",
        /// The model asks for tool calls.
        ToolCalls = "tool_calls",
        /// The output reached `max_tokens`.
        MaxTokens = "max_tokens",
        /// The output reached one of the `stop` sequences.
        StopSequence = "stop_sequence",
        /// The model declined to answer.
        Refusal = "refusal",
    }
}

/// Canonical `value` of a model reply: the complete output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatOutput {
    /// The text the model wrote. Empty when it wrote none.
    pub text: String,
    /// The tool calls the model asks for. Empty when it asks for none.
    pub tool_calls: Vec<ToolCall>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// What the call consumed.
    pub usage: ModelUsage,
    /// The provider's own response, for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Map<String, Value>>,
}

/// Increment of one tool call in a stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallDelta {
    /// Position of the call among the tool calls of the output.
    #[serde(deserialize_with = "int")]
    pub index: u64,
    /// Identifier of the call, in the first increment of the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Name of the tool, in the first increment of the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The next piece of the JSON text of the arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_delta: Option<String>,
}

/// Canonical `delta` of a model stream item. At least one member is present.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatDelta {
    /// The next piece of text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The next piece of a tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<ToolCallDelta>,
    /// Usage so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ModelUsage>,
}

impl ChatDelta {
    /// A delta that carries a piece of text.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn content_is_a_string_or_blocks() {
        let request = json!({
            "system": "You write Python.",
            "messages": [
                {"role": "user", "content": "Write parity."},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Running the tests."},
                    {"type": "tool_use", "id": "tu_1", "name": "run_tests", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [{"type": "text", "text": "ok"}]},
                    {"type": "tool_result", "tool_use_id": "tu_2", "content": "failed", "is_error": true}
                ]}
            ],
            "temperature": 0,
            "max_tokens": 1024
        });
        let typed: ChatRequest = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(typed.messages[0].content.as_text(), Some("Write parity."));
        assert_eq!(typed.messages[1].content.as_blocks().unwrap().len(), 2);
        assert_eq!(serde_json::to_value(&typed).unwrap(), request);
    }

    #[test]
    fn blocks_are_closed() {
        for bad in [
            json!({"type": "text", "text": "a", "extra": 1}),
            json!({"type": "image", "url": "u"}),
            json!({"text": "a"}),
            json!({"type": "tool_use", "id": "t", "name": "bad name", "input": {}}),
            json!({"type": "tool_result", "tool_use_id": "t", "content": [{"type": "tool_use", "id": "t", "name": "n", "input": {}}]}),
            json!({"type": "tool_result", "tool_use_id": "t", "content": 3}),
        ] {
            assert!(
                serde_json::from_value::<ContentBlock>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        assert!(serde_json::from_value::<TextBlock>(
            json!({"type": "text", "text": "a", "extra": 1})
        )
        .is_err());
        assert!(serde_json::from_value::<TextBlock>(json!({"type": "note", "text": "a"})).is_err());
        assert_eq!(
            serde_json::to_value(TextBlock::new("a")).unwrap(),
            json!({"type": "text", "text": "a"})
        );
        assert_eq!(
            serde_json::to_value(ContentBlock::text("a")).unwrap(),
            json!({"type": "text", "text": "a"})
        );
    }

    #[test]
    fn messages_carry_provider_content() {
        let message: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "workspace.read", "input": {"path": "a.py"}}],
            // `raw` is the provider's own content, with the provider's tool names.
            "raw": {"anthropic": {"content": [
                {"type": "thinking", "thinking": "", "signature": "c2ln"},
                {"type": "tool_use", "id": "toolu_1", "name": "workspace_read", "input": {"path": "a.py"}}
            ]}}
        }))
        .unwrap();
        let raw = message.raw.as_ref().unwrap();
        assert_eq!(raw["anthropic"]["content"][0]["signature"], "c2ln");
        let written = serde_json::to_value(&message).unwrap();
        assert_eq!(written["raw"]["anthropic"]["content"][1]["id"], "toolu_1");
        assert_eq!(
            written["raw"]["anthropic"]["content"][1]["name"],
            "workspace_read"
        );
        assert_eq!(serde_json::from_value::<Message>(written).unwrap(), message);

        let plain = Message::assistant("done");
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"role": "assistant", "content": "done"})
        );
        let mut members = Map::new();
        members.insert("local".into(), json!({"id": "r1"}));
        assert_eq!(
            serde_json::to_value(Message::user("hi").with_raw(members)).unwrap(),
            json!({"role": "user", "content": "hi", "raw": {"local": {"id": "r1"}}})
        );
        assert!(serde_json::from_value::<Message>(
            json!({"role": "user", "content": "hi", "extra": 1})
        )
        .is_err());
    }

    #[test]
    fn constructors() {
        let request = ChatRequest::new(vec![Message::user("hi"), Message::assistant("hello")]);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"}]})
        );
        assert_eq!(
            serde_json::to_value(ChatDelta::text("Hi")).unwrap(),
            json!({"text": "Hi"})
        );
        let content: Content = "plain".into();
        assert_eq!(content, TextOr::Text("plain".to_owned()));
    }
}
