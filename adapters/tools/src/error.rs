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

/// `validation_failed` at stage `input` about one workspace path (`data.file`). A refusal of a
/// name Windows cannot hold ([`crate::path::WINDOWS_NAME`]) also gets `data.reason`
/// `windows_name`.
pub(crate) fn bad_path(path: &str, reason: impl Into<String>) -> ErrorObject {
    let reason = reason.into();
    let windows = reason.starts_with(crate::path::WINDOWS_NAME);
    let error = errors::validation_failed("input", format!("the path {path:?} {reason}"))
        .with_data("file", path);
    if windows {
        error.with_data("reason", WINDOWS_NAME_REASON)
    } else {
        error
    }
}

/// `data.reason` of a path that names a file Windows cannot hold.
pub(crate) const WINDOWS_NAME_REASON: &str = "windows_name";

/// `data.reason` of a path that reaches an entry spelled differently on a file system that folds
/// names.
pub(crate) const NAME_COLLISION_REASON: &str = "name_collision";

/// `data.reason` of a change that would create a symbolic link where links are not supported.
pub(crate) const LINKS_UNSUPPORTED_REASON: &str = "links_unsupported";

/// `validation_failed` at stage `input` for a path that, on a file system that folds names
/// (case-insensitive, or normalization-insensitive), reaches an entry spelled differently:
/// `data.reason` `name_collision`, `data.file` the path, `data.existing` the on-disk spelling
/// when it is known.
pub(crate) fn name_collision(collision: &crate::path::Collision) -> ErrorObject {
    let message = match &collision.existing {
        Some(existing) => format!(
            "the path {:?} names {existing:?} on this file system, which does not tell names \
             apart by letter case or Unicode normalization; use the existing spelling",
            collision.path
        ),
        None => format!(
            "the path {:?} names an entry spelled differently on this file system, which does \
             not tell names apart by letter case or Unicode normalization",
            collision.path
        ),
    };
    let mut error = ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("input validation failed: {message}"),
    )
    .with_data("stage", "input")
    .with_data("reason", NAME_COLLISION_REASON)
    .with_data("file", collision.path.as_str());
    if let Some(existing) = &collision.existing {
        error = error.with_data("existing", existing.as_str());
    }
    error
}

/// `validation_failed` at stage `input` for a change that would create a symbolic link on a
/// platform where the workspace does not create links (Windows): `data.reason`
/// `links_unsupported`, `data.file` the path.
pub(crate) fn links_unsupported(path: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!(
            "input validation failed: the path {path:?} would become a symbolic link, which this \
             platform's workspaces do not create"
        ),
    )
    .with_data("stage", "input")
    .with_data("reason", LINKS_UNSUPPORTED_REASON)
    .with_data("file", path)
}

/// `validation_failed` at stage `input` for a workspace path that leads to something other than
/// a regular file or a directory (a named pipe, a socket, a device), which is never opened:
/// `data.file` names the path and `data.reason` is `not a regular file`.
pub(crate) fn not_regular(path: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!(
            "input validation failed: the path {path:?} is {}",
            crate::fsutil::NOT_REGULAR
        ),
    )
    .with_data("stage", "input")
    .with_data("reason", crate::fsutil::NOT_REGULAR)
    .with_data("file", path)
}

/// Whether `error` is [`not_regular`].
pub(crate) fn is_not_regular(error: &ErrorObject) -> bool {
    error.code == ErrorCode::ValidationFailed
        && error.data_member("reason").and_then(Value::as_str) == Some(crate::fsutil::NOT_REGULAR)
}

/// `error` for a read of the path in the tool argument `path`: a [`not_regular`] error also gets
/// `data.path` (the argument's JSON pointer), as other errors about an argument do.
pub(crate) fn at_path_argument(error: ErrorObject) -> ErrorObject {
    if is_not_regular(&error) && error.data_member("path").is_none() {
        error.with_data("path", "/path")
    } else {
        error
    }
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
