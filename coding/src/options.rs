//! Options of the loop and the reviewer, and the JSON Schemas of this crate.
//!
//! The schemas live in `coding/schema/` (JSON Schema draft 2020-12) and are embedded here. Options
//! that arrive as JSON (`config.controller.options` of the built-in controllers, or
//! [`Repair::from_options`](crate::Repair::from_options)) are validated against their schema
//! first; a violation is `validation_failed` with `data.stage` `config` and `data.path` at the
//! offending member.

use std::sync::OnceLock;

use reins_core::error::errors;
use reins_protocol::common::EffectClass;
use reins_protocol::schema::CompiledSchema;
use reins_protocol::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::checks::Check;

/// One of the JSON Schemas of this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Schema {
    /// `repair-options.schema.json`: the options of `coding.repair`.
    RepairOptions,
    /// `review-options.schema.json`: the options of `coding.review`.
    ReviewOptions,
    /// `repair-output.schema.json`: the `finish` output of the loop.
    RepairOutput,
    /// `review-output.schema.json`: the `finish` output of the reviewer (the findings).
    ReviewOutput,
}

const REPAIR_OPTIONS: &str = include_str!("../schema/repair-options.schema.json");
const REVIEW_OPTIONS: &str = include_str!("../schema/review-options.schema.json");
const REPAIR_OUTPUT: &str = include_str!("../schema/repair-output.schema.json");
const REVIEW_OUTPUT: &str = include_str!("../schema/review-output.schema.json");

static PARSED: [OnceLock<Value>; 4] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];
static COMPILED: [OnceLock<CompiledSchema>; 4] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

impl Schema {
    /// Every schema of the crate.
    pub const ALL: [Schema; 4] = [
        Schema::RepairOptions,
        Schema::ReviewOptions,
        Schema::RepairOutput,
        Schema::ReviewOutput,
    ];

    fn index(self) -> usize {
        match self {
            Schema::RepairOptions => 0,
            Schema::ReviewOptions => 1,
            Schema::RepairOutput => 2,
            Schema::ReviewOutput => 3,
        }
    }

    /// The file name under `coding/schema/`.
    pub fn file_name(self) -> &'static str {
        match self {
            Schema::RepairOptions => "repair-options.schema.json",
            Schema::ReviewOptions => "review-options.schema.json",
            Schema::RepairOutput => "repair-output.schema.json",
            Schema::ReviewOutput => "review-output.schema.json",
        }
    }

    /// The schema as text, exactly as the file holds it.
    pub fn text(self) -> &'static str {
        match self {
            Schema::RepairOptions => REPAIR_OPTIONS,
            Schema::ReviewOptions => REVIEW_OPTIONS,
            Schema::RepairOutput => REPAIR_OUTPUT,
            Schema::ReviewOutput => REVIEW_OUTPUT,
        }
    }

    /// The schema as JSON.
    pub fn json(self) -> &'static Value {
        PARSED[self.index()].get_or_init(|| {
            serde_json::from_str(self.text()).expect("the embedded schemas are JSON")
        })
    }

    /// The compiled schema (offline, draft 2020-12).
    pub fn compiled(self) -> &'static CompiledSchema {
        COMPILED[self.index()].get_or_init(|| {
            CompiledSchema::compile(self.json()).expect("the embedded schemas compile")
        })
    }

    /// Check `value` against the schema. A violation is `validation_failed` with `data.stage`
    /// `stage`, `data.path` (a JSON pointer) and `data.reason`.
    pub fn validate(self, value: &Value, stage: &str) -> Result<(), ErrorObject> {
        match self.compiled().validate(value) {
            Ok(()) => Ok(()),
            Err(issues) => {
                let first = issues.into_iter().next();
                let (path, reason) = first
                    .map(|issue| (issue.path, issue.message))
                    .unwrap_or_default();
                let at = if path.is_empty() {
                    "the value"
                } else {
                    path.as_str()
                };
                Err(errors::validation_failed_at(
                    stage,
                    &path,
                    format!("{} does not accept {at}: {reason}", self.file_name()),
                ))
            }
        }
    }
}

/// The default of `max_repairs`.
pub const DEFAULT_MAX_REPAIRS: u64 = 2;
/// The default of `max_turns`.
pub const DEFAULT_MAX_TURNS: u64 = 30;
/// The default of `max_tool_result_bytes`.
pub const DEFAULT_MAX_TOOL_RESULT_BYTES: u64 = 16 * 1024;
/// The default of `max_history_bytes`.
pub const DEFAULT_MAX_HISTORY_BYTES: u64 = 512 * 1024;
/// The default of `max_tokens`.
pub const DEFAULT_MAX_TOKENS: u64 = 16_000;
/// The default of `max_denials`.
pub const DEFAULT_MAX_DENIALS: u64 = 2;
/// The default of `max_corrections`.
pub const DEFAULT_MAX_CORRECTIONS: u64 = 2;

fn coder() -> String {
    "coder".to_owned()
}

fn reviewer() -> String {
    "reviewer".to_owned()
}

fn max_repairs() -> u64 {
    DEFAULT_MAX_REPAIRS
}

fn max_turns() -> u64 {
    DEFAULT_MAX_TURNS
}

fn max_tool_result_bytes() -> u64 {
    DEFAULT_MAX_TOOL_RESULT_BYTES
}

fn max_history_bytes() -> u64 {
    DEFAULT_MAX_HISTORY_BYTES
}

fn max_tokens() -> u64 {
    DEFAULT_MAX_TOKENS
}

fn max_denials() -> u64 {
    DEFAULT_MAX_DENIALS
}

fn max_corrections() -> u64 {
    DEFAULT_MAX_CORRECTIONS
}

/// The options of the default coding loop (`repair-options.schema.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairOptions {
    /// Model role. Default `coder`.
    #[serde(default = "coder")]
    pub model: String,
    /// Replaces the default system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Appended to the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Tools offered to the model; `None` means the default set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Evidence the loop produces after each attempt.
    #[serde(default)]
    pub checks: Vec<Check>,
    /// Run the checks before the first model call; `None` means "when there are checks".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<bool>,
    /// Repair attempts after the first.
    #[serde(default = "max_repairs")]
    pub max_repairs: u64,
    /// Model turns per attempt.
    #[serde(default = "max_turns")]
    pub max_turns: u64,
    /// Size cap of one tool result in the history.
    #[serde(default = "max_tool_result_bytes")]
    pub max_tool_result_bytes: u64,
    /// Size cap of the conversation.
    #[serde(default = "max_history_bytes")]
    pub max_history_bytes: u64,
    /// `max_tokens` of every model call.
    #[serde(default = "max_tokens")]
    pub max_tokens: u64,
    /// `options` of every chat request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_options: Option<Map<String, Value>>,
    /// Denied tool calls before the loop gives up.
    #[serde(default = "max_denials")]
    pub max_denials: u64,
}

impl Default for RepairOptions {
    fn default() -> Self {
        Self {
            model: coder(),
            system: None,
            instructions: None,
            tools: None,
            checks: Vec::new(),
            baseline: None,
            max_repairs: DEFAULT_MAX_REPAIRS,
            max_turns: DEFAULT_MAX_TURNS,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            max_history_bytes: DEFAULT_MAX_HISTORY_BYTES,
            max_tokens: DEFAULT_MAX_TOKENS,
            model_options: None,
            max_denials: DEFAULT_MAX_DENIALS,
        }
    }
}

impl RepairOptions {
    /// Read options from JSON (`None` is `{}`), after validating them against
    /// `repair-options.schema.json`.
    pub fn from_json(options: Option<&Map<String, Value>>) -> Result<Self, ErrorObject> {
        let value = Value::Object(options.cloned().unwrap_or_default());
        Schema::RepairOptions.validate(&value, "config")?;
        serde_json::from_value(value)
            .map_err(|error| errors::validation_failed("config", error.to_string()))
    }

    /// The options as JSON, in the shape of `repair-options.schema.json`.
    pub fn to_json(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(members)) => members,
            _ => Map::new(),
        }
    }
}

/// The options of the read-only reviewer (`review-options.schema.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewOptions {
    /// Model role. Default `reviewer`.
    #[serde(default = "reviewer")]
    pub model: String,
    /// Replaces the default system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Appended to the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Tools offered to the model besides `review.submit`; `None` means the default set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Effect classes besides `fs.read` that offered tools may declare. Unsafe for a reviewer
    /// meant to be read-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_effects: Vec<EffectClass>,
    /// Model turns in all.
    #[serde(default = "max_turns")]
    pub max_turns: u64,
    /// Size cap of one tool result in the history.
    #[serde(default = "max_tool_result_bytes")]
    pub max_tool_result_bytes: u64,
    /// Size cap of the conversation.
    #[serde(default = "max_history_bytes")]
    pub max_history_bytes: u64,
    /// `max_tokens` of every model call.
    #[serde(default = "max_tokens")]
    pub max_tokens: u64,
    /// `options` of every chat request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_options: Option<Map<String, Value>>,
    /// Correction rounds for findings with invalid locations.
    #[serde(default = "max_corrections")]
    pub max_corrections: u64,
}

impl Default for ReviewOptions {
    fn default() -> Self {
        Self {
            model: reviewer(),
            system: None,
            instructions: None,
            tools: None,
            allow_effects: Vec::new(),
            max_turns: DEFAULT_MAX_TURNS,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            max_history_bytes: DEFAULT_MAX_HISTORY_BYTES,
            max_tokens: DEFAULT_MAX_TOKENS,
            model_options: None,
            max_corrections: DEFAULT_MAX_CORRECTIONS,
        }
    }
}

impl ReviewOptions {
    /// Read options from JSON (`None` is `{}`), after validating them against
    /// `review-options.schema.json`.
    pub fn from_json(options: Option<&Map<String, Value>>) -> Result<Self, ErrorObject> {
        let value = Value::Object(options.cloned().unwrap_or_default());
        Schema::ReviewOptions.validate(&value, "config")?;
        serde_json::from_value(value)
            .map_err(|error| errors::validation_failed("config", error.to_string()))
    }

    /// The options as JSON, in the shape of `review-options.schema.json`.
    pub fn to_json(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(members)) => members,
            _ => Map::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn defaults_round_trip_through_the_schemas() {
        let repair = RepairOptions::from_json(None).unwrap();
        assert_eq!(repair, RepairOptions::default());
        let json = Value::Object(repair.to_json());
        Schema::RepairOptions.validate(&json, "config").unwrap();
        let review = ReviewOptions::from_json(None).unwrap();
        assert_eq!(review, ReviewOptions::default());
        Schema::ReviewOptions
            .validate(&Value::Object(review.to_json()), "config")
            .unwrap();
    }

    #[test]
    fn bad_options_name_the_member() {
        let options = json!({"max_repairs": -1});
        let error = RepairOptions::from_json(options.as_object()).unwrap_err();
        assert_eq!(error.code.as_str(), "validation_failed");
        assert_eq!(error.data_member("stage"), Some(&json!("config")));
        assert_eq!(error.data_member("path"), Some(&json!("/max_repairs")));
        let unknown = json!({"max_repair": 1});
        assert!(RepairOptions::from_json(unknown.as_object()).is_err());
        let effects = json!({"allow_effects": ["teleport"]});
        assert!(ReviewOptions::from_json(effects.as_object()).is_err());
    }
}
