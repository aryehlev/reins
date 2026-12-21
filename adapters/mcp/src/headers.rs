//! The request headers of the Streamable HTTP transport that mirror the body (MCP 2026-07-28,
//! Streamable HTTP, "Standard Request Headers" and "Custom Headers from Tool Parameters"): the
//! value encoding, and the tool parameters annotated with `x-mcp-header`.
//!
//! Nothing here needs the HTTP client, so the rules are checked (and unit tested) in every build.

use std::borrow::Cow;
use std::collections::BTreeSet;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{Map, Value};

/// The prefix of a base64-encoded header value.
const SENTINEL_PREFIX: &str = "=?base64?";
/// The suffix of a base64-encoded header value.
const SENTINEL_SUFFIX: &str = "?=";
/// The largest integer a mirrored integer parameter may hold: 2^53 - 1.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// A header value as the transport sends it: the value itself when it is plain visible ASCII
/// (spaces inside allowed) without leading or trailing whitespace and does not look like the
/// sentinel form; otherwise `=?base64?<base64 of the UTF-8 bytes>?=`.
pub fn encode_header_value(value: &str) -> Cow<'_, str> {
    let plain = value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        && !value.starts_with(' ')
        && !value.ends_with(' ')
        && !(value.starts_with(SENTINEL_PREFIX) && value.ends_with(SENTINEL_SUFFIX));
    if plain {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(format!(
            "{SENTINEL_PREFIX}{}{SENTINEL_SUFFIX}",
            STANDARD.encode(value.as_bytes())
        ))
    }
}

/// Whether `name` is an HTTP field-name token (`1*tchar`, RFC 9110 section 5.6.2).
pub(crate) fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// A tool parameter mirrored into a header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeaderParam {
    /// The `x-mcp-header` value: the header is `Mcp-Param-<name>`.
    pub name: String,
    /// The chain of `properties` keys that leads to the parameter.
    pub path: Vec<String>,
    /// Its JSON type: `string`, `integer` or `boolean`.
    pub kind: ParamKind,
}

/// The type of a mirrored parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParamKind {
    String,
    Integer,
    Boolean,
}

/// Keywords whose value is a schema.
const SCHEMA_KEYWORDS: &[&str] = &[
    "items",
    "additionalItems",
    "contains",
    "additionalProperties",
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
    "unevaluatedItems",
    "unevaluatedProperties",
];
/// Keywords whose value is an array of schemas.
const SCHEMA_ARRAY_KEYWORDS: &[&str] = &["prefixItems", "allOf", "anyOf", "oneOf"];
/// Keywords whose value maps names to schemas (other than `properties`).
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "patternProperties",
    "dependentSchemas",
    "$defs",
    "definitions",
];

/// The parameters of an input schema that are annotated with `x-mcp-header`, or why the tool
/// cannot be offered over HTTP: an annotation that is not a token, not unique (ignoring case),
/// on a type other than `string`, `integer` or `boolean`, or not reachable from the root through
/// `properties` alone.
pub(crate) fn header_params(schema: &Value) -> Result<Vec<HeaderParam>, String> {
    let mut found = Vec::new();
    walk(schema, &mut Vec::new(), true, &mut found)?;
    let mut seen = BTreeSet::new();
    for param in &found {
        if !seen.insert(param.name.to_ascii_lowercase()) {
            return Err(format!(
                "its x-mcp-header {:?} is used more than once (header names ignore case)",
                param.name
            ));
        }
    }
    Ok(found)
}

fn walk(
    schema: &Value,
    path: &mut Vec<String>,
    reachable: bool,
    found: &mut Vec<HeaderParam>,
) -> Result<(), String> {
    let Value::Object(members) = schema else {
        return Ok(());
    };
    if let Some(name) = members.get("x-mcp-header") {
        let shown = || format!("/{}", path.join("/properties/"));
        if !reachable || path.is_empty() {
            return Err(format!(
                "it annotates a schema with x-mcp-header that is not a property reached through properties alone ({})",
                if path.is_empty() { "the root or a subschema".to_owned() } else { shown() }
            ));
        }
        let Some(name) = name.as_str().filter(|name| is_token(name)) else {
            return Err(format!(
                "the x-mcp-header of the parameter {} is not an HTTP header name token",
                shown()
            ));
        };
        let kind = match members.get("type").and_then(Value::as_str) {
            Some("string") => ParamKind::String,
            Some("integer") => ParamKind::Integer,
            Some("boolean") => ParamKind::Boolean,
            _ => {
                return Err(format!(
                    "the parameter {} has an x-mcp-header but is not of type string, integer or boolean",
                    shown()
                ))
            }
        };
        found.push(HeaderParam {
            name: name.to_owned(),
            path: path.clone(),
            kind,
        });
    }
    for (keyword, value) in members {
        if keyword == "properties" {
            if let Value::Object(properties) = value {
                for (name, property) in properties {
                    path.push(name.clone());
                    let result = walk(property, path, reachable, found);
                    path.pop();
                    result?;
                }
            }
        } else if SCHEMA_KEYWORDS.contains(&keyword.as_str()) {
            walk(value, path, false, found)?;
        } else if SCHEMA_ARRAY_KEYWORDS.contains(&keyword.as_str()) {
            if let Value::Array(schemas) = value {
                for schema in schemas {
                    walk(schema, path, false, found)?;
                }
            }
        } else if SCHEMA_MAP_KEYWORDS.contains(&keyword.as_str()) {
            if let Value::Object(schemas) = value {
                for schema in schemas.values() {
                    walk(schema, path, false, found)?;
                }
            }
        }
    }
    Ok(())
}

/// The `Mcp-Param-*` headers of a call with `arguments`: one per parameter that has a value
/// (absent or null means no header). `Err` holds the JSON Pointer of a value that cannot be
/// mirrored (of another type, or an integer outside ±(2^53 - 1)) and why.
pub(crate) fn param_headers(
    params: &[HeaderParam],
    arguments: &Map<String, Value>,
) -> Result<Vec<(String, String)>, (String, String)> {
    let mut headers = Vec::new();
    for param in params {
        let mut value = None;
        let mut members = Some(arguments);
        for (index, key) in param.path.iter().enumerate() {
            let Some(next) = members.and_then(|members| members.get(key)) else {
                break;
            };
            if index + 1 == param.path.len() {
                value = Some(next);
            } else {
                members = next.as_object();
            }
        }
        let pointer = || {
            param
                .path
                .iter()
                .map(|key| format!("/{}", crate::config::pointer_escape(key)))
                .collect::<String>()
        };
        let text = match (param.kind, value) {
            (_, None | Some(Value::Null)) => continue,
            (ParamKind::String, Some(Value::String(text))) => text.clone(),
            (ParamKind::Boolean, Some(Value::Bool(flag))) => flag.to_string(),
            (ParamKind::Integer, Some(Value::Number(number))) => {
                let integer = number.as_i64().or_else(|| {
                    number
                        .as_f64()
                        .filter(|float| float.fract() == 0.0 && float.abs() < 9.3e15)
                        .map(|float| float as i64)
                });
                match integer {
                    Some(integer) if integer.abs() <= MAX_SAFE_INTEGER => integer.to_string(),
                    _ => {
                        return Err((
                            pointer(),
                            format!(
                                "the parameter is mirrored into the header Mcp-Param-{} and must be an integer from -{MAX_SAFE_INTEGER} to {MAX_SAFE_INTEGER}",
                                param.name
                            ),
                        ))
                    }
                }
            }
            (kind, Some(_)) => {
                return Err((
                    pointer(),
                    format!(
                        "the parameter is mirrored into the header Mcp-Param-{} and must be a {}",
                        param.name,
                        match kind {
                            ParamKind::String => "string",
                            ParamKind::Integer => "integer",
                            ParamKind::Boolean => "boolean",
                        }
                    ),
                ))
            }
        };
        headers.push((
            format!("Mcp-Param-{}", param.name),
            encode_header_value(&text).into_owned(),
        ));
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn values_are_encoded_as_the_specification_shows() {
        // The table of "Value Encoding" (MCP 2026-07-28, Streamable HTTP).
        assert_eq!(encode_header_value("us-west1"), "us-west1");
        assert_eq!(
            encode_header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(encode_header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(
            encode_header_value("line1\nline2"),
            "=?base64?bGluZTEKbGluZTI=?="
        );
        assert_eq!(
            encode_header_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
        assert_eq!(encode_header_value("inner space"), "inner space");
        assert_eq!(encode_header_value("tab\there"), "=?base64?dGFiCWhlcmU=?=");
        // Only a value that both starts with the prefix and ends with the suffix matches the
        // sentinel; the two may overlap.
        assert_eq!(encode_header_value("=?base64?"), "=?base64?");
        assert_eq!(
            encode_header_value("=?base64?="),
            "=?base64?PT9iYXNlNjQ/PQ==?="
        );
        assert_eq!(encode_header_value(""), "");
    }

    #[test]
    fn header_names_are_tokens() {
        for good in ["Region", "x-1", "a.b", "A_b~c", "!#$%&'*+-.^_`|~"] {
            assert!(is_token(good), "{good}");
        }
        for bad in ["", "a b", "a:b", "a\r", "é", "a/b", "a\"b", "(a)"] {
            assert!(!is_token(bad), "{bad:?}");
        }
    }

    #[test]
    fn annotations_are_found_through_properties_only() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": {"type": "string", "x-mcp-header": "Region"},
                "config": {"type": "object", "properties": {
                    "id": {"type": "integer", "x-mcp-header": "Config-Id"},
                    "flag": {"type": "boolean", "x-mcp-header": "Flag"}
                }},
                "plain": {"type": "string"}
            }
        });
        let params = header_params(&schema).unwrap();
        assert_eq!(params.len(), 3);
        assert!(params.contains(&HeaderParam {
            name: "Config-Id".to_owned(),
            path: vec!["config".to_owned(), "id".to_owned()],
            kind: ParamKind::Integer
        }));
        assert_eq!(header_params(&json!({"type": "object"})).unwrap(), vec![]);
        // A property named like the keyword is a property, not an annotation.
        assert_eq!(
            header_params(
                &json!({"type": "object", "properties": {"x-mcp-header": {"type": "string"}}})
            )
            .unwrap(),
            vec![]
        );
    }

    #[test]
    fn invalid_annotations_make_the_tool_invalid() {
        let bad = [
            json!({"type": "object", "properties": {"a": {"type": "number", "x-mcp-header": "A"}}}),
            json!({"type": "object", "properties": {"a": {"type": "object", "x-mcp-header": "A"}}}),
            json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "A B"}}}),
            json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": ""}}}),
            json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": 5}}}),
            json!({"type": "object", "properties": {
                "a": {"type": "string", "x-mcp-header": "Same"},
                "b": {"type": "string", "x-mcp-header": "same"}
            }}),
            json!({"type": "object", "properties": {"list": {"type": "array", "items": {"type": "string", "x-mcp-header": "Item"}}}}),
            json!({"type": "object", "anyOf": [{"properties": {"a": {"type": "string", "x-mcp-header": "A"}}}]}),
            json!({"type": "object", "properties": {"a": {"allOf": [{"type": "string", "x-mcp-header": "A"}]}}}),
            json!({"type": "object", "$defs": {"d": {"type": "string", "x-mcp-header": "D"}}}),
            json!({"type": "object", "if": {"properties": {"a": {"type": "string", "x-mcp-header": "A"}}}}),
            json!({"type": "string", "x-mcp-header": "Root"}),
        ];
        for schema in bad {
            assert!(header_params(&schema).is_err(), "{schema}");
        }
    }

    #[test]
    fn arguments_become_encoded_headers() {
        let params = header_params(&json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "n": {"type": "integer", "x-mcp-header": "N"},
            "on": {"type": "boolean", "x-mcp-header": "On"},
            "deep": {"type": "object", "properties": {"v": {"type": "string", "x-mcp-header": "V"}}}
        }}))
        .unwrap();
        let headers = |args: Value| param_headers(&params, args.as_object().unwrap());
        let mut got =
            headers(json!({"region": " eu ", "n": 42, "on": false, "deep": {"v": "x"}})).unwrap();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("Mcp-Param-N".to_owned(), "42".to_owned()),
                ("Mcp-Param-On".to_owned(), "false".to_owned()),
                (
                    "Mcp-Param-Region".to_owned(),
                    "=?base64?IGV1IA==?=".to_owned()
                ),
                ("Mcp-Param-V".to_owned(), "x".to_owned()),
            ]
        );
        assert_eq!(headers(json!({"region": null})).unwrap(), vec![]);
        assert_eq!(headers(json!({"deep": "not an object"})).unwrap(), vec![]);
        assert_eq!(
            headers(json!({"n": 9_007_199_254_740_991_i64})).unwrap(),
            vec![("Mcp-Param-N".to_owned(), "9007199254740991".to_owned())]
        );
        assert_eq!(
            headers(json!({"n": 9_007_199_254_740_992_i64}))
                .unwrap_err()
                .0,
            "/n"
        );
        assert_eq!(headers(json!({"n": 1.5})).unwrap_err().0, "/n");
        assert_eq!(
            headers(json!({"n": 3.0})).unwrap(),
            vec![("Mcp-Param-N".to_owned(), "3".to_owned())]
        );
        assert_eq!(headers(json!({"on": "yes"})).unwrap_err().0, "/on");
    }
}
