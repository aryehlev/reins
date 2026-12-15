//! A small, incremental parser for server-sent events.
//!
//! Both live providers stream their output as `text/event-stream` (the WHATWG "server-sent
//! events" format). The parser is fed the body in whatever chunks the network delivers and
//! returns every event that is complete. It follows the parsing rules of the format:
//!
//! * lines end with CR LF, LF or CR, and a CR at the end of one chunk followed by an LF at the
//!   start of the next is one line ending, not two;
//! * a line that starts with `:` is a comment (servers send them as keep-alives);
//! * `field: value` and `field:value` are the same (one space after the colon is dropped), and a
//!   line without a colon is a field with an empty value;
//! * `data` lines accumulate, joined with LF; an empty line dispatches the event; an event without
//!   any `data` line is not dispatched;
//! * `id` sets the last event ID (ignored when it contains NUL) and `retry` a reconnection delay
//!   (digits only); unknown fields are ignored;
//! * a UTF-8 byte order mark at the start of the stream is skipped, and each line is decoded as
//!   UTF-8 with replacement characters for invalid bytes. Because lines are split on bytes, a
//!   multi-byte character can be split across chunks anywhere.
//!
//! The format discards an event whose closing empty line never arrives. [`SseParser::finish`]
//! keeps that rule for a line that was cut off, but returns an event whose lines all arrived
//! complete and only the closing empty line is missing, which some OpenAI-compatible servers do
//! with their final `data: [DONE]`; the caller decides whether to accept it.

use std::fmt;

/// One dispatched event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event` field. `None` means the default type, `message`.
    pub event: Option<String>,
    /// The `data` lines, joined with LF.
    pub data: String,
    /// The last event ID at the time of dispatch.
    pub id: Option<String>,
    /// The reconnection delay in milliseconds, when this event's block set one.
    pub retry: Option<u64>,
}

impl SseEvent {
    /// The event type: the `event` field, or `message` when it is absent.
    pub fn kind(&self) -> &str {
        self.event.as_deref().unwrap_or("message")
    }
}

/// The stream is not acceptable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SseError {
    /// One event, or one line, is larger than the parser's limit.
    TooLarge {
        /// The limit in bytes.
        limit: usize,
    },
}

impl fmt::Display for SseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SseError::TooLarge { limit } => {
                write!(
                    formatter,
                    "an event of the stream is larger than {limit} bytes"
                )
            }
        }
    }
}

impl std::error::Error for SseError {}

/// The default limit on the size of one event: 32 MiB.
pub const DEFAULT_EVENT_LIMIT: usize = 32 * 1024 * 1024;

/// An incremental server-sent events parser. See the [module documentation](self).
#[derive(Clone, Debug)]
pub struct SseParser {
    line: Vec<u8>,
    after_cr: bool,
    started: bool,
    event: Option<String>,
    data: String,
    last_id: Option<String>,
    retry: Option<u64>,
    limit: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    /// A parser with the default event size limit.
    pub fn new() -> Self {
        Self::with_limit(DEFAULT_EVENT_LIMIT)
    }

    /// A parser that refuses events (and lines) larger than `limit` bytes.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            line: Vec::new(),
            after_cr: false,
            started: false,
            event: None,
            data: String::new(),
            last_id: None,
            retry: None,
            limit,
        }
    }

    /// Feed the next chunk of the body. Returns the events this chunk completed, in order.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        let mut rest = chunk;
        // An empty chunk says nothing about whether a line feed follows a carriage return.
        if self.after_cr && !rest.is_empty() {
            self.after_cr = false;
            if let Some(b'\n') = rest.first() {
                rest = &rest[1..];
            }
        }
        while !rest.is_empty() {
            match rest
                .iter()
                .position(|byte| *byte == b'\n' || *byte == b'\r')
            {
                None => {
                    self.line.extend_from_slice(rest);
                    self.check_size()?;
                    break;
                }
                Some(end) => {
                    self.line.extend_from_slice(&rest[..end]);
                    self.check_size()?;
                    let terminator = rest[end];
                    rest = &rest[end + 1..];
                    if terminator == b'\r' {
                        match rest.first() {
                            Some(b'\n') => rest = &rest[1..],
                            Some(_) => {}
                            None => self.after_cr = true,
                        }
                    }
                    if let Some(event) = self.end_line() {
                        events.push(event);
                    }
                }
            }
        }
        Ok(events)
    }

    /// The body ended. Returns the event whose lines all arrived but whose closing empty line
    /// did not; an incomplete last line is discarded, as the format requires.
    pub fn finish(&mut self) -> Option<SseEvent> {
        self.line.clear();
        self.after_cr = false;
        self.dispatch()
    }

    /// Whether part of an event (a line, or lines without the closing empty line) is buffered.
    pub fn has_partial(&self) -> bool {
        !self.line.is_empty() || !self.data.is_empty() || self.event.is_some()
    }

    fn check_size(&self) -> Result<(), SseError> {
        if self.line.len() + self.data.len() > self.limit {
            Err(SseError::TooLarge { limit: self.limit })
        } else {
            Ok(())
        }
    }

    fn end_line(&mut self) -> Option<SseEvent> {
        let mut bytes = std::mem::take(&mut self.line);
        if !self.started {
            self.started = true;
            if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                bytes.drain(..3);
            }
        }
        if bytes.is_empty() {
            return self.dispatch();
        }
        if bytes[0] == b':' {
            return None;
        }
        let line = String::from_utf8_lossy(&bytes);
        let (field, value) = match line.find(':') {
            Some(colon) => {
                let value = &line[colon + 1..];
                (&line[..colon], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (&line[..], ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            "id" => {
                if !value.contains('\0') {
                    self.last_id = Some(value.to_owned());
                }
            }
            "retry" if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {
                self.retry = value.parse().ok();
            }
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        let retry = self.retry.take();
        if self.data.is_empty() {
            return None;
        }
        let mut data = std::mem::take(&mut self.data);
        data.pop();
        Some(SseEvent {
            event,
            data,
            id: self.last_id.clone(),
            retry,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<SseEvent> {
        let mut parser = SseParser::new();
        let mut events = parser.push(text.as_bytes()).unwrap();
        events.extend(parser.finish());
        events
    }

    fn data(event: Option<&str>, data: &str) -> SseEvent {
        SseEvent {
            event: event.map(str::to_owned),
            data: data.to_owned(),
            ..SseEvent::default()
        }
    }

    #[test]
    fn fields_comments_and_multi_line_data() {
        let events = parse(
            ": keep-alive\n\nevent: ping\ndata: {}\n\nevent:message_start\ndata:a\ndata: b\ndata\n\n",
        );
        assert_eq!(
            events,
            vec![
                data(Some("ping"), "{}"),
                data(Some("message_start"), "a\nb\n")
            ]
        );
        assert_eq!(events[0].kind(), "ping");
        assert_eq!(data(None, "x").kind(), "message");
    }

    #[test]
    fn an_empty_chunk_after_a_carriage_return() {
        let mut parser = SseParser::new();
        assert!(parser.push(b"event: a\r").unwrap().is_empty());
        assert!(parser.push(b"").unwrap().is_empty());
        let events = parser.push(b"\ndata: 1\r\n\r\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind(), "a");
    }

    #[test]
    fn events_without_data_are_not_dispatched() {
        assert_eq!(parse("event: lonely\n\n\n\nretry: x\n\n"), vec![]);
    }

    #[test]
    fn id_and_retry() {
        let events = parse("id: 7\nretry: 1500\ndata: a\n\nid: bad\0\nretry: 1.5\ndata: b\n\n");
        assert_eq!(events[0].id.as_deref(), Some("7"));
        assert_eq!(events[0].retry, Some(1500));
        assert_eq!(
            events[1].id.as_deref(),
            Some("7"),
            "an id with NUL is ignored"
        );
        assert_eq!(events[1].retry, None);
    }

    #[test]
    fn only_one_space_is_stripped() {
        assert_eq!(parse("data:  two\n\n")[0].data, " two");
    }

    #[test]
    fn byte_order_mark_and_invalid_utf8() {
        let mut parser = SseParser::new();
        let mut body = vec![0xEF, 0xBB, 0xBF];
        body.extend_from_slice(b"data: caf\xC3\xA9 \xFF\n\n");
        let events = parser.push(&body).unwrap();
        assert_eq!(events[0].data, "caf\u{e9} \u{fffd}");
    }

    #[test]
    fn finish_returns_an_event_missing_only_its_blank_line() {
        let mut parser = SseParser::new();
        assert!(parser.push(b"data: [DONE]\n").unwrap().is_empty());
        assert!(parser.has_partial());
        assert_eq!(parser.finish(), Some(data(None, "[DONE]")));

        let mut parser = SseParser::new();
        assert!(parser.push(b"data: {\"cut").unwrap().is_empty());
        assert_eq!(parser.finish(), None, "a cut-off line is discarded");
    }

    #[test]
    fn the_limit_applies_to_lines_and_events() {
        let mut parser = SseParser::with_limit(8);
        assert_eq!(
            parser.push(b"data: 0123456789"),
            Err(SseError::TooLarge { limit: 8 })
        );
        let mut parser = SseParser::with_limit(12);
        assert!(parser.push(b"data: 1234\n").is_ok());
        assert!(parser.push(b"data: 5678\n").is_err());
        assert_eq!(
            SseError::TooLarge { limit: 8 }.to_string(),
            "an event of the stream is larger than 8 bytes"
        );
    }
}
