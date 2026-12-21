//! The state of a script controller (specification section 6.8, revision 1.4).
//!
//! A script controller writes its program as ordinary code that awaits model calls, tool calls,
//! input, checkpoints and child runs. It is replayed from the start for every decide request, with the
//! outcomes so far kept in its `state` as a journal. The layout of that state is a convention of
//! the specification, so that every binding's script controller reads what another one wrote:
//! [`ScriptState`], [`JournalEntry`] and [`JournalPending`] are the schema definitions of the
//! same names in `controller.schema.json`. The runtime never looks inside `state`; no message
//! refers to these types.
//!
//! The digest of an action's arguments (section 6.8.4) is a SHA-256 of an RFC 8785 text; this
//! crate has no hash function, so the reference script controller (`reins-core`, module
//! `script`) computes it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{string_enum, BoundEvidence};
use crate::error::ErrorObject;
use crate::ident::{Digest, Name};
use crate::serde_util::present;

string_enum! {
    /// The action a journal entry or a pending action is about.
    JournalEntryType, kind = "journal entry type" {
        /// A `model` action and its `model` event.
        Model = "model",
        /// A `tool` action and its `tool` event.
        Tool = "tool",
        /// An `input` action and its `input` event.
        Input = "input",
        /// A `checkpoint` action and its `checkpoint` event.
        Checkpoint = "checkpoint",
        /// A `spawn` action and its `spawn` event (section 6.8.9, capability `children`).
        Spawn = "spawn",
        /// A `join` action and its `join` event (section 6.8.9, capability `children`).
        Join = "join",
    }
}

impl JournalEntryType {
    /// Whether entries of this type carry a `name`: `model` and `tool`.
    pub const fn has_name(self) -> bool {
        matches!(self, JournalEntryType::Model | JournalEntryType::Tool)
    }
}

/// The `state` of a script controller: `{"journal": [...], "pending"?: {...}}` and nothing else.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptState {
    /// The outcomes of the script's actions, in the order the script performed them.
    pub journal: Vec<JournalEntry>,
    /// The action the reply that wrote this state proposed. Absent after a reply that ends the
    /// run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<JournalPending>,
}

/// One journal entry: the controller event that answered an action, without `null` members,
/// plus the digest of the action's arguments.
///
/// Deserialization refuses what the schema refuses about the outcome: exactly one of `value` and
/// `error`, and `evidence` only with a `value`. That `name` is present exactly for `model` and
/// `tool`, and `evidence` only on a `tool` entry, is checked by the schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "JournalEntryWire")]
pub struct JournalEntry {
    /// The action, and the event that answered it.
    #[serde(rename = "type")]
    pub entry_type: JournalEntryType,
    /// The model role or the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Name>,
    /// Digest of the action's arguments (section 6.8.4).
    pub args: Digest,
    /// The value of the event. `Some(Value::Null)` is a real `null` value.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<Value>,
    /// The error of the event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
    /// Evidence of a `tool` entry, when the event carried evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<BoundEvidence>>,
}

/// The members of [`JournalEntry`] as they arrive, before the outcome check.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalEntryWire {
    #[serde(rename = "type")]
    entry_type: JournalEntryType,
    #[serde(default)]
    name: Option<Name>,
    args: Digest,
    #[serde(default, deserialize_with = "present")]
    value: Option<Value>,
    #[serde(default)]
    error: Option<ErrorObject>,
    #[serde(default)]
    evidence: Option<Vec<BoundEvidence>>,
}

impl TryFrom<JournalEntryWire> for JournalEntry {
    type Error = &'static str;

    fn try_from(wire: JournalEntryWire) -> Result<Self, Self::Error> {
        match (&wire.value, &wire.error) {
            (Some(_), Some(_)) => return Err("a journal entry has a value or an error, not both"),
            (None, None) => return Err("a journal entry needs a value or an error"),
            _ => {}
        }
        if wire.evidence.is_some() && wire.value.is_none() {
            return Err("evidence in a journal entry goes with a value");
        }
        Ok(Self {
            entry_type: wire.entry_type,
            name: wire.name,
            args: wire.args,
            value: wire.value,
            error: wire.error,
            evidence: wire.evidence,
        })
    }
}

/// The action a script controller's reply proposes, kept in its state until the event that
/// answers it arrives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalPending {
    /// The action type.
    #[serde(rename = "type")]
    pub entry_type: JournalEntryType,
    /// The model role or the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Name>,
    /// Digest of the action's arguments.
    pub args: Digest,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_state_reads_and_writes_back_unchanged() {
        let digest = format!("sha256:{}", "0".repeat(64));
        let text = json!({
            "journal": [
                {"type": "model", "name": "plan", "args": digest, "value": null},
                {"type": "checkpoint", "args": digest, "value": {}},
                {"type": "tool", "name": "fs.read", "args": digest,
                 "error": {"code": "tool_failed", "message": "no such file"}}
            ],
            "pending": {"type": "input", "args": digest}
        });
        let state: ScriptState = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(state.journal.len(), 3);
        assert_eq!(state.journal[0].value, Some(Value::Null));
        assert_eq!(state.journal[2].value, None);
        assert_eq!(
            state.pending.as_ref().map(|pending| pending.entry_type),
            Some(JournalEntryType::Input)
        );
        assert_eq!(serde_json::to_value(&state).unwrap(), text);
    }

    #[test]
    fn other_members_are_refused() {
        let error = serde_json::from_value::<ScriptState>(json!({"journal": [], "notes": 1}));
        assert!(error.is_err());
        let digest = format!("sha256:{}", "0".repeat(64));
        let error =
            serde_json::from_value::<JournalPending>(json!({"type": "finish", "args": digest}));
        assert!(error.is_err());
        assert!(JournalEntryType::Tool.has_name());
        assert!(!JournalEntryType::Checkpoint.has_name());
    }

    #[test]
    fn spawn_and_join_entries_have_no_name() {
        let digest = format!("sha256:{}", "0".repeat(64));
        let text = json!({
            "journal": [
                {"type": "spawn", "args": digest,
                 "value": {"children": [{"key": "a", "run": "parent/0/a"}]}},
                {"type": "join", "args": digest,
                 "error": {"code": "validation_failed", "message": "not a child"}}
            ],
            "pending": {"type": "join", "args": digest}
        });
        let state: ScriptState = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(state.journal[0].entry_type, JournalEntryType::Spawn);
        assert_eq!(state.journal[1].entry_type, JournalEntryType::Join);
        assert_eq!(serde_json::to_value(&state).unwrap(), text);
        assert!(!JournalEntryType::Spawn.has_name());
        assert!(!JournalEntryType::Join.has_name());
    }
}
