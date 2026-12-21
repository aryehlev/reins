//! The line codec: JSON Lines framing, message classes, and what to do with bad input
//! (specification sections 2.1, 2.2 and 2.7).
//!
//! Receiving has three stages, and each has a function here.
//!
//! 1. [`LineBuffer`] splits a byte stream into lines, on the byte 0x0A only.
//! 2. [`parse_line`] checks that a line is well-formed: UTF-8 without a byte order mark, one
//!    JSON object, no raw line break, no duplicate member names, at most 16 MiB.
//! 3. [`classify`] decides what the object is for a given [`Receiver`] (request, reply, stream
//!    item or notification), reads its `id`, and checks `v` and `op`.
//!
//! [`decode`] runs stages 2 and 3 on one line. What comes out is a [`Frame`], which is then
//! validated against its schema and turned into a typed message with [`Frame::decode`].
//!
//! A JSON text nests at most [`MAX_NESTING_DEPTH`] (128) levels of arrays and objects, the
//! object of the message itself included (section 12, rule 8). A deeper line is a JSON text and
//! not malformed either: [`parse_line`] refuses it, and [`decode`] reads it with `null` in place
//! of each value nested too deeply, so that it fails step 7 like a line with an unpaired escape.
//!
//! A line whose strings hold an unpaired surrogate escape such as `"\ud83d"` is a JSON text, so
//! it is not malformed, but it holds no valid string (section 2.6). [`parse_line`] cannot build
//! an object from it and reports it as not a JSON text; [`decode`] reads it anyway, with U+FFFD in
//! place of each unpaired escape, so that the message can be answered: its [`Frame`] carries the
//! defect, and [`Frame::validate`] reports it at step 7 as `invalid_message` with `data.path`.
//!
//! When a stage fails the result is a [`Rejection`]: the structured error together with what
//! the specification says to do about it, which depends on the class of the message. A request
//! is answered with an error reply; a reply fails the request it belongs to; a line that is not
//! well-formed, or has no readable `id`, is a fault of the connection.
//!
//! Sending is [`encode`], or [`write_line`], which also flushes.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::io;

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess,
    Visitor,
};
use serde::Serialize;
use serde_json::{Map, Number, Value};

use crate::envelope::ErrorReply;
use crate::error::ErrorObject;
use crate::host::HostRequest;
use crate::ident::MessageId;
use crate::schema::{self, Definition};

/// The longest line a receiver must accept, including its line feed: 16 MiB.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// How many levels of arrays and objects a JSON text may nest, the outermost object included
/// (section 12, rule 8): `{"a":[[1]]}` nests three levels. A text that nests deeper is refused by
/// [`parse_text`] and [`parse_line`], and fails step 7 of section 2.7 in [`decode`] and
/// [`parse_body`].
pub const MAX_NESTING_DEPTH: usize = 128;

/// Why a line is not well-formed (section 2.1).
///
/// Such a line cannot be answered, because the receiver cannot tell which request it belonged
/// to. It is a fault of the connection.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LineError {
    /// The line is longer than [`MAX_LINE_BYTES`].
    #[error("the line is {length} bytes long; a line, including its line feed, is at most 16777216 bytes")]
    TooLong {
        /// Length of the line in bytes, including its line feed. When the line was cut off by
        /// a [`LineBuffer`], the number of bytes seen before it gave up.
        length: usize,
    },
    /// The line starts with a UTF-8 byte order mark.
    #[error("the line starts with a byte order mark")]
    ByteOrderMark,
    /// The line is not valid UTF-8.
    #[error("the line is not valid UTF-8: the byte at offset {offset} does not start or continue a sequence")]
    InvalidUtf8 {
        /// Offset of the first byte that is not part of valid UTF-8.
        offset: usize,
    },
    /// The JSON text holds a raw line feed or carriage return.
    #[error("the line holds a raw line feed or carriage return at offset {offset}; a message is one line")]
    LineBreak {
        /// Offset of the line feed or carriage return.
        offset: usize,
    },
    /// The line is not a JSON text, or is one that nests deeper than [`MAX_NESTING_DEPTH`]
    /// levels.
    #[error("the line is not a JSON text: {message}")]
    NotJson {
        /// What the JSON parser reported.
        message: String,
    },
    /// The line is a JSON text, but not an object.
    #[error("the line holds a JSON {found}; a message is a JSON object")]
    NotAnObject {
        /// The JSON type that was found: `null`, `boolean`, `number`, `string` or `array`.
        found: &'static str,
    },
    /// An object, at any depth, has two members of the same name.
    #[error("an object has two members named {name:?}")]
    DuplicateMember {
        /// The name that occurs twice.
        name: String,
    },
    /// The line is empty or holds only JSON whitespace. [`parse_line`] does not report it (it
    /// returns `Ok(None)`, because a receiver should ignore such a line); the functions that
    /// must produce a message do.
    #[error("the line is empty; a message is a JSON object")]
    Blank,
}

impl LineError {
    /// The error as the protocol names it: `invalid_message`.
    pub fn to_error(&self) -> ErrorObject {
        ErrorObject::invalid_message(self.to_string(), None)
    }
}

/// Builds a [`Value`] and refuses an object with two members of the same name.
///
/// The name is handed out through `duplicate`, because an error raised inside a visitor reaches
/// the caller only as text. An array or object nested deeper than [`MAX_NESTING_DEPTH`] levels is
/// read without being built (serde_json skips a value without recursion) and becomes `null`, and
/// `deep` is set: the recursion never goes deeper than that.
struct NoDuplicates<'a> {
    duplicate: &'a RefCell<Option<String>>,
    deep: &'a Cell<bool>,
    /// How many arrays and objects enclose the value.
    enclosing: usize,
}

impl<'a> NoDuplicates<'a> {
    /// The reader of a value in an array or object that `self` reads.
    fn inner(&self) -> NoDuplicates<'a> {
        NoDuplicates {
            duplicate: self.duplicate,
            deep: self.deep,
            enclosing: self.enclosing + 1,
        }
    }

    /// Whether an array or object read here nests too deeply.
    fn too_deep(&self) -> bool {
        self.enclosing >= MAX_NESTING_DEPTH
    }
}

impl<'de> DeserializeSeed<'de> for NoDuplicates<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NoDuplicates<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("a JSON number is finite"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Value, A::Error> {
        if self.too_deep() {
            self.deep.set(true);
            while sequence.next_element::<IgnoredAny>()?.is_some() {}
            return Ok(Value::Null);
        }
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element_seed(self.inner())? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        if self.too_deep() {
            self.deep.set(true);
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(Value::Null);
        }
        let mut object = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if object.contains_key(&name) {
                let error = de::Error::custom(format_args!("duplicate member {name:?}"));
                *self.duplicate.borrow_mut() = Some(name);
                return Err(error);
            }
            let value = map.next_value_seed(self.inner())?;
            object.insert(name, value);
        }
        Ok(Value::Object(object))
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_json_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Read a JSON text that holds one object. The text may span several lines.
///
/// This is the reading rule for documents, such as a run configuration in a file. An object
/// with two members of the same name is refused, and so is a text that starts with a byte order
/// mark. For a line that arrived on a pipe use [`parse_line`], which applies the framing rules
/// too.
pub fn parse_text(text: &str) -> Result<Map<String, Value>, LineError> {
    if text.starts_with('\u{feff}') {
        return Err(LineError::ByteOrderMark);
    }
    if text.bytes().all(is_json_whitespace) {
        return Err(LineError::Blank);
    }
    match read_object(text)? {
        (object, false) => Ok(object),
        (_, true) => Err(LineError::NotJson {
            message: too_deep(text).message,
        }),
    }
}

/// Read a JSON text that holds one object, with `null` in place of every array or object nested
/// deeper than [`MAX_NESTING_DEPTH`] levels, and whether there was one.
fn read_object(text: &str) -> Result<(Map<String, Value>, bool), LineError> {
    let duplicate = RefCell::new(None);
    let deep = Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    // `NoDuplicates` bounds the depth itself, one level beyond serde_json's own limit.
    deserializer.disable_recursion_limit();
    let parsed = NoDuplicates {
        duplicate: &duplicate,
        deep: &deep,
        enclosing: 0,
    }
    .deserialize(&mut deserializer)
    .and_then(|value| deserializer.end().map(|()| value));
    match parsed {
        Ok(Value::Object(object)) => Ok((object, deep.get())),
        Ok(other) => Err(LineError::NotAnObject {
            found: json_type(&other),
        }),
        Err(error) => Err(match duplicate.into_inner() {
            Some(name) => LineError::DuplicateMember { name },
            None => LineError::NotJson {
                message: error.to_string(),
            },
        }),
    }
}

/// Step 1 of section 2.7: check that a line is well-formed and read the object it holds.
///
/// `line` is one line of the stream, with or without its terminator: a final line feed is
/// removed, and so is a carriage return directly before it, which a receiver must tolerate.
/// `Ok(None)` is a line that is empty or holds only JSON whitespace; a receiver ignores it.
///
/// A line is refused when it is longer than [`MAX_LINE_BYTES`], starts with a byte order mark,
/// is not UTF-8, holds a raw line feed or carriage return, is not a JSON text, is not a JSON
/// object, or holds an object with two members of the same name.
///
/// A string with an unpaired surrogate escape cannot be read into an object either, and neither
/// can a text that nests deeper than [`MAX_NESTING_DEPTH`] levels: both are reported as
/// [`LineError::NotJson`] here. Such a line is not malformed (section 2.6, section 12 rule 8): a
/// receiver of messages uses [`decode`], which answers it at step 7 instead.
pub fn parse_line(line: &[u8]) -> Result<Option<Map<String, Value>>, LineError> {
    let (content, length) = match line.strip_suffix(b"\n") {
        Some(content) => (content, line.len()),
        None => (line, line.len() + 1),
    };
    if length > MAX_LINE_BYTES {
        return Err(LineError::TooLong { length });
    }
    let content = content.strip_suffix(b"\r").unwrap_or(content);
    if content.starts_with(b"\xef\xbb\xbf") {
        return Err(LineError::ByteOrderMark);
    }
    let text = std::str::from_utf8(content).map_err(|error| LineError::InvalidUtf8 {
        offset: error.valid_up_to(),
    })?;
    if content.iter().copied().all(is_json_whitespace) {
        return Ok(None);
    }
    if let Some(offset) = content
        .iter()
        .position(|byte| matches!(byte, b'\n' | b'\r'))
    {
        return Err(LineError::LineBreak { offset });
    }
    parse_text(text).map(Some)
}

/// The four classes of message (section 2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageClass {
    /// Has `op` and `id`. Answered by exactly one reply.
    Request,
    /// Has `id` and no `op`, and exactly one payload form. Never answered.
    Reply,
    /// Has `id` and `delta`, and no `op`: partial output of an `invoke`. Never answered.
    StreamItem,
    /// `event`, `end` or `cancel`, sent by the runtime. Never answered.
    Notification,
}

/// Who reads a line. The same object is classified differently by different receivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Receiver {
    /// The runtime, reading what a host sent: host operations, and the replies of a host that
    /// serves a controller or adapters itself.
    RuntimeFromHost,
    /// The runtime, reading what a worker sent: replies, stream items, and (revision 1.4) the
    /// requests `artifact` and `put_artifact` of the worker capability `artifacts`.
    RuntimeFromWorker,
    /// A worker, reading what the runtime sent: `hello`, `decide`, `invoke`, and the
    /// notification `cancel`.
    Worker,
    /// A worker that negotiated the worker capability `artifacts` (revision 1.4), reading what
    /// the runtime sent: what [`Worker`](Receiver::Worker) reads, and the replies to its own
    /// requests `artifact` and `put_artifact` (section 2.2).
    WorkerWithArtifacts,
    /// A host, reading what the runtime sent: replies to its requests, the notifications
    /// `event`, `end` and `cancel`, and `decide` and `invoke` when it serves a controller or
    /// adapters.
    Host,
}

impl Receiver {
    /// Whether the receiver is the runtime.
    pub const fn is_runtime(self) -> bool {
        matches!(
            self,
            Receiver::RuntimeFromHost | Receiver::RuntimeFromWorker
        )
    }

    /// The `op`s of the requests this receiver knows.
    pub fn request_ops(self) -> &'static [&'static str] {
        match self {
            Receiver::RuntimeFromHost => HostRequest::OPS,
            Receiver::RuntimeFromWorker => &["artifact", "put_artifact"],
            Receiver::Worker | Receiver::WorkerWithArtifacts => &["hello", "decide", "invoke"],
            Receiver::Host => &["decide", "invoke"],
        }
    }

    /// The `op`s of the notifications this receiver acts on.
    pub fn notification_ops(self) -> &'static [&'static str] {
        match self {
            Receiver::RuntimeFromHost | Receiver::RuntimeFromWorker => &[],
            Receiver::Worker | Receiver::WorkerWithArtifacts => &["cancel"],
            Receiver::Host => &["event", "end", "cancel"],
        }
    }
}

/// What a receiver does about a message it rejects (section 2.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// The line was not well-formed or had no readable `id` (steps 1 and 2). No reply is
    /// possible. The receiver discards the line and describes the problem on its diagnostic
    /// channel. The runtime also fails every request it has in flight on the connection with
    /// `invalid_message` and closes the connection; a host or worker may close it.
    ConnectionFault,
    /// A request was rejected. The receiver answers it with an error reply to this `id`;
    /// [`Rejection::reply`] builds it.
    Reply(MessageId),
    /// A reply or stream item was rejected. It cannot be answered: the receiver treats the
    /// request with this `id` as failed with the error. For a `decide` reply this fails the
    /// run, for an `invoke` reply it fails the effect.
    FailRequest(MessageId),
    /// A notification was rejected. Notifications are never answered: the receiver discards it
    /// and may log it.
    Discard,
}

/// A message that a receiver does not accept: the error, and what to do about it.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("{error}")]
pub struct Rejection {
    /// What is wrong with the message.
    pub error: ErrorObject,
    /// What the specification tells the receiver to do.
    pub disposition: Disposition,
}

impl Rejection {
    /// A rejection of a line that is not well-formed.
    pub fn connection_fault(error: &LineError) -> Self {
        Self {
            error: error.to_error(),
            disposition: Disposition::ConnectionFault,
        }
    }

    /// The error reply to send, when the rejected message was a request.
    pub fn reply(&self) -> Option<ErrorReply> {
        match &self.disposition {
            Disposition::Reply(id) => Some(ErrorReply::new(id.clone(), self.error.clone())),
            _ => None,
        }
    }

    /// Whether the rejection is a fault of the connection.
    pub fn is_connection_fault(&self) -> bool {
        self.disposition == Disposition::ConnectionFault
    }
}

/// A well-formed message that was classified for its receiver: steps 1 to 4 of section 2.7 are
/// done.
///
/// What remains is step 5 for a reply or stream item (does the `id` belong to a request in
/// flight, which only the caller knows), the capability checks of step 6
/// ([`CapabilitySet`](crate::capability::CapabilitySet)), and the schema of step 7
/// ([`validate`](Frame::validate), [`decode`](Frame::decode)).
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    class: MessageClass,
    receiver: Receiver,
    op: Option<&'static str>,
    id: Option<MessageId>,
    message: Value,
    /// Why the message fails step 7 whatever its schema says: a string with an unpaired
    /// surrogate escape.
    defect: Option<ErrorObject>,
}

impl Frame {
    /// The class of the message.
    pub fn class(&self) -> MessageClass {
        self.class
    }

    /// The receiver the message was classified for.
    pub fn receiver(&self) -> Receiver {
        self.receiver
    }

    /// The operation of a request or notification. A `decide` request that omits `op` has the
    /// operation `decide` here. `None` for a reply or stream item.
    pub fn op(&self) -> Option<&'static str> {
        self.op
    }

    /// The member `id`. `None` only for the notifications `event` and `end`.
    pub fn id(&self) -> Option<&MessageId> {
        self.id.as_ref()
    }

    /// The message: a JSON object.
    ///
    /// When the line held an unpaired surrogate escape, the message holds U+FFFD in its place
    /// and [`defect`](Frame::defect) says so: act on the message only after
    /// [`validate`](Frame::validate) or [`decode`](Frame::decode) accepted it.
    pub fn message(&self) -> &Value {
        &self.message
    }

    /// The `invalid_message` error of a message that cannot be accepted whatever its schema
    /// says, because a string in it holds an unpaired surrogate escape (section 2.6). `data.path`
    /// points at the string, or at the object when the escape is in a member name.
    /// [`validate`](Frame::validate) reports it at step 7.
    pub fn defect(&self) -> Option<&ErrorObject> {
        self.defect.as_ref()
    }

    /// The message: a JSON object.
    pub fn into_message(self) -> Value {
        self.message
    }

    /// Whether the message is a reply with the payload form `error`.
    pub fn is_error_reply(&self) -> bool {
        self.class == MessageClass::Reply && self.message.get("error").is_some()
    }

    /// The schema definition of the message, when the message itself determines it.
    ///
    /// That is the case for requests and notifications (by `op`), for stream items and for
    /// error replies. The definition of any other reply depends on the request it answers, which
    /// only the caller knows: `None`.
    pub fn definition(&self) -> Option<Definition> {
        match (self.class, self.op) {
            (MessageClass::Request, Some(op)) => match (self.receiver, op) {
                (Receiver::RuntimeFromHost, op) => Definition::host_request(op),
                (Receiver::RuntimeFromWorker, "artifact") => {
                    Some(Definition::WORKER_ARTIFACT_REQUEST)
                }
                (Receiver::RuntimeFromWorker, "put_artifact") => {
                    Some(Definition::WORKER_PUT_ARTIFACT_REQUEST)
                }
                (Receiver::Worker | Receiver::WorkerWithArtifacts, "hello") => {
                    Some(Definition::WORKER_HELLO_REQUEST)
                }
                (Receiver::Worker | Receiver::WorkerWithArtifacts | Receiver::Host, "decide") => {
                    Some(Definition::DECIDE_REQUEST)
                }
                (Receiver::Worker | Receiver::WorkerWithArtifacts | Receiver::Host, "invoke") => {
                    Some(Definition::INVOKE_REQUEST)
                }
                _ => None,
            },
            (MessageClass::Notification, Some("cancel")) => Some(Definition::CANCEL_NOTIFICATION),
            (MessageClass::Notification, Some("event")) => Some(Definition::EVENT_NOTIFICATION),
            (MessageClass::Notification, Some("end")) => Some(Definition::END_NOTIFICATION),
            (MessageClass::StreamItem, _) => Some(Definition::INVOKE_DELTA),
            (MessageClass::Reply, _) if self.is_error_reply() => Some(Definition::ERROR_REPLY),
            _ => None,
        }
    }

    /// Reject the message with `error`: the disposition follows from its class.
    ///
    /// Use it for the failures this module cannot detect, such as a capability check of step 6.
    pub fn reject(&self, error: ErrorObject) -> Rejection {
        Rejection {
            error,
            disposition: disposition(self.class, self.id.as_ref()),
        }
    }

    /// Step 7: validate the message against a schema definition. A violation is
    /// `invalid_message` with `data.path`, and so is a [`defect`](Frame::defect).
    pub fn validate(&self, definition: Definition) -> Result<(), Rejection> {
        if let Some(defect) = &self.defect {
            return Err(self.reject(defect.clone()));
        }
        definition
            .validate(&self.message)
            .map_err(|issues| self.reject(schema::invalid_message(&issues)))
    }

    /// Step 7, and the typed message: validate against `definition`, then build `T`, which must
    /// be the type that corresponds to the definition.
    pub fn decode<T: DeserializeOwned>(self, definition: Definition) -> Result<T, Rejection> {
        self.validate(definition)?;
        let disposition = disposition(self.class, self.id.as_ref());
        T::deserialize(self.message).map_err(|error| Rejection {
            error: ErrorObject::invalid_message(error.to_string(), None),
            disposition,
        })
    }
}

fn disposition(class: MessageClass, id: Option<&MessageId>) -> Disposition {
    match (class, id) {
        (MessageClass::Request, Some(id)) => Disposition::Reply(id.clone()),
        (MessageClass::Reply | MessageClass::StreamItem, Some(id)) => {
            Disposition::FailRequest(id.clone())
        }
        (MessageClass::Notification, _) => Disposition::Discard,
        // A request, reply or stream item always has an `id` by the time it is classified.
        (_, None) => Disposition::ConnectionFault,
    }
}

fn known_op(op: &str, known: &[&'static str]) -> Option<&'static str> {
    known.iter().copied().find(|candidate| *candidate == op)
}

/// Steps 2 to 4 of section 2.7 on a parsed object: classify it for `receiver`, read its `id`,
/// and check `v` and `op`.
///
/// The checks, in order:
///
/// * A string `id` that is a valid identifier must be present, unless the object is an `event`
///   or `end` notification. Otherwise the message cannot be answered: a connection fault.
/// * `v` must be 1. Another integer is `unsupported_version`; a missing `v`, or one that is not
///   an integer, is `invalid_message` with `data.path` set to `/v`.
/// * The `op` of a request must be one the receiver knows, otherwise `unsupported_op`. An `op`
///   that is not a string is `invalid_message` with `data.path` set to `/op`.
/// * A worker sends no requests, so for [`Receiver::Worker`] an object without `op` and without
///   `event` is `invalid_message`. A worker that negotiated the worker capability `artifacts`
///   sends `artifact` and `put_artifact` (revision 1.4): for [`Receiver::WorkerWithArtifacts`]
///   such an object is a reply.
pub fn classify(message: Map<String, Value>, receiver: Receiver) -> Result<Frame, Rejection> {
    let op_member = message.get("op");
    let op_text = op_member.and_then(Value::as_str);
    let notification_op = match receiver {
        Receiver::Worker | Receiver::WorkerWithArtifacts | Receiver::Host => {
            op_text.and_then(|op| known_op(op, &["event", "end", "cancel"]))
        }
        Receiver::RuntimeFromHost | Receiver::RuntimeFromWorker => None,
    };
    // An object without `op` that has `event` is a decide request, for a worker and for a host.
    let bare_decide =
        op_member.is_none() && !receiver.is_runtime() && message.contains_key("event");
    let class = if notification_op.is_some() {
        MessageClass::Notification
    } else if op_member.is_some() || bare_decide {
        MessageClass::Request
    } else if receiver.is_runtime() && message.contains_key("delta") {
        MessageClass::StreamItem
    } else {
        MessageClass::Reply
    };

    // Step 2: a string `id` can be read, unless the object is an `event` or `end` notification.
    let id = if matches!(notification_op, Some("event" | "end")) {
        None
    } else {
        match message.get("id") {
            Some(Value::String(id)) => match MessageId::new(id.as_str()) {
                Ok(id) => Some(id),
                Err(error) => {
                    return Err(Rejection {
                        error: ErrorObject::invalid_message(
                            format!("the member `id` is unusable: {error}"),
                            Some("/id"),
                        ),
                        disposition: Disposition::ConnectionFault,
                    });
                }
            },
            Some(_) => {
                return Err(Rejection {
                    error: ErrorObject::invalid_message(
                        "the member `id` is not a string",
                        Some("/id"),
                    ),
                    disposition: Disposition::ConnectionFault,
                });
            }
            None => {
                return Err(Rejection {
                    error: ErrorObject::invalid_message("the member `id` is missing", Some("/id")),
                    disposition: Disposition::ConnectionFault,
                });
            }
        }
    };
    // A worker without `artifacts` sends no requests, so nothing it receives is a reply: section
    // 2.2 has it answer such an object with `invalid_message`, as it would answer a request.
    let stray_reply = class == MessageClass::Reply && receiver == Receiver::Worker;
    let answered_as = if stray_reply {
        MessageClass::Request
    } else {
        class
    };
    let reject = |error: ErrorObject| Rejection {
        error,
        disposition: disposition(answered_as, id.as_ref()),
    };

    // Step 3: `v` is a version the receiver speaks.
    schema::check_version_member(message.get("v")).map_err(&reject)?;

    // Step 4: the `op` is known to the receiver.
    let op = match class {
        MessageClass::Request if bare_decide => Some("decide"),
        MessageClass::Request => match op_text {
            Some(op) => match known_op(op, receiver.request_ops()) {
                Some(op) => Some(op),
                None => return Err(reject(ErrorObject::unsupported_op(op))),
            },
            None => {
                return Err(reject(ErrorObject::invalid_message(
                    "the member `op` is not a string",
                    Some("/op"),
                )));
            }
        },
        MessageClass::Notification => match notification_op {
            Some(op) if receiver.notification_ops().contains(&op) => Some(op),
            Some(op) => return Err(reject(ErrorObject::unsupported_op(op))),
            None => None,
        },
        MessageClass::Reply if stray_reply => {
            return Err(reject(ErrorObject::invalid_message(
                "the message has neither `op` nor `event`; a worker receives requests and notifications only",
                Some("/op"),
            )));
        }
        MessageClass::Reply | MessageClass::StreamItem => None,
    };
    Ok(Frame {
        class,
        receiver,
        op,
        id,
        message: Value::Object(message),
        defect: None,
    })
}

/// Steps 1 to 4 of section 2.7 on one line: [`parse_line`], then [`classify`].
///
/// `Ok(None)` is a line that is empty or holds only JSON whitespace, which a receiver ignores.
///
/// A line that is a JSON object except that a string holds an unpaired surrogate escape is
/// read with U+FFFD in place of each such escape and classified as usual, so that it can be
/// answered. The [`Frame`] carries the defect ([`Frame::defect`]) and fails step 7. When the
/// escape is in the `id` itself, the `id` cannot be read: a fault of the connection (step 2).
/// A line that nests deeper than [`MAX_NESTING_DEPTH`] levels is read the same way, with `null`
/// in place of each value nested too deeply; its defect is `invalid_message` with `data.path`
/// the first such value.
pub fn decode(line: &[u8], receiver: Receiver) -> Result<Option<Frame>, Rejection> {
    match parse_line(line) {
        Ok(Some(message)) => classify(message, receiver).map(Some),
        Ok(None) => Ok(None),
        Err(error @ LineError::NotJson { .. }) => match read_unpaired(line) {
            Some((message, Defect::Unpaired(unpaired))) => {
                if unpaired.pointer == "/id" && !unpaired.in_name {
                    return Err(Rejection {
                        error: ErrorObject::invalid_message(
                            format!(
                                "the member `id` holds the unpaired surrogate escape {}, so it cannot be read",
                                unpaired.escape
                            ),
                            Some("/id"),
                        ),
                        disposition: Disposition::ConnectionFault,
                    });
                }
                let mut frame = classify(message, receiver)?;
                frame.defect = Some(unpaired.error());
                Ok(Some(frame))
            }
            Some((message, Defect::TooDeep(deep))) => {
                let mut frame = classify(message, receiver)?;
                frame.defect = Some(deep);
                Ok(Some(frame))
            }
            None => Err(Rejection::connection_fault(&error)),
        },
        Err(error) => Err(Rejection::connection_fault(&error)),
    }
}

/// Read the body of an HTTP request (section 11.3): one JSON text that holds an object, UTF-8
/// without a byte order mark and without duplicate member names. Unlike a line it may span
/// several lines; [`MAX_LINE_BYTES`] still bounds it, and the
/// caller enforces that before reading it.
///
/// A body whose only fault is an unpaired surrogate escape in a string (section 2.6), or that
/// nests deeper than [`MAX_NESTING_DEPTH`] levels, is read as [`decode`] reads such a line: with
/// U+FFFD in place of each such escape and `null` in place of each value nested too deeply,
/// together with the `invalid_message` error that step 7 reports for it, so that a server
/// answers it as it would on a pipe instead of refusing the body as not JSON.
pub fn parse_body(body: &[u8]) -> Result<(Map<String, Value>, Option<ErrorObject>), LineError> {
    if body.starts_with(b"\xef\xbb\xbf") {
        return Err(LineError::ByteOrderMark);
    }
    let text = std::str::from_utf8(body).map_err(|error| LineError::InvalidUtf8 {
        offset: error.valid_up_to(),
    })?;
    match parse_text(text) {
        Ok(message) => Ok((message, None)),
        Err(error @ LineError::NotJson { .. }) => match read_defective(text) {
            Some((message, defect)) => Ok((message, Some(defect.error()))),
            None => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// Why a JSON text that holds an object cannot be read as it is.
enum Defect {
    /// A string holds an unpaired surrogate escape; the first one.
    Unpaired(Unpaired),
    /// An array or object nests deeper than [`MAX_NESTING_DEPTH`] levels; the error that says
    /// where the first one is.
    TooDeep(ErrorObject),
}

impl Defect {
    fn error(self) -> ErrorObject {
        match self {
            Defect::Unpaired(unpaired) => unpaired.error(),
            Defect::TooDeep(error) => error,
        }
    }
}

/// Read a JSON text that [`parse_text`] refused as not a JSON text, in case its only faults are
/// unpaired surrogate escapes or nesting too deep: the object, with U+FFFD in place of every
/// unpaired escape and `null` in place of every value nested too deeply, and the first defect
/// (an unpaired escape before nesting).
fn read_defective(text: &str) -> Option<(Map<String, Value>, Defect)> {
    let (unpaired, replaced) = match find_unpaired(text) {
        Some((unpaired, offsets)) => {
            let mut replaced = String::with_capacity(text.len());
            let mut copied = 0;
            for offset in offsets {
                replaced.push_str(&text[copied..offset]);
                replaced.push_str("\\ufffd");
                copied = offset + 6;
            }
            replaced.push_str(&text[copied..]);
            (Some(unpaired), Cow::Owned(replaced))
        }
        None => (None, Cow::Borrowed(text)),
    };
    let (message, deep) = read_object(&replaced).ok()?;
    match (unpaired, deep) {
        (Some(unpaired), _) => Some((message, Defect::Unpaired(unpaired))),
        (None, true) => Some((message, Defect::TooDeep(too_deep(&replaced).error))),
        (None, false) => None,
    }
}

/// What is wrong with a JSON text that nests deeper than [`MAX_NESTING_DEPTH`] levels: a
/// description, and the `invalid_message` error with `data.path` the first array or object nested
/// too deeply.
struct TooDeep {
    message: String,
    error: ErrorObject,
}

fn too_deep(text: &str) -> TooDeep {
    let place = deep_pointer(text);
    let message = match &place {
        Some(pointer) => format!(
            "the value at {pointer:?} nests deeper than {MAX_NESTING_DEPTH} levels of arrays and objects (section 12, rule 8)"
        ),
        None => format!(
            "the text nests deeper than {MAX_NESTING_DEPTH} levels of arrays and objects (section 12, rule 8)"
        ),
    };
    let error = ErrorObject::invalid_message(message.clone(), place.as_deref());
    TooDeep { message, error }
}

/// The JSON Pointer of the first array or object of a JSON text that has more than
/// [`MAX_NESTING_DEPTH`] arrays and objects around it, itself included. `None` when there is
/// none, or when the text is not JSON enough to tell.
fn deep_pointer(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut stack: Vec<Container> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' | b'[' if stack.len() == MAX_NESTING_DEPTH => {
                return Some(pointer(&stack, false));
            }
            b'{' => stack.push(Container::Object {
                name: None,
                expects_name: true,
            }),
            b'[' => stack.push(Container::Array { index: 0 }),
            b'}' | b']' => {
                stack.pop()?;
            }
            b',' => match stack.last_mut() {
                Some(Container::Object { expects_name, .. }) => *expects_name = true,
                Some(Container::Array { index }) => *index += 1,
                None => return None,
            },
            b':' => match stack.last_mut() {
                Some(Container::Object { expects_name, .. }) => *expects_name = false,
                _ => return None,
            },
            b'"' => {
                let (end, decoded, _) = read_string(text, at)?;
                if let Some(Container::Object {
                    name,
                    expects_name: true,
                }) = stack.last_mut()
                {
                    *name = Some(decoded);
                }
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// The first unpaired surrogate escape of a JSON text.
#[derive(Debug, PartialEq, Eq)]
struct Unpaired {
    /// JSON Pointer of the string that holds it; of the object, when the string is a member
    /// name.
    pointer: String,
    /// Whether the string is a member name.
    in_name: bool,
    /// The escape as written, such as `\ud83d`.
    escape: String,
}

impl Unpaired {
    fn error(&self) -> ErrorObject {
        let place = if self.pointer.is_empty() {
            "the message".to_owned()
        } else {
            format!("{:?}", self.pointer)
        };
        let what = if self.in_name {
            format!("a member name of the object at {place}")
        } else {
            format!("the string at {place}")
        };
        ErrorObject::invalid_message(
            format!(
                "{what} holds the unpaired surrogate escape {}; a string is a sequence of Unicode scalar values (section 2.6)",
                self.escape
            ),
            Some(&self.pointer),
        )
    }
}

/// Read a line that [`parse_line`] refused as not a JSON text, in case its only faults are
/// unpaired surrogate escapes or nesting too deep ([`read_defective`]).
fn read_unpaired(line: &[u8]) -> Option<(Map<String, Value>, Defect)> {
    let content = line.strip_suffix(b"\n").unwrap_or(line);
    let content = content.strip_suffix(b"\r").unwrap_or(content);
    read_defective(std::str::from_utf8(content).ok()?)
}

/// Where a JSON text is while [`find_unpaired`] scans it.
enum Container {
    /// An object, with the name of its last member and whether a name comes next.
    Object {
        name: Option<String>,
        expects_name: bool,
    },
    /// An array, with the index of its current element.
    Array { index: usize },
}

/// Find the unpaired surrogate escapes in the strings of a JSON text: the first one, and the
/// byte offsets of all of them. `None` when there is none, or when the text is not JSON enough
/// to tell (the parser reports such a text).
fn find_unpaired(text: &str) -> Option<(Unpaired, Vec<usize>)> {
    let bytes = text.as_bytes();
    let mut stack: Vec<Container> = Vec::new();
    let mut first = None;
    let mut offsets = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' => stack.push(Container::Object {
                name: None,
                expects_name: true,
            }),
            b'[' => stack.push(Container::Array { index: 0 }),
            b'}' | b']' => {
                stack.pop()?;
            }
            b',' => match stack.last_mut() {
                Some(Container::Object { expects_name, .. }) => *expects_name = true,
                Some(Container::Array { index }) => *index += 1,
                None => return None,
            },
            b':' => match stack.last_mut() {
                Some(Container::Object { expects_name, .. }) => *expects_name = false,
                _ => return None,
            },
            b'"' => {
                let (end, decoded, unpaired) = read_string(text, at)?;
                let in_name = matches!(
                    stack.last(),
                    Some(Container::Object {
                        expects_name: true,
                        ..
                    })
                );
                if let (None, Some(&offset)) = (&first, unpaired.first()) {
                    first = Some(Unpaired {
                        pointer: pointer(&stack, in_name),
                        in_name,
                        escape: text[offset..offset + 6].to_owned(),
                    });
                }
                offsets.extend(unpaired);
                if in_name {
                    if let Some(Container::Object { name, .. }) = stack.last_mut() {
                        *name = Some(decoded);
                    }
                }
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    first.map(|first| (first, offsets))
}

/// The JSON Pointer of the value the scan is in: of the containing object for a member name.
fn pointer(stack: &[Container], in_name: bool) -> String {
    let mut pointer = String::new();
    let levels = if in_name {
        stack.len().saturating_sub(1)
    } else {
        stack.len()
    };
    for container in &stack[..levels] {
        pointer.push('/');
        match container {
            Container::Object { name, .. } => pointer.push_str(
                &name
                    .as_deref()
                    .unwrap_or_default()
                    .replace('~', "~0")
                    .replace('/', "~1"),
            ),
            Container::Array { index } => pointer.push_str(&index.to_string()),
        }
    }
    pointer
}

/// Read the string that starts with the quotation mark at `start`: the offset after it, its
/// content (U+FFFD for an unpaired escape), and the offsets of its unpaired escapes.
fn read_string(text: &str, start: usize) -> Option<(usize, String, Vec<usize>)> {
    let bytes = text.as_bytes();
    let mut content = String::new();
    let mut unpaired = Vec::new();
    let mut at = start + 1;
    let mut run = at;
    loop {
        match *bytes.get(at)? {
            b'"' => {
                content.push_str(&text[run..at]);
                return Some((at + 1, content, unpaired));
            }
            b'\\' => {
                content.push_str(&text[run..at]);
                let simple = match *bytes.get(at + 1)? {
                    b'"' => Some('"'),
                    b'\\' => Some('\\'),
                    b'/' => Some('/'),
                    b'b' => Some('\u{8}'),
                    b'f' => Some('\u{c}'),
                    b'n' => Some('\n'),
                    b'r' => Some('\r'),
                    b't' => Some('\t'),
                    b'u' => None,
                    _ => return None,
                };
                if let Some(character) = simple {
                    content.push(character);
                    at += 2;
                } else {
                    let unit = hex_unit(bytes.get(at + 2..at + 6)?)?;
                    let low = if bytes.get(at + 6..at + 8) == Some(&b"\\u"[..]) {
                        bytes.get(at + 8..at + 12).and_then(hex_unit)
                    } else {
                        None
                    };
                    match (unit, low) {
                        (0xD800..=0xDBFF, Some(low @ 0xDC00..=0xDFFF)) => {
                            let scalar = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                            content.push(char::from_u32(scalar)?);
                            at += 12;
                        }
                        (0xD800..=0xDFFF, _) => {
                            unpaired.push(at);
                            content.push('\u{fffd}');
                            at += 6;
                        }
                        _ => {
                            content.push(char::from_u32(unit)?);
                            at += 6;
                        }
                    }
                }
                run = at;
            }
            _ => at += 1,
        }
    }
}

/// The value of four hexadecimal digits.
fn hex_unit(digits: &[u8]) -> Option<u32> {
    let digits = std::str::from_utf8(digits).ok()?;
    if digits.len() != 4 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// Splits a byte stream into lines on the byte 0x0A and on nothing else.
///
/// Characters such as U+2028 and U+0085 may appear unescaped inside JSON strings, so a
/// line-splitting routine that also splits on them must not be used. Push whatever was read
/// with [`push`](LineBuffer::push), then take complete lines with
/// [`next_line`](LineBuffer::next_line) until it returns `None`.
///
/// A line that grows beyond [`MAX_LINE_BYTES`] is reported once as [`LineError::TooLong`]; its
/// bytes are dropped up to the next line feed, so memory use stays bounded.
#[derive(Clone, Debug, Default)]
pub struct LineBuffer {
    buffer: Vec<u8>,
    /// Where the data that was not handed out yet begins.
    start: usize,
    /// Up to where the buffer was searched for a line feed.
    scanned: usize,
    /// True while the rest of an oversized line is being dropped.
    discarding: bool,
}

impl LineBuffer {
    /// An empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append bytes that were read from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start >= self.buffer.len() / 2 {
            self.buffer.drain(..self.start);
            self.scanned -= self.start;
            self.start = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// The next complete line, without its line feed and without a carriage return directly
    /// before it. `None` when no complete line is buffered.
    pub fn next_line(&mut self) -> Option<Result<Vec<u8>, LineError>> {
        loop {
            let found = self.buffer[self.scanned..]
                .iter()
                .position(|byte| *byte == b'\n');
            let Some(offset) = found else {
                self.scanned = self.buffer.len();
                let pending = self.buffer.len() - self.start;
                if self.discarding {
                    self.clear();
                } else if pending >= MAX_LINE_BYTES {
                    // No line feed within the limit: whatever follows, the line is too long.
                    self.clear();
                    self.discarding = true;
                    return Some(Err(LineError::TooLong { length: pending }));
                }
                return None;
            };
            let end = self.scanned + offset;
            let line_start = self.start;
            self.start = end + 1;
            self.scanned = self.start;
            if self.discarding {
                // The end of a line that was already reported.
                self.discarding = false;
                continue;
            }
            let length = end + 1 - line_start;
            if length > MAX_LINE_BYTES {
                return Some(Err(LineError::TooLong { length }));
            }
            let line = &self.buffer[line_start..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            return Some(Ok(line.to_vec()));
        }
    }

    /// Number of buffered bytes that do not form a complete line yet.
    pub fn pending(&self) -> usize {
        self.buffer.len() - self.start
    }

    /// What is left when the stream ends: the bytes after the last line feed. A sender
    /// terminates every line, so anything here is a message that was cut off.
    pub fn into_remainder(self) -> Vec<u8> {
        let mut buffer = self.buffer;
        buffer.drain(..self.start);
        buffer
    }

    fn clear(&mut self) {
        self.buffer.clear();
        self.start = 0;
        self.scanned = 0;
    }
}

/// Why a message cannot be written as a line.
#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    /// The value cannot be serialized as JSON.
    #[error("the message cannot be serialized: {0}")]
    Json(#[from] serde_json::Error),
    /// The value does not serialize as a JSON object.
    #[error("the value is not a JSON object; a message is a JSON object")]
    NotAnObject,
    /// The line would be longer than [`MAX_LINE_BYTES`]. Larger content travels as an artifact
    /// reference.
    #[error("the line would be {length} bytes long; a line, including its line feed, is at most 16777216 bytes")]
    TooLong {
        /// Length of the line in bytes, including its line feed.
        length: usize,
    },
}

/// Write a message as one line: the JSON object, compact, followed by one line feed.
///
/// Line feeds, carriage returns and other control characters inside strings are written as
/// escapes, so the JSON text never holds a raw line break.
pub fn encode<T: Serialize + ?Sized>(message: &T) -> Result<String, EncodeError> {
    let mut line = serde_json::to_string(message)?;
    if !line.starts_with('{') {
        return Err(EncodeError::NotAnObject);
    }
    line.push('\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(EncodeError::TooLong { length: line.len() });
    }
    Ok(line)
}

/// Write a message as one line to `writer` and flush, as a sender must after every line.
pub fn write_line<W: io::Write, T: Serialize + ?Sized>(
    writer: &mut W,
    message: &T,
) -> io::Result<()> {
    let line =
        encode(message).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::error::ErrorCode;

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(object) => object,
            other => panic!("not an object: {other}"),
        }
    }

    #[test]
    fn bodies_span_lines_and_report_unpaired_surrogates_as_a_defect() {
        let (body, defect) = parse_body(b"{\n  \"input\": {\"a\": 1}\n}\n").unwrap();
        assert_eq!(Value::Object(body), json!({"input": {"a": 1}}));
        assert!(defect.is_none());
        let (body, defect) = parse_body(br#"{"input": "x\ud800y"}"#).unwrap();
        assert_eq!(body["input"], json!("x\u{fffd}y"));
        let defect = defect.expect("the escape is reported");
        assert_eq!(defect.code, crate::ErrorCode::InvalidMessage);
        assert_eq!(defect.data.as_ref().unwrap()["path"], json!("/input"));
        assert!(matches!(
            parse_body(b"\xef\xbb\xbf{}"),
            Err(LineError::ByteOrderMark)
        ));
        assert!(matches!(
            parse_body(b"[1]"),
            Err(LineError::NotAnObject { .. })
        ));
        assert!(matches!(
            parse_body(br#"{"a": 1, "a": 2}"#),
            Err(LineError::DuplicateMember { .. })
        ));
        assert!(matches!(parse_body(b"{"), Err(LineError::NotJson { .. })));
        assert!(matches!(
            parse_body(b"\xff"),
            Err(LineError::InvalidUtf8 { .. })
        ));
    }

    /// A message of `depth` levels in all: the object and `depth - 1` arrays in its `value`.
    fn nested_reply(depth: usize) -> String {
        format!(
            r#"{{"v":1,"id":"call_1","value":{}{}}}"#,
            "[".repeat(depth - 1),
            "]".repeat(depth - 1)
        )
    }

    #[test]
    fn a_text_nests_128_levels_and_no_more() {
        // 128 levels are read everywhere, as section 12 allows.
        let line = nested_reply(MAX_NESTING_DEPTH);
        assert!(parse_text(&line).is_ok());
        assert!(parse_line(line.as_bytes()).unwrap().is_some());
        let (body, defect) = parse_body(line.as_bytes()).unwrap();
        assert!(defect.is_none());
        // serde_json alone reads 127 levels: the expected value is built by hand.
        let mut value = json!([]);
        for _ in 0..MAX_NESTING_DEPTH - 2 {
            value = json!([value]);
        }
        assert_eq!(
            Value::Object(body),
            json!({"v": 1, "id": "call_1", "value": value})
        );
        let frame = decode(line.as_bytes(), Receiver::RuntimeFromWorker)
            .unwrap()
            .unwrap();
        assert!(frame.defect().is_none());
        assert!(frame.validate(Definition::INVOKE_REPLY).is_ok());

        // 129 levels: a JSON text, refused as a document, and failing step 7 as a message, at the
        // first array nested too deeply.
        let line = nested_reply(MAX_NESTING_DEPTH + 1);
        // The object is level 1, `value` level 2: level 129 is 127 elements further.
        let pointer = format!("/value{}", "/0".repeat(MAX_NESTING_DEPTH - 1));
        match parse_line(line.as_bytes()) {
            Err(LineError::NotJson { message }) => {
                assert!(message.contains("nests deeper than 128"), "{message}");
                assert!(message.contains(&pointer), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_text(&line), Err(LineError::NotJson { .. })));
        let frame = decode(line.as_bytes(), Receiver::RuntimeFromWorker)
            .unwrap()
            .unwrap();
        assert_eq!(frame.class(), MessageClass::Reply);
        let defect = frame.defect().unwrap();
        assert_eq!(defect.code, ErrorCode::InvalidMessage);
        assert_eq!(defect.data.as_ref().unwrap()["path"], json!(pointer));
        let rejection = frame.validate(Definition::INVOKE_REPLY).unwrap_err();
        assert_eq!(
            rejection.disposition,
            Disposition::FailRequest("call_1".parse().unwrap())
        );
        let (_, defect) = parse_body(line.as_bytes()).unwrap();
        assert_eq!(defect.unwrap().data.unwrap()["path"], json!(pointer));

        // Absurd depth costs no recursion: a request is answered, wherever its `id` is.
        let deep = format!(
            r#"{{"v":1,"op":"result","params":{{"run":"r","x":{}{}}},"id":"far"}}"#,
            "[".repeat(1_000_000),
            "]".repeat(1_000_000)
        );
        let frame = decode(deep.as_bytes(), Receiver::RuntimeFromHost)
            .unwrap()
            .unwrap();
        assert_eq!(
            frame.message()["params"]["x"].as_array().map(Vec::len),
            Some(1)
        );
        let rejection = frame
            .validate(Definition::host_request("result").unwrap())
            .unwrap_err();
        assert_eq!(
            rejection.disposition,
            Disposition::Reply("far".parse().unwrap())
        );
        assert!(
            rejection.error.message.contains("nests deeper"),
            "{}",
            rejection.error.message
        );
        // Without an `id`, or with a fault besides the depth, it is still a fault.
        let anonymous = format!(
            r#"{{"v":1,"op":"result","x":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert!(decode(anonymous.as_bytes(), Receiver::RuntimeFromHost)
            .unwrap_err()
            .is_connection_fault());
        let broken = format!(
            r#"{{"v":1,"id":"b","x":{}{}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert!(decode(broken.as_bytes(), Receiver::RuntimeFromHost)
            .unwrap_err()
            .is_connection_fault());
        let twice = format!(
            r#"{{"v":1,"id":"b","id":"c","x":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert!(decode(twice.as_bytes(), Receiver::RuntimeFromHost)
            .unwrap_err()
            .is_connection_fault());
    }

    #[test]
    fn duplicate_members_are_found_at_any_depth() {
        assert_eq!(
            parse_text(r#"{"v":1,"id":"a","v":1}"#),
            Err(LineError::DuplicateMember {
                name: "v".to_owned()
            })
        );
        assert_eq!(
            parse_text(r#"{"v":1,"id":"a","value":[{"k":1,"k":2}]}"#),
            Err(LineError::DuplicateMember {
                name: "k".to_owned()
            })
        );
        // The same name in different objects is fine, and escapes are compared after decoding.
        assert!(parse_text(r#"{"a":{"k":1},"b":{"k":2}}"#).is_ok());
        assert_eq!(
            parse_text(r#"{"k":1,"k":2}"#),
            Err(LineError::DuplicateMember {
                name: "k".to_owned()
            })
        );
    }

    #[test]
    fn numbers_keep_their_kind() {
        let parsed =
            parse_text(r#"{"a":1,"b":-1,"c":1.0,"d":1e2,"e":18446744073709551615}"#).unwrap();
        assert!(parsed["a"].is_u64());
        assert!(parsed["b"].is_i64());
        assert!(parsed["c"].is_f64());
        assert!(parsed["d"].is_f64());
        assert_eq!(parsed["e"], json!(u64::MAX));
        let plain: Value =
            serde_json::from_str(r#"{"a":1,"b":-1,"c":1.0,"d":1e2,"e":18446744073709551615}"#)
                .unwrap();
        assert_eq!(Value::Object(parsed), plain);
    }

    #[test]
    fn the_buffer_splits_on_line_feeds_only() {
        let mut buffer = LineBuffer::new();
        buffer.push("{\"a\":\"x\u{2028}y\u{85}z\"}\r\n{\"b\"".as_bytes());
        assert_eq!(
            buffer.next_line().unwrap().unwrap(),
            "{\"a\":\"x\u{2028}y\u{85}z\"}".as_bytes()
        );
        assert_eq!(buffer.next_line(), None);
        assert_eq!(buffer.pending(), 4);
        buffer.push(b":1}\n\n");
        assert_eq!(buffer.next_line().unwrap().unwrap(), b"{\"b\":1}");
        assert_eq!(buffer.next_line().unwrap().unwrap(), b"");
        assert_eq!(buffer.next_line(), None);
        buffer.push(b"{\"cut\":");
        assert_eq!(buffer.into_remainder(), b"{\"cut\":");
    }

    #[test]
    fn the_disposition_follows_the_class() {
        let request = classify(
            object(json!({"v": 2, "id": "h1", "op": "resume", "params": {}})),
            Receiver::RuntimeFromHost,
        );
        let rejection = request.unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::UnsupportedVersion);
        assert_eq!(
            rejection.disposition,
            Disposition::Reply("h1".parse().unwrap())
        );
        assert_eq!(rejection.reply().unwrap().id, "h1");

        let reply = classify(
            object(json!({"v": 2, "id": "r/0", "state": {}, "action": {}})),
            Receiver::RuntimeFromWorker,
        );
        let rejection = reply.unwrap_err();
        assert_eq!(
            rejection.disposition,
            Disposition::FailRequest("r/0".parse().unwrap())
        );
        assert!(rejection.reply().is_none());

        let notification = classify(
            object(json!({"v": 2, "op": "end", "sub": "s"})),
            Receiver::Host,
        );
        assert_eq!(notification.unwrap_err().disposition, Disposition::Discard);
    }

    #[test]
    fn workers_with_artifacts_send_requests_and_read_replies() {
        // The runtime reads the two worker requests of revision 1.4 (section 7.10).
        let read = classify(
            object(json!({"v": 1, "id": "w1", "op": "artifact", "params": {
                "invoke": "call_3", "ref": "log_0a1b2c3d4e5f6071"
            }})),
            Receiver::RuntimeFromWorker,
        )
        .unwrap();
        assert_eq!(read.class(), MessageClass::Request);
        assert_eq!(read.definition(), Some(Definition::WORKER_ARTIFACT_REQUEST));
        read.validate(Definition::WORKER_ARTIFACT_REQUEST).unwrap();
        let put = classify(
            object(json!({"v": 1, "id": "w2", "op": "put_artifact", "params": {
                "invoke": "call_3", "kind": "text", "content": "ok"
            }})),
            Receiver::RuntimeFromWorker,
        )
        .unwrap();
        assert_eq!(
            put.definition(),
            Some(Definition::WORKER_PUT_ARTIFACT_REQUEST)
        );
        // Any other request of a worker is still unknown.
        let other = classify(
            object(json!({"v": 1, "id": "w3", "op": "resume", "params": {"run": "r"}})),
            Receiver::RuntimeFromWorker,
        )
        .unwrap_err();
        assert_eq!(other.error.code, ErrorCode::UnsupportedOp);
        assert_eq!(other.disposition, Disposition::Reply("w3".parse().unwrap()));

        // The reply of the runtime: a reply for a worker with `artifacts`, a stray message
        // answered with `invalid_message` for a worker without.
        let reply = json!({"v": 1, "id": "w2", "result": {"ref": "text_00ff00ff00ff00ff", "kind": "text", "bytes": 2}});
        let frame = classify(object(reply.clone()), Receiver::WorkerWithArtifacts).unwrap();
        assert_eq!(frame.class(), MessageClass::Reply);
        assert_eq!(frame.op(), None);
        let stray = classify(object(reply), Receiver::Worker).unwrap_err();
        assert_eq!(stray.error.code, ErrorCode::InvalidMessage);
        assert_eq!(stray.disposition, Disposition::Reply("w2".parse().unwrap()));
        // Both read the same requests and notifications.
        for receiver in [Receiver::Worker, Receiver::WorkerWithArtifacts] {
            assert_eq!(receiver.request_ops(), ["hello", "decide", "invoke"]);
            assert_eq!(receiver.notification_ops(), ["cancel"]);
            assert!(!receiver.is_runtime());
        }
    }

    #[test]
    fn an_unpaired_surrogate_fails_its_message_at_step_7_not_the_connection() {
        // A request: answered with `invalid_message` at the string, after steps 2 to 4.
        let line =
            br#"{"v":1,"id":"g1","op":"signal","params":{"run":"r","input":{"text":"abc\ud83d"}}}"#;
        let frame = decode(line, Receiver::RuntimeFromHost).unwrap().unwrap();
        assert_eq!(frame.class(), MessageClass::Request);
        assert_eq!(frame.op(), Some("signal"));
        assert_eq!(frame.message()["params"]["input"]["text"], "abc\u{fffd}");
        let defect = frame.defect().unwrap();
        assert_eq!(defect.code, ErrorCode::InvalidMessage);
        assert_eq!(defect.data.as_ref().unwrap()["path"], "/params/input/text");
        assert!(defect.message.contains("\\ud83d"), "{}", defect.message);
        let rejection = frame
            .validate(Definition::host_request("signal").unwrap())
            .unwrap_err();
        assert_eq!(
            rejection.disposition,
            Disposition::Reply("g1".parse().unwrap())
        );
        assert_eq!(rejection.error, *defect);

        // A reply of a worker: fails only its request.
        let line = br#"{"v":1,"id":"call_1","value":{"name":"caf\udce9","list":["ok","\udce9x"]}}"#;
        let frame = decode(line, Receiver::RuntimeFromWorker).unwrap().unwrap();
        assert_eq!(frame.class(), MessageClass::Reply);
        assert_eq!(
            frame.defect().unwrap().data.as_ref().unwrap()["path"],
            "/value/name"
        );
        let rejection = frame.validate(Definition::INVOKE_REPLY).unwrap_err();
        assert_eq!(
            rejection.disposition,
            Disposition::FailRequest("call_1".parse().unwrap())
        );

        // Later strings, array elements, member names and pointer escapes.
        let cases = [
            (
                r#"{"v":1,"id":"a","value":["x","y\udfff"]}"#,
                "/value/1",
                false,
            ),
            (
                r#"{"v":1,"id":"a","value":{"a/b~c":[0,{"k":"\ud800\ud800"}]}}"#,
                "/value/a~1b~0c/1/k",
                false,
            ),
            (r#"{"v":1,"id":"a","value":{"n\ud800":1}}"#, "/value", true),
            (r#"{"v":1,"id":"a","x\udc00":1}"#, "", true),
            (
                r#"{"v":1,"id":"a","value":"\u00e9\ud83d\ude00\\ud800 \ud800"}"#,
                "/value",
                false,
            ),
        ];
        for (text, path, in_name) in cases {
            let frame = decode(text.as_bytes(), Receiver::RuntimeFromWorker)
                .unwrap_or_else(|rejection| panic!("{text}: {rejection}"))
                .unwrap();
            let defect = frame.defect().unwrap_or_else(|| panic!("{text}"));
            assert_eq!(defect.data.as_ref().unwrap()["path"], path, "{text}");
            assert_eq!(defect.message.contains("member name"), in_name, "{text}");
        }
        // Pairs, escaped backslashes and the escape spelled in other ways are not unpaired.
        let paired = decode(
            br#"{"v":1,"id":"a","value":"\ud83d\ude00 \\ud800 \u00e9"}"#,
            Receiver::RuntimeFromWorker,
        )
        .unwrap()
        .unwrap();
        assert_eq!(paired.defect(), None);
        assert_eq!(paired.message()["value"], "\u{1f600} \\ud800 \u{e9}");

        // An unpaired escape in the `id` leaves no id to answer: step 2.
        let rejection = decode(
            br#"{"v":1,"id":"g\ud800","op":"result","params":{"run":"r"}}"#,
            Receiver::RuntimeFromHost,
        )
        .unwrap_err();
        assert!(rejection.is_connection_fault());
        assert_eq!(rejection.error.data.as_ref().unwrap()["path"], "/id");
        // Steps 2 to 4 still come first.
        let rejection = decode(
            br#"{"v":2,"id":"g","op":"result","params":{"run":"\ud800"}}"#,
            Receiver::RuntimeFromHost,
        )
        .unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::UnsupportedVersion);
        // Text that is wrong in another way as well stays a fault of the connection.
        for text in [
            r#"{"v":1,"id":"a","value":"\ud800",}"#,
            r#"{"v":1,"id":"a","value":"\ud800""#,
            r#"["\ud800"]"#,
            r#"{"v":1,"id":"a","value":"\ud800","value":1}"#,
            r#"{"v":1,"id":"a","value":"\ud80"}"#,
        ] {
            let rejection = decode(text.as_bytes(), Receiver::RuntimeFromHost).unwrap_err();
            assert!(rejection.is_connection_fault(), "{text}");
        }
        // parse_line and parse_text, which must build an object, still refuse the line.
        assert!(matches!(
            parse_line(br#"{"a":"\ud800"}"#),
            Err(LineError::NotJson { .. })
        ));
    }

    #[test]
    fn encode_writes_one_line() {
        let line = encode(&json!({"text": "a\nb\r\u{1}", "wide": "\u{2028}"})).unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        assert!(!line.contains('\r'));
        assert!(matches!(encode(&json!([1])), Err(EncodeError::NotAnObject)));
        assert!(matches!(encode("text"), Err(EncodeError::NotAnObject)));

        let mut written = Vec::new();
        write_line(&mut written, &json!({"v": 1})).unwrap();
        assert_eq!(written, b"{\"v\":1}\n");
        assert_eq!(
            write_line(&mut written, &json!(1)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
