//! Diagnostics on standard error, only when the settings ask for them (`log`).
//!
//! Standard output carries protocol messages only. Diagnostics never contain credentials: the
//! runtime never holds any outside the model adapters, which redact their own errors.

use std::fmt;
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
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr, "reins-runtime: {message}");
        }
    }
}
