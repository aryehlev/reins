//! Observers: telemetry, logs and metrics receive every event, redacted.
//!
//! An [`Observer`] sees each durable event after it was committed and each ephemeral event when it
//! is published, after [`redact`] removed the payload slots that can carry task content (arguments,
//! values, outputs, deltas, custom data, evidence data) and masked what looks like a credential in
//! the remaining strings. Artifact content never appears in events in the first place: large values
//! travel as references.
//!
//! Masking is a safety net, not a guarantee: credentials must not reach events at all (the run
//! configuration never holds them, section 9), and the masking only recognises common shapes
//! (`Bearer …`, `sk-…`, `ghp_…`, `xox…-`, `AKIA…`, and `key=value` pairs whose key names a secret).

use reins_protocol::events::Event;
use serde_json::{Map, Value};

/// Receives redacted events. Called synchronously by the engine; keep it fast.
pub trait Observer: Send + Sync {
    /// One event, already redacted.
    fn observe(&self, event: &Event);
}

/// An observer made of a function.
pub struct FnObserver<F>(pub F);

impl<F: Fn(&Event) + Send + Sync> Observer for FnObserver<F> {
    fn observe(&self, event: &Event) {
        (self.0)(event)
    }
}

/// Members that carry content rather than metadata. They are removed (or, where the event
/// requires them, replaced by `null`).
const PAYLOAD: &[&str] = &[
    "args", "value", "output", "data", "delta", "input", "prompt",
];
const REQUIRED_PAYLOAD: &[(&str, &str)] = &[
    ("model.delta", "delta"),
    ("tool.progress", "delta"),
    ("input.requested", "prompt"),
];

/// The redacted form of an event (as JSON): payload slots removed, credential-like strings masked.
pub fn redact(event: &Value) -> Value {
    let Some(object) = event.as_object() else {
        return event.clone();
    };
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    let mut redacted = Map::new();
    for (name, value) in object {
        if PAYLOAD.contains(&name.as_str()) {
            if REQUIRED_PAYLOAD.contains(&(kind, name.as_str())) {
                let placeholder = if name == "prompt" {
                    Value::from("[redacted]")
                } else {
                    Value::Null
                };
                redacted.insert(name.clone(), placeholder);
            }
            continue;
        }
        redacted.insert(name.clone(), redact_nested(value));
    }
    Value::Object(redacted)
}

fn redact_nested(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(mask(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_nested).collect()),
        Value::Object(members) => Value::Object(
            members
                .iter()
                .filter(|(name, _)| !matches!(name.as_str(), "data" | "args" | "value" | "output"))
                .map(|(name, value)| (name.clone(), redact_nested(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

const SECRET_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
];
const TOKEN_PREFIXES: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AKIA",
];

/// Mask substrings of `text` that look like credentials.
pub fn mask(text: &str) -> String {
    let words: Vec<&str> = text.split(' ').collect();
    let mut out = Vec::with_capacity(words.len());
    let mut mask_next = false;
    for word in words {
        if mask_next && !word.is_empty() {
            out.push("[redacted]".to_owned());
            mask_next = false;
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower == "basic" {
            mask_next = true;
            out.push(word.to_owned());
            continue;
        }
        if TOKEN_PREFIXES
            .iter()
            .any(|prefix| word.starts_with(prefix) && word.len() >= prefix.len() + 8)
        {
            out.push("[redacted]".to_owned());
            continue;
        }
        if let Some((key, _)) = word.split_once(['=', ':']) {
            let key = key
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .to_ascii_lowercase();
            if SECRET_KEYS.iter().any(|secret| key.ends_with(secret)) && word.len() > key.len() + 1
            {
                let separator = if word.contains('=') { '=' } else { ':' };
                out.push(format!(
                    "{}{separator}[redacted]",
                    word.split_once(separator)
                        .map(|(key, _)| key)
                        .unwrap_or(word)
                ));
                continue;
            }
        }
        out.push(word.to_owned());
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use reins_protocol::schema::Definition;
    use serde_json::json;

    use super::*;

    #[test]
    fn payloads_are_removed_and_credentials_masked() {
        let started = json!({"type": "tool.started", "run": "r", "seq": 3, "call": "call_1", "effect": "r/1", "tool": "t", "args": {"x": 1}});
        assert_eq!(
            redact(&started),
            json!({"type": "tool.started", "run": "r", "seq": 3, "call": "call_1", "effect": "r/1", "tool": "t"})
        );
        let delta = json!({"type": "model.delta", "run": "r", "seq": 3, "ephemeral": true, "call": "call_1", "name": "coder", "delta": {"text": "hi"}});
        let redacted = redact(&delta);
        assert_eq!(redacted["delta"], Value::Null);
        Definition::EVENT.validate(&redacted).unwrap();
        let failed = json!({"type": "run.failed", "run": "r", "seq": 9, "usage": {"steps": 1, "input_tokens": 0, "output_tokens": 0, "cost_usd": 0, "elapsed_ms": 0},
            "error": {"code": "internal", "message": "request failed: Authorization: Bearer abc.def api_key=s3cr3t sk-abcdefghijklmnop", "data": {"body": "x"}}});
        let redacted = redact(&failed);
        assert_eq!(
            redacted["error"]["message"],
            "request failed: Authorization: Bearer [redacted] api_key=[redacted] [redacted]"
        );
        assert!(redacted["error"].get("data").is_none());
        Definition::EVENT.validate(&redacted).unwrap();
    }
}
