//! Templates and patterns of the scenario format (conformance/README.md, "Templates" and
//! "Patterns").

use std::collections::HashMap;

use serde_json::{Map, Value};

/// Values saved by earlier steps (`save`).
pub type Vars = HashMap<String, Value>;

/// The member names that make a one-member object a template.
const TEMPLATES: [&str; 3] = ["$var", "$repeat", "$from"];

/// The member names that make a one-member object a matcher.
const MATCHERS: [&str; 7] = [
    "$any",
    "$absent",
    "$type",
    "$contains",
    "$exact",
    "$len",
    "$prefix",
];

/// The single member of a one-member object whose name starts with `$`.
fn keyword(map: &Map<String, Value>) -> Option<(&str, &Value)> {
    if map.len() != 1 {
        return None;
    }
    let (name, value) = map.iter().next()?;
    name.starts_with('$').then_some((name.as_str(), value))
}

/// Expand the templates in `value`: `{"$var": name}` from `vars`, `{"$repeat": [text, n]}`,
/// and `{"$from": pointer}` from `from` (only where a request is at hand: host replies and the
/// fake runtime's messages). Matchers are left as they are.
pub fn expand(value: &Value, vars: &Vars, from: Option<&Value>) -> Result<Value, String> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| expand(item, vars, from))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(map) => {
            if let Some((name, argument)) = keyword(map) {
                if TEMPLATES.contains(&name) {
                    return template(name, argument, vars, from);
                }
            }
            let mut expanded = Map::new();
            for (key, item) in map {
                expanded.insert(key.clone(), expand(item, vars, from)?);
            }
            Ok(Value::Object(expanded))
        }
        other => Ok(other.clone()),
    }
}

fn template(
    name: &str,
    argument: &Value,
    vars: &Vars,
    from: Option<&Value>,
) -> Result<Value, String> {
    match name {
        "$var" => {
            let key = argument
                .as_str()
                .ok_or_else(|| format!("$var takes a name, not {argument}"))?;
            vars.get(key)
                .cloned()
                .ok_or_else(|| format!("no step saved the variable {key:?}"))
        }
        "$repeat" => {
            let (text, count) = match argument.as_array().map(Vec::as_slice) {
                Some([Value::String(text), count]) => (text, count.as_u64()),
                _ => (&String::new(), None),
            };
            let count = count.ok_or_else(|| {
                format!("$repeat takes [text, count] with a count of at least 0, not {argument}")
            })?;
            let count = usize::try_from(count).map_err(|_| "$repeat count too large".to_owned())?;
            Ok(Value::String(text.repeat(count)))
        }
        "$from" => {
            let pointer = argument
                .as_str()
                .ok_or_else(|| format!("$from takes a JSON Pointer, not {argument}"))?;
            let context = from.ok_or_else(|| {
                "$from is only allowed in host replies and in the fake runtime's messages"
                    .to_owned()
            })?;
            context
                .pointer(pointer)
                .cloned()
                .ok_or_else(|| format!("$from {pointer:?}: the request has no such member"))
        }
        _ => unreachable!("not a template: {name}"),
    }
}

/// Whether two JSON values are equal, numbers compared by value.
pub fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => numbers_equal(a, b),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| equal(x, y)))
        }
        _ => left == right,
    }
}

fn numbers_equal(a: &serde_json::Number, b: &serde_json::Number) -> bool {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_u64(), b.as_u64()) {
        return x == y;
    }
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn short(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 300 {
        let head: String = text.chars().take(300).collect();
        format!("{head}... ({} bytes)", text.len())
    } else {
        text
    }
}

/// Match `actual` (None: the member is absent) against `pattern`. The error says where the
/// first mismatch is, as a JSON Pointer under `path`.
pub fn check(pattern: &Value, actual: Option<&Value>, path: &str) -> Result<(), String> {
    check_mode(pattern, actual, path, false)
}

/// `check`; `strict` (inside `$exact`) also refuses object members the pattern does not list.
fn check_mode(
    pattern: &Value,
    actual: Option<&Value>,
    path: &str,
    strict: bool,
) -> Result<(), String> {
    let at = if path.is_empty() { "/" } else { path };
    if let Value::Object(map) = pattern {
        if let Some((name, argument)) = keyword(map) {
            if MATCHERS.contains(&name) {
                return matcher(name, argument, actual, at, strict);
            }
            if TEMPLATES.contains(&name) {
                return Err(format!("{at}: the template {name} was not expanded"));
            }
            return Err(format!("{at}: unknown matcher {name}"));
        }
    }
    let Some(actual) = actual else {
        return Err(format!("{at}: missing, expected {}", short(pattern)));
    };
    match (pattern, actual) {
        (Value::Object(expected), Value::Object(object)) => {
            for (key, item) in expected {
                let child = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                check_mode(item, object.get(key), &child, strict)?;
            }
            let extra: Vec<&str> = object
                .keys()
                .filter(|key| strict && !expected.contains_key(*key))
                .map(String::as_str)
                .collect();
            if extra.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "{at}: unexpected members {} in {}",
                    extra.join(", "),
                    short(actual)
                ))
            }
        }
        (Value::Array(expected), Value::Array(items)) => {
            if expected.len() != items.len() {
                return Err(format!(
                    "{at}: expected {} items, got {}: {}",
                    expected.len(),
                    items.len(),
                    short(actual)
                ));
            }
            for (index, (item, value)) in expected.iter().zip(items).enumerate() {
                check_mode(item, Some(value), &format!("{path}/{index}"), strict)?;
            }
            Ok(())
        }
        (Value::Number(a), Value::Number(b)) if numbers_equal(a, b) => Ok(()),
        (expected, actual) if expected == actual => Ok(()),
        (expected, actual) => Err(format!(
            "{at}: expected {}, got {}",
            short(expected),
            short(actual)
        )),
    }
}

fn matcher(
    name: &str,
    argument: &Value,
    actual: Option<&Value>,
    at: &str,
    strict: bool,
) -> Result<(), String> {
    if name == "$absent" {
        return match actual {
            None => Ok(()),
            Some(value) => Err(format!("{at}: expected no member, got {}", short(value))),
        };
    }
    let Some(actual) = actual else {
        return Err(format!("{at}: missing, expected {name} {argument}"));
    };
    match name {
        "$any" => Ok(()),
        "$type" => {
            let wanted = argument.as_str().unwrap_or_default();
            let ok = match wanted {
                "integer" => actual.as_i64().is_some() || actual.as_u64().is_some(),
                other => type_name(actual) == other,
            };
            if ok {
                Ok(())
            } else {
                Err(format!("{at}: expected a {wanted}, got {}", short(actual)))
            }
        }
        "$contains" => {
            let Value::Array(items) = actual else {
                return Err(format!("{at}: expected an array, got {}", short(actual)));
            };
            if items
                .iter()
                .any(|item| check_mode(argument, Some(item), at, strict).is_ok())
            {
                Ok(())
            } else {
                Err(format!(
                    "{at}: no item matches {}: {}",
                    short(argument),
                    short(actual)
                ))
            }
        }
        "$exact" => check_mode(argument, Some(actual), at, true),
        "$len" => {
            let length = match actual {
                Value::String(text) => text.chars().count(),
                Value::Array(items) => items.len(),
                Value::Object(map) => map.len(),
                other => return Err(format!("{at}: $len of a {}", type_name(other))),
            };
            if argument.as_u64() == Some(length as u64) {
                Ok(())
            } else {
                Err(format!("{at}: expected length {argument}, got {length}"))
            }
        }
        "$prefix" => {
            let prefix = argument.as_str().unwrap_or_default();
            match actual.as_str() {
                Some(text) if text.starts_with(prefix) => Ok(()),
                _ => Err(format!(
                    "{at}: expected a string starting with {prefix:?}, got {}",
                    short(actual)
                )),
            }
        }
        _ => unreachable!("not a matcher: {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subsets_matchers_and_templates() {
        let actual = json!({"a": 1, "b": [1.0, "x"], "c": {"d": null}});
        assert!(check(&json!({"a": 1.0, "b": [1, "x"]}), Some(&actual), "").is_ok());
        assert!(check(&json!({"z": {"$absent": true}}), Some(&actual), "").is_ok());
        assert!(check(&json!({"c": {"d": {"$any": true}}}), Some(&actual), "").is_ok());
        assert!(check(&json!({"b": {"$contains": "x"}}), Some(&actual), "").is_ok());
        assert!(check(&json!({"c": {"$exact": {}}}), Some(&actual), "").is_err());
        assert!(check(
            &json!({"$exact": {"a": 1, "b": [{"$any": true}, "x"], "c": {"d": null}}}),
            Some(&actual),
            ""
        )
        .is_ok());
        assert!(check(
            &json!({"$exact": {"a": {"$type": "integer"}, "b": {"$len": 2}, "c": {}}}),
            Some(&actual),
            ""
        )
        .is_err());
        assert!(check(&json!({"$exact": {"a": 1, "b": {"$len": 2}, "c": {"d": null}, "e": {"$absent": true}}}), Some(&actual), "").is_ok());
        assert!(check(&json!({"b": {"$len": 2}}), Some(&actual), "").is_ok());
        assert!(check(&json!({"b": [1]}), Some(&actual), "").is_err());
        let error = check(&json!({"c": {"d": 2}}), Some(&actual), "").unwrap_err();
        assert!(error.starts_with("/c/d:"), "{error}");
        let mut vars = Vars::new();
        vars.insert("id".into(), json!("req_1"));
        let expanded = expand(
            &json!({"r": {"$var": "id"}, "s": {"$repeat": ["ab", 3]}, "f": {"$from": "/x"}}),
            &vars,
            Some(&json!({"x": [1]})),
        )
        .unwrap();
        assert_eq!(expanded, json!({"r": "req_1", "s": "ababab", "f": [1]}));
        assert!(expand(&json!({"$from": "/x"}), &vars, None).is_err());
    }
}
