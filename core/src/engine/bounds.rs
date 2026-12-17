//! Bounds on what enters a run and on what its result may hold (revision 1.4).
//!
//! * **Nesting** (specification section 12, rule 8; H7). Free-form values are refused where they
//!   enter when they nest deeper than [`MAX_VALUE_DEPTH`] levels (controller `state`:
//!   [`MAX_STATE_DEPTH`]), so that every message the engine derives from them stays within the
//!   codec's 128 levels.
//! * **Results** (sections 5.3, 5.4 and 8.10; H6). [`ResultLimits`] bounds each evidence item, the
//!   evidence bound to one revision, the file list of a [`DiffRef`](reins_protocol::common::DiffRef)
//!   and the whole result of a run, so that a `result` reply, the `run.completed` event and every
//!   `events` page fit in one message (section 2.1).
//!
//! The engine clamps the limits into their bounds (the precedent of
//! [`lease_ms`](super::EngineBuilder::lease_ms)); a runtime that reads them from a settings file
//! refuses a value out of bounds instead, naming its path.

use std::ops::RangeInclusive;

use reins_protocol::depth::too_deep;
pub use reins_protocol::depth::{MAX_STATE_DEPTH, MAX_VALUE_DEPTH};
use reins_protocol::{ErrorCode, ErrorObject};
use serde::Serialize;
use serde_json::{Map, Value};

/// Bounds on what the result of a run may hold (revision 1.4). See the
/// [module documentation](self).
///
/// Every limit has a default and bounds; [`EngineBuilder::result_limits`](super::EngineBuilder::result_limits)
/// clamps a value into its bounds. The names of the members are the runtime settings
/// `results.<member>`, which is also what `data.bound` of an error says (section 4.3).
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
    /// envelope of a `result` reply or an `event` notification).
    pub const ENVELOPE_BYTES: u64 = 4_096;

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
        let clamp = |value: u64, bounds: &RangeInclusive<u64>| {
            value.clamp(*bounds.start(), *bounds.end())
        };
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
pub(crate) fn escape(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// Where `value`, found at `prefix` (a JSON Pointer), nests deeper than `limit` levels: the
/// pointer of the first array or object past the limit, `prefix` included.
pub(crate) fn deep_at(prefix: &str, value: &Value, limit: usize) -> Option<String> {
    too_deep(value, limit).map(|pointer| format!("{prefix}{pointer}"))
}

/// [`deep_at`] for an object held as a map (it is level 1, its members level 2).
pub(crate) fn deep_map_at(prefix: &str, map: &Map<String, Value>, limit: usize) -> Option<String> {
    map.iter().find_map(|(name, member)| {
        too_deep(member, limit.saturating_sub(1))
            .map(|pointer| format!("{prefix}/{}{pointer}", escape(name)))
    })
}

/// A value of a tool or a model nests too deeply (section 12, rule 8): `validation_failed`,
/// stage `output`, with `data.reason` `too_deep`, `data.limit` and `data.path`.
pub(crate) fn too_deep_output(what: &str, path: &str, limit: usize) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("{what} nests deeper than {limit} levels at {path:?}"),
    )
    .with_data("stage", "output")
    .with_data("reason", "too_deep")
    .with_data("limit", limit as u64)
    .with_data("path", path)
}

/// The error a tool or a model adapter returned, when its `data` nests too deeply (section 12,
/// rule 8): `code` (`tool_failed` or `model_failed`) with `data.cause` the error without its
/// `data`, `data.reason` `too_deep`, `data.limit` and `data.path` (into the error). `None` when
/// the error is within the limit.
pub(crate) fn error_too_deep(error: &ErrorObject, code: ErrorCode) -> Option<ErrorObject> {
    let path = deep_map_at("/data", error.data.as_ref()?, MAX_VALUE_DEPTH)?;
    let mut cause = error.clone();
    cause.data = None;
    Some(
        ErrorObject::new(
            code,
            format!(
                "the error's data nests deeper than {MAX_VALUE_DEPTH} levels: {}",
                error.message
            ),
        )
        .with_cause(&cause)
        .with_data("reason", "too_deep")
        .with_data("limit", MAX_VALUE_DEPTH as u64)
        .with_data("path", path),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
        let mut deep = json!(1);
        for _ in 0..3 {
            deep = json!([deep]);
        }
        let map = json!({"a/b": deep}).as_object().unwrap().clone();
        // The map is level 1, the member's arrays levels 2 to 4.
        assert_eq!(deep_map_at("/options", &map, 4), None);
        assert_eq!(
            deep_map_at("/options", &map, 3).as_deref(),
            Some("/options/a~1b/0/0")
        );
        assert_eq!(deep_at("/input", &deep, 2).as_deref(), Some("/input/0"));

        let mut value = json!(1);
        for _ in 0..MAX_VALUE_DEPTH {
            value = json!([value]);
        }
        let error = ErrorObject::new(ErrorCode::ToolFailed, "boom").with_data("trace", value);
        let replaced = error_too_deep(&error, ErrorCode::ToolFailed).unwrap();
        assert_eq!(replaced.code, ErrorCode::ToolFailed);
        assert_eq!(replaced.data_member("reason"), Some(&json!("too_deep")));
        assert_eq!(replaced.data_member("limit"), Some(&json!(100)));
        assert!(replaced.data_member("path").unwrap().as_str().unwrap().starts_with("/data/trace/0"));
        let cause = replaced.cause().unwrap();
        assert_eq!((cause.message.as_str(), cause.data), ("boom", None));
        let shallow = ErrorObject::new(ErrorCode::ToolFailed, "fine").with_data("a", json!([[1]]));
        assert!(error_too_deep(&shallow, ErrorCode::ToolFailed).is_none());
    }
}
