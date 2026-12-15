//! Where adapters read their environment variables, and how credentials are kept out of output.
//!
//! Credentials come only from the environment of the process the adapter runs in (specification
//! section 12): never from the run configuration, never from the arguments of a call. An
//! [`Env`] is that environment; [`Env::process`] reads the real one, and tests use
//! [`Env::from_pairs`] so that they never need to change the process environment.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde_json::Value;

/// A source of environment variables.
#[derive(Clone)]
pub struct Env {
    vars: Option<Arc<BTreeMap<String, String>>>,
}

impl Env {
    /// The environment of this process.
    pub fn process() -> Self {
        Self { vars: None }
    }

    /// A fixed set of variables (and nothing from the process environment).
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            vars: Some(Arc::new(
                pairs
                    .into_iter()
                    .map(|(name, value)| (name.into(), value.into()))
                    .collect(),
            )),
        }
    }

    /// The value of `name`. An empty value counts as unset.
    pub fn var(&self, name: &str) -> Option<String> {
        let value = match &self.vars {
            None => std::env::var(name).ok(),
            Some(vars) => vars.get(name).cloned(),
        };
        value.filter(|value| !value.is_empty())
    }
}

impl Default for Env {
    fn default() -> Self {
        Self::process()
    }
}

impl fmt::Debug for Env {
    /// Names only; values are never printed.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.vars {
            None => formatter.write_str("Env::process()"),
            Some(vars) => formatter
                .debug_tuple("Env::from_pairs")
                .field(&vars.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

/// A credential read from the environment. It is never printed and is removed from every text
/// an adapter returns.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret {
    value: String,
    variable: String,
}

/// What replaces a credential that turns up in output.
pub const REDACTED: &str = "[redacted]";

impl Secret {
    /// A credential and the name of the variable it came from.
    pub fn new(value: String, variable: impl Into<String>) -> Self {
        Self {
            value,
            variable: variable.into(),
        }
    }

    /// The credential, for the request header only.
    pub fn expose(&self) -> &str {
        &self.value
    }

    /// The name of the environment variable it came from.
    pub fn variable(&self) -> &str {
        &self.variable
    }

    /// `text` with every occurrence of the credential replaced by [`REDACTED`].
    pub fn redact(&self, text: &str) -> String {
        if self.value.is_empty() || !text.contains(&self.value) {
            text.to_owned()
        } else {
            text.replace(&self.value, REDACTED)
        }
    }

    /// Redact every string (and every member name) inside a JSON value.
    pub fn redact_value(&self, value: &mut Value) {
        if self.value.is_empty() {
            return;
        }
        match value {
            Value::String(text) => {
                if text.contains(&self.value) {
                    *text = text.replace(&self.value, REDACTED);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_value(item)),
            Value::Object(members) => {
                let names: Vec<String> = members
                    .keys()
                    .filter(|name| name.contains(&self.value))
                    .cloned()
                    .collect();
                for name in names {
                    if let Some(member) = members.remove(&name) {
                        members.insert(name.replace(&self.value, REDACTED), member);
                    }
                }
                members
                    .values_mut()
                    .for_each(|member| self.redact_value(member));
            }
            _ => {}
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Secret(from {})", self.variable)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn fixed_environments_and_empty_values() {
        let env = Env::from_pairs([("A", "1"), ("EMPTY", "")]);
        assert_eq!(env.var("A").as_deref(), Some("1"));
        assert_eq!(env.var("EMPTY"), None);
        assert_eq!(env.var("MISSING"), None);
        assert_eq!(format!("{env:?}"), "Env::from_pairs([\"A\", \"EMPTY\"])");
        assert!(Env::process()
            .var("REINS_MODELS_SURELY_UNSET_VARIABLE")
            .is_none());
    }

    #[test]
    fn secrets_are_redacted_and_never_printed() {
        let secret = Secret::new("sk-test-123".into(), "KEY");
        assert_eq!(format!("{secret:?}"), "Secret(from KEY)");
        assert_eq!(secret.redact("bad key sk-test-123!"), "bad key [redacted]!");
        let mut value = json!({"a": ["sk-test-123", 1], "sk-test-123": {"b": "x sk-test-123"}});
        secret.redact_value(&mut value);
        assert_eq!(
            value,
            json!({"a": ["[redacted]", 1], "[redacted]": {"b": "x [redacted]"}})
        );
        assert_eq!(secret.expose(), "sk-test-123");
        assert_eq!(secret.variable(), "KEY");
    }
}
