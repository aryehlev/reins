//! The structured errors this crate returns, with the `data` members of specification section 4.3.

use std::io;

use reins_core::error::errors;
use reins_protocol::ident::RevisionId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

/// `tool_failed`: the tool ran and failed.
pub(crate) fn tool_failed(message: impl Into<String>) -> ErrorObject {
    ErrorObject::new(ErrorCode::ToolFailed, message)
}

/// `validation_failed` at stage `input`.
pub(crate) fn invalid(reason: impl Into<String>) -> ErrorObject {
    errors::validation_failed("input", reason)
}

/// `validation_failed` at stage `input` about one argument (`data.path` is its JSON pointer).
pub(crate) fn invalid_at(argument: &str, reason: impl Into<String>) -> ErrorObject {
    let reason = reason.into();
    errors::validation_failed_at(
        "input",
        &format!("/{argument}"),
        format!("{argument} {reason}"),
    )
}

/// `validation_failed` at stage `input` about one workspace path (`data.file`).
pub(crate) fn bad_path(path: &str, reason: impl Into<String>) -> ErrorObject {
    let reason = reason.into();
    errors::validation_failed("input", format!("the path {path:?} {reason}"))
        .with_data("file", path)
}

/// `validation_failed` at stage `config`.
pub(crate) fn config(reason: impl Into<String>) -> ErrorObject {
    errors::validation_failed("config", reason)
}

/// `not_found` for a file of a workspace.
pub(crate) fn no_file(path: &str) -> ErrorObject {
    errors::not_found("file", "file", path)
}

/// `stale_revision` with the paths whose content differs and the revision the workspace has.
pub(crate) fn stale(paths: Vec<String>, actual: Option<&RevisionId>) -> ErrorObject {
    let mut error = ErrorObject::new(
        ErrorCode::StaleRevision,
        format!(
            "the content changed since the change was based on it: {}",
            paths.join(", ")
        ),
    )
    .with_data(
        "paths",
        paths.into_iter().map(Value::from).collect::<Vec<_>>(),
    );
    if let Some(actual) = actual {
        error = error.with_data("actual", actual.as_str());
    }
    error
}

/// `internal` for an I/O failure, naming what was being done.
pub(crate) fn io(what: &str, error: &io::Error) -> ErrorObject {
    errors::internal(format!("{what}: {error}"))
}

/// `isolation_unavailable`: the operation is disabled on this machine.
pub(crate) fn unavailable(message: impl Into<String>) -> ErrorObject {
    ErrorObject::new(ErrorCode::IsolationUnavailable, message)
}
