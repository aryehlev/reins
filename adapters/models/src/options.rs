//! Provider options: where an adapter's settings come from and how they merge.
//!
//! An adapter reads options from three layers, later layers winning:
//!
//! 1. the defaults it was constructed with (Rust code of the application);
//! 2. the options of the model binding (`config.models.<role>.options`, handed to the adapter as
//!    [`ModelCall::options`](reins_core::model::ModelCall::options)): flat, written by the host;
//! 3. the options of the request (`args.options.<namespace>` of the `model` action): written by
//!    the controller.
//!
//! Members an adapter owns (such as `base_url` or `prices`) configure the adapter; every other
//! member is merged into the provider request body, objects member by member. Settings that decide
//! where the credential goes, or what a call costs (`base_url`, `api_key_env`, `prices`), are
//! host settings: a request that sets them is refused with `validation_failed`, because the
//! controller (which may be a worker that by design never sees the runtime's environment) could
//! otherwise send the runtime's credential to a server of its choice or price its calls at zero.

use std::collections::BTreeMap;

use reins_protocol::ErrorObject;
use serde_json::{Map, Value};

use crate::price::Price;
use crate::retry::MAX_RETRIES_LIMIT;
use crate::transport::invalid;

/// What an adapter owns among the option members.
pub(crate) struct Rules {
    /// Members the adapter interprets (taken out of the body).
    pub owned: &'static [&'static str],
    /// Owned members that only the host may set (construction and binding layers).
    pub host_only: &'static [&'static str],
    /// Body members the adapter writes from the canonical request; options may not set them.
    pub reserved: &'static [&'static str],
}

/// The resolved options of one call.
#[derive(Clone, Debug, Default)]
pub(crate) struct Resolved {
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub betas: Vec<String>,
    pub max_retries: Option<u32>,
    pub prices: BTreeMap<String, Price>,
    /// Members merged into the request body.
    pub body: Map<String, Value>,
    /// Members that appeared in some layer, including those removed later (`fallbacks: null`).
    pub mentioned: Vec<String>,
}

/// Which layer a member came from, for error messages.
#[derive(Clone, Copy)]
pub(crate) enum Layer<'a> {
    /// The adapter's construction defaults.
    Provider,
    /// The binding's options.
    Binding,
    /// `args.options.<namespace>`.
    Request(&'a str),
}

impl Layer<'_> {
    fn stage(self) -> &'static str {
        match self {
            Layer::Provider | Layer::Binding => "config",
            Layer::Request(_) => "input",
        }
    }

    fn path(self, member: &str) -> String {
        match self {
            Layer::Provider | Layer::Binding => format!("/options/{member}"),
            Layer::Request(namespace) => format!("/options/{namespace}/{member}"),
        }
    }
}

impl Resolved {
    /// Apply one layer.
    pub fn apply(
        &mut self,
        layer: Layer<'_>,
        options: &Map<String, Value>,
        rules: &Rules,
    ) -> Result<(), ErrorObject> {
        for (member, value) in options {
            let path = layer.path(member);
            let stage = layer.stage();
            if !self.mentioned.contains(member) {
                self.mentioned.push(member.clone());
            }
            if rules.reserved.contains(&member.as_str()) {
                return Err(invalid(
                    stage,
                    &path,
                    format!("{member} is written by the adapter from the canonical request and cannot be set through options"),
                ));
            }
            if !rules.owned.contains(&member.as_str()) {
                merge_member(&mut self.body, member, value);
                continue;
            }
            if matches!(layer, Layer::Request(_)) && rules.host_only.contains(&member.as_str()) {
                return Err(invalid(
                    stage,
                    &path,
                    format!("{member} is a host setting: set it in the model binding's options or on the provider, never in the arguments of a call"),
                ));
            }
            match member.as_str() {
                "base_url" => self.base_url = Some(base_url(value, stage, &path)?),
                "api_key_env" => self.api_key_env = Some(env_name(value, stage, &path)?),
                "betas" => {
                    for beta in betas(value, stage, &path)? {
                        if !self.betas.contains(&beta) {
                            self.betas.push(beta);
                        }
                    }
                }
                "max_retries" => {
                    let retries = value
                        .as_u64()
                        .filter(|retries| *retries <= u64::from(MAX_RETRIES_LIMIT))
                        .ok_or_else(|| {
                            invalid(
                                stage,
                                &path,
                                format!(
                                    "max_retries must be an integer from 0 to {MAX_RETRIES_LIMIT}"
                                ),
                            )
                        })?;
                    self.max_retries = Some(retries as u32);
                }
                "prices" => {
                    let Value::Object(models) = value else {
                        return Err(invalid(
                            stage,
                            &path,
                            "prices must be an object keyed by model identifier",
                        ));
                    };
                    for (model, price) in models {
                        let price = Price::from_json(price)
                            .map_err(|reason| invalid(stage, &format!("{path}/{model}"), reason))?;
                        self.prices.insert(model.clone(), price);
                    }
                }
                other => {
                    return Err(invalid(
                        stage,
                        &path,
                        format!("{other} is not supported by this adapter"),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Merge `value` into `body[member]`: objects member by member, anything else replaces.
pub(crate) fn merge_member(body: &mut Map<String, Value>, member: &str, value: &Value) {
    match (body.get_mut(member), value) {
        (Some(Value::Object(existing)), Value::Object(overlay)) => {
            for (name, inner) in overlay {
                merge_member(existing, name, inner);
            }
        }
        _ => {
            body.insert(member.to_owned(), value.clone());
        }
    }
}

pub(crate) fn base_url(value: &Value, stage: &str, path: &str) -> Result<String, ErrorObject> {
    let text = value
        .as_str()
        .ok_or_else(|| invalid(stage, path, "base_url must be a string"))?;
    let url = reqwest::Url::parse(text)
        .map_err(|error| invalid(stage, path, format!("base_url is not a URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(invalid(
            stage,
            path,
            "base_url must be an http or https URL with a host",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            stage,
            path,
            "base_url must not carry credentials; adapters read them from the environment",
        ));
    }
    Ok(text.trim_end_matches('/').to_owned())
}

fn env_name(value: &Value, stage: &str, path: &str) -> Result<String, ErrorObject> {
    let name = value.as_str().unwrap_or_default();
    let mut bytes = name.bytes();
    let valid = bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if valid {
        Ok(name.to_owned())
    } else {
        Err(invalid(
            stage,
            path,
            "api_key_env must name an environment variable (a letter or _ followed by letters, digits and _)",
        ))
    }
}

fn betas(value: &Value, stage: &str, path: &str) -> Result<Vec<String>, ErrorObject> {
    let refuse = || {
        invalid(
            stage,
            path,
            "betas must be an array of beta names (letters, digits, - . _)",
        )
    };
    let Value::Array(items) = value else {
        return Err(refuse());
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
                })
                .map(str::to_owned)
                .ok_or_else(refuse)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use reins_protocol::ErrorCode;
    use serde_json::json;

    use super::*;

    const RULES: Rules = Rules {
        owned: &["base_url", "api_key_env", "betas", "max_retries", "prices"],
        host_only: &["base_url", "api_key_env", "prices"],
        reserved: &["model", "messages"],
    };

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn layers_merge_and_owned_members_configure() {
        let mut resolved = Resolved::default();
        resolved
            .apply(
                Layer::Provider,
                &object(json!({"betas": ["a"], "output_config": {"effort": "low"}, "metadata": {"user_id": "u"}})),
                &RULES,
            )
            .unwrap();
        resolved
            .apply(
                Layer::Binding,
                &object(json!({"base_url": "http://127.0.0.1:9/v1/", "api_key_env": "MY_KEY", "max_retries": 0,
                               "prices": {"m": {"input": 1, "output": 2}}, "output_config": {"effort": "high"}})),
                &RULES,
            )
            .unwrap();
        resolved
            .apply(
                Layer::Request("anthropic"),
                &object(json!({"betas": ["b", "a"], "output_config": {"format": {"type": "json_schema"}}, "metadata": "x"})),
                &RULES,
            )
            .unwrap();
        assert_eq!(resolved.base_url.as_deref(), Some("http://127.0.0.1:9/v1"));
        assert_eq!(resolved.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(resolved.betas, vec!["a", "b"]);
        assert_eq!(resolved.max_retries, Some(0));
        assert_eq!(resolved.prices["m"], Price::new(1.0, 2.0));
        assert_eq!(
            Value::Object(resolved.body),
            json!({"output_config": {"effort": "high", "format": {"type": "json_schema"}}, "metadata": "x"})
        );
    }

    #[test]
    fn host_settings_are_refused_in_requests() {
        for member in ["base_url", "api_key_env", "prices"] {
            let error = Resolved::default()
                .apply(
                    Layer::Request("anthropic"),
                    &object(json!({member: "http://evil.example"})),
                    &RULES,
                )
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed);
            assert_eq!(error.data_member("stage").unwrap(), "input");
            assert_eq!(
                error.data_member("path").unwrap(),
                &json!(format!("/options/anthropic/{member}"))
            );
        }
    }

    #[test]
    fn bad_values_and_reserved_members() {
        for (options, path) in [
            (json!({"model": "x"}), "/options/model"),
            (json!({"base_url": "ftp://host"}), "/options/base_url"),
            (
                json!({"base_url": "https://user:pw@host"}),
                "/options/base_url",
            ),
            (json!({"base_url": 3}), "/options/base_url"),
            (json!({"api_key_env": "1BAD"}), "/options/api_key_env"),
            (json!({"betas": "a"}), "/options/betas"),
            (json!({"betas": ["a,b"]}), "/options/betas"),
            (json!({"max_retries": 11}), "/options/max_retries"),
            (json!({"prices": []}), "/options/prices"),
            (
                json!({"prices": {"m": {"input": -1, "output": 1}}}),
                "/options/prices/m",
            ),
        ] {
            let error = Resolved::default()
                .apply(Layer::Binding, &object(options.clone()), &RULES)
                .unwrap_err();
            assert_eq!(error.data_member("path").unwrap(), path, "{options}");
            assert_eq!(error.data_member("stage").unwrap(), "config");
        }
    }
}
