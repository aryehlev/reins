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

use crate::common::{string_enum, ChatFeature, ChatFeatureSet, JsonSchema, ModelUsage};
use crate::error::{ErrorCode, ErrorObject};
use crate::ident::{ArtifactId, Name, RunId};
use crate::serde_util::{int, opt_float, opt_int, present, string_constant};

string_constant! {
    /// The `type` of a text block: `"text"`.
    TextType = "text"
}

/// A block of text: a block of a message, and (with image blocks, revision 1.4) of the content of
/// a tool result.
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

/// Content of a tool result: a string, or text blocks and (revision 1.4) image blocks.
pub type ToolResultContent = TextOr<ToolResultPart>;

/// One block of the content of a tool result: text, or (revision 1.4) an image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolResultPart {
    /// Text.
    Text {
        /// The text.
        text: String,
    },
    /// An image. Chat feature `image`. Revision 1.4.
    Image {
        /// A `base64` source with an image media type, or an `artifact` source.
        source: MediaSource,
    },
}

impl ToolResultPart {
    /// A text block.
    pub fn text(text: impl Into<String>) -> Self {
        ToolResultPart::Text { text: text.into() }
    }

    /// The text of a text block; `None` for an image.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            ToolResultPart::Text { text } => Some(text),
            ToolResultPart::Image { .. } => None,
        }
    }
}

impl From<TextBlock> for ToolResultPart {
    fn from(block: TextBlock) -> Self {
        ToolResultPart::Text { text: block.text }
    }
}

impl From<ImageBlock> for ToolResultPart {
    fn from(block: ImageBlock) -> Self {
        ToolResultPart::Image {
            source: block.source,
        }
    }
}

string_constant! {
    /// The `type` of an image block: `"image"`.
    ImageType = "image"
}

string_constant! {
    /// The `type` of a document block: `"document"`.
    DocumentType = "document"
}

string_constant! {
    /// The `media_type` of a `text` media source: `"text/plain"`.
    TextPlain = "text/plain"
}

/// The media types an image block accepts in a `base64` source (section 7.7).
pub const IMAGE_MEDIA_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The media types a document block accepts in a `base64` source (section 7.7).
pub const DOCUMENT_MEDIA_TYPES: [&str; 2] = ["application/pdf", "text/plain"];

/// Where the bytes of an image or a document block come from (section 7.7). Revision 1.4.
///
/// The runtime replaces every `artifact` source with a `base64` source before the call, so a
/// provider only ever sees `base64` and `text` sources.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaSource {
    /// The bytes themselves.
    Base64 {
        /// Media type of the bytes. The block restricts it.
        media_type: String,
        /// RFC 4648 base64 of the bytes.
        data: String,
    },
    /// An artifact of the run or of a descendant.
    Artifact {
        /// The artifact (wire member `ref`).
        #[serde(rename = "ref")]
        reference: ArtifactId,
        /// The run of the artifact. Absent means the run of the call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<RunId>,
    },
    /// Plain text. For a document block only.
    Text {
        /// Always `text/plain`.
        media_type: TextPlain,
        /// The text.
        data: String,
    },
}

impl MediaSource {
    /// Whether a block that uses `feature` (`image` or `document`) accepts this source as it is
    /// written: an `artifact` source always (its media type is checked when it is resolved), a
    /// `base64` source with one of the block's media types, a `text` source in a document only.
    pub fn accepted_by(&self, feature: ChatFeature) -> bool {
        match (self, feature) {
            (MediaSource::Artifact { .. }, ChatFeature::Image | ChatFeature::Document) => true,
            (MediaSource::Base64 { media_type, .. }, ChatFeature::Image) => {
                IMAGE_MEDIA_TYPES.contains(&media_type.as_str())
            }
            (MediaSource::Base64 { media_type, .. }, ChatFeature::Document) => {
                DOCUMENT_MEDIA_TYPES.contains(&media_type.as_str())
            }
            (MediaSource::Text { .. }, ChatFeature::Document) => true,
            _ => false,
        }
    }
}

/// An image, in a `user` message or in the content of a `tool_result` block. Chat feature
/// `image`. Revision 1.4.
///
/// On the wire it is `{"type":"image","source":...}`. In a message it is
/// [`ContentBlock::Image`], in a tool result [`ToolResultPart::Image`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageBlock {
    /// Always `"image"`.
    #[serde(rename = "type")]
    pub block_type: ImageType,
    /// A `base64` source with an image media type, or an `artifact` source.
    pub source: MediaSource,
}

impl ImageBlock {
    /// An image block with `source`.
    pub fn new(source: MediaSource) -> Self {
        Self {
            block_type: ImageType,
            source,
        }
    }
}

/// A document, in a `user` message. Chat feature `document`. Revision 1.4.
///
/// On the wire it is `{"type":"document","source":...}`. In a message it is
/// [`ContentBlock::Document`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentBlock {
    /// Always `"document"`.
    #[serde(rename = "type")]
    pub block_type: DocumentType,
    /// A `base64` source of a PDF or plain text, a `text` source, or an `artifact` source.
    pub source: MediaSource,
    /// Title of the document, for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl DocumentBlock {
    /// A document block with `source` and no title.
    pub fn new(source: MediaSource) -> Self {
        Self {
            block_type: DocumentType,
            source,
            title: None,
        }
    }
}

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
    /// An image, in a `user` message. Chat feature `image`. Revision 1.4.
    Image {
        /// A `base64` source with an image media type, or an `artifact` source.
        source: MediaSource,
    },
    /// A document, in a `user` message. Chat feature `document`. Revision 1.4.
    Document {
        /// A `base64` source of a PDF or plain text, a `text` source, or an `artifact` source.
        source: MediaSource,
        /// Title of the document, for the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

impl ContentBlock {
    /// A text block.
    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock::Text { text: text.into() }
    }

    /// The chat feature the block uses itself, if any: `image` or `document`. The images in the
    /// content of a `tool_result` are not counted here (see [`ChatRequest::media`]).
    pub fn feature(&self) -> Option<ChatFeature> {
        match self {
            ContentBlock::Image { .. } => Some(ChatFeature::Image),
            ContentBlock::Document { .. } => Some(ChatFeature::Document),
            ContentBlock::Text { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        }
    }
}

impl From<ImageBlock> for ContentBlock {
    fn from(block: ImageBlock) -> Self {
        ContentBlock::Image {
            source: block.source,
        }
    }
}

impl From<DocumentBlock> for ContentBlock {
    fn from(block: DocumentBlock) -> Self {
        ContentBlock::Document {
            source: block.source,
            title: block.title,
        }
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
    /// Ask for one JSON value that satisfies a schema, returned as [`ChatOutput::structured`].
    /// Chat feature `structured`. It cannot be combined with `tools` (the schema checks that,
    /// this type does not). Revision 1.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<StructuredRequest>,
}

/// The answer a chat request with `structured` asks for (section 7.7). Revision 1.4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredRequest {
    /// Name of the answer, for the provider.
    pub name: Name,
    /// What the answer is, for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The schema the answer must satisfy. It must not reference resources outside itself.
    pub schema: JsonSchema,
}

/// An image or document block of a chat request, as [`ChatRequest::media`] finds it.
#[derive(Debug, PartialEq)]
pub struct MediaUse<'a> {
    /// `image` or `document`.
    pub feature: ChatFeature,
    /// The role of the message that holds the block.
    pub role: Role,
    /// JSON Pointer to the block in the request.
    pub path: String,
    /// The block's source.
    pub source: &'a MediaSource,
}

impl ChatRequest {
    /// A request that holds the given messages and nothing else.
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }

    /// The image and document blocks of the request, in order: the messages in order, the
    /// blocks of each in order, and the content of a `tool_result` block where the block is.
    pub fn media(&self) -> Vec<MediaUse<'_>> {
        let mut found = Vec::new();
        for (index, message) in self.messages.iter().enumerate() {
            let Some(blocks) = message.content.as_blocks() else {
                continue;
            };
            for (position, block) in blocks.iter().enumerate() {
                let path = format!("/messages/{index}/content/{position}");
                match block {
                    ContentBlock::Image { source } => found.push(MediaUse {
                        feature: ChatFeature::Image,
                        role: message.role,
                        path,
                        source,
                    }),
                    ContentBlock::Document { source, .. } => found.push(MediaUse {
                        feature: ChatFeature::Document,
                        role: message.role,
                        path,
                        source,
                    }),
                    ContentBlock::ToolResult { content, .. } => {
                        for (part_index, part) in
                            content.as_blocks().into_iter().flatten().enumerate()
                        {
                            if let ToolResultPart::Image { source } = part {
                                found.push(MediaUse {
                                    feature: ChatFeature::Image,
                                    role: message.role,
                                    path: format!("{path}/content/{part_index}"),
                                    source,
                                });
                            }
                        }
                    }
                    ContentBlock::Text { .. } | ContentBlock::ToolUse { .. } => {}
                }
            }
        }
        found
    }

    /// Every source of an image or document block, for replacing `artifact` sources with
    /// `base64` sources before the call (section 7.7). Same order as [`media`](Self::media).
    pub fn media_sources_mut(&mut self) -> Vec<&mut MediaSource> {
        let mut found = Vec::new();
        for message in &mut self.messages {
            let TextOr::Blocks(blocks) = &mut message.content else {
                continue;
            };
            for block in blocks {
                match block {
                    ContentBlock::Image { source } | ContentBlock::Document { source, .. } => {
                        found.push(source);
                    }
                    ContentBlock::ToolResult {
                        content: TextOr::Blocks(parts),
                        ..
                    } => {
                        for part in parts {
                            if let ToolResultPart::Image { source } = part {
                                found.push(source);
                            }
                        }
                    }
                    ContentBlock::Text { .. }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. } => {}
                }
            }
        }
        found
    }

    /// The chat features the request uses (section 7.7).
    pub fn features(&self) -> ChatFeatureSet {
        let mut features: ChatFeatureSet = self.media().iter().map(|media| media.feature).collect();
        if self.structured.is_some() {
            features = features.with(ChatFeature::Structured);
        }
        features
    }

    /// The first use of a feature outside `supported`, with the JSON Pointer to the member or
    /// block that uses it: the blocks in the order of [`media`](Self::media), then `structured`.
    pub fn first_unsupported(&self, supported: ChatFeatureSet) -> Option<(ChatFeature, String)> {
        self.media()
            .into_iter()
            .find(|media| !supported.contains(media.feature))
            .map(|media| (media.feature, media.path))
            .or_else(|| {
                (self.structured.is_some() && !supported.contains(ChatFeature::Structured))
                    .then(|| (ChatFeature::Structured, "/structured".to_owned()))
            })
    }

    /// The check of section 7.7 for a `model` action of the role `role`, whose bindings support
    /// `supported`: `validation_failed` with `data.stage` `input`, `data.path` the first member
    /// or block that uses a feature outside `supported`, `data.reason` `unsupported_feature` and
    /// `data.feature`.
    pub fn check_features(&self, role: &str, supported: ChatFeatureSet) -> Result<(), ErrorObject> {
        match self.first_unsupported(supported) {
            None => Ok(()),
            Some((feature, path)) => Err(unsupported_feature(role, feature, &path)),
        }
    }
}

/// The error of a model call that uses a chat feature its role lacks (section 7.7):
/// `validation_failed` with `data.stage` `input`, `data.path`, `data.reason`
/// `unsupported_feature` and `data.feature`.
pub fn unsupported_feature(role: &str, feature: ChatFeature, path: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("the role {role} has no model with the feature {feature}"),
    )
    .with_data("stage", "input")
    .with_data("path", path)
    .with_data("reason", "unsupported_feature")
    .with_data("feature", feature.as_str())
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
    /// The answer of a request with `structured`: one JSON value that satisfies its schema.
    /// Present exactly when the request had `structured` and the call succeeded. Revision 1.4.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub structured: Option<Value>,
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

    fn media_request() -> ChatRequest {
        serde_json::from_value(json!({
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "What changed?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
                    {"type": "document", "source": {"type": "artifact", "ref": "log_0a1b2c3d4e5f6071"}, "title": "build log"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "screenshot", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                        {"type": "text", "text": "the page"},
                        {"type": "image", "source": {"type": "artifact", "ref": "art_12", "run": "run_7"}}
                    ]}
                ]}
            ],
            "structured": {"name": "answer", "schema": {"type": "object"}}
        }))
        .unwrap()
    }

    #[test]
    fn media_blocks_are_found_with_their_paths() {
        let request = media_request();
        let found: Vec<_> = request
            .media()
            .into_iter()
            .map(|media| (media.feature, media.role, media.path))
            .collect();
        assert_eq!(
            found,
            [
                (
                    ChatFeature::Image,
                    Role::User,
                    "/messages/0/content/1".to_owned()
                ),
                (
                    ChatFeature::Document,
                    Role::User,
                    "/messages/0/content/2".to_owned()
                ),
                (
                    ChatFeature::Image,
                    Role::User,
                    "/messages/2/content/0/content/1".to_owned()
                ),
            ]
        );
        assert_eq!(request.features(), ChatFeatureSet::all());

        // The sources can be replaced in place, in the same order.
        let mut request = request;
        let resolved = MediaSource::Base64 {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        *request.media_sources_mut()[2] = resolved.clone();
        assert_eq!(request.media()[2].source, &resolved);
        assert_eq!(request.media_sources_mut().len(), 3);
    }

    #[test]
    fn unsupported_features_name_the_first_block_then_structured() {
        let request = media_request();
        assert_eq!(request.first_unsupported(ChatFeatureSet::all()), None);
        assert_eq!(
            request.first_unsupported(ChatFeatureSet::empty()),
            Some((ChatFeature::Image, "/messages/0/content/1".to_owned()))
        );
        let images = ChatFeatureSet::empty().with(ChatFeature::Image);
        assert_eq!(
            request.first_unsupported(images),
            Some((ChatFeature::Document, "/messages/0/content/2".to_owned()))
        );
        let media = images.with(ChatFeature::Document);
        assert_eq!(
            request.first_unsupported(media),
            Some((ChatFeature::Structured, "/structured".to_owned()))
        );
        let error = request.check_features("coder", media).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(
            serde_json::to_value(&error.data).unwrap(),
            json!({"stage": "input", "path": "/structured", "reason": "unsupported_feature", "feature": "structured"})
        );
        assert!(error.message.contains("coder"));
        // A request without media or `structured` uses no feature.
        let plain = ChatRequest::new(vec![Message::user("hi")]);
        assert!(plain.features().is_empty());
        assert!(plain
            .check_features("coder", ChatFeatureSet::empty())
            .is_ok());
    }

    #[test]
    fn media_sources_and_blocks_follow_section_7_7() {
        let png = MediaSource::Base64 {
            media_type: "image/png".into(),
            data: "AA==".into(),
        };
        let pdf = MediaSource::Base64 {
            media_type: "application/pdf".into(),
            data: "AA==".into(),
        };
        let text: MediaSource = serde_json::from_value(
            json!({"type": "text", "media_type": "text/plain", "data": "x"}),
        )
        .unwrap();
        let artifact: MediaSource =
            serde_json::from_value(json!({"type": "artifact", "ref": "art_12"})).unwrap();
        assert!(png.accepted_by(ChatFeature::Image) && !png.accepted_by(ChatFeature::Document));
        assert!(pdf.accepted_by(ChatFeature::Document) && !pdf.accepted_by(ChatFeature::Image));
        assert!(text.accepted_by(ChatFeature::Document) && !text.accepted_by(ChatFeature::Image));
        assert!(artifact.accepted_by(ChatFeature::Image));
        assert!(artifact.accepted_by(ChatFeature::Document));
        assert!(!artifact.accepted_by(ChatFeature::Structured));
        // `text` sources are `text/plain` only, and sources are closed.
        for bad in [
            json!({"type": "text", "media_type": "text/markdown", "data": "x"}),
            json!({"type": "artifact", "ref": "art_12", "data": "x"}),
            json!({"type": "url", "url": "u"}),
        ] {
            assert!(
                serde_json::from_value::<MediaSource>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        // A tool result holds text and image parts only.
        let part: ToolResultPart = serde_json::from_value(
            json!({"type": "image", "source": {"type": "artifact", "ref": "art_12"}}),
        )
        .unwrap();
        assert_eq!(part.as_text(), None);
        assert!(serde_json::from_value::<ToolResultPart>(
            json!({"type": "document", "source": {"type": "artifact", "ref": "art_12"}})
        )
        .is_err());
        assert_eq!(
            serde_json::to_value(ContentBlock::from(ImageBlock::new(png))).unwrap(),
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}})
        );
    }

    #[test]
    fn structured_requests_and_outputs() {
        let request: ChatRequest = serde_json::from_value(json!({
            "messages": [{"role": "user", "content": "{}"}],
            "structured": {"name": "rename", "description": "The rename plan.", "schema": {"type": "object"}}
        }))
        .unwrap();
        let structured = request.structured.as_ref().unwrap();
        assert_eq!(structured.name.as_str(), "rename");
        assert_eq!(
            request.features(),
            ChatFeatureSet::empty().with(ChatFeature::Structured)
        );
        let output: ChatOutput = serde_json::from_value(json!({
            "text": "", "tool_calls": [], "stop": "end",
            "usage": {"input_tokens": 9, "output_tokens": 4},
            "structured": {"title": "t"}
        }))
        .unwrap();
        assert_eq!(output.structured, Some(json!({"title": "t"})));
        assert!(serde_json::from_value::<StructuredRequest>(
            json!({"name": "rename", "schema": {}, "strict": true})
        )
        .is_err());
    }
}
