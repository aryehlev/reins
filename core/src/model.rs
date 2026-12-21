//! Model providers: the adapters behind `model` actions (specification section 7.7).
//!
//! A `model` action names a *role*; `config.models.<role>` binds it to a provider by name, an
//! optional model identifier, provider options and an ordered list of fallbacks. The engine
//! calls the provider with a [`ModelCall`], forwards its deltas to hosts as ephemeral
//! `model.delta` events, and gives the controller only the complete output.
//!
//! Live providers (Anthropic, OpenAI-compatible) live in a separate crate. This module has the
//! trait and [`ScriptedProvider`], which returns fixed responses.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;

use async_trait::async_trait;
use reins_protocol::common::{ChatFeatureSet, ModelUsage};
use reins_protocol::ident::{CallId, EffectId, Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};

use crate::call::{CancelToken, DeltaSink};
use crate::error::errors;

/// One attempt to obtain output from a model.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelCall {
    /// The call ID of this attempt.
    pub call: CallId,
    /// The effect ID of the `model` action; the same for every attempt (fallbacks, re-executions).
    pub effect: EffectId,
    /// The run.
    pub run: RunId,
    /// The role the controller named.
    pub role: Name,
    /// The provider name of this attempt's binding.
    pub provider: Name,
    /// The provider's model identifier from the binding.
    pub model: Option<String>,
    /// The request: the action's `args`, or what the context builder assembled from them.
    /// Live providers expect the canonical chat request; a scripted provider accepts anything.
    pub args: Map<String, Value>,
    /// Provider options from the binding (never credentials).
    pub options: Option<Map<String, Value>>,
    /// Milliseconds the provider has; the engine enforces it.
    pub deadline_ms: u64,
    /// 1 for the primary binding, 2 for the first fallback, and so on.
    pub attempt: u64,
}

/// The complete output of a model call.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelOutput {
    /// The output the controller receives as the `value` of the `model` event. Live providers
    /// return the canonical `ChatOutput`.
    pub value: Value,
    /// Consumption, counted against `max_tokens` and `max_cost_usd`. When absent the engine
    /// reads `value.usage` if it is a well-formed `ModelUsage`.
    pub usage: Option<ModelUsage>,
}

impl ModelOutput {
    /// Output without separate usage.
    pub fn new(value: Value) -> Self {
        Self { value, usage: None }
    }

    /// Output with usage.
    pub fn with_usage(value: Value, usage: ModelUsage) -> Self {
        Self {
            value,
            usage: Some(usage),
        }
    }

    /// The usage the engine accounts for: `usage`, or `value.usage` when it parses.
    pub fn effective_usage(&self) -> Option<ModelUsage> {
        self.usage
            .or_else(|| serde_json::from_value(self.value.get("usage")?.clone()).ok())
    }
}

/// A model adapter.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// Produce output. Send deltas through `deltas` while running. Return when `cancel` fires
    /// if you can; the engine stops waiting either way. Errors are restricted as section 4.4
    /// says: codes other than `model_failed`, `validation_failed`, `cancelled`, `internal`
    /// and `x_...` reach the controller wrapped in `model_failed`.
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject>;

    /// The chat features (section 7.7) this provider supports: `structured`, `image`,
    /// `document`. The engine refuses a model call whose canonical request uses a feature that
    /// one of the role's bindings does not declare, before the provider sees it, and reports a
    /// role's features in `run_info.models`. Default: none, so a provider written before revision
    /// 1.4 never receives the new members.
    fn chat_features(&self) -> ChatFeatureSet {
        ChatFeatureSet::empty()
    }
}

/// One scripted answer.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptedResponse {
    /// Deltas to send first.
    pub deltas: Vec<Value>,
    /// The outcome. `None` means: never answer, until the call is cancelled.
    pub outcome: Option<Result<ModelOutput, ErrorObject>>,
}

impl ScriptedResponse {
    /// A response with a value.
    pub fn value(value: Value) -> Self {
        Self {
            deltas: Vec::new(),
            outcome: Some(Ok(ModelOutput::new(value))),
        }
    }

    /// A response with a value and usage.
    pub fn with_usage(value: Value, usage: ModelUsage) -> Self {
        Self {
            deltas: Vec::new(),
            outcome: Some(Ok(ModelOutput::with_usage(value, usage))),
        }
    }

    /// A failure.
    pub fn error(error: ErrorObject) -> Self {
        Self {
            deltas: Vec::new(),
            outcome: Some(Err(error)),
        }
    }

    /// Send `deltas`, then never answer until cancelled.
    pub fn hang(deltas: Vec<Value>) -> Self {
        Self {
            deltas,
            outcome: None,
        }
    }

    /// Send `deltas` before the outcome.
    #[must_use]
    pub fn streaming(mut self, deltas: Vec<Value>) -> Self {
        self.deltas = deltas;
        self
    }
}

#[derive(Debug, Default)]
struct ScriptState {
    queues: BTreeMap<String, VecDeque<ScriptedResponse>>,
    assigned: HashMap<(String, String), ScriptedResponse>,
    calls: Vec<ModelCall>,
}

/// A provider with fixed responses per role.
///
/// The first call for an effect takes the next response of its role; a later call for the
/// same effect (a re-execution after a recovery) gets the same response again, so a resumed
/// run sees what an uninterrupted run would have seen. Every call is recorded.
#[derive(Debug, Default)]
pub struct ScriptedProvider {
    state: Mutex<ScriptState>,
    fallback: Option<ScriptedResponse>,
    features: ChatFeatureSet,
}

impl ScriptedProvider {
    /// A provider without responses.
    pub fn new() -> Self {
        Self::default()
    }

    /// A provider that answers every call with the same response.
    pub fn always(response: ScriptedResponse) -> Self {
        Self {
            state: Mutex::default(),
            fallback: Some(response),
            features: ChatFeatureSet::empty(),
        }
    }

    /// Declare chat features ([`ModelProvider::chat_features`]). Default: none.
    #[must_use]
    pub fn with_features(mut self, features: ChatFeatureSet) -> Self {
        self.features = features;
        self
    }

    /// Append a response for `role`.
    #[must_use]
    pub fn respond(self, role: &str, response: ScriptedResponse) -> Self {
        self.lock()
            .queues
            .entry(role.to_owned())
            .or_default()
            .push_back(response);
        self
    }

    /// Append a response with `value` for `role`.
    #[must_use]
    pub fn respond_value(self, role: &str, value: Value) -> Self {
        self.respond(role, ScriptedResponse::value(value))
    }

    /// The calls received so far.
    pub fn calls(&self) -> Vec<ModelCall> {
        self.lock().calls.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ScriptState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn select(&self, call: &ModelCall) -> Option<ScriptedResponse> {
        let mut state = self.lock();
        state.calls.push(call.clone());
        let key = (call.role.to_string(), call.effect.to_string());
        if let Some(response) = state.assigned.get(&key) {
            return Some(response.clone());
        }
        let next = state
            .queues
            .get_mut(call.role.as_str())
            .and_then(VecDeque::pop_front)
            .or_else(|| self.fallback.clone())?;
        state.assigned.insert(key, next.clone());
        Some(next)
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        let Some(response) = self.select(&call) else {
            return Err(ErrorObject::new(
                ErrorCode::ModelFailed,
                format!(
                    "the scripted provider has no response left for role {}",
                    call.role
                ),
            ));
        };
        for delta in response.deltas {
            deltas.send(delta);
            tokio::task::yield_now().await;
        }
        match response.outcome {
            Some(outcome) => outcome,
            None => {
                cancel.cancelled().await;
                Err(errors::cancelled("the model call"))
            }
        }
    }

    fn chat_features(&self) -> ChatFeatureSet {
        self.features
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(effect: &str) -> ModelCall {
        ModelCall {
            call: "call_1".parse().unwrap(),
            effect: effect.parse().unwrap(),
            run: "r".parse().unwrap(),
            role: "coder".parse().unwrap(),
            provider: "scripted".parse().unwrap(),
            model: None,
            args: Map::new(),
            options: None,
            deadline_ms: 1000,
            attempt: 1,
        }
    }

    #[tokio::test]
    async fn responses_are_assigned_per_effect() {
        let provider = ScriptedProvider::new()
            .respond_value("coder", json!(1))
            .respond_value("coder", json!(2));
        let first = provider
            .call(call("r/0"), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        let again = provider
            .call(call("r/0"), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        let second = provider
            .call(call("r/2"), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        assert_eq!(
            (first.value, again.value, second.value),
            (json!(1), json!(1), json!(2))
        );
        let exhausted = provider
            .call(call("r/4"), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(exhausted.code, ErrorCode::ModelFailed);
        assert_eq!(provider.calls().len(), 4);
    }

    #[test]
    fn usage_is_read_from_the_value_when_absent() {
        let output = ModelOutput::new(json!({"usage": {"input_tokens": 3, "output_tokens": 4}}));
        assert_eq!(output.effective_usage().unwrap().output_tokens, 4);
        assert_eq!(ModelOutput::new(json!("text")).effective_usage(), None);
    }
}
