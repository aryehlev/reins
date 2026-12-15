//! The structured error object and the closed registry of error codes (specification section 4).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::common::ProtocolRange;
use crate::ident::{checked_string, is_extension_word};

checked_string! {
    /// An application-defined error code: `^x_[a-z0-9_]{1,62}$`.
    ///
    /// Only a controller in a `fail` action and a tool in an error reply may introduce one. The
    /// runtime passes it through unchanged.
    ApplicationCode, kind = "application error code", expected = "x_ followed by 1 to 62 of a-z 0-9 _", check = is_extension_word
}

/// A string is neither a code of the version 1 registry nor an application-defined code.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown error code {0:?}: not in the version 1 registry and not an application code (x_...)"
)]
pub struct UnknownErrorCode(String);

macro_rules! error_codes {
    ($( $(#[$meta:meta])* $variant:ident = $text:literal, )*) => {
        /// An error code: a member of the closed version 1 registry, or an application-defined
        /// code that starts with `x_`.
        ///
        /// Programs branch on the code, and on the members of `data` the specification defines
        /// for it, never on the message.
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub enum ErrorCode {
            $( $(#[$meta])* $variant, )*
            /// An application-defined code (`x_...`), valid only in `fail` actions and in errors
            /// returned by tools.
            Application(ApplicationCode),
        }

        impl ErrorCode {
            /// Every code of the version 1 registry, in the order of the specification.
            pub const REGISTRY: &'static [ErrorCode] = &[$( ErrorCode::$variant, )*];

            /// The code as it appears on the wire.
            pub fn as_str(&self) -> &str {
                match self {
                    $( ErrorCode::$variant => $text, )*
                    ErrorCode::Application(code) => code.as_str(),
                }
            }

            fn from_registry(code: &str) -> Option<ErrorCode> {
                match code {
                    $( $text => Some(ErrorCode::$variant), )*
                    _ => None,
                }
            }
        }
    };
}

error_codes! {
    /// The message is malformed, has a wrong type, a missing or unknown member, or more than one
    /// payload form.
    InvalidMessage = "invalid_message",
    /// `v` is not spoken by the receiver, or the `hello` ranges do not overlap.
    UnsupportedVersion = "unsupported_version",
    /// The receiver does not know the `op`.
    UnsupportedOp = "unsupported_op",
    /// A decision proposes an action type that is unknown or not negotiated.
    UnsupportedAction = "unsupported_action",
    /// Something requires a protocol capability that was not negotiated, or an `invoke` names an
    /// adapter capability the receiver does not provide.
    UnsupportedCapability = "unsupported_capability",
    /// A reply's `id` matches no request that is in flight or was closed by a deadline or a
    /// cancellation.
    MismatchedReply = "mismatched_reply",
    /// A run, pending request, subscription, artifact, tool, model role, controller, worker or
    /// workspace does not exist.
    NotFound = "not_found",
    /// The operation does not fit the current state.
    Conflict = "conflict",
    /// A workspace operation was based on a revision or a file hash that is no longer current.
    StaleRevision = "stale_revision",
    /// `resolve` names a request that is no longer pending, and the response is not a repetition
    /// of the recorded one.
    RequestNotPending = "request_not_pending",
    /// `resolve` repeats the response that was already recorded. A host can treat it as success.
    AlreadyResolved = "already_resolved",
    /// A pending request reached its deadline. The action did not run.
    RequestExpired = "request_expired",
    /// Something an approval was bound to changed. The action did not run.
    RequestInvalidated = "request_invalidated",
    /// Policy, the grants or the host refused the action. Final for that exact action in that run.
    Denied = "denied",
    /// A limit of the run was reached.
    BudgetExceeded = "budget_exceeded",
    /// A request was not answered within its deadline.
    DeadlineExceeded = "deadline_exceeded",
    /// The work stopped because the run or the call was cancelled.
    Cancelled = "cancelled",
    /// The tool requires an isolation level this runtime cannot provide here.
    IsolationUnavailable = "isolation_unavailable",
    /// Content failed a declared schema or a semantic check.
    ValidationFailed = "validation_failed",
    /// `finish` was rejected: required evidence is missing for the candidate revision.
    VerificationFailed = "verification_failed",
    /// The tool ran and failed, or its adapter broke.
    ToolFailed = "tool_failed",
    /// The model adapter could not produce output.
    ModelFailed = "model_failed",
    /// The controller did not produce an acceptable decision. The run fails.
    ControllerFailed = "controller_failed",
    /// An effect that is not idempotent started, its result was not recorded, and reconciliation
    /// could not determine what happened. It must not be retried blindly.
    UnknownOutcome = "unknown_outcome",
    /// A remote worker used a lease that is no longer valid.
    LeaseExpired = "lease_expired",
    /// The transport credentials are missing or invalid, or the identity may not perform the
    /// operation.
    Unauthorized = "unauthorized",
    /// The controller gave up. Conventional code of a `fail` action.
    Blocked = "blocked",
    /// An unexpected failure inside the emitter.
    Internal = "internal",
}

impl ErrorCode {
    /// Build an application-defined code. Fails unless `code` matches `^x_[a-z0-9_]{1,62}$`.
    pub fn application(code: impl Into<String>) -> Result<ErrorCode, crate::ident::SyntaxError> {
        ApplicationCode::new(code).map(ErrorCode::Application)
    }

    /// Whether the code is application-defined (`x_...`) rather than a member of the registry.
    pub fn is_application(&self) -> bool {
        matches!(self, ErrorCode::Application(_))
    }

    /// The HTTP status a failed operation with this code is reported with (section 11).
    pub fn http_status(&self) -> u16 {
        match self {
            ErrorCode::InvalidMessage
            | ErrorCode::UnsupportedVersion
            | ErrorCode::UnsupportedOp
            | ErrorCode::UnsupportedAction
            | ErrorCode::UnsupportedCapability => 400,
            ErrorCode::Unauthorized => 401,
            ErrorCode::NotFound => 404,
            ErrorCode::Conflict
            | ErrorCode::StaleRevision
            | ErrorCode::RequestNotPending
            | ErrorCode::AlreadyResolved
            | ErrorCode::MismatchedReply
            | ErrorCode::Cancelled => 409,
            ErrorCode::LeaseExpired => 410,
            ErrorCode::ValidationFailed | ErrorCode::IsolationUnavailable => 422,
            ErrorCode::DeadlineExceeded => 504,
            _ => 500,
        }
    }

    /// Whether the runtime passes this code through unchanged when a tool returns it
    /// (section 4.4). Any other code is delivered to the controller as `tool_failed`.
    pub fn allowed_from_tool(&self) -> bool {
        matches!(
            self,
            ErrorCode::ToolFailed
                | ErrorCode::ValidationFailed
                | ErrorCode::StaleRevision
                | ErrorCode::NotFound
                | ErrorCode::Cancelled
                | ErrorCode::IsolationUnavailable
                | ErrorCode::Internal
                | ErrorCode::Application(_)
        )
    }

    /// Whether the runtime passes this code through unchanged when a model adapter returns it
    /// (section 4.4). Any other code is delivered to the controller as `model_failed`.
    pub fn allowed_from_model(&self) -> bool {
        matches!(
            self,
            ErrorCode::ModelFailed
                | ErrorCode::ValidationFailed
                | ErrorCode::Cancelled
                | ErrorCode::Internal
                | ErrorCode::Application(_)
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ErrorCode {
    type Err = UnknownErrorCode;

    fn from_str(code: &str) -> Result<ErrorCode, UnknownErrorCode> {
        if let Some(known) = ErrorCode::from_registry(code) {
            return Ok(known);
        }
        ApplicationCode::new(code)
            .map(ErrorCode::Application)
            .map_err(|_| UnknownErrorCode(code.chars().take(80).collect()))
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = String::deserialize(deserializer)?;
        code.parse().map_err(serde::de::Error::custom)
    }
}

/// The structured error object.
///
/// It appears wherever a failure is reported: in error replies, controller events, host-facing
/// events, results and `fail` actions. The schema definition is `Error`; the Rust name avoids a
/// clash with `std::error::Error`, which this type implements.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorObject {
    /// What went wrong, for programs.
    pub code: ErrorCode,
    /// Human-readable explanation. It must not contain credentials.
    pub message: String,
    /// True when repeating the same request may succeed. Absent means false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    /// Machine-readable details. The specification defines members per code (section 4.3);
    /// anything else is free-form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
}

impl ErrorObject {
    /// An error with a code and a message and nothing else.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: None,
            data: None,
        }
    }

    /// Set one member of `data`.
    #[must_use]
    pub fn with_data(mut self, member: impl Into<String>, value: impl Into<Value>) -> Self {
        self.data
            .get_or_insert_with(Map::new)
            .insert(member.into(), value.into());
        self
    }

    /// Set `retryable`.
    #[must_use]
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    /// Record the error that caused this one in `data.cause`.
    #[must_use]
    pub fn with_cause(self, cause: &ErrorObject) -> Self {
        self.with_data("cause", cause.to_value())
    }

    /// Whether repeating the same request may succeed. An absent `retryable` means false.
    pub fn is_retryable(&self) -> bool {
        self.retryable.unwrap_or(false)
    }

    /// One member of `data`.
    pub fn data_member(&self, member: &str) -> Option<&Value> {
        self.data.as_ref()?.get(member)
    }

    /// The error recorded in `data.cause`, when there is one and it is a well-formed error object.
    pub fn cause(&self) -> Option<ErrorObject> {
        ErrorObject::deserialize(self.data_member("cause")?).ok()
    }

    /// The error as a JSON value.
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "code".to_owned(),
            Value::String(self.code.as_str().to_owned()),
        );
        object.insert("message".to_owned(), Value::String(self.message.clone()));
        if let Some(retryable) = self.retryable {
            object.insert("retryable".to_owned(), Value::Bool(retryable));
        }
        if let Some(data) = &self.data {
            object.insert("data".to_owned(), Value::Object(data.clone()));
        }
        Value::Object(object)
    }

    /// `invalid_message`. `path` is a JSON Pointer to the offending member, when one is known.
    pub fn invalid_message(message: impl Into<String>, path: Option<&str>) -> Self {
        let error = Self::new(ErrorCode::InvalidMessage, message);
        match path {
            Some(path) => error.with_data("path", path),
            None => error,
        }
    }

    /// `unsupported_version`, with the `v` that was received and the emitter's own range.
    pub fn unsupported_version(received: u64, supported: ProtocolRange) -> Self {
        Self::new(
            ErrorCode::UnsupportedVersion,
            format!("protocol version {received} is not supported"),
        )
        .with_data("received", received)
        .with_data(
            "supported",
            serde_json::json!({"min": supported.min, "max": supported.max}),
        )
    }

    /// `unsupported_op`, with the unknown `op`.
    pub fn unsupported_op(op: &str) -> Self {
        Self::new(
            ErrorCode::UnsupportedOp,
            format!("unknown operation {op:?}"),
        )
        .with_data("op", op)
    }

    /// `unsupported_action`, with the action type that is unknown or was not negotiated.
    pub fn unsupported_action(action_type: &Value) -> Self {
        let shown = match action_type {
            Value::String(name) => format!("{name:?}"),
            other => other.to_string(),
        };
        Self::new(
            ErrorCode::UnsupportedAction,
            format!("action type {shown} is unknown or was not negotiated"),
        )
        .with_data("type", action_type.clone())
    }

    /// `unsupported_capability`, with the protocol or adapter capability that is missing.
    pub fn unsupported_capability(capability: &str, what: &str) -> Self {
        Self::new(
            ErrorCode::UnsupportedCapability,
            format!("{what} requires the capability {capability:?}, which was not negotiated"),
        )
        .with_data("capability", capability)
    }

    /// `controller_failed`, wrapping the cause that made the decision unacceptable (section 6.5).
    pub fn controller_failed(cause: &ErrorObject) -> Self {
        Self::new(
            ErrorCode::ControllerFailed,
            format!(
                "the controller did not produce an acceptable decision: {}",
                cause.message
            ),
        )
        .with_cause(cause)
    }

    /// What the runtime turns a tool's error reply into (section 4.4): the error itself when its
    /// code is one a tool may use, otherwise `tool_failed` with the original in `data.cause`.
    #[must_use]
    pub fn from_tool(self) -> Self {
        if self.code.allowed_from_tool() {
            self
        } else {
            self.wrapped(ErrorCode::ToolFailed, "tool")
        }
    }

    /// What the runtime turns a model adapter's error reply into (section 4.4): the error itself
    /// when its code is one a model adapter may use, otherwise `model_failed` with the original
    /// in `data.cause`.
    #[must_use]
    pub fn from_model(self) -> Self {
        if self.code.allowed_from_model() {
            self
        } else {
            self.wrapped(ErrorCode::ModelFailed, "model adapter")
        }
    }

    fn wrapped(self, code: ErrorCode, emitter: &str) -> Self {
        let mut wrapper = Self::new(
            code,
            format!(
                "the {emitter} failed with the reserved code {}: {}",
                self.code, self.message
            ),
        );
        wrapper.retryable = self.retryable;
        wrapper.with_cause(&self)
    }
}

impl fmt::Display for ErrorObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ErrorObject {}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn registry_has_twenty_eight_codes_that_round_trip() {
        assert_eq!(ErrorCode::REGISTRY.len(), 28);
        for code in ErrorCode::REGISTRY {
            assert_eq!(&code.as_str().parse::<ErrorCode>().unwrap(), code);
            assert!(!code.is_application());
            assert_eq!(serde_json::to_value(code).unwrap(), json!(code.as_str()));
            assert_eq!(
                &serde_json::from_value::<ErrorCode>(json!(code.as_str())).unwrap(),
                code
            );
        }
    }

    #[test]
    fn application_codes_are_the_only_escape() {
        let code: ErrorCode = "x_corpus_missing".parse().unwrap();
        assert!(code.is_application());
        assert_eq!(code.as_str(), "x_corpus_missing");
        assert_eq!(code, ErrorCode::application("x_corpus_missing").unwrap());
        for bad in [
            "corpus_missing",
            "x_",
            "X_a",
            "x_Upper",
            "Invalid_message",
            "",
            "internal ",
        ] {
            assert!(bad.parse::<ErrorCode>().is_err(), "{bad:?}");
            assert!(
                serde_json::from_value::<ErrorCode>(json!(bad)).is_err(),
                "{bad:?}"
            );
        }
        assert!(ErrorCode::application("blocked").is_err());
    }

    #[test]
    fn http_statuses_follow_section_11() {
        let expected = [
            ("invalid_message", 400),
            ("unsupported_version", 400),
            ("unsupported_op", 400),
            ("unsupported_action", 400),
            ("unsupported_capability", 400),
            ("unauthorized", 401),
            ("not_found", 404),
            ("conflict", 409),
            ("stale_revision", 409),
            ("request_not_pending", 409),
            ("already_resolved", 409),
            ("mismatched_reply", 409),
            ("cancelled", 409),
            ("lease_expired", 410),
            ("validation_failed", 422),
            ("isolation_unavailable", 422),
            ("deadline_exceeded", 504),
            ("denied", 500),
            ("budget_exceeded", 500),
            ("internal", 500),
            ("x_anything", 500),
        ];
        for (code, status) in expected {
            assert_eq!(
                code.parse::<ErrorCode>().unwrap().http_status(),
                status,
                "{code}"
            );
        }
    }

    #[test]
    fn error_object_builders() {
        let error = ErrorObject::unsupported_version(2, ProtocolRange { min: 1, max: 1 });
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({
                "code": "unsupported_version",
                "message": "protocol version 2 is not supported",
                "data": {"received": 2, "supported": {"min": 1, "max": 1}}
            })
        );
        assert_eq!(serde_json::to_value(&error).unwrap(), error.to_value());
        assert!(!error.is_retryable());

        let error = ErrorObject::invalid_message("bad", Some("/action/type")).with_retryable(true);
        assert_eq!(error.data_member("path"), Some(&json!("/action/type")));
        assert!(error.is_retryable());
        assert_eq!(error.to_string(), "invalid_message: bad");
        assert_eq!(serde_json::to_value(&error).unwrap(), error.to_value());

        assert_eq!(
            ErrorObject::unsupported_op("frobnicate").data_member("op"),
            Some(&json!("frobnicate"))
        );
        assert_eq!(
            ErrorObject::unsupported_action(&json!("teleport")).data_member("type"),
            Some(&json!("teleport"))
        );
        assert_eq!(
            ErrorObject::unsupported_action(&json!(7)).data_member("type"),
            Some(&json!(7))
        );
        assert_eq!(
            ErrorObject::unsupported_capability("emit", "the member `emit`")
                .data_member("capability"),
            Some(&json!("emit"))
        );
    }

    #[test]
    fn unknown_members_are_rejected() {
        let result: Result<ErrorObject, _> =
            serde_json::from_value(json!({"code": "internal", "message": "x", "stack": "..."}));
        assert!(result.is_err());
        let result: Result<ErrorObject, _> = serde_json::from_value(json!({"code": "internal"}));
        assert!(result.is_err());
        let result: Result<ErrorObject, _> =
            serde_json::from_value(json!({"code": "internal", "message": "x", "data": []}));
        assert!(result.is_err());
    }

    #[test]
    fn adapter_errors_cannot_imitate_the_runtime() {
        let denied = ErrorObject::new(ErrorCode::Denied, "no").with_retryable(true);
        let from_tool = denied.clone().from_tool();
        assert_eq!(from_tool.code, ErrorCode::ToolFailed);
        assert_eq!(from_tool.cause(), Some(denied.clone()));
        assert_eq!(from_tool.retryable, Some(true));

        let from_model = denied.clone().from_model();
        assert_eq!(from_model.code, ErrorCode::ModelFailed);
        assert_eq!(from_model.cause(), Some(denied));

        for code in [
            "tool_failed",
            "validation_failed",
            "stale_revision",
            "not_found",
            "cancelled",
            "isolation_unavailable",
            "internal",
            "x_own",
        ] {
            let error = ErrorObject::new(code.parse().unwrap(), "m");
            assert_eq!(error.clone().from_tool(), error, "{code}");
        }
        for code in [
            "model_failed",
            "validation_failed",
            "cancelled",
            "internal",
            "x_own",
        ] {
            let error = ErrorObject::new(code.parse().unwrap(), "m");
            assert_eq!(error.clone().from_model(), error, "{code}");
        }
        for code in [
            "tool_failed",
            "stale_revision",
            "not_found",
            "budget_exceeded",
            "request_expired",
        ] {
            let error = ErrorObject::new(code.parse().unwrap(), "m");
            assert_eq!(error.from_model().code, ErrorCode::ModelFailed, "{code}");
        }
    }

    #[test]
    fn controller_failed_records_the_cause() {
        let cause = ErrorObject::unsupported_action(&json!("teleport"));
        let failed = ErrorObject::controller_failed(&cause);
        assert_eq!(failed.code, ErrorCode::ControllerFailed);
        assert_eq!(failed.cause(), Some(cause));
    }
}
