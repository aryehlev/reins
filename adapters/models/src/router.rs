//! Bind model roles to providers in Rust.
//!
//! A [`Router`] is a registry of providers by name and of [`Binding`]s by role (provider, model,
//! options and ordered fallbacks; specification section 9). It installs both into what runs the
//! loop:
//!
//! * [`Router::apply_to`] an [`AgentConfig`]: providers into `providers`, bindings into
//!   `bindings`;
//! * [`Router::register`] on an [`EngineBuilder`], and [`Router::models`] for the
//!   `config.models` of the runs.
//!
//! The engine then makes each attempt (the primary target, each fallback) a call of its own, with
//! its own events and deadline. The router also implements [`ModelProvider`] itself, for calling
//! models directly (scripts, tests, a controller of your own): it picks the binding by
//! [`ModelCall::role`] and tries the fallbacks in order when an attempt fails with `model_failed`
//! or `deadline_exceeded`, as the engine does.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::agent::AgentConfig;
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::engine::EngineBuilder;
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_protocol::common::ChatFeatureSet;
use reins_protocol::config::{ModelBinding, ModelTarget};
use reins_protocol::{ErrorCode, ErrorObject, Name};
use serde_json::{Map, Value};

use crate::anthropic::AnthropicProvider;
use crate::openai::OpenAiProvider;
use crate::transport::invalid;

/// One target: a provider, a model and options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Target {
    provider: String,
    model: Option<String>,
    options: Map<String, Value>,
}

impl Target {
    /// A target on `provider` with its default model.
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            ..Self::default()
        }
    }

    /// The model identifier.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// One option (for example `api_key_env`, `base_url` or `output_config`). Never a credential.
    #[must_use]
    pub fn option(mut self, member: impl Into<String>, value: Value) -> Self {
        self.options.insert(member.into(), value);
        self
    }

    fn to_target(&self, path: &str) -> Result<ModelTarget, ErrorObject> {
        Ok(ModelTarget {
            provider: provider_name(&self.provider, path)?,
            model: self.model.clone(),
            options: (!self.options.is_empty()).then(|| self.options.clone()),
        })
    }
}

/// What a role is bound to: a target and the targets to fall back to, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Binding {
    target: Target,
    fallback: Vec<Target>,
}

impl Binding {
    /// A binding to `provider` with its default model.
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            target: Target::new(provider),
            fallback: Vec::new(),
        }
    }

    /// The model identifier.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.target = self.target.model(model);
        self
    }

    /// One option of the primary target. Never a credential.
    #[must_use]
    pub fn option(mut self, member: impl Into<String>, value: Value) -> Self {
        self.target = self.target.option(member, value);
        self
    }

    /// A target to fall back to after the previous ones failed.
    #[must_use]
    pub fn fallback(mut self, target: Target) -> Self {
        self.fallback.push(target);
        self
    }

    /// The binding in the protocol's shape, for `config.models.<role>`.
    pub fn to_model_binding(&self) -> Result<ModelBinding, ErrorObject> {
        self.model_binding("/models")
    }

    fn model_binding(&self, path: &str) -> Result<ModelBinding, ErrorObject> {
        let primary = self.target.to_target(&format!("{path}/provider"))?;
        let fallback = self
            .fallback
            .iter()
            .enumerate()
            .map(|(index, target)| target.to_target(&format!("{path}/fallback/{index}/provider")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ModelBinding {
            provider: primary.provider,
            model: primary.model,
            options: primary.options,
            fallback: (!fallback.is_empty()).then_some(fallback),
        })
    }

    fn targets(&self) -> impl Iterator<Item = &Target> {
        std::iter::once(&self.target).chain(&self.fallback)
    }
}

fn provider_name(name: &str, path: &str) -> Result<Name, ErrorObject> {
    name.parse().map_err(|_| {
        invalid(
            "config",
            path,
            format!("{name:?} is not a provider name: 1 to 128 characters from A-Z a-z 0-9 _ . -"),
        )
    })
}

/// A registry of providers and role bindings.
#[derive(Clone, Default)]
pub struct Router {
    providers: BTreeMap<String, Arc<dyn ModelProvider>>,
    bindings: BTreeMap<String, Binding>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Router")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .field("bindings", &self.bindings)
            .finish()
    }
}

impl Router {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry with the built-in adapters under their provider names: `anthropic`
    /// ([`AnthropicProvider::new`]) and `openai` ([`OpenAiProvider::new`], which needs a
    /// `base_url` in its bindings).
    pub fn builtin() -> Self {
        Self::new()
            .provider(
                crate::anthropic::PROVIDER,
                Arc::new(AnthropicProvider::new()),
            )
            .provider(crate::openai::PROVIDER, Arc::new(OpenAiProvider::new()))
    }

    /// Register a provider under a name (replacing one of the same name).
    #[must_use]
    pub fn provider(mut self, name: impl Into<String>, provider: Arc<dyn ModelProvider>) -> Self {
        self.providers.insert(name.into(), provider);
        self
    }

    /// Bind a role (replacing an earlier binding of it).
    #[must_use]
    pub fn bind(mut self, role: impl Into<String>, binding: Binding) -> Self {
        self.bindings.insert(role.into(), binding);
        self
    }

    /// The registered providers.
    pub fn providers(&self) -> &BTreeMap<String, Arc<dyn ModelProvider>> {
        &self.providers
    }

    /// The bindings.
    pub fn bindings(&self) -> &BTreeMap<String, Binding> {
        &self.bindings
    }

    /// Check that every role and provider name is valid and every target names a registered
    /// provider. Fails with `validation_failed` (`data.stage` `config`).
    pub fn validate(&self) -> Result<(), ErrorObject> {
        for name in self.providers.keys() {
            provider_name(name, &format!("/providers/{name}"))?;
        }
        for (role, binding) in &self.bindings {
            let path = format!("/models/{role}");
            role.parse::<Name>()
                .map_err(|_| invalid("config", &path, format!("{role:?} is not a role name")))?;
            binding.model_binding(&path)?;
            for (index, target) in binding.targets().enumerate() {
                if !self.providers.contains_key(&target.provider) {
                    let at = if index == 0 {
                        format!("{path}/provider")
                    } else {
                        format!("{path}/fallback/{}/provider", index - 1)
                    };
                    return Err(invalid(
                        "config",
                        &at,
                        format!("no provider named {:?} is registered", target.provider),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The bindings in the protocol's shape, for `RunConfig::models`.
    pub fn models(&self) -> Result<BTreeMap<Name, ModelBinding>, ErrorObject> {
        self.validate()?;
        self.bindings
            .iter()
            .map(|(role, binding)| {
                let path = format!("/models/{role}");
                let name: Name = role.parse().map_err(|_| {
                    invalid("config", &path, format!("{role:?} is not a role name"))
                })?;
                Ok((name, binding.model_binding(&path)?))
            })
            .collect()
    }

    /// Register every provider on an engine builder.
    #[must_use]
    pub fn register(&self, mut builder: EngineBuilder) -> EngineBuilder {
        for (name, provider) in &self.providers {
            builder = builder.model_provider(name, provider.clone());
        }
        builder
    }

    /// Put the providers and the bindings into an agent configuration (replacing entries of the
    /// same names).
    pub fn apply_to(&self, config: &mut AgentConfig) -> Result<(), ErrorObject> {
        let models = self.models()?;
        for (name, provider) in &self.providers {
            config.providers.insert(name.clone(), provider.clone());
        }
        for (role, binding) in models {
            config.bindings.insert(role.into_string(), binding);
        }
        Ok(())
    }
}

#[async_trait]
impl ModelProvider for Router {
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        let role = call.role.as_str();
        let binding = self.bindings.get(role).ok_or_else(|| {
            invalid(
                "config",
                &format!("/models/{role}"),
                format!("the router has no binding for the role {role:?}"),
            )
        })?;
        let mut failures = Vec::new();
        for (index, target) in binding.targets().enumerate() {
            let provider = self.providers.get(&target.provider).ok_or_else(|| {
                invalid(
                    "config",
                    &format!("/models/{role}"),
                    format!("no provider named {:?} is registered", target.provider),
                )
            })?;
            let mut attempt = call.clone();
            attempt.provider = provider_name(&target.provider, &format!("/models/{role}"))?;
            attempt.model = target.model.clone();
            attempt.options = (!target.options.is_empty()).then(|| target.options.clone());
            attempt.attempt = index as u64 + 1;
            match provider.call(attempt, deltas.clone(), cancel.clone()).await {
                Ok(output) => return Ok(output),
                Err(error)
                    if matches!(
                        error.code,
                        ErrorCode::ModelFailed | ErrorCode::DeadlineExceeded
                    ) && !cancel.is_cancelled() =>
                {
                    failures.push(error);
                }
                Err(error) => return Err(error),
            }
        }
        let last = failures.pop().expect("a binding has at least one target");
        if failures.is_empty() {
            return Err(last);
        }
        let attempts = failures.len() + 1;
        Err(ErrorObject::new(
            last.code.clone(),
            format!(
                "all {attempts} targets of the role {role} failed; the last: {}",
                last.message
            ),
        )
        .with_cause(&last)
        .with_retryable(last.is_retryable()))
    }

    /// The chat features every registered provider declares (none without providers): the
    /// router may send a call of any role to any of them.
    fn chat_features(&self) -> ChatFeatureSet {
        ChatFeatureSet::common(
            self.providers
                .values()
                .map(|provider| provider.chat_features()),
        )
    }
}
