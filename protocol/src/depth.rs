//! Nesting depth of free-form values (specification section 12, rule 8, and section 2.5).
//!
//! A message nests at most [`MAX_NESTING_DEPTH`](crate::codec::MAX_NESTING_DEPTH) (128) levels
//! of arrays and objects. Free-form values travel inside other messages, so revision 1.4 gives
//! them a floor of their own: a runtime accepts free-form values of at least [`MAX_VALUE_DEPTH`]
//! levels and controller `state` of at least [`MAX_STATE_DEPTH`] levels, and every message the
//! protocol derives from them wraps them in at most 16 further levels, so it stays within 128.
//! A runtime may refuse a deeper value where it enters; [`too_deep`] finds where.
//!
//! Depth counts arrays and objects: a scalar has depth 1, so do `[]` and `{}`, `[[1]]` has
//! depth 2. Both functions here walk the value with a stack of their own, never by recursion, so
//! a value of any depth costs no call stack.

use serde_json::Value;

/// The nesting a runtime accepts in a free-form value (task `input`, `config` options, signal
/// payloads, the value of `resolve`, action `args`, `output`, `emit` values, tool and model
/// values, evidence `data`, error `data`). Revision 1.4.
pub const MAX_VALUE_DEPTH: usize = 100;

/// The nesting a runtime accepts in controller `state`. Revision 1.4.
pub const MAX_STATE_DEPTH: usize = 112;

/// The most levels a message the protocol defines adds around a free-form value. Revision 1.4.
pub const MAX_WRAPPER_DEPTH: usize = 16;

// Every message derived from a value within its floor stays within the codec's nesting limit.
const _: () = assert!(MAX_VALUE_DEPTH + MAX_WRAPPER_DEPTH <= crate::codec::MAX_NESTING_DEPTH);
const _: () = assert!(MAX_STATE_DEPTH + MAX_WRAPPER_DEPTH <= crate::codec::MAX_NESTING_DEPTH);

/// The nesting depth of a value: the number of arrays and objects on the deepest path, and 1 for
/// a scalar.
pub fn depth(value: &Value) -> usize {
    let mut deepest = 1;
    let mut stack: Vec<(&Value, usize)> = vec![(value, 1)];
    while let Some((value, level)) = stack.pop() {
        deepest = deepest.max(level);
        match value {
            Value::Array(items) => {
                stack.extend(
                    items
                        .iter()
                        .filter(|item| is_container(item))
                        .map(|item| (item, level + 1)),
                );
            }
            Value::Object(members) => {
                stack.extend(
                    members
                        .values()
                        .filter(|item| is_container(item))
                        .map(|item| (item, level + 1)),
                );
            }
            _ => {}
        }
    }
    deepest
}

/// Where a value nests deeper than `limit` levels: the JSON Pointer (RFC 6901) of the first
/// array or object, in document order, that lies past the limit, relative to the value. `None`
/// when the value is within the limit.
///
/// A limit of 0 refuses every value, with the pointer `""`.
///
/// ```
/// use reins_protocol::depth::too_deep;
/// use serde_json::json;
///
/// let value = json!({"a": [1, {"b": []}]});
/// assert_eq!(too_deep(&value, 4), None);
/// assert_eq!(too_deep(&value, 3).as_deref(), Some("/a/1/b"));
/// assert_eq!(too_deep(&value, 2).as_deref(), Some("/a/1"));
/// assert_eq!(too_deep(&json!({"a/b": {"~": {}}}), 2).as_deref(), Some("/a~1b/~0"));
/// ```
pub fn too_deep(value: &Value, limit: usize) -> Option<String> {
    if limit == 0 {
        return Some(String::new());
    }
    let root = Frame::open(value)?;
    // One frame per open container; `path` holds the segment of every frame but the root's.
    let mut stack = vec![root];
    let mut path: Vec<String> = Vec::new();
    loop {
        let next = match stack.last_mut() {
            None => return None,
            Some(Frame::Array(items)) => {
                items.next().map(|(index, item)| (index.to_string(), item))
            }
            Some(Frame::Object(members)) => members.next().map(|(name, item)| (escape(name), item)),
        };
        match next {
            None => {
                stack.pop();
                path.pop();
            }
            Some((segment, item)) => {
                if let Some(frame) = Frame::open(item) {
                    path.push(segment);
                    if stack.len() >= limit {
                        return Some(path.iter().fold(String::new(), |mut pointer, segment| {
                            pointer.push('/');
                            pointer.push_str(segment);
                            pointer
                        }));
                    }
                    stack.push(frame);
                }
            }
        }
    }
}

fn is_container(value: &Value) -> bool {
    matches!(value, Value::Array(_) | Value::Object(_))
}

enum Frame<'a> {
    Array(std::iter::Enumerate<std::slice::Iter<'a, Value>>),
    Object(serde_json::map::Iter<'a>),
}

impl<'a> Frame<'a> {
    fn open(value: &'a Value) -> Option<Frame<'a>> {
        match value {
            Value::Array(items) => Some(Frame::Array(items.iter().enumerate())),
            Value::Object(members) => Some(Frame::Object(members.iter())),
            _ => None,
        }
    }
}

/// One reference token of a JSON Pointer: `~` becomes `~0` and `/` becomes `~1`.
fn escape(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `levels` arrays, one inside the other, around the number 1.
    fn nested(levels: usize) -> Value {
        let mut value = json!(1);
        for _ in 0..levels {
            value = Value::Array(vec![value]);
        }
        value
    }

    #[test]
    fn a_scalar_and_an_empty_container_have_depth_one() {
        assert_eq!(depth(&json!(1)), 1);
        assert_eq!(depth(&json!("text")), 1);
        assert_eq!(depth(&json!(null)), 1);
        assert_eq!(depth(&json!([])), 1);
        assert_eq!(depth(&json!({})), 1);
        assert_eq!(depth(&json!([1, 2, 3])), 1);
        assert_eq!(depth(&json!([[1]])), 2);
        assert_eq!(depth(&json!({"a": {"b": [1]}, "c": 2})), 3);
    }

    #[test]
    fn a_value_within_the_limit_is_not_too_deep() {
        assert_eq!(too_deep(&json!(1), 1), None);
        assert_eq!(too_deep(&json!([1, 2]), 1), None);
        assert_eq!(too_deep(&nested(MAX_VALUE_DEPTH), MAX_VALUE_DEPTH), None);
        assert_eq!(too_deep(&nested(MAX_STATE_DEPTH), MAX_STATE_DEPTH), None);
    }

    #[test]
    fn the_pointer_names_the_first_container_past_the_limit() {
        let value = nested(MAX_VALUE_DEPTH + 1);
        let pointer = too_deep(&value, MAX_VALUE_DEPTH).expect("101 levels are too deep");
        assert_eq!(pointer, "/0".repeat(MAX_VALUE_DEPTH));
        assert_eq!(depth(&value), MAX_VALUE_DEPTH + 1);

        // Document order: the first offending member wins, the second is not reported.
        let value = json!({"shallow": [1], "deep": [[[]]], "deeper": [[[[]]]]});
        assert_eq!(too_deep(&value, 3).as_deref(), Some("/deep/0/0"));
        assert_eq!(too_deep(&value, 4).as_deref(), Some("/deeper/0/0/0"));
        assert_eq!(too_deep(&value, 5), None);
    }

    #[test]
    fn member_names_are_escaped_in_the_pointer() {
        let value = json!({"a/b": {"c~d": {"": []}}});
        assert_eq!(too_deep(&value, 3).as_deref(), Some("/a~1b/c~0d/"));
    }

    #[test]
    fn a_limit_of_zero_refuses_everything() {
        assert_eq!(too_deep(&json!(1), 0).as_deref(), Some(""));
        assert_eq!(too_deep(&json!([]), 0).as_deref(), Some(""));
    }

    #[test]
    fn a_very_deep_value_is_measured_without_recursion() {
        // 100 000 levels: a recursive walk would overflow the test thread's stack. The value is
        // dismantled by hand for the same reason (its `Drop` is recursive).
        let levels = 100_000;
        let mut value = Value::Array(Vec::new());
        for _ in 1..levels {
            value = Value::Array(vec![value]);
        }
        assert_eq!(depth(&value), levels);
        let pointer = too_deep(&value, MAX_VALUE_DEPTH).expect("too deep");
        assert_eq!(pointer, "/0".repeat(MAX_VALUE_DEPTH));
        assert_eq!(too_deep(&value, levels), None);
        let mut rest = vec![value];
        while let Some(mut item) = rest.pop() {
            if let Value::Array(items) = &mut item {
                rest.append(items);
            }
        }
    }
}
