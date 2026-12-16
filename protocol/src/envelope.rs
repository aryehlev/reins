//! What every message has in common: the member `v`, extension members, and the two reply
//! shapes that are not specific to one contract (the result reply and the error reply).

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, DeserializeOwned, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::error::ErrorObject;
use crate::ident::MessageId;
use crate::PROTOCOL_VERSION;

/// The member `v` of a message: protocol major version 1.
///
/// The type has one value. It serializes as the integer `1` and deserializes from nothing else,
/// so a typed message is a version 1 message by construction. A line with another `v` never
/// reaches a typed message: the codec answers it with `unsupported_version` first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Version;

impl Version {
    /// The version as a number.
    pub const fn number(self) -> u32 {
        PROTOCOL_VERSION
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(PROTOCOL_VERSION)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let version: u64 = crate::serde_util::int(deserializer)?;
        if version == u64::from(PROTOCOL_VERSION) {
            Ok(Version)
        } else {
            Err(de::Error::custom(format_args!(
                "unsupported protocol version {version}, expected {PROTOCOL_VERSION}"
            )))
        }
    }
}

/// A member name was used as an extension member but does not start with `x_`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not an extension member name: extension members start with `x_`")]
pub struct NotAnExtension(String);

/// Extension members of an object: the members whose names start with `x_`.
///
/// The top-level object of every message, every host-facing event and the top-level object of
/// the run configuration accept such members (section 2.5). A receiver ignores the ones it does
/// not understand; this type keeps them, so that a message read and written again is unchanged.
///
/// When used as a flattened member (which is how every message type uses it), deserialization
/// fails on a member that is neither defined by the message nor an extension. That gives the
/// typed messages the strictness of the schemas: unknown members are errors, `x_` members are not.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extensions(BTreeMap<String, Value>);

impl Extensions {
    /// No extension members.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether there are no extension members.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Number of extension members.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The value of one extension member.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    /// Set an extension member. The name must start with `x_`. Returns the previous value.
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        value: impl Into<Value>,
    ) -> Result<Option<Value>, NotAnExtension> {
        let name = name.into();
        if name.starts_with("x_") {
            Ok(self.0.insert(name, value.into()))
        } else {
            Err(NotAnExtension(name))
        }
    }

    /// Remove an extension member.
    pub fn remove(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name)
    }

    /// The extension members in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(name, value)| (name.as_str(), value))
    }
}

impl Serialize for Extensions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(&self.0)
    }
}

impl<'de> Deserialize<'de> for Extensions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ExtensionsVisitor;

        impl<'de> Visitor<'de> for ExtensionsVisitor {
            type Value = Extensions;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("extension members (names that start with `x_`)")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Extensions, A::Error> {
                let mut members = BTreeMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    if !name.starts_with("x_") {
                        return Err(de::Error::custom(format_args!("unknown member `{name}`")));
                    }
                    members.insert(name, map.next_value::<Value>()?);
                }
                Ok(Extensions(members))
            }
        }

        deserializer.deserialize_map(ExtensionsVisitor)
    }
}

/// An object without members: `{}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

/// The body of a failed HTTP response (specification section 11.3): `{"error": <error object>}`,
/// without `v` and `id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    /// What went wrong.
    pub error: ErrorObject,
}

impl ErrorBody {
    /// The body that carries `error`.
    pub fn new(error: ErrorObject) -> Self {
        Self { error }
    }
}

impl From<ErrorReply> for ErrorBody {
    fn from(reply: ErrorReply) -> Self {
        Self { error: reply.error }
    }
}

/// A reply that reports the failure of a request, in any of the three contracts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorReply {
    /// Protocol version.
    pub v: Version,
    /// The `id` of the request.
    pub id: MessageId,
    /// What went wrong.
    pub error: ErrorObject,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl ErrorReply {
    /// The error reply to the request `id`.
    pub fn new(id: MessageId, error: ErrorObject) -> Self {
        Self {
            v: Version,
            id,
            error,
            extensions: Extensions::new(),
        }
    }
}

/// A request whose members travel in `params`: every host operation.
///
/// `O` is the constant `op` of the operation and `P` its parameters; see the aliases in
/// [`host`](crate::host), for example [`StartRequest`](crate::host::StartRequest). The requests
/// of the other two contracts (`decide`, `invoke`, and `hello` to a worker) carry their members
/// at the top level and have types of their own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request<O, P> {
    /// Protocol version.
    pub v: Version,
    /// Identifier of the request, unique among the requests its sender has sent on the connection.
    pub id: MessageId,
    /// The operation.
    pub op: O,
    /// The parameters of the operation.
    pub params: P,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl<O: Default, P> Request<O, P> {
    /// The request `id` with the given parameters.
    pub fn new(id: MessageId, params: P) -> Self {
        Self {
            v: Version,
            id,
            op: O::default(),
            params,
            extensions: Extensions::new(),
        }
    }
}

/// A successful reply with the payload form `result`.
///
/// Every host operation, and `hello` in both directions, is answered this way. The type of the
/// result depends on the request; see the aliases in [`host`](crate::host) and
/// [`adapter`](crate::adapter), for example [`StartReply`](crate::host::StartReply).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply<R> {
    /// Protocol version.
    pub v: Version,
    /// The `id` of the request.
    pub id: MessageId,
    /// The result of the operation.
    pub result: R,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl<R> Reply<R> {
    /// The reply to the request `id`.
    pub fn new(id: MessageId, result: R) -> Self {
        Self {
            v: Version,
            id,
            result,
            extensions: Extensions::new(),
        }
    }
}

/// What answers a request: the successful reply, or an error reply.
///
/// It serializes as whichever it holds. It deserializes as an error reply when the message has
/// the member `error`, and as the successful reply otherwise.
#[derive(Clone, Debug, PartialEq)]
pub enum Response<T> {
    /// The successful reply.
    Ok(T),
    /// The request failed.
    Error(ErrorReply),
}

impl<T> Response<T> {
    /// The response as a `Result`.
    // The error is the reply itself and is moved once; boxing it would only add an allocation.
    #[allow(clippy::result_large_err)]
    pub fn into_result(self) -> Result<T, ErrorReply> {
        match self {
            Response::Ok(reply) => Ok(reply),
            Response::Error(reply) => Err(reply),
        }
    }

    /// The error, when the request failed.
    pub fn error(&self) -> Option<&ErrorObject> {
        match self {
            Response::Ok(_) => None,
            Response::Error(reply) => Some(&reply.error),
        }
    }
}

impl<T> From<Result<T, ErrorReply>> for Response<T> {
    fn from(result: Result<T, ErrorReply>) -> Self {
        match result {
            Ok(reply) => Response::Ok(reply),
            Err(reply) => Response::Error(reply),
        }
    }
}

impl<T: Serialize> Serialize for Response<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Response::Ok(reply) => reply.serialize(serializer),
            Response::Error(reply) => reply.serialize(serializer),
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Response<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value.get("error").is_some() {
            ErrorReply::deserialize(value)
                .map(Response::Error)
                .map_err(de::Error::custom)
        } else {
            T::deserialize(value)
                .map(Response::Ok)
                .map_err(de::Error::custom)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn an_error_body_is_the_error_alone() {
        let reply = ErrorReply::new(
            "h1".parse().unwrap(),
            ErrorObject::new(ErrorCode::NotFound, "run run_404 does not exist"),
        );
        let body = ErrorBody::from(reply);
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            json!({"error": {"code": "not_found", "message": "run run_404 does not exist"}})
        );
        assert_eq!(body, ErrorBody::new(body.error.clone()));
        for bad in [
            json!({"v": 1, "error": {"code": "not_found", "message": "m"}}),
            json!({"error": {"code": "forbidden", "message": "m"}}),
            json!({"code": "not_found", "message": "m"}),
        ] {
            assert!(
                serde_json::from_value::<ErrorBody>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn version_is_one() {
        assert_eq!(serde_json::to_value(Version).unwrap(), json!(1));
        assert_eq!(
            serde_json::from_value::<Version>(json!(1)).unwrap(),
            Version
        );
        assert_eq!(
            serde_json::from_value::<Version>(json!(1.0)).unwrap(),
            Version
        );
        for bad in [
            json!(2),
            json!(0),
            json!("1"),
            json!(null),
            json!(1.5),
            json!(true),
        ] {
            assert!(
                serde_json::from_value::<Version>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        assert_eq!(Version.number(), 1);
    }

    #[test]
    fn extension_members_survive_and_other_members_are_errors() {
        let text = json!({"v": 1, "id": "call_3", "x_trace": "4bf92f35", "x_n": [1, {"a": null}], "error": {"code": "internal", "message": "m"}});
        let reply: ErrorReply = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(reply.extensions.len(), 2);
        assert_eq!(reply.extensions.get("x_trace"), Some(&json!("4bf92f35")));
        assert_eq!(serde_json::to_value(&reply).unwrap(), text);

        let unknown = json!({"v": 1, "id": "call_3", "trace": "4bf92f35", "error": {"code": "internal", "message": "m"}});
        let error = serde_json::from_value::<ErrorReply>(unknown).unwrap_err();
        assert!(
            error.to_string().contains("unknown member `trace`"),
            "{error}"
        );

        let two_forms = json!({"v": 1, "id": "call_3", "result": {}, "error": {"code": "internal", "message": "m"}});
        assert!(serde_json::from_value::<ErrorReply>(two_forms).is_err());
    }

    #[test]
    fn extensions_accept_only_x_names() {
        let mut extensions = Extensions::new();
        assert!(extensions.is_empty());
        assert_eq!(extensions.insert("x_a", 1).unwrap(), None);
        assert_eq!(extensions.insert("x_a", 2).unwrap(), Some(json!(1)));
        assert!(extensions.insert("a", 1).is_err());
        assert!(extensions.insert("X_a", 1).is_err());
        assert_eq!(
            extensions.iter().collect::<Vec<_>>(),
            vec![("x_a", &json!(2))]
        );
        assert_eq!(extensions.remove("x_a"), Some(json!(2)));
        assert!(extensions.is_empty());
    }

    #[test]
    fn a_response_is_a_reply_or_an_error_reply() {
        let ok: Response<Reply<Empty>> =
            serde_json::from_value(json!({"v": 1, "id": "h1", "result": {}})).unwrap();
        assert!(ok.error().is_none());
        assert!(ok.clone().into_result().is_ok());
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"v": 1, "id": "h1", "result": {}})
        );

        let text = json!({"v": 1, "id": "h1", "error": {"code": "conflict", "message": "m"}});
        let failed: Response<Reply<Empty>> = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(failed.error().unwrap().code, ErrorCode::Conflict);
        assert_eq!(serde_json::to_value(&failed).unwrap(), text);
        assert_eq!(Response::from(failed.clone().into_result()), failed);

        // More than one payload form is neither.
        let both = json!({"v": 1, "id": "h1", "result": {}, "error": {"code": "conflict", "message": "m"}});
        assert!(serde_json::from_value::<Response<Reply<Empty>>>(both).is_err());
    }

    #[test]
    fn requests_carry_op_and_params() {
        crate::serde_util::string_constant! {
            /// The `op` of a test request.
            PingOp = "ping"
        }
        assert_eq!(PingOp::VALUE, "ping");
        let request: Request<PingOp, Empty> = Request::new("h1".parse().unwrap(), Empty {});
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value,
            json!({"v": 1, "id": "h1", "op": "ping", "params": {}})
        );
        assert_eq!(
            serde_json::from_value::<Request<PingOp, Empty>>(value).unwrap(),
            request
        );
        let other = json!({"v": 1, "id": "h1", "op": "pong", "params": {}});
        assert!(serde_json::from_value::<Request<PingOp, Empty>>(other).is_err());
    }

    #[test]
    fn replies_round_trip() {
        let reply = Reply::new("h1".parse().unwrap(), Empty {});
        let value = serde_json::to_value(&reply).unwrap();
        assert_eq!(value, json!({"v": 1, "id": "h1", "result": {}}));
        assert_eq!(
            serde_json::from_value::<Reply<Empty>>(value).unwrap(),
            reply
        );
        assert!(serde_json::from_value::<Reply<Empty>>(
            json!({"v": 1, "id": "h1", "result": {"a": 1}})
        )
        .is_err());
        assert!(
            serde_json::from_value::<Reply<Empty>>(json!({"v": 2, "id": "h1", "result": {}}))
                .is_err()
        );

        let error = ErrorReply::new(
            "h1".parse().unwrap(),
            ErrorObject::new(ErrorCode::NotFound, "no such run"),
        );
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({"v": 1, "id": "h1", "error": {"code": "not_found", "message": "no such run"}})
        );
    }
}
