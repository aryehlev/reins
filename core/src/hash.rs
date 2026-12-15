//! Digests and the canonical form of JSON.
//!
//! The protocol binds approvals to `args_hash`: `sha256:` followed by the SHA-256 of the
//! [RFC 8785](https://www.rfc-editor.org/rfc/rfc8785) canonical form of the arguments
//! (specification section 10.4). Files, artifacts and workspace contents are identified by the
//! same kind of digest.

use reins_protocol::ident::Digest;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

/// The SHA-256 of `bytes` as 64 lowercase hexadecimal digits.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let mut text = String::with_capacity(64);
    for byte in hash {
        text.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        text.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    text
}

/// The digest of `bytes` in the protocol's syntax, `sha256:<hex>`.
pub fn digest(bytes: &[u8]) -> Digest {
    Digest::new(format!("sha256:{}", sha256_hex(bytes)))
        .expect("a SHA-256 digest is a valid Digest")
}

/// `args_hash` of an action: the digest of the RFC 8785 canonical form of `args`.
pub fn args_hash(args: &Map<String, Value>) -> Digest {
    digest(canonical_json(&Value::Object(args.clone())).as_bytes())
}

/// The RFC 8785 (JSON Canonicalization Scheme) form of `value`.
///
/// Object members are sorted by the UTF-16 code units of their names, strings use the minimal
/// escaping of ECMAScript's `JSON.stringify`, and numbers are written as ECMAScript writes a
/// double. Integers that serde_json holds exactly are written exactly.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if number.is_u64() || number.is_i64() {
                out.push_str(&number.to_string());
            } else {
                out.push_str(&es_number(number.as_f64().unwrap_or(0.0)));
            }
        }
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(members) => {
            let mut sorted: Vec<(&String, &Value)> = members.iter().collect();
            sorted.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (index, (name, member)) in sorted.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(name, out);
                out.push(':');
                write_value(member, out);
            }
            out.push('}');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            control if u32::from(control) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", u32::from(control)))
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// ECMAScript's Number::toString for a finite double (ECMA-262, section 6.1.6.1.20).
fn es_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if !value.is_finite() {
        return "null".to_owned();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    // `{:e}` gives the shortest digits that round-trip, as `d.ddde<exp>`.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i64 = exponent.parse().unwrap_or(0);
    let k = digits.len() as i64;
    let n = exponent + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let (whole, fraction) = digits.split_at(n as usize);
        format!("{whole}.{fraction}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let exponent = n - 1;
        let exponent_sign = if exponent >= 0 { "+" } else { "-" };
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{exponent_sign}{}", exponent.abs())
        } else {
            format!("{first}.{rest}e{exponent_sign}{}", exponent.abs())
        }
    };
    format!("{sign}{body}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn canonical_form_sorts_members_and_escapes_minimally() {
        // U+FF61 precedes U+1F600 by code point but follows it by UTF-16 code unit (0xD83D).
        let value = json!({"b": [1, true, null], "a": "é\n\u{1}", "\u{ff61}": 1, "\u{1f600}": 2, "c": {"z": 1, "y": 2}});
        assert_eq!(
            canonical_json(&value),
            "{\"a\":\"é\\n\\u0001\",\"b\":[1,true,null],\"c\":{\"y\":2,\"z\":1},\"\u{1f600}\":2,\"\u{ff61}\":1}"
        );
    }

    #[test]
    fn numbers_are_written_as_ecmascript_writes_them() {
        for (value, expected) in [
            (1.5, "1.5"),
            (-0.25, "-0.25"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (123.456, "123.456"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (4.5, "4.5"),
            (2.0, "2"),
        ] {
            assert_eq!(es_number(value), expected, "{value}");
        }
        assert_eq!(canonical_json(&json!([0.0031, 640, -3])), "[0.0031,640,-3]");
    }

    #[test]
    fn args_hash_of_the_specification_example() {
        // The example policy query of section 7.8 binds `{"patch_ref": "diff_21"}`.
        let args = json!({"patch_ref": "diff_21"});
        let hash = args_hash(args.as_object().unwrap());
        assert_eq!(
            hash.as_str(),
            format!("sha256:{}", sha256_hex(br#"{"patch_ref":"diff_21"}"#))
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
