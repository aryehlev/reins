//! The allowlists of what a run configuration may make the runtime hand out:
//! `models.allow_endpoints`, `models.allow_key_env` and `workers.allow_env_from`.
//!
//! A run configuration arrives over the wire. The built-in live adapters (`anthropic`,
//! `openai`) send a credential of the runtime's environment to their endpoint, so the runtime
//! decides, not the configuration, which secret may go to which server:
//!
//! * **The provider's own endpoint** (no `base_url`: Anthropic's, or `ANTHROPIC_BASE_URL` of the
//!   runtime's environment, set by whoever starts the runtime). `api_key_env` may name the
//!   provider's own variable (`ANTHROPIC_API_KEY` for `anthropic`, `OPENAI_API_KEY` for `openai`)
//!   or a variable `models.allow_key_env` lists. The other provider's variable is refused: a
//!   configuration cannot send the OpenAI key to Anthropic.
//! * **Any other endpoint** (`base_url`, the only endpoint-changing option of both adapters, see
//!   docs/reference/models.md) must be listed in `models.allow_endpoints`, and receives only the
//!   variables its entry lists in `key_env`: `api_key_env` must name one of them. An `anthropic`
//!   binding without `api_key_env` would send `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, so
//!   it is allowed only when the entry lists both. An `openai` binding without `api_key_env`
//!   sends no credential.
//!
//! A worker gets nothing of the runtime's environment but a fixed baseline (protocol section
//! 9). `{"from": NAME}` in a worker's `env` copies a variable of the runtime's environment into
//! a program the configuration chooses, so `NAME` must be listed in `workers.allow_env_from`.
//!
//! Every refusal is `denied` with `data.source` `settings`, `data.path` at the member and
//! `data.reason` `endpoint_not_allowed`, `key_env_not_allowed` or `env_not_allowed` (protocol
//! section 4.3, revision 1.4); the value itself is not repeated.

use std::collections::{BTreeMap, BTreeSet};

use reins_models::reqwest::Url;
use reins_protocol::config::{EnvValue, ModelBinding, RunConfig};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};

use crate::settings::{ModelSettings, WorkerSettings};

/// The option that changes the endpoint of a built-in live adapter.
pub(crate) const ENDPOINT_OPTION: &str = "base_url";

/// The option that names the variable holding a built-in live adapter's credential.
pub(crate) const KEY_ENV_OPTION: &str = "api_key_env";

/// The credential variable of the OpenAI-compatible adapter's own endpoint.
pub(crate) const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";

/// The variable a binding of `provider` may always name for the provider's own endpoint.
fn own_key_env(provider: &str) -> Option<&'static str> {
    match provider {
        reins_models::anthropic::PROVIDER => Some(reins_models::anthropic::API_KEY_ENV),
        reins_models::openai::PROVIDER => Some(OPENAI_KEY_ENV),
        _ => None,
    }
}

/// The variables an adapter of `provider` sends when a binding names no `api_key_env`.
fn default_credentials(provider: &str) -> &'static [&'static str] {
    match provider {
        reins_models::anthropic::PROVIDER => &[
            reins_models::anthropic::API_KEY_ENV,
            reins_models::anthropic::AUTH_TOKEN_ENV,
        ],
        _ => &[],
    }
}

/// Whether `name` can be the name of an environment variable: not empty, without `=` and NUL.
pub(crate) fn is_variable_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// The canonical form an endpoint is compared in: an http or https URL with a host and no
/// credentials, without trailing slashes.
pub(crate) fn normalize(endpoint: &str) -> Result<String, String> {
    let url = Url::parse(endpoint).map_err(|error| format!("not a URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("not an http or https URL with a host".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("an endpoint must not carry credentials".to_owned());
    }
    Ok(endpoint.trim_end_matches('/').to_owned())
}

/// A refusal by the settings (protocol section 4.3, revision 1.4): `denied` with `data.source`
/// `settings`, `data.path` at the member and `data.reason`.
fn denied(message: &str, path: String, reason: &str) -> ErrorObject {
    ErrorObject::new(ErrorCode::Denied, message)
        .with_data("source", "settings")
        .with_data("path", path)
        .with_data("reason", reason)
}

/// The endpoints, credential variables and copied variables run configurations may name.
#[derive(Clone, Debug, Default)]
pub(crate) struct Allowlist {
    /// Each allowed endpoint (normalized) with the variables that may be sent to it.
    endpoints: BTreeMap<String, BTreeSet<String>>,
    /// The variables a binding of a provider's own endpoint may name besides the provider's own.
    key_env: BTreeSet<String>,
    /// The variables `{"from": NAME}` may copy into a worker's environment.
    env_from: BTreeSet<String>,
}

impl Allowlist {
    /// The allowlist of the settings (already checked by `Settings::check`). Entries for the
    /// same endpoint are merged.
    pub(crate) fn new(models: &ModelSettings, workers: &WorkerSettings) -> Self {
        let mut endpoints: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for entry in &models.allow_endpoints {
            if let Ok(url) = normalize(&entry.url) {
                endpoints
                    .entry(url)
                    .or_default()
                    .extend(entry.key_env.iter().cloned());
            }
        }
        Self {
            endpoints,
            key_env: models.allow_key_env.iter().cloned().collect(),
            env_from: workers.allow_env_from.iter().cloned().collect(),
        }
    }

    /// Check every binding (primary and fallbacks) whose provider `live` says is a built-in
    /// live adapter, then every `{"from": NAME}` of the workers.
    pub(crate) fn check(
        &self,
        config: &RunConfig,
        live: impl Fn(&str) -> bool,
    ) -> Result<(), ErrorObject> {
        for (role, binding) in config.models.iter().flatten() {
            let ModelBinding {
                provider,
                options,
                fallback,
                ..
            } = binding;
            if live(provider.as_str()) {
                self.check_options(
                    provider.as_str(),
                    options.as_ref(),
                    &format!("/config/models/{role}/options"),
                )?;
            }
            for (index, target) in fallback.iter().flatten().enumerate() {
                if live(target.provider.as_str()) {
                    self.check_options(
                        target.provider.as_str(),
                        target.options.as_ref(),
                        &format!("/config/models/{role}/fallback/{index}/options"),
                    )?;
                }
            }
        }
        self.check_workers(config)
    }

    fn check_options(
        &self,
        provider: &str,
        options: Option<&Map<String, Value>>,
        path: &str,
    ) -> Result<(), ErrorObject> {
        let empty = Map::new();
        let options = options.unwrap_or(&empty);
        let key_env = options.get(KEY_ENV_OPTION);
        let refused_key = |message: &str| {
            Err(denied(
                message,
                format!("{path}/{KEY_ENV_OPTION}"),
                "key_env_not_allowed",
            ))
        };
        let Some(endpoint) = options.get(ENDPOINT_OPTION) else {
            // The provider's own endpoint.
            if let Some(name) = key_env {
                let allowed = name.as_str().is_some_and(|name| {
                    own_key_env(provider) == Some(name) || self.key_env.contains(name)
                });
                if !allowed {
                    return refused_key(
                        "the run configuration names a credential variable this runtime does not send to the provider's own endpoint; the runtime's settings must list it in models.allow_key_env",
                    );
                }
            }
            return Ok(());
        };
        let Some(allowed) = endpoint
            .as_str()
            .and_then(|text| normalize(text).ok())
            .and_then(|endpoint| self.endpoints.get(&endpoint))
        else {
            return Err(denied(
                "the run configuration sets a model endpoint this runtime does not allow; the runtime's settings must list it in models.allow_endpoints",
                format!("{path}/{ENDPOINT_OPTION}"),
                "endpoint_not_allowed",
            ));
        };
        match key_env {
            Some(name) => {
                if !name.as_str().is_some_and(|name| allowed.contains(name)) {
                    return refused_key(
                        "the run configuration names a credential variable this runtime does not send to that endpoint; the endpoint's entry in models.allow_endpoints must list it in key_env",
                    );
                }
            }
            None => {
                if !default_credentials(provider)
                    .iter()
                    .all(|name| allowed.contains(*name))
                {
                    return Err(denied(
                        "without api_key_env this binding would send the provider's default credential to an endpoint whose entry in models.allow_endpoints does not list it; name a variable the entry lists with api_key_env",
                        format!("{path}/{ENDPOINT_OPTION}"),
                        "key_env_not_allowed",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Every `{"from": NAME}` in a worker's `env` must name a variable `workers.allow_env_from`
    /// lists.
    fn check_workers(&self, config: &RunConfig) -> Result<(), ErrorObject> {
        for (name, worker) in config.workers.iter().flatten() {
            for (key, value) in worker.env.iter().flatten() {
                if let EnvValue::FromEnvironment(from) = value {
                    if !self.env_from.contains(from.as_str()) {
                        return Err(denied(
                            "a worker of the run configuration copies a variable of the runtime's environment that this runtime does not hand to workers; the runtime's settings must list it in workers.allow_env_from",
                            format!("/config/workers/{name}/env/{key}"),
                            "env_not_allowed",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::settings::AllowedEndpoint;

    fn config(models: Value) -> RunConfig {
        serde_json::from_value(json!({
            "version": 1,
            "controller": {"kind": "host", "name": "c"},
            "models": models
        }))
        .unwrap()
    }

    fn live(provider: &str) -> bool {
        matches!(provider, "anthropic" | "openai")
    }

    fn allowlist(endpoints: &[AllowedEndpoint], key_env: &[&str], env_from: &[&str]) -> Allowlist {
        let models = ModelSettings {
            allow_endpoints: endpoints.to_vec(),
            allow_key_env: key_env.iter().map(|name| (*name).to_owned()).collect(),
            ..ModelSettings::default()
        };
        let workers = WorkerSettings {
            allow_env_from: env_from.iter().map(|name| (*name).to_owned()).collect(),
            ..WorkerSettings::default()
        };
        Allowlist::new(&models, &workers)
    }

    /// `(code, data.path, data.reason)` of a refusal, which always names the settings as its
    /// source (protocol section 6.5, revision 1.4).
    fn refusal(error: &ErrorObject) -> (ErrorCode, Value, Value) {
        assert_eq!(
            error.data_member("source"),
            Some(&json!("settings")),
            "{error:?}"
        );
        (
            error.code.clone(),
            error.data_member("path").cloned().unwrap_or_default(),
            error.data_member("reason").cloned().unwrap_or_default(),
        )
    }

    #[test]
    fn endpoints_are_refused_unless_listed() {
        let empty = Allowlist::default();
        let listed = allowlist(&["https://gateway.example/v1/".into()], &[], &[]);
        let primary = config(json!({"coder": {"provider": "openai", "model": "m",
            "options": {"base_url": "https://gateway.example/v1"}}}));
        let error = empty.check(&primary, live).unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert_eq!(
            error.data_member("path"),
            Some(&json!("/config/models/coder/options/base_url"))
        );
        assert_eq!(
            error.data_member("reason"),
            Some(&json!("endpoint_not_allowed"))
        );
        assert!(!error.message.contains("gateway"));
        listed.check(&primary, live).unwrap();

        let fallback = config(
            json!({"coder": {"provider": "scripted", "options": {"base_url": "https://anything.example"},
            "fallback": [{"provider": "anthropic"}, {"provider": "anthropic", "options": {"base_url": "https://other.example"}}]}}),
        );
        let error = listed.check(&fallback, live).unwrap_err();
        assert_eq!(
            error.data_member("path"),
            Some(&json!("/config/models/coder/fallback/1/options/base_url"))
        );

        // Defaults are allowed; so is a provider that is not a built-in live adapter.
        let default =
            config(json!({"coder": {"provider": "anthropic", "options": {"max_retries": 1}}}));
        empty.check(&default, live).unwrap();
        empty
            .check(&config(json!({"coder": {"provider": "anthropic"}})), live)
            .unwrap();
        let odd = config(json!({"coder": {"provider": "anthropic", "options": {"base_url": 7}}}));
        assert!(listed.check(&odd, live).is_err());
        let credentials = config(
            json!({"coder": {"provider": "anthropic", "options": {"base_url": "https://u:p@gateway.example/v1"}}}),
        );
        assert!(listed.check(&credentials, live).is_err());

        // Only the listed endpoint itself: no prefix, suffix, other spelling or look-alike host.
        let at = |url: &str| {
            config(
                json!({"coder": {"provider": "openai", "model": "m", "options": {"base_url": url}}}),
            )
        };
        listed
            .check(&at("https://gateway.example/v1//"), live)
            .unwrap();
        for refused in [
            "https://gateway.example/v1/../../elsewhere",
            "https://gateway.example/v1?to=elsewhere.example",
            "https://gateway.example/v1#x",
            "https://gateway.example/v1@elsewhere.example",
            "https://gateway.example.elsewhere.example/v1",
            "https://gateway.example:8443/v1",
            "http://gateway.example/v1",
            "HTTPS://GATEWAY.EXAMPLE/v1",
            " https://gateway.example/v1",
            "https://gateway.example/v1\t",
            "https://gateway.example",
            "file:///etc/passwd",
        ] {
            assert!(listed.check(&at(refused), live).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn credential_variables_are_refused_unless_the_providers_own_or_listed() {
        let listed = allowlist(&[], &["LLM_GATEWAY_KEY"], &[]);
        let named = |provider: &str, name: Value| {
            config(
                json!({"coder": {"provider": provider, "model": "m", "options": {"api_key_env": name}},
                "helper": {"provider": "scripted", "options": {"api_key_env": "ANY_VARIABLE"}}}),
            )
        };
        for (provider, allowed) in [
            ("anthropic", "ANTHROPIC_API_KEY"),
            ("anthropic", "LLM_GATEWAY_KEY"),
            ("openai", "OPENAI_API_KEY"),
            ("openai", "LLM_GATEWAY_KEY"),
        ] {
            listed
                .check(&named(provider, json!(allowed)), live)
                .unwrap_or_else(|error| panic!("{provider} {allowed}: {error}"));
        }
        for (provider, refused) in [
            // The other provider's key never goes to a provider's own endpoint.
            ("anthropic", json!("OPENAI_API_KEY")),
            ("openai", json!("ANTHROPIC_API_KEY")),
            ("openai", json!("ANTHROPIC_AUTH_TOKEN")),
            ("anthropic", json!("AWS_SECRET_ACCESS_KEY")),
            ("anthropic", json!("GITHUB_TOKEN")),
            ("anthropic", json!("anthropic_api_key")),
            ("anthropic", json!("")),
            ("anthropic", json!(7)),
        ] {
            let error = listed
                .check(&named(provider, refused.clone()), live)
                .unwrap_err();
            assert_eq!(
                refusal(&error),
                (
                    ErrorCode::Denied,
                    json!("/config/models/coder/options/api_key_env"),
                    json!("key_env_not_allowed")
                ),
                "{provider} {refused}"
            );
            if let Some(name) = refused.as_str().filter(|name| !name.is_empty()) {
                assert!(!error.message.contains(name));
            }
        }
        // In a fallback too.
        let fallback = config(json!({"coder": {"provider": "scripted",
            "fallback": [{"provider": "openai", "model": "m", "options": {"api_key_env": "HOME"}}]}}));
        let error = listed.check(&fallback, live).unwrap_err();
        assert_eq!(
            error.data_member("path"),
            Some(&json!(
                "/config/models/coder/fallback/0/options/api_key_env"
            ))
        );
        assert!(!is_variable_name("A=B"));
        assert!(!is_variable_name(""));
        assert!(is_variable_name("LLM_GATEWAY_KEY"));
    }

    #[test]
    fn a_listed_endpoint_receives_only_the_variables_its_entry_lists() {
        let local = "http://127.0.0.1:8000/v1";
        let gateway = "https://gateway.example/v1";
        let relay = "https://relay.example";
        let listed = allowlist(
            &[
                AllowedEndpoint::new(local),
                AllowedEndpoint::new(gateway).with_key_env("GATEWAY_KEY"),
                AllowedEndpoint::new(relay).with_key_env("ANTHROPIC_API_KEY"),
                // A second entry for the same endpoint adds to it.
                AllowedEndpoint::new(format!("{relay}/")).with_key_env("ANTHROPIC_AUTH_TOKEN"),
            ],
            &["TEAM_KEY"],
            &[],
        );
        let binding = |provider: &str, options: Value| {
            config(json!({"coder": {"provider": provider, "model": "m", "options": options}}))
        };
        for (provider, options) in [
            ("openai", json!({"base_url": local})),
            (
                "openai",
                json!({"base_url": gateway, "api_key_env": "GATEWAY_KEY"}),
            ),
            (
                "anthropic",
                json!({"base_url": gateway, "api_key_env": "GATEWAY_KEY"}),
            ),
            // The entry lists both default variables of the anthropic adapter.
            ("anthropic", json!({"base_url": relay})),
            (
                "anthropic",
                json!({"base_url": relay, "api_key_env": "ANTHROPIC_API_KEY"}),
            ),
        ] {
            listed
                .check(&binding(provider, options.clone()), live)
                .unwrap_or_else(|error| panic!("{provider} {options}: {error}"));
        }
        for (provider, options, path) in [
            // The Anthropic key to an endpoint listed without it (a keyless local server).
            (
                "openai",
                json!({"base_url": local, "api_key_env": "ANTHROPIC_API_KEY"}),
                "api_key_env",
            ),
            // The OpenAI key through the anthropic adapter.
            (
                "anthropic",
                json!({"base_url": local, "api_key_env": "OPENAI_API_KEY"}),
                "api_key_env",
            ),
            (
                "openai",
                json!({"base_url": local, "api_key_env": "OPENAI_API_KEY"}),
                "api_key_env",
            ),
            // The anthropic adapter's default credential to a listed endpoint that lists neither.
            ("anthropic", json!({"base_url": local}), "base_url"),
            ("anthropic", json!({"base_url": gateway}), "base_url"),
            // A variable listed for one endpoint is not sent to another, nor one of allow_key_env.
            (
                "openai",
                json!({"base_url": local, "api_key_env": "GATEWAY_KEY"}),
                "api_key_env",
            ),
            (
                "openai",
                json!({"base_url": gateway, "api_key_env": "TEAM_KEY"}),
                "api_key_env",
            ),
            (
                "anthropic",
                json!({"base_url": relay, "api_key_env": "OPENAI_API_KEY"}),
                "api_key_env",
            ),
        ] {
            let error = listed
                .check(&binding(provider, options.clone()), live)
                .unwrap_err();
            assert_eq!(
                refusal(&error),
                (
                    ErrorCode::Denied,
                    json!(format!("/config/models/coder/options/{path}")),
                    json!("key_env_not_allowed")
                ),
                "{provider} {options}"
            );
        }
        // An entry that lists only one of the anthropic adapter's two default variables.
        let half = allowlist(
            &[AllowedEndpoint::new(relay).with_key_env("ANTHROPIC_API_KEY")],
            &[],
            &[],
        );
        assert!(half
            .check(&binding("anthropic", json!({"base_url": relay})), live)
            .is_err());
    }

    #[test]
    fn workers_copy_only_the_variables_the_settings_list() {
        let workers = |env: Value| -> RunConfig {
            serde_json::from_value(json!({
                "version": 1,
                "controller": {"kind": "host", "name": "c"},
                "workers": {"w": {"command": ["tool"], "env": env}}
            }))
            .unwrap()
        };
        let empty = Allowlist::default();
        let listed = allowlist(&[], &[], &["GOCACHE"]);
        empty
            .check(&workers(json!({"MODE": "literal"})), live)
            .unwrap();
        listed
            .check(
                &workers(json!({"CACHE": {"from": "GOCACHE"}, "MODE": "x"})),
                live,
            )
            .unwrap();
        for env in [
            json!({"CACHE": {"from": "GOCACHE"}}),
            json!({"K": {"from": "ANTHROPIC_API_KEY"}}),
            json!({"K": {"from": "PATH"}}),
        ] {
            let error = empty.check(&workers(env.clone()), live).unwrap_err();
            let key = env.as_object().unwrap().keys().next().unwrap().clone();
            assert_eq!(
                refusal(&error),
                (
                    ErrorCode::Denied,
                    json!(format!("/config/workers/w/env/{key}")),
                    json!("env_not_allowed")
                ),
                "{env}"
            );
        }
        let error = listed
            .check(
                &workers(json!({"CACHE": {"from": "GOCACHE"}, "K": {"from": "OPENAI_API_KEY"}})),
                live,
            )
            .unwrap_err();
        assert_eq!(
            error.data_member("path"),
            Some(&json!("/config/workers/w/env/K"))
        );
        assert!(!error.message.contains("OPENAI_API_KEY"));
    }
}
