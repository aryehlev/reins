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
//! When a stage fails the result is a [`Rejection`]: the structured error together with what
//! the specification says to do about it, which depends on the class of the message. A request
//! is answered with an error reply; a reply fails the request it belongs to; a line that is not
//! well-formed, or has no readable `id`, is a fault of the connection.
//!
//! Sending is [`encode`], or [`write_line`], which also flushes.

use std::cell::RefCell;
use std::fmt;
use std::io;

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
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
    /// The line is not a JSON text.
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
/// the caller only as text.
struct NoDuplicates<'a> {
    duplicate: &'a RefCell<Option<String>>,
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
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element_seed(NoDuplicates {
            duplicate: self.duplicate,
        })? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if object.contains_key(&name) {
                let error = de::Error::custom(format_args!("duplicate member {name:?}"));
                *self.duplicate.borrow_mut() = Some(name);
                return Err(error);
            }
            let value = map.next_value_seed(NoDuplicates {
                duplicate: self.duplicate,
            })?;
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
    let duplicate = RefCell::new(None);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let parsed = NoDuplicates {
        duplicate: &duplicate,
    }
    .deserialize(&mut deserializer)
    .and_then(|value| deserializer.end().map(|()| value));
    match parsed {
        Ok(Value::Object(object)) => Ok(object),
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
    /// The runtime, reading what a worker sent: replies and stream items. A worker sends no
    /// requests in version 1.
    RuntimeFromWorker,
    /// A worker, reading what the runtime sent: `hello`, `decide`, `invoke`, and the
    /// notification `cancel`.
    Worker,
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
            Receiver::RuntimeFromWorker => &[],
            Receiver::Worker => &["hello", "decide", "invoke"],
            Receiver::Host => &["decide", "invoke"],
        }
    }

    /// The `op`s of the notifications this receiver acts on.
    pub fn notification_ops(self) -> &'static [&'static str] {
        match self {
            Receiver::RuntimeFromHost | Receiver::RuntimeFromWorker => &[],
            Receiver::Worker => &["cancel"],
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
    pub fn message(&self) -> &Value {
        &self.message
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
                (Receiver::Worker, "hello") => Some(Definition::WORKER_HELLO_REQUEST),
                (Receiver::Worker | Receiver::Host, "decide") => Some(Definition::DECIDE_REQUEST),
                (Receiver::Worker | Receiver::Host, "invoke") => Some(Definition::INVOKE_REQUEST),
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
    /// `invalid_message` with `data.path`.
    pub fn validate(&self, definition: Definition) -> Result<(), Rejection> {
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
/// * A worker sends no requests, so for a worker an object without `op` and without `event` is
///   `invalid_message`.
pub fn classify(message: Map<String, Value>, receiver: Receiver) -> Result<Frame, Rejection> {
    let op_member = message.get("op");
    let op_text = op_member.and_then(Value::as_str);
    let notification_op = match receiver {
        Receiver::Worker | Receiver::Host => {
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
    // A worker sends no requests, so nothing it receives is a reply: section 2.2 has it answer
    // such an object with `invalid_message`, as it would answer a request.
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
    })
}

/// Steps 1 to 4 of section 2.7 on one line: [`parse_line`], then [`classify`].
///
/// `Ok(None)` is a line that is empty or holds only JSON whitespace, which a receiver ignores.
pub fn decode(line: &[u8], receiver: Receiver) -> Result<Option<Frame>, Rejection> {
    match parse_line(line) {
        Ok(Some(message)) => classify(message, receiver).map(Some),
        Ok(None) => Ok(None),
        Err(error) => Err(Rejection::connection_fault(&error)),
    }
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
