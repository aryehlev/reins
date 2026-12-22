//! The error type of the host API.
//!
//! Every failure the engine reports to a host is a structured error object of the protocol
//! (specification section 4): a code from the closed registry, a message for people and, where
//! the specification defines them, machine-readable members of `data`. [`Error`] wraps
//! [`ErrorObject`] so that it can be returned with `?` and still be sent on a wire unchanged.
//! Extension traits (controllers, tools, model providers, ...) return [`ErrorObject`] directly,
//! exactly what a worker would put in an error reply.

use std::fmt;

use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

/// A failure of a host operation: a protocol error object.
#[derive(Clone, Debug, PartialEq)]
pub struct Error(ErrorObject);

/// `Result` with [`Error`] as the error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Wrap an error object.
    pub fn new(object: ErrorObject) -> Self {
        Error(object)
    }

    /// The error object.
    pub fn object(&self) -> &ErrorObject {
        &self.0
    }

    /// Unwrap the error object.
    pub fn into_object(self) -> ErrorObject {
        self.0
    }

    /// The error code. Programs branch on it, never on the message.
    pub fn code(&self) -> &ErrorCode {
        &self.0.code
    }

    /// One member of `data`.
    pub fn data_member(&self, member: &str) -> Option<&Value> {
        self.0.data_member(member)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for Error {}

impl From<ErrorObject> for Error {
    fn from(object: ErrorObject) -> Self {
        Error(object)
    }
}

impl From<Error> for ErrorObject {
    fn from(error: Error) -> Self {
        error.0
    }
}

/// Constructors for the error objects the engine emits, with the `data` members of section 4.3.
pub mod errors {
    use reins_protocol::common::{IsolationLevel, RunStatus};
    use reins_protocol::{ErrorCode, ErrorObject};
    use serde_json::Value;

    use crate::tool::IsolationReason;

    /// `not_found`; `member` is the `data` member that identifies what is missing (`run`,
    /// `request`, `ref`, `tool`, `sub`, ...).
    pub fn not_found(member: &str, what: &str, id: &str) -> ErrorObject {
        ErrorObject::new(ErrorCode::NotFound, format!("there is no {what} {id:?}"))
            .with_data(member, id)
    }

    /// `conflict` with `data.reason` and `data.run`.
    pub fn conflict(reason: &str, run: &str, message: impl Into<String>) -> ErrorObject {
        ErrorObject::new(ErrorCode::Conflict, message)
            .with_data("reason", reason)
            .with_data("run", run)
    }

    /// `conflict` with `data.reason` `run_final` and the final status.
    pub fn run_final(run: &str, status: RunStatus) -> ErrorObject {
        conflict(
            "run_final",
            run,
            format!("run {run:?} has ended with status {status}"),
        )
        .with_data("status", status.as_str())
    }

    /// `validation_failed` with `data.stage` and `data.reason`.
    pub fn validation_failed(stage: &str, reason: impl Into<String>) -> ErrorObject {
        let reason = reason.into();
        ErrorObject::new(
            ErrorCode::ValidationFailed,
            format!("{stage} validation failed: {reason}"),
        )
        .with_data("stage", stage)
        .with_data("reason", reason)
    }

    /// `validation_failed` with `data.stage`, `data.path` and `data.reason`.
    pub fn validation_failed_at(stage: &str, path: &str, reason: impl Into<String>) -> ErrorObject {
        validation_failed(stage, reason).with_data("path", path)
    }

    /// `validation_failed` for a context builder nobody provides: at `start`, and for a model call
    /// whose builder is missing or was withdrawn during the run (sections 7.9 and 8.15).
    pub fn unknown_context_builder(name: &str) -> ErrorObject {
        validation_failed_at(
            "config",
            "/config/context/builder",
            format!("unknown context builder {name}"),
        )
    }

    /// `internal`.
    pub fn internal(message: impl Into<String>) -> ErrorObject {
        ErrorObject::new(ErrorCode::Internal, message)
    }

    /// `denied` with `data.source` (`policy`, `host`, `grants` or `previous`).
    pub fn denied(source: &str, message: impl Into<String>) -> ErrorObject {
        ErrorObject::new(ErrorCode::Denied, message).with_data("source", source)
    }

    /// `request_not_pending` with the REQUIRED `data.state`.
    pub fn request_not_pending(request: &str, state: &str) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::RequestNotPending,
            format!("request {request:?} is not pending: it is {state}"),
        )
        .with_data("state", state)
        .with_data("request", request)
    }

    /// `already_resolved`.
    pub fn already_resolved(request: &str) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::AlreadyResolved,
            format!("request {request:?} was already resolved with this response"),
        )
        .with_data("request", request)
    }

    /// `deadline_exceeded` with `data.deadline_ms`.
    pub fn deadline_exceeded(what: &str, deadline_ms: u64) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::DeadlineExceeded,
            format!("{what} did not finish within {deadline_ms} ms"),
        )
        .with_data("deadline_ms", deadline_ms)
    }

    /// `invalid_message` for a free-form value that nests deeper than `limit` levels (section
    /// 12, rule 8; revision 1.4): `data.path` the JSON Pointer of the first array or object past
    /// the limit (within the params of the operation, or within a decide reply), `data.reason`
    /// `too_deep` and `data.limit` the number of levels.
    pub fn too_deep(path: &str, limit: usize) -> ErrorObject {
        ErrorObject::invalid_message(
            format!("a value nests deeper than {limit} levels at {path:?}"),
            Some(path),
        )
        .with_data("reason", "too_deep")
        .with_data("limit", limit as u64)
    }

    /// `isolation_unavailable` for a tool (section 4.3; `data.reason` revision 1.4):
    /// `data.tool`, `data.isolation` the level it requires and `data.reason` why that level is
    /// not provided, [`machine`](crate::tool::IsolationReason::Machine) or
    /// [`not_contained`](crate::tool::IsolationReason::NotContained). For an unavailable kind
    /// of workspace use [`workspace_unavailable`].
    pub fn isolation_unavailable(
        tool: &str,
        isolation: IsolationLevel,
        reason: IsolationReason,
    ) -> ErrorObject {
        let message = match reason {
            IsolationReason::NotContained => format!(
                "{tool} requires the isolation level {}, and the process that serves it is not \
                 contained at that level",
                isolation.as_str()
            ),
            IsolationReason::Workspace => format!(
                "{tool} requires the isolation level {}, and its workspace is not available",
                isolation.as_str()
            ),
            _ => format!(
                "{tool} requires the isolation level {}, which this engine cannot provide",
                isolation.as_str()
            ),
        };
        ErrorObject::new(ErrorCode::IsolationUnavailable, message)
            .with_data("tool", tool)
            .with_data("isolation", isolation.as_str())
            .with_data("reason", reason.as_str())
    }

    /// `isolation_unavailable` with `data.reason` `workspace` and no `isolation` or `tool`: the
    /// kind of workspace a `start` asks for is not available here (sections 4.3 and 8.3,
    /// revision 1.4). `message` says which kind.
    pub fn workspace_unavailable(message: impl Into<String>) -> ErrorObject {
        ErrorObject::new(ErrorCode::IsolationUnavailable, message)
            .with_data("reason", IsolationReason::Workspace.as_str())
    }

    /// `cancelled`.
    pub fn cancelled(what: &str) -> ErrorObject {
        ErrorObject::new(ErrorCode::Cancelled, format!("{what} was cancelled"))
    }

    /// `validation_failed` for a `spawn` or `join` action (sections 4.3 and 10.11, revision
    /// 1.4): `data.stage` `input`, `data.path` into the action and `data.reason` one of the
    /// reasons of section 10.11 (`fan_out`, `duplicate_key`, `grant_not_held`,
    /// `unknown_controller`, `budget`, `run_exists`, `not_a_child`, `already_joined`,
    /// `too_large`). Callers add `bound`, `limit` and `size` where the reason has them.
    pub fn action_refused(path: &str, reason: &str, message: impl Into<String>) -> ErrorObject {
        ErrorObject::new(ErrorCode::ValidationFailed, message)
            .with_data("stage", "input")
            .with_data("path", path)
            .with_data("reason", reason)
    }

    /// `budget_exceeded` with `data.limit`, `data.max` and `data.used`.
    pub fn budget_exceeded(limit: &str, max: f64, used: f64) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::BudgetExceeded,
            format!("the run reached its limit {limit}"),
        )
        .with_data("limit", limit)
        .with_data("max", number(max))
        .with_data("used", number(used))
    }

    /// A JSON number for a quantity that is integral whenever it can be.
    pub fn number(value: f64) -> Value {
        if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
            if value >= 0.0 {
                Value::from(value as u64)
            } else {
                Value::from(value as i64)
            }
        } else {
            serde_json::Number::from_f64(value)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        }
    }
}

/// Setting `data` from a JSON object in one call.
pub(crate) trait WithDataObject {
    /// Replace `data` with the members of `data` (which must be an object; anything else is ignored).
    fn with_data_object(self, data: serde_json::Value) -> Self;
}

impl WithDataObject for ErrorObject {
    fn with_data_object(mut self, data: serde_json::Value) -> Self {
        if let serde_json::Value::Object(members) = data {
            self.data = Some(members);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::common::RunStatus;
    use reins_protocol::schema::Definition;

    use super::*;

    #[test]
    fn constructed_errors_follow_the_schema() {
        for error in [
            errors::not_found("run", "run", "run_9"),
            errors::conflict("run_owned", "run_1", "owned"),
            errors::run_final("run_1", RunStatus::Completed),
            errors::validation_failed("config", "no such tool"),
            errors::validation_failed_at("input", "/patch", "not a string"),
            errors::unknown_context_builder("project"),
            errors::internal("boom"),
            errors::denied("policy", "no"),
            errors::request_not_pending("req_1", "expired"),
            errors::already_resolved("req_1"),
            errors::deadline_exceeded("the call", 10),
            errors::cancelled("the call"),
            errors::budget_exceeded("max_cost_usd", 0.5, 0.75),
            errors::too_deep("/task/input/0", 100),
            errors::isolation_unavailable(
                "exec.run",
                reins_protocol::common::IsolationLevel::Sandbox,
                crate::tool::IsolationReason::Machine,
            ),
            errors::isolation_unavailable(
                "boxed",
                reins_protocol::common::IsolationLevel::Process,
                crate::tool::IsolationReason::NotContained,
            ),
            errors::workspace_unavailable("workspaces of kind x_cloud are not available here"),
            errors::action_refused("/runs/0", "not_a_child", "the run r is not a child"),
            errors::action_refused("/children", "fan_out", "too many")
                .with_data("bound", "children.per_spawn")
                .with_data("limit", 8)
                .with_data("size", 9),
            errors::budget_exceeded("max_steps", 40.0, 40.0).with_data("reserved", 12),
        ] {
            Definition::ERROR
                .validate(&error.to_value())
                .unwrap_or_else(|issues| panic!("{error}: {issues:?}"));
        }
        let error = Error::from(errors::request_not_pending("req_1", "resolved"));
        assert_eq!(error.code(), &ErrorCode::RequestNotPending);
        assert_eq!(error.data_member("state").unwrap(), "resolved");
        assert_eq!(errors::number(3.0), Value::from(3));
        assert_eq!(errors::number(0.5), serde_json::json!(0.5));
        let refused = errors::isolation_unavailable(
            "boxed",
            reins_protocol::common::IsolationLevel::Process,
            crate::tool::IsolationReason::NotContained,
        );
        assert_eq!(
            refused.data,
            serde_json::json!({"tool": "boxed", "isolation": "process", "reason": "not_contained"})
                .as_object()
                .cloned()
        );
        assert_eq!(
            errors::workspace_unavailable("no").data,
            serde_json::json!({"reason": "workspace"})
                .as_object()
                .cloned()
        );
        let deep = errors::too_deep("/input/0", 100);
        assert_eq!(deep.code, ErrorCode::InvalidMessage);
        assert_eq!(
            deep.data,
            serde_json::json!({"path": "/input/0", "reason": "too_deep", "limit": 100})
                .as_object()
                .cloned()
        );
    }
}
