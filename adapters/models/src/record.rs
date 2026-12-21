//! Record model calls to JSON Lines and replay them without network access.
//!
//! [`RecordingProvider`] wraps any provider: it forwards each call, and records the call (role,
//! provider, model, arguments, binding options), every delta and the outcome (output and usage,
//! or the error). [`ReplayProvider`] answers calls from such a recording: the same deltas, then
//! the same outcome, with no network access and no clock, so a run replays deterministically.
//!
//! One JSON object per line ([`Recording`]):
//!
//! ```text
//! {"v":1,"key":"sha256:…","role":"coder","provider":"anthropic","model":"claude-opus-5-5",
//!  "args":{…},"options":{…},"deltas":[{"text":"Hi"}],"value":{…},"usage":{…}}
//! ```
//!
//! `key` is the digest of the canonical JSON (RFC 8785) of `{"args", "model", "options",
//! "provider"}` of the call ([`call_key`]). A replay looks the call's key up: recordings with the
//! same key are returned in the order they were recorded, and the last one again once they are
//! used up (a re-executed call gets the same answer). In [sequential](ReplayProvider::sequential)
//! mode keys are ignored and recordings are returned in file order. A call without a recording
//! fails with `model_failed` (`data.reason` `replay_miss`, `data.key`).
//!
//! Calls that end `cancelled` are not recorded: cancellation belongs to the run, not to the
//! model. Recordings hold what the adapters return, which never includes credentials; they do
//! hold the prompts and outputs, so treat recording files like transcripts.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::hash::{canonical_json, digest};
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_protocol::common::{ChatFeatureSet, ModelUsage};
use reins_protocol::{ErrorCode, ErrorObject};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The version of the recording format, written as `v`.
pub const FORMAT_VERSION: u64 = 1;

/// One recorded call: a line of the recording.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    /// [`FORMAT_VERSION`].
    pub v: u64,
    /// [`call_key`] of the call.
    pub key: String,
    /// The model role.
    pub role: String,
    /// The provider name of the binding.
    pub provider: String,
    /// The model of the binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The arguments.
    pub args: Map<String, Value>,
    /// The binding's options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
    /// The deltas, in order.
    #[serde(default)]
    pub deltas: Vec<Value>,
    /// The output, when the call succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// The usage the provider reported separately, when it succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ModelUsage>,
    /// The error, when the call failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl Recording {
    /// The outcome as the provider returned it.
    pub fn outcome(&self) -> Result<ModelOutput, ErrorObject> {
        match (&self.error, &self.value) {
            (Some(error), _) => Err(error.clone()),
            (None, Some(value)) => Ok(ModelOutput {
                value: value.clone(),
                usage: self.usage,
            }),
            (None, None) => Err(ErrorObject::new(
                ErrorCode::ModelFailed,
                "the recording has neither a value nor an error",
            )
            .with_data("reason", "replay_invalid")
            .with_data("key", self.key.clone())
            .with_retryable(false)),
        }
    }

    /// The recording as one line of JSON (without the line feed).
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("a recording serializes")
    }
}

/// The replay key of a call: `sha256:` and the digest of the canonical JSON of
/// `{"args", "model", "options", "provider"}`.
pub fn call_key(call: &ModelCall) -> String {
    let identity = json!({
        "args": call.args,
        "model": call.model,
        "options": call.options,
        "provider": call.provider.as_str(),
    });
    digest(canonical_json(&identity).as_bytes())
        .as_str()
        .to_owned()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records the calls of another provider. Cloning shares the recording.
#[derive(Clone)]
pub struct RecordingProvider {
    inner: Arc<dyn ModelProvider>,
    recordings: Arc<Mutex<Vec<Recording>>>,
    file: Option<Arc<Mutex<File>>>,
}

impl std::fmt::Debug for RecordingProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecordingProvider")
            .field("recordings", &lock(&self.recordings).len())
            .field("file", &self.file.is_some())
            .finish_non_exhaustive()
    }
}

impl RecordingProvider {
    /// Record in memory; read the result with [`recordings`](Self::recordings) or
    /// [`to_jsonl`](Self::to_jsonl).
    pub fn new(inner: Arc<dyn ModelProvider>) -> Self {
        Self {
            inner,
            recordings: Arc::new(Mutex::new(Vec::new())),
            file: None,
        }
    }

    /// Record in memory and append each recording to the file at `path` as soon as its call
    /// ends (the file is created when missing).
    pub fn to_file(inner: Arc<dyn ModelProvider>, path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: Some(Arc::new(Mutex::new(file))),
            ..Self::new(inner)
        })
    }

    /// The recordings so far, in the order the calls ended.
    pub fn recordings(&self) -> Vec<Recording> {
        lock(&self.recordings).clone()
    }

    /// The recordings as JSON Lines.
    pub fn to_jsonl(&self) -> String {
        lock(&self.recordings)
            .iter()
            .map(|recording| recording.to_line() + "\n")
            .collect()
    }

    /// A replay of what was recorded so far, declaring the chat features of the recorded
    /// provider.
    pub fn replay(&self) -> ReplayProvider {
        ReplayProvider::new(self.recordings()).with_features(self.inner.chat_features())
    }
}

#[async_trait]
impl ModelProvider for RecordingProvider {
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tap = DeltaSink::new({
            let seen = seen.clone();
            let deltas = deltas.clone();
            move |delta: Value| {
                lock(&seen).push(delta.clone());
                deltas.send(delta);
            }
        });
        let mut recording = Recording {
            v: FORMAT_VERSION,
            key: call_key(&call),
            role: call.role.as_str().to_owned(),
            provider: call.provider.as_str().to_owned(),
            model: call.model.clone(),
            args: call.args.clone(),
            options: call.options.clone(),
            deltas: Vec::new(),
            value: None,
            usage: None,
            error: None,
        };
        let outcome = self.inner.call(call, tap, cancel).await;
        if matches!(&outcome, Err(error) if error.code == ErrorCode::Cancelled) {
            return outcome;
        }
        recording.deltas = std::mem::take(&mut *lock(&seen));
        match &outcome {
            Ok(output) => {
                recording.value = Some(output.value.clone());
                recording.usage = output.usage;
            }
            Err(error) => recording.error = Some(error.clone()),
        }
        if let Some(file) = &self.file {
            let mut file = lock(file);
            // A recording that cannot be written must not fail the call it records.
            let _ = writeln!(file, "{}", recording.to_line()).and_then(|()| file.flush());
        }
        lock(&self.recordings).push(recording);
        outcome
    }

    /// The chat features of the recorded provider.
    fn chat_features(&self) -> ChatFeatureSet {
        self.inner.chat_features()
    }
}

/// Why a recording could not be read.
#[derive(Debug)]
pub enum ReplayError {
    /// The file could not be read.
    Io(std::io::Error),
    /// A line is not a recording.
    Line {
        /// 1-based line number.
        line: usize,
        /// What is wrong.
        reason: String,
    },
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplayError::Io(error) => write!(formatter, "the recording could not be read: {error}"),
            ReplayError::Line { line, reason } => {
                write!(formatter, "line {line} of the recording: {reason}")
            }
        }
    }
}

impl std::error::Error for ReplayError {}

/// Answers calls from recordings. Cloning shares the position in the recording.
#[derive(Clone, Debug)]
pub struct ReplayProvider {
    state: Arc<Mutex<ReplayState>>,
    sequential: bool,
    features: ChatFeatureSet,
}

#[derive(Debug)]
struct ReplayState {
    all: Vec<Recording>,
    next: usize,
    by_key: HashMap<String, (Vec<usize>, usize)>,
    used: Vec<bool>,
}

impl ReplayProvider {
    /// A replay that matches calls by [`call_key`].
    pub fn new(recordings: Vec<Recording>) -> Self {
        let mut by_key: HashMap<String, (Vec<usize>, usize)> = HashMap::new();
        for (index, recording) in recordings.iter().enumerate() {
            by_key
                .entry(recording.key.clone())
                .or_default()
                .0
                .push(index);
        }
        let used = vec![false; recordings.len()];
        Self {
            state: Arc::new(Mutex::new(ReplayState {
                all: recordings,
                next: 0,
                by_key,
                used,
            })),
            sequential: false,
            features: ChatFeatureSet::empty(),
        }
    }

    /// Read JSON Lines (blank lines are skipped).
    pub fn from_jsonl(text: &str) -> Result<Self, ReplayError> {
        let mut recordings = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let recording: Recording =
                serde_json::from_str(line).map_err(|error| ReplayError::Line {
                    line: index + 1,
                    reason: error.to_string(),
                })?;
            if recording.v != FORMAT_VERSION {
                return Err(ReplayError::Line {
                    line: index + 1,
                    reason: format!("format version {} is not {FORMAT_VERSION}", recording.v),
                });
            }
            recordings.push(recording);
        }
        Ok(Self::new(recordings))
    }

    /// Read a JSON Lines file.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ReplayError> {
        let text = std::fs::read_to_string(path).map_err(ReplayError::Io)?;
        Self::from_jsonl(&text)
    }

    /// Ignore keys: answer the n-th call with the n-th recording.
    #[must_use]
    pub fn sequential(mut self) -> Self {
        self.sequential = true;
        self
    }

    /// Declare the chat features (section 7.7) of the provider that was recorded, so that the
    /// engine sends this replay requests that use them. Default: none.
    #[must_use]
    pub fn with_features(mut self, features: ChatFeatureSet) -> Self {
        self.features = features;
        self
    }

    /// How many recordings no call has used yet.
    pub fn unused(&self) -> usize {
        lock(&self.state).used.iter().filter(|used| !**used).count()
    }

    fn take(&self, key: &str) -> Option<Recording> {
        let mut state = lock(&self.state);
        let index = if self.sequential {
            let index = state.next;
            if index >= state.all.len() {
                return None;
            }
            state.next += 1;
            index
        } else {
            let (indices, position) = state.by_key.get_mut(key)?;
            let index = indices[(*position).min(indices.len() - 1)];
            *position += 1;
            index
        };
        state.used[index] = true;
        Some(state.all[index].clone())
    }
}

#[async_trait]
impl ModelProvider for ReplayProvider {
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        if cancel.is_cancelled() {
            return Err(ErrorObject::new(
                ErrorCode::Cancelled,
                "the model call was cancelled",
            ));
        }
        let key = call_key(&call);
        let Some(recording) = self.take(&key) else {
            return Err(ErrorObject::new(
                ErrorCode::ModelFailed,
                format!(
                    "no recorded response for this call of role {} (provider {}, model {})",
                    call.role,
                    call.provider,
                    call.model.as_deref().unwrap_or("default")
                ),
            )
            .with_data("reason", "replay_miss")
            .with_data("key", key)
            .with_retryable(false));
        };
        for delta in &recording.deltas {
            deltas.send(delta.clone());
        }
        recording.outcome()
    }

    /// The features given to [`with_features`](Self::with_features); none by default.
    fn chat_features(&self) -> ChatFeatureSet {
        self.features
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: Value) -> ModelCall {
        ModelCall {
            call: "call_1".parse().unwrap(),
            effect: "r/0".parse().unwrap(),
            run: "r".parse().unwrap(),
            role: "coder".parse().unwrap(),
            provider: "anthropic".parse().unwrap(),
            model: Some("m".into()),
            args: args.as_object().unwrap().clone(),
            options: None,
            deadline_ms: 1000,
            attempt: 1,
        }
    }

    #[test]
    fn keys_ignore_member_order_and_the_role() {
        let first = call(json!({"a": 1, "b": [1, 2]}));
        let mut second = call(json!({"b": [1, 2], "a": 1}));
        second.role = "reviewer".parse().unwrap();
        second.attempt = 2;
        assert_eq!(call_key(&first), call_key(&second));
        assert!(call_key(&first).starts_with("sha256:"));
        let mut other = first.clone();
        other.model = Some("n".into());
        assert_ne!(call_key(&first), call_key(&other));
        let mut options = first.clone();
        options.options = Some(Map::new());
        assert_ne!(call_key(&first), call_key(&options));
    }

    #[test]
    fn lines_are_checked() {
        assert!(ReplayProvider::from_jsonl("\n\n").is_ok());
        let error = ReplayProvider::from_jsonl("\n{\"v\": 1}\n").unwrap_err();
        assert!(
            matches!(error, ReplayError::Line { line: 2, .. }),
            "{error}"
        );
        let line = Recording {
            v: 2,
            key: "k".into(),
            role: "r".into(),
            provider: "p".into(),
            model: None,
            args: Map::new(),
            options: None,
            deltas: vec![],
            value: Some(json!(1)),
            usage: None,
            error: None,
        }
        .to_line();
        assert!(ReplayProvider::from_jsonl(&line).is_err());
    }
}
