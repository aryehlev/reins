//! Bounds on what enters a run and on what its result may hold (revision 1.4).
//!
//! * **Nesting** (specification section 12, rule 8; H7). Free-form values are refused where they
//!   enter when they nest deeper than [`MAX_VALUE_DEPTH`] levels (controller `state`:
//!   [`MAX_STATE_DEPTH`]), so that every message the engine derives from them stays within the
//!   codec's 128 levels. The entries are the host operations `start` (task input and every
//!   `options`), `signal` and `resolve` (`invalid_message`, `data.reason` `too_deep`), a decision
//!   (`controller_failed` with that `invalid_message` as `data.cause`), and the reply of a tool or
//!   a model adapter (`validation_failed`, stage `output`, `data.reason` `too_deep`; for the `data`
//!   of an error reply, a context builder's included, `tool_failed` or `model_failed`).
//! * **Results** (sections 5.3, 5.4 and 8.10; H6). [`ResultLimits`] bounds each evidence item, the
//!   evidence bound to one revision, the file list of a [`DiffRef`](reins_protocol::common::DiffRef)
//!   and the whole result of a run, so that a `result` reply, the `run.completed` event and every
//!   `events` page fit in one message (section 2.1).
//!
//! The engine clamps the limits into their bounds (the precedent of
//! [`lease_ms`](super::EngineBuilder::lease_ms)); a runtime that reads them from a settings file
//! refuses a value out of bounds instead, naming its path. The error `data` follows section 4.3:
//! `limit` is a number, `bound` names the setting, `size` is what was measured.

use std::ops::RangeInclusive;

use reins_protocol::common::{BoundEvidence, Evidence, Usage};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::Action;
use reins_protocol::depth::{too_deep, MAX_STATE_DEPTH, MAX_VALUE_DEPTH};
use reins_protocol::host::{ResolveResponse, Task};
use reins_protocol::{ErrorCode, ErrorObject};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::controller::Decision;
use crate::error::errors;
use crate::record::FinalResult;

/// Bounds on what the result of a run may hold (revision 1.4): each evidence item, the evidence
/// bound to one revision, the file list of a diff reference and the whole result.
///
/// Every limit has a default and bounds; [`EngineBuilder::result_limits`](super::EngineBuilder::result_limits)
/// clamps a value into its bounds. The names of the members are the runtime settings
/// `results.<member>`, which is also what `data.bound` of an error says (section 4.3).
///
/// ```
/// use reins_core::engine::ResultLimits;
///
/// let limits = ResultLimits::default().with_result_bytes(1).clamped();
/// assert_eq!(limits.result_bytes, *ResultLimits::RESULT_BYTES.start());
/// assert_eq!(limits.evidence_item_bytes, ResultLimits::DEFAULT_EVIDENCE_ITEM_BYTES);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResultLimits {
    /// The largest serialized evidence item a tool may return (`results.evidence_item_bytes`).
    pub evidence_item_bytes: u64,
    /// The most evidence, serialized as it is bound (`BoundEvidence`), that one revision of a
    /// workspace may collect (`results.revision_evidence_bytes`).
    pub revision_evidence_bytes: u64,
    /// The longest serialized `DiffRef.files` list; a longer list is omitted and the host reads
    /// the files from the diff artifact (`results.diff_files_bytes`).
    pub diff_files_bytes: u64,
    /// The largest serialized `run.completed` event, plus [`ENVELOPE_BYTES`](Self::ENVELOPE_BYTES)
    /// for the message around it; also the largest `events` page (`results.result_bytes`).
    pub result_bytes: u64,
}

impl ResultLimits {
    /// Default of [`evidence_item_bytes`](Self::evidence_item_bytes): 256 KiB.
    pub const DEFAULT_EVIDENCE_ITEM_BYTES: u64 = 262_144;
    /// Bounds of [`evidence_item_bytes`](Self::evidence_item_bytes).
    pub const EVIDENCE_ITEM_BYTES: RangeInclusive<u64> = 1_024..=1_048_576;
    /// Default of [`revision_evidence_bytes`](Self::revision_evidence_bytes): 4 MiB.
    pub const DEFAULT_REVISION_EVIDENCE_BYTES: u64 = 4_194_304;
    /// Bounds of [`revision_evidence_bytes`](Self::revision_evidence_bytes).
    pub const REVISION_EVIDENCE_BYTES: RangeInclusive<u64> = 65_536..=8_388_608;
    /// Default of [`diff_files_bytes`](Self::diff_files_bytes): 256 KiB.
    pub const DEFAULT_DIFF_FILES_BYTES: u64 = 262_144;
    /// Bounds of [`diff_files_bytes`](Self::diff_files_bytes).
    pub const DIFF_FILES_BYTES: RangeInclusive<u64> = 0..=1_048_576;
    /// Default of [`result_bytes`](Self::result_bytes): the line limit less 64 KiB, which leaves
    /// room for the `_ref` rule of section 2.1.
    pub const DEFAULT_RESULT_BYTES: u64 = reins_protocol::MAX_LINE_BYTES as u64 - 65_536;
    /// Bounds of [`result_bytes`](Self::result_bytes).
    pub const RESULT_BYTES: RangeInclusive<u64> = 1_048_576..=Self::DEFAULT_RESULT_BYTES;
    /// What the message around a result may add to the serialized `run.completed` event (the
    /// envelope of a `result` reply or an `event` notification), and what the members of an
    /// `events` page other than its events may take.
    pub const ENVELOPE_BYTES: u64 = 4_096;

    /// The runtime setting of [`evidence_item_bytes`](Self::evidence_item_bytes), as `data.bound`
    /// names it.
    pub const EVIDENCE_ITEM_BOUND: &'static str = "results.evidence_item_bytes";
    /// The runtime setting of [`revision_evidence_bytes`](Self::revision_evidence_bytes).
    pub const REVISION_EVIDENCE_BOUND: &'static str = "results.revision_evidence_bytes";
    /// The runtime setting of [`diff_files_bytes`](Self::diff_files_bytes).
    pub const DIFF_FILES_BOUND: &'static str = "results.diff_files_bytes";
    /// The runtime setting of [`result_bytes`](Self::result_bytes).
    pub const RESULT_BOUND: &'static str = "results.result_bytes";

    /// The same limits with `evidence_item_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_evidence_item_bytes(mut self, bytes: u64) -> Self {
        self.evidence_item_bytes = bytes;
        self
    }

    /// The same limits with `revision_evidence_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_revision_evidence_bytes(mut self, bytes: u64) -> Self {
        self.revision_evidence_bytes = bytes;
        self
    }

    /// The same limits with `diff_files_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_diff_files_bytes(mut self, bytes: u64) -> Self {
        self.diff_files_bytes = bytes;
        self
    }

    /// The same limits with `result_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_result_bytes(mut self, bytes: u64) -> Self {
        self.result_bytes = bytes;
        self
    }

    /// Every limit moved into its bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        let clamp =
            |value: u64, bounds: &RangeInclusive<u64>| value.clamp(*bounds.start(), *bounds.end());
        Self {
            evidence_item_bytes: clamp(self.evidence_item_bytes, &Self::EVIDENCE_ITEM_BYTES),
            revision_evidence_bytes: clamp(
                self.revision_evidence_bytes,
                &Self::REVISION_EVIDENCE_BYTES,
            ),
            diff_files_bytes: clamp(self.diff_files_bytes, &Self::DIFF_FILES_BYTES),
            result_bytes: clamp(self.result_bytes, &Self::RESULT_BYTES),
        }
    }
}

impl Default for ResultLimits {
    fn default() -> Self {
        Self {
            evidence_item_bytes: Self::DEFAULT_EVIDENCE_ITEM_BYTES,
            revision_evidence_bytes: Self::DEFAULT_REVISION_EVIDENCE_BYTES,
            diff_files_bytes: Self::DEFAULT_DIFF_FILES_BYTES,
            result_bytes: Self::DEFAULT_RESULT_BYTES,
        }
    }
}

/// The length in bytes of the compact JSON form of `value`, measured without building it.
pub(crate) fn json_size<T: Serialize + ?Sized>(value: &T) -> u64 {
    struct Counter(u64);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => u64::MAX,
    }
}

/// One reference token of a JSON Pointer: `~` becomes `~0` and `/` becomes `~1`.
fn escape(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// Where `value`, found at `prefix` (a JSON Pointer), nests deeper than `limit` levels: the
/// pointer of the first array or object past the limit, `prefix` included.
fn deep_at(prefix: &str, value: &Value, limit: usize) -> Option<String> {
    too_deep(value, limit).map(|pointer| format!("{prefix}{pointer}"))
}

/// [`deep_at`] for an object held as a map (it is level 1, its members level 2).
fn deep_map_at(prefix: &str, map: &Map<String, Value>, limit: usize) -> Option<String> {
    if limit == 0 {
        return Some(prefix.to_owned());
    }
    map.iter().find_map(|(name, member)| {
        let pointer = match limit - 1 {
            // Only the map itself is allowed: any array or object in it is too deep.
            0 => (member.is_array() || member.is_object()).then(String::new),
            inner => too_deep(member, inner),
        };
        pointer.map(|pointer| format!("{prefix}/{}{pointer}", escape(name)))
    })
}

/// `start` (section 8.3): the task input and every `options` of the task and the configuration,
/// with `data.path` a pointer into the params of `start`.
pub(crate) fn start_too_deep(task: &Task, config: &RunConfig) -> Option<ErrorObject> {
    let limit = MAX_VALUE_DEPTH;
    let mut found = deep_at("/task/input", &task.input, limit);
    let mut options = |prefix: String, map: Option<&Map<String, Value>>| {
        if found.is_none() {
            found = map.and_then(|map| deep_map_at(&prefix, map, limit));
        }
    };
    options(
        "/task/workspace/options".to_owned(),
        task.workspace
            .as_ref()
            .and_then(|spec| spec.options.as_ref()),
    );
    options(
        "/config/controller/options".to_owned(),
        config.controller.options.as_ref(),
    );
    for (role, binding) in config.models.iter().flatten() {
        let role = escape(role.as_str());
        options(
            format!("/config/models/{role}/options"),
            binding.options.as_ref(),
        );
        for (index, target) in binding.fallback.iter().flatten().enumerate() {
            options(
                format!("/config/models/{role}/fallback/{index}/options"),
                target.options.as_ref(),
            );
        }
    }
    options(
        "/config/context/options".to_owned(),
        config
            .context
            .as_ref()
            .and_then(|context| context.options.as_ref()),
    );
    found.map(|path| errors::too_deep(&path, limit))
}

/// `signal` (section 8.6): the input, with `data.path` a pointer into the params.
pub(crate) fn signal_too_deep(input: &Value) -> Option<ErrorObject> {
    deep_at("/input", input, MAX_VALUE_DEPTH).map(|path| errors::too_deep(&path, MAX_VALUE_DEPTH))
}

/// `resolve` (section 8.7): the value of an input response, with `data.path` a pointer into the
/// params.
pub(crate) fn response_too_deep(response: &ResolveResponse) -> Option<ErrorObject> {
    let ResolveResponse::Input(input) = response else {
        return None;
    };
    deep_at("/response/value", &input.value, MAX_VALUE_DEPTH)
        .map(|path| errors::too_deep(&path, MAX_VALUE_DEPTH))
}

/// A decision (section 6.5): `state` within [`MAX_STATE_DEPTH`], action arguments, `output`,
/// the `schema` of an `input` action, the `input` of each child of a `spawn`, the `data` of a
/// `fail` error and of `emit` items within [`MAX_VALUE_DEPTH`]. The error is the
/// `invalid_message` that becomes `data.cause` of `controller_failed`, with `data.path` a pointer
/// into the decide reply.
pub(crate) fn decision_too_deep(decision: &Decision) -> Option<ErrorObject> {
    if let Some(path) = deep_map_at("/state", &decision.state, MAX_STATE_DEPTH) {
        return Some(errors::too_deep(&path, MAX_STATE_DEPTH));
    }
    let limit = MAX_VALUE_DEPTH;
    let found = match &decision.action {
        Action::Model { args, .. } | Action::Tool { args, .. } => {
            deep_map_at("/action/args", args, limit)
        }
        Action::Finish {
            output: Some(output),
            ..
        } => deep_at("/action/output", output, limit),
        Action::Fail { error } => error
            .data
            .as_ref()
            .and_then(|data| deep_map_at("/action/error/data", data, limit)),
        // The schema of an `input` action travels in `input.requested` and in the `pending` of
        // a result as a value does, so it is bounded as one.
        Action::Input {
            schema: Some(schema),
            ..
        } => deep_at("/action/schema", schema.as_value(), limit),
        Action::Spawn { children } => children.iter().enumerate().find_map(|(index, child)| {
            deep_at(
                &format!("/action/children/{index}/input"),
                &child.input,
                limit,
            )
        }),
        _ => None,
    };
    let found = found.or_else(|| {
        decision
            .emit
            .iter()
            .flatten()
            .enumerate()
            .find_map(|(index, item)| {
                item.data
                    .as_ref()
                    .and_then(|data| deep_at(&format!("/emit/{index}/data"), data, limit))
            })
    });
    found.map(|path| errors::too_deep(&path, limit))
}

/// The error reply of a controller: its `data`, with `data.path` a pointer into the error reply.
pub(crate) fn decide_error_too_deep(error: &ErrorObject) -> Option<ErrorObject> {
    let path = deep_map_at("/error/data", error.data.as_ref()?, MAX_VALUE_DEPTH)?;
    Some(errors::too_deep(&path, MAX_VALUE_DEPTH))
}

/// A value of a tool or a model nests too deeply (section 12, rule 8): `validation_failed`,
/// stage `output`, with `data.reason` `too_deep`, `data.limit` and `data.path`.
fn too_deep_output(what: &str, path: &str, limit: usize) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("{what} nests deeper than {limit} levels at {path:?}"),
    )
    .with_data("stage", "output")
    .with_data("reason", "too_deep")
    .with_data("limit", limit as u64)
    .with_data("path", path)
}

/// The reply of a tool or a model adapter: its `value` and the `data` of its evidence, with
/// `data.path` a pointer into the reply's result (`/value/…`, `/evidence/<index>/data/…`).
pub(crate) fn output_too_deep(
    what: &str,
    value: &Value,
    evidence: &[Evidence],
) -> Option<ErrorObject> {
    let limit = MAX_VALUE_DEPTH;
    let path = deep_at("/value", value, limit).or_else(|| {
        evidence.iter().enumerate().find_map(|(index, item)| {
            item.data
                .as_ref()
                .and_then(|data| deep_at(&format!("/evidence/{index}/data"), data, limit))
        })
    })?;
    Some(too_deep_output(what, &path, limit))
}

/// The error a tool, a model adapter or a context builder returned, when its `data` nests too
/// deeply (section 12, rule 8): `code` (`tool_failed` or `model_failed`) with `data.cause` the
/// error without its `data`, `data.reason` `too_deep`, `data.limit` and `data.path` (into the
/// error). `None` when the error is within the limit.
pub(crate) fn error_too_deep(error: &ErrorObject, code: ErrorCode) -> Option<ErrorObject> {
    let path = deep_map_at("/data", error.data.as_ref()?, MAX_VALUE_DEPTH)?;
    Some(
        ErrorObject::new(
            code,
            format!(
                "the error's data nests deeper than {MAX_VALUE_DEPTH} levels: {}",
                error.message
            ),
        )
        .with_cause(&without_data(error))
        .with_data("reason", "too_deep")
        .with_data("limit", MAX_VALUE_DEPTH as u64)
        .with_data("path", path),
    )
}

/// The error without its `data` when that nests too deeply to be recorded; otherwise unchanged.
pub(crate) fn shallow(error: ErrorObject) -> ErrorObject {
    match &error.data {
        Some(data) if deep_map_at("/data", data, MAX_VALUE_DEPTH).is_some() => without_data(&error),
        _ => error,
    }
}

fn without_data(error: &ErrorObject) -> ErrorObject {
    let mut cause = error.clone();
    cause.data = None;
    cause
}

/// The evidence a tool returned, against the bounds of section 5.3: each item (serialized as
/// the tool returned it) within `evidence_item_bytes`, and the evidence of the revision it is
/// bound to (`ledger_bytes` already recorded, plus `bound`, the new items as they will be bound)
/// within `revision_evidence_bytes`. The error is `validation_failed`, stage `output`, with
/// `data.reason` `evidence_limit`, `limit`, `bound`, `path` (`/evidence/<index>`) and `size`.
pub(crate) fn evidence_over(
    limits: &ResultLimits,
    tool: &str,
    evidence: &[Evidence],
    bound: &[BoundEvidence],
    ledger_bytes: u64,
) -> Option<ErrorObject> {
    let mut total = ledger_bytes;
    for (index, (item, bound)) in evidence.iter().zip(bound).enumerate() {
        let size = json_size(item);
        if size > limits.evidence_item_bytes {
            return Some(evidence_limit(
                tool,
                index,
                limits.evidence_item_bytes,
                ResultLimits::EVIDENCE_ITEM_BOUND,
                size,
            ));
        }
        total = total.saturating_add(json_size(bound));
        if total > limits.revision_evidence_bytes {
            return Some(evidence_limit(
                tool,
                index,
                limits.revision_evidence_bytes,
                ResultLimits::REVISION_EVIDENCE_BOUND,
                total,
            ));
        }
    }
    None
}

/// The evidence a `join` would record in this run (each joined item keeps its child's binding,
/// section 10.9), against the bounds of section 5.3 here: each item, as its tool returned it,
/// within `evidence_item_bytes`, and the evidence of each revision (what `ledger` holds for it,
/// plus the joined items bound to it, in order) within `revision_evidence_bytes`. Evidence is
/// never dropped to make it fit: the join is refused with `validation_failed`, stage `input`,
/// path `/runs`, `data.reason` `too_large`, `limit`, `bound` and `size` (bytes).
pub(crate) fn joined_evidence_over<'a>(
    limits: &ResultLimits,
    ledger: &[BoundEvidence],
    joined: impl IntoIterator<Item = &'a BoundEvidence>,
) -> Option<ErrorObject> {
    let mut totals: Vec<(Option<&'a reins_protocol::ident::RevisionId>, u64)> = Vec::new();
    for item in joined {
        let unbound = Evidence {
            name: item.name.clone(),
            passed: item.passed,
            summary: item.summary.clone(),
            data: item.data.clone(),
        };
        let size = json_size(&unbound);
        if size > limits.evidence_item_bytes {
            return Some(join_evidence_limit(
                limits.evidence_item_bytes,
                ResultLimits::EVIDENCE_ITEM_BOUND,
                size,
            ));
        }
        let revision = item.revision.as_ref();
        let index = match totals.iter().position(|(seen, _)| *seen == revision) {
            Some(index) => index,
            None => {
                let recorded = ledger
                    .iter()
                    .filter(|recorded| recorded.revision.as_ref() == revision)
                    .map(json_size)
                    .fold(0u64, u64::saturating_add);
                totals.push((revision, recorded));
                totals.len() - 1
            }
        };
        let total = totals[index].1.saturating_add(json_size(item));
        totals[index].1 = total;
        if total > limits.revision_evidence_bytes {
            return Some(join_evidence_limit(
                limits.revision_evidence_bytes,
                ResultLimits::REVISION_EVIDENCE_BOUND,
                total,
            ));
        }
    }
    None
}

fn join_evidence_limit(limit: u64, bound: &str, size: u64) -> ErrorObject {
    errors::action_refused(
        "/runs",
        "too_large",
        format!(
            "the evidence the join would record exceeds {bound} ({size} bytes, at most {limit}): \
             evidence is never dropped to make it fit"
        ),
    )
    .with_data("limit", limit)
    .with_data("bound", bound)
    .with_data("size", size)
}

fn evidence_limit(tool: &str, index: usize, limit: u64, bound: &str, size: u64) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!(
            "the evidence of {tool} exceeds {bound} ({size} bytes, at most {limit}) at item {index}"
        ),
    )
    .with_data("stage", "output")
    .with_data("reason", "evidence_limit")
    .with_data("limit", limit)
    .with_data("bound", bound)
    .with_data("path", format!("/evidence/{index}"))
    .with_data("size", size)
}

/// The most bytes of its message that the `data.cause` of a [`failure_too_large`] keeps.
pub(crate) const CAUSE_MESSAGE_BYTES: usize = 4_096;

/// The size the end of a run gives its result (section 8.10), from what the reducer would
/// record: its final event (`run.completed` or `run.failed`), or the result a `result` reply
/// carries with the usage (for a failed run, the error next to the diffs and evidence of the
/// partial result), whichever is larger, plus [`ResultLimits::ENVELOPE_BYTES`].
pub(crate) fn final_size(event: &Value, result: Option<(&FinalResult, &Usage)>) -> u64 {
    let result = result.map_or(0, |(result, usage)| {
        json_size(result).saturating_add(json_size(usage))
    });
    json_size(event)
        .max(result)
        .saturating_add(ResultLimits::ENVELOPE_BYTES)
}

/// The end of a run with `error`, which a controller gave (a `fail` action or an error reply),
/// when its result would take `size` bytes (see [`final_size`]): `None` when that fits within
/// `result_bytes`; otherwise the failure the run ends with instead, so that its result and
/// `run.failed` still fit in one message (section 8.10, revision 1.4): `controller_failed` with
/// `data.reason` `result_too_large`, `limit`, `bound` and `size`, and as `data.cause` the error
/// without its `data` and with at most [`CAUSE_MESSAGE_BYTES`] of its message.
pub(crate) fn failure_too_large(
    limits: &ResultLimits,
    size: u64,
    error: &ErrorObject,
) -> Option<ErrorObject> {
    if size <= limits.result_bytes {
        return None;
    }
    let limit = limits.result_bytes;
    let mut cause = without_data(error);
    if cause.message.len() > CAUSE_MESSAGE_BYTES {
        let mut end = CAUSE_MESSAGE_BYTES;
        while !cause.message.is_char_boundary(end) {
            end -= 1;
        }
        cause.message.truncate(end);
    }
    Some(
        ErrorObject::new(
            ErrorCode::ControllerFailed,
            format!(
                "the failure the controller gave would make the result of the run take {size} \
                 bytes, more than {limit}; data.cause holds it without its data"
            ),
        )
        .with_cause(&cause)
        .with_data("reason", "result_too_large")
        .with_data("limit", limit)
        .with_data("bound", ResultLimits::RESULT_BOUND)
        .with_data("size", size),
    )
}

/// The size a `finish` would give the result (section 8.10): the serialized `run.completed`
/// event plus [`ResultLimits::ENVELOPE_BYTES`] (see [`final_size`]). `None` when it fits within
/// `result_bytes`; otherwise the failure the run ends with instead: `controller_failed` with
/// `data.cause` `internal`, `data.reason` `result_too_large`, `limit`, `bound` and `size`.
pub(crate) fn result_too_large(limits: &ResultLimits, size: u64) -> Option<ErrorObject> {
    if size <= limits.result_bytes {
        return None;
    }
    let limit = limits.result_bytes;
    let cause = errors::internal(format!(
        "the result of the run would take {size} bytes, more than the {limit} one message may hold"
    ));
    Some(
        ErrorObject::new(
            ErrorCode::ControllerFailed,
            format!(
                "the finish was refused: its result would take {size} bytes, more than {limit}"
            ),
        )
        .with_cause(&cause)
        .with_data("reason", "result_too_large")
        .with_data("limit", limit)
        .with_data("bound", ResultLimits::RESULT_BOUND)
        .with_data("size", size),
    )
}

/// The file list of a diff reference, or `None` when its serialized form is longer than
/// `diff_files_bytes` (section 5.4: the host then reads the files from the diff artifact).
pub(crate) fn files_within<T: Serialize>(limits: &ResultLimits, files: Vec<T>) -> Option<Vec<T>> {
    (json_size(&files) <= limits.diff_files_bytes).then_some(files)
}

/// The leading events that fit in one `events` page of `result_bytes` (section 8.4): at least
/// one when there is one, then as many as fit with [`ResultLimits::ENVELOPE_BYTES`] for the
/// rest of the page.
pub(crate) fn page_within(limits: &ResultLimits, mut events: Vec<Value>) -> Vec<Value> {
    let mut total = ResultLimits::ENVELOPE_BYTES;
    let mut keep = 0;
    for event in &events {
        // The event and the comma after it.
        let size = json_size(event).saturating_add(1);
        if keep > 0 && total.saturating_add(size) > limits.result_bytes {
            break;
        }
        total = total.saturating_add(size);
        keep += 1;
    }
    events.truncate(keep);
    events
}

#[cfg(test)]
mod tests {
    use reins_protocol::ident::Name;
    use serde_json::json;

    use super::*;

    fn nested(levels: usize) -> Value {
        let mut value = json!(1);
        for _ in 0..levels {
            value = json!([value]);
        }
        value
    }

    #[test]
    fn limits_are_clamped_into_their_bounds() {
        let limits = ResultLimits::default();
        assert_eq!(limits.result_bytes, 16_711_680);
        assert_eq!(limits.clamped(), limits, "the defaults are in bounds");
        let low = ResultLimits::default()
            .with_evidence_item_bytes(0)
            .with_revision_evidence_bytes(1)
            .with_diff_files_bytes(0)
            .with_result_bytes(5)
            .clamped();
        assert_eq!(
            (
                low.evidence_item_bytes,
                low.revision_evidence_bytes,
                low.diff_files_bytes,
                low.result_bytes
            ),
            (1_024, 65_536, 0, 1_048_576)
        );
        let high = ResultLimits::default()
            .with_evidence_item_bytes(u64::MAX)
            .with_revision_evidence_bytes(u64::MAX)
            .with_diff_files_bytes(u64::MAX)
            .with_result_bytes(u64::MAX)
            .clamped();
        assert_eq!(
            (
                high.evidence_item_bytes,
                high.revision_evidence_bytes,
                high.diff_files_bytes,
                high.result_bytes
            ),
            (1_048_576, 8_388_608, 1_048_576, 16_711_680)
        );
    }

    #[test]
    fn sizes_are_the_compact_json_length() {
        let value = json!({"a": [1, "two", null], "b": {"c": true}});
        assert_eq!(
            json_size(&value),
            serde_json::to_vec(&value).unwrap().len() as u64
        );
    }

    #[test]
    fn pointers_into_maps_and_errors_are_escaped_and_prefixed() {
        let deep = nested(3);
        let map = json!({"a/b": deep}).as_object().unwrap().clone();
        // The map is level 1, the member's arrays levels 2 to 4.
        assert_eq!(deep_map_at("/options", &map, 4), None);
        assert_eq!(
            deep_map_at("/options", &map, 3).as_deref(),
            Some("/options/a~1b/0/0")
        );
        assert_eq!(
            deep_map_at("/options", &map, 0).as_deref(),
            Some("/options")
        );
        assert_eq!(deep_at("/input", &deep, 2).as_deref(), Some("/input/0/0"));

        let error = ErrorObject::new(ErrorCode::ToolFailed, "boom")
            .with_data("trace", nested(MAX_VALUE_DEPTH));
        let replaced = error_too_deep(&error, ErrorCode::ToolFailed).unwrap();
        assert_eq!(replaced.code, ErrorCode::ToolFailed);
        assert_eq!(replaced.data_member("reason"), Some(&json!("too_deep")));
        assert_eq!(replaced.data_member("limit"), Some(&json!(100)));
        assert!(replaced
            .data_member("path")
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("/data/trace/0"));
        let cause = replaced.cause().unwrap();
        assert_eq!((cause.message.as_str(), cause.data), ("boom", None));
        assert_eq!(shallow(error.clone()).data, None);
        let fine = ErrorObject::new(ErrorCode::ToolFailed, "fine").with_data("a", json!([[1]]));
        assert!(error_too_deep(&fine, ErrorCode::ToolFailed).is_none());
        assert_eq!(shallow(fine.clone()), fine);
    }

    #[test]
    fn values_of_a_reply_are_checked_with_their_paths() {
        let evidence = |data: Value| {
            let mut item = Evidence::new(Name::new("tests").unwrap(), true);
            item.data = Some(data);
            item
        };
        assert!(output_too_deep("t", &nested(100), &[evidence(nested(100))]).is_none());
        let error = output_too_deep("t", &nested(101), &[]).unwrap();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(error.data_member("stage"), Some(&json!("output")));
        assert!(error
            .data_member("path")
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("/value/0"));
        let error =
            output_too_deep("t", &json!(1), &[evidence(json!(1)), evidence(nested(101))]).unwrap();
        assert!(error
            .data_member("path")
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("/evidence/1/data/0"));
    }

    #[test]
    fn evidence_is_bounded_per_item_and_per_revision() {
        let limits = ResultLimits::default()
            .with_evidence_item_bytes(1_024)
            .with_revision_evidence_bytes(65_536)
            .clamped();
        let item = |bytes: usize| {
            let mut item = Evidence::new(Name::new("tests").unwrap(), true);
            item.summary = Some("x".repeat(bytes));
            item
        };
        let bind = |items: &[Evidence]| -> Vec<BoundEvidence> {
            items
                .iter()
                .map(|item| {
                    serde_json::from_value(json!({
                        "name": item.name, "passed": item.passed, "summary": item.summary,
                        "call": "call_1", "effect": "run/1", "tool": "t"
                    }))
                    .unwrap()
                })
                .collect()
        };
        let small = vec![item(900)];
        assert!(evidence_over(&limits, "t", &small, &bind(&small), 0).is_none());
        let large = vec![item(900), item(1_100)];
        let error = evidence_over(&limits, "t", &large, &bind(&large), 0).unwrap();
        assert_eq!(error.data_member("reason"), Some(&json!("evidence_limit")));
        assert_eq!(
            error.data_member("bound"),
            Some(&json!("results.evidence_item_bytes"))
        );
        assert_eq!(error.data_member("path"), Some(&json!("/evidence/1")));
        assert_eq!(error.data_member("limit"), Some(&json!(1_024)));
        assert!(error.data_member("size").unwrap().as_u64().unwrap() > 1_024);
        // The revision already holds almost all it may.
        let error = evidence_over(&limits, "t", &small, &bind(&small), 65_000).unwrap();
        assert_eq!(
            error.data_member("bound"),
            Some(&json!("results.revision_evidence_bytes"))
        );
        assert_eq!(error.data_member("path"), Some(&json!("/evidence/0")));
    }

    #[test]
    fn a_page_keeps_at_least_one_event_and_stops_before_the_limit() {
        let limits = ResultLimits::default().with_result_bytes(0).clamped();
        let big = json!({"type": "custom", "data": "x".repeat(600_000)});
        let small = json!({"type": "custom"});
        let page = page_within(&limits, vec![big.clone(), big.clone(), small.clone()]);
        assert_eq!(page.len(), 1);
        let page = page_within(&limits, vec![small.clone(), big.clone(), big.clone()]);
        assert_eq!(page.len(), 2);
        let huge = json!({"type": "custom", "data": "x".repeat(2_000_000)});
        assert_eq!(page_within(&limits, vec![huge, small]).len(), 1);
        assert!(page_within(&limits, Vec::new()).is_empty());
    }

    #[test]
    fn a_result_is_measured_with_its_envelope() {
        let limits = ResultLimits::default().with_result_bytes(0).clamped();
        let fits = json!({"output": "x".repeat(1_048_576 - 5_000)});
        assert!(result_too_large(&limits, final_size(&fits, None)).is_none());
        let over = json!({"output": "x".repeat(1_048_576 - 4_000)});
        let error = result_too_large(&limits, final_size(&over, None)).unwrap();
        assert_eq!(error.code, ErrorCode::ControllerFailed);
        assert_eq!(error.cause().unwrap().code, ErrorCode::Internal);
        assert_eq!(
            error.data_member("reason"),
            Some(&json!("result_too_large"))
        );
        assert_eq!(
            error.data_member("bound"),
            Some(&json!("results.result_bytes"))
        );
        assert_eq!(error.data_member("limit"), Some(&json!(1_048_576)));
        assert_eq!(
            error.data_member("size"),
            Some(&json!(json_size(&over) + ResultLimits::ENVELOPE_BYTES))
        );
        let files = vec!["a.py".to_owned(), "b.py".to_owned()];
        let none = ResultLimits::default().with_diff_files_bytes(0).clamped();
        assert_eq!(files_within(&none, files.clone()), None, "the bound is 0");
        let limits = ResultLimits::default();
        assert_eq!(files_within(&limits, files.clone()), Some(files));
    }

    #[test]
    fn a_failure_is_measured_with_its_result_and_replaced_by_a_brief_one() {
        let limits = ResultLimits::default().with_result_bytes(0).clamped();
        let event = json!({"type": "run.failed", "error": {"code": "x_big", "message": "m"}});
        // The result of a failed run holds the evidence of its partial result too: the larger of
        // the two is measured.
        let result = FinalResult {
            output: None,
            diffs: Vec::new(),
            evidence: Vec::new(),
            error: Some(
                ErrorObject::new(ErrorCode::ControllerFailed, "m")
                    .with_data("blob", "y".repeat(2_000_000)),
            ),
        };
        let usage = Usage::default();
        let size = final_size(&event, Some((&result, &usage)));
        assert_eq!(
            size,
            json_size(&result) + json_size(&usage) + ResultLimits::ENVELOPE_BYTES
        );
        assert!(failure_too_large(&limits, 1_048_576, &event_error(&event)).is_none());

        let long = "é".repeat(CAUSE_MESSAGE_BYTES);
        let error = ErrorObject::new(ErrorCode::ToolFailed, long.clone())
            .with_data("blob", "y".repeat(2_000_000));
        let replaced = failure_too_large(&limits, size, &error).unwrap();
        assert_eq!(replaced.code, ErrorCode::ControllerFailed);
        assert_eq!(
            replaced.data_member("reason"),
            Some(&json!("result_too_large"))
        );
        assert_eq!(replaced.data_member("limit"), Some(&json!(1_048_576)));
        assert_eq!(
            replaced.data_member("bound"),
            Some(&json!("results.result_bytes"))
        );
        assert_eq!(replaced.data_member("size"), Some(&json!(size)));
        let cause = replaced.cause().unwrap();
        assert_eq!(cause.code, ErrorCode::ToolFailed);
        assert_eq!(cause.data, None);
        // The message is cut at a character boundary within the bound.
        assert!(cause.message.len() <= CAUSE_MESSAGE_BYTES);
        assert!(cause.message.len() > CAUSE_MESSAGE_BYTES - 2);
        assert!(long.starts_with(&cause.message));
        assert!(json_size(&replaced) < 2 * CAUSE_MESSAGE_BYTES as u64);
    }

    fn event_error(event: &Value) -> ErrorObject {
        serde_json::from_value(event["error"].clone()).unwrap()
    }
}
