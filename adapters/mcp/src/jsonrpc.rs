//! JSON-RPC 2.0 messages as MCP uses them on stdio: one message per line.

use serde_json::{json, Map, Value};

/// JSON-RPC: the method does not exist.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC: invalid method parameters. MCP uses it for an unknown tool and for arguments the
/// server refuses.
pub(crate) const INVALID_PARAMS: i64 = -32602;
/// MCP 2026-07-28: the server does not support the requested protocol version.
pub(crate) const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
/// MCP 2026-07-28: the request lacks a client capability the server requires.
pub(crate) const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;
/// MCP 2026-07-28: a transport header contradicts the request body (Streamable HTTP).
pub(crate) const HEADER_MISMATCH: i64 = -32020;

/// An error response.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    /// The error as a JSON value, for `data.rpc_error` of a Reins error.
    pub fn to_value(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }

    /// Whether the code is one of the errors MCP 2026-07-28 defines, which identify a modern
    /// server when it answers the version probe.
    pub fn is_modern(&self) -> bool {
        matches!(
            self.code,
            UNSUPPORTED_PROTOCOL_VERSION | MISSING_REQUIRED_CLIENT_CAPABILITY | HEADER_MISMATCH
        )
    }
}

/// A message received from a server.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Incoming {
    /// A response: its `id` and its result or error.
    Response {
        id: Value,
        outcome: Result<Value, RpcError>,
    },
    /// A response that cannot be used: both or neither of `result` and `error`, or an `error`
    /// that is not an error object. Only the request it answers fails.
    BadResponse { id: Value, reason: String },
    /// A request from the server.
    Request {
        id: Value,
        method: String,
        params: Option<Value>,
    },
    /// A notification from the server.
    Notification {
        method: String,
        params: Option<Value>,
    },
}

/// Classify one JSON value read from the server. `Err` when it is not a JSON-RPC 2.0 message at
/// all: a fault of the connection.
pub(crate) fn classify(value: Value) -> Result<Incoming, String> {
    let Value::Object(mut message) = value else {
        return Err(format!(
            "a message is a JSON object, not {}",
            kind_of(&value)
        ));
    };
    if message.get("jsonrpc") != Some(&Value::String("2.0".to_owned())) {
        return Err("the message lacks \"jsonrpc\": \"2.0\"".to_owned());
    }
    let id = message.remove("id");
    if let Some(id) = &id {
        if !(id.is_string() || id.is_i64() || id.is_u64() || id.is_null()) {
            return Err(format!("the id is a JSON {}", kind_of(id)));
        }
    }
    match message.remove("method") {
        Some(Value::String(method)) => {
            let params = message.remove("params");
            if let Some(params) = &params {
                if !(params.is_object() || params.is_array()) {
                    return Err(format!(
                        "the params of {method:?} are a JSON {}",
                        kind_of(params)
                    ));
                }
            }
            match id {
                Some(Value::Null) => Err(format!("the request {method:?} has a null id")),
                Some(id) => Ok(Incoming::Request { id, method, params }),
                None => Ok(Incoming::Notification { method, params }),
            }
        }
        Some(other) => Err(format!("the method is a JSON {}", kind_of(&other))),
        None => {
            let Some(id) = id else {
                return Err("the message has neither a method nor an id".to_owned());
            };
            let result = message.remove("result");
            let error = message.remove("error");
            match (result, error) {
                (Some(result), None) => Ok(Incoming::Response {
                    id,
                    outcome: Ok(result),
                }),
                (None, Some(error)) => match rpc_error(error) {
                    Ok(error) => Ok(Incoming::Response {
                        id,
                        outcome: Err(error),
                    }),
                    Err(reason) => Ok(Incoming::BadResponse { id, reason }),
                },
                (Some(_), Some(_)) => Ok(Incoming::BadResponse {
                    id,
                    reason: "the response has both a result and an error".to_owned(),
                }),
                (None, None) => Ok(Incoming::BadResponse {
                    id,
                    reason: "the response has neither a result nor an error".to_owned(),
                }),
            }
        }
    }
}

fn rpc_error(error: Value) -> Result<RpcError, String> {
    let Value::Object(mut error) = error else {
        return Err("the error of the response is not an object".to_owned());
    };
    let code = error
        .get("code")
        .and_then(Value::as_i64)
        .ok_or("the error of the response has no integer code")?;
    let message = match error.remove("message") {
        Some(Value::String(message)) => message,
        _ => return Err("the error of the response has no message string".to_owned()),
    };
    Ok(RpcError {
        code,
        message,
        data: error.remove("data"),
    })
}

/// The JSON type of a value, for messages.
pub(crate) fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// A request line, with its line feed.
pub(crate) fn request(id: u64, method: &str, params: Map<String, Value>) -> String {
    line(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
}

/// A notification line, with its line feed.
pub(crate) fn notification(method: &str, params: Option<Map<String, Value>>) -> String {
    match params {
        Some(params) => line(&json!({"jsonrpc": "2.0", "method": method, "params": params})),
        None => line(&json!({"jsonrpc": "2.0", "method": method})),
    }
}

/// A response line, with its line feed.
pub(crate) fn response(id: &Value, result: Value) -> String {
    line(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// An error response line, with its line feed.
pub(crate) fn error_response(id: &Value, code: i64, message: &str) -> String {
    line(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
}

fn line(message: &Value) -> String {
    // serde_json escapes every control character inside strings, so the text holds no raw line
    // feed: one message is one line.
    let mut text = message.to_string();
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_requests_and_notifications_are_told_apart() {
        assert_eq!(
            classify(json!({"jsonrpc": "2.0", "id": 3, "result": {"x": 1}})).unwrap(),
            Incoming::Response {
                id: json!(3),
                outcome: Ok(json!({"x": 1}))
            }
        );
        assert_eq!(
            classify(json!({"jsonrpc": "2.0", "id": 3, "error": {"code": -32602, "message": "no", "data": 7}}))
                .unwrap(),
            Incoming::Response {
                id: json!(3),
                outcome: Err(RpcError {
                    code: -32602,
                    message: "no".to_owned(),
                    data: Some(json!(7))
                })
            }
        );
        assert!(matches!(
            classify(json!({"jsonrpc": "2.0", "id": "a", "method": "ping"})).unwrap(),
            Incoming::Request { .. }
        ));
        assert!(matches!(
            classify(json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}}))
                .unwrap(),
            Incoming::Notification { .. }
        ));
    }

    #[test]
    fn a_broken_response_fails_only_its_request() {
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "result": 1, "error": {"code": 1, "message": "x"}}),
            json!({"jsonrpc": "2.0", "id": 1}),
            json!({"jsonrpc": "2.0", "id": 1, "error": "bad"}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": "x", "message": "x"}}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 1}}),
        ] {
            assert!(
                matches!(classify(message.clone()), Ok(Incoming::BadResponse { .. })),
                "{message}"
            );
        }
    }

    #[test]
    fn what_is_not_json_rpc_is_a_fault() {
        for message in [
            json!([1]),
            json!("text"),
            json!({"id": 1, "result": 1}),
            json!({"jsonrpc": "1.0", "id": 1, "result": 1}),
            json!({"jsonrpc": "2.0", "id": 1.5, "result": 1}),
            json!({"jsonrpc": "2.0", "id": {}, "result": 1}),
            json!({"jsonrpc": "2.0", "method": 5}),
            json!({"jsonrpc": "2.0", "method": "x", "params": 5}),
            json!({"jsonrpc": "2.0", "id": null, "method": "x"}),
            json!({"jsonrpc": "2.0"}),
        ] {
            assert!(classify(message.clone()).is_err(), "{message}");
        }
    }

    #[test]
    fn lines_are_single_lines() {
        let text = request(
            1,
            "tools/call",
            json!({"text": "a\nb\r\u{2028}"})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert!(text.ends_with('\n'));
        assert!(!text[..text.len() - 1].contains('\n'));
        assert!(!text.contains('\r'));
    }
}
