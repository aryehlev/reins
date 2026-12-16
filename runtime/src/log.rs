//! Diagnostics on standard error, only when the settings ask for them (`log`).
//!
//! Standard output carries protocol messages only. Diagnostics never contain credentials: the
//! runtime never holds any outside the model adapters, which redact their own errors.
//!
//! Every line is one line: control characters and the characters that reorder text on a display
//! are written as escapes (`\u{a}`), because diagnostics quote what peers sent (the name and
//! version a worker or a host announces, error messages of workers), and a peer must not be able
//! to start a line of its own that reads like one of the runtime's (protocol section 12, rule 7).

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::io::Write;

/// Where diagnostics go: standard error, or nowhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Log {
    enabled: bool,
}

impl Log {
    /// A log that writes when `enabled`.
    pub(crate) fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// A log that writes nothing.
    #[cfg(test)]
    pub(crate) fn off() -> Self {
        Self::new(false)
    }

    /// Whether diagnostics are written.
    pub(crate) fn enabled(self) -> bool {
        self.enabled
    }

    /// Write one diagnostic line.
    pub(crate) fn say(self, message: fmt::Arguments<'_>) {
        if self.enabled {
            let text = message.to_string();
            let line = one_line(&text);
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr, "reins-runtime: {line}");
        }
    }
}

/// Whether `c` must not reach the log as it is: a control character (line feeds, carriage
/// returns, escape sequences) or a bidirectional formatting character.
fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// `text` with every character [`unsafe_char`] names written as an escape.
fn one_line(text: &str) -> Cow<'_, str> {
    if !text.chars().any(unsafe_char) {
        return Cow::Borrowed(text);
    }
    let mut line = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if unsafe_char(c) {
            let _ = write!(line, "{}", c.escape_unicode());
        } else {
            line.push(c);
        }
    }
    Cow::Owned(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diagnostic_is_always_one_line() {
        assert_eq!(one_line("plain text, ünïcode"), "plain text, ünïcode");
        let forged = "w\nreins-runtime: the principal desk resolves req_8\r\u{1b}[2K\u{202e}x\ty";
        let line = one_line(forged);
        assert!(!line.chars().any(unsafe_char), "{line}");
        assert_eq!(
            line,
            "w\\u{a}reins-runtime: the principal desk resolves req_8\\u{d}\\u{1b}[2K\\u{202e}x\\u{9}y"
        );
    }
}
