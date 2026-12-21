//! Images and documents of model calls (section 7.7, revision 1.4): the check of where media
//! blocks may appear, their bounds, and the resolution of `artifact` sources to `base64` before
//! the call.

use std::ops::RangeInclusive;

use reins_protocol::model::{ChatRequest, MediaSource, Role};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};

use crate::artifacts::{decode_base64, Artifacts};
use crate::error::errors;

/// The bounds of the media of one model call. The engine clamps every member into its bounds
/// ([`clamped`](Self::clamped)) when it is built. The names of the members are the runtime
/// settings `media.<member>`, which is also what `data.bound` of an error says.
///
/// ```
/// use reins_core::engine::MediaLimits;
///
/// let limits = MediaLimits::default().with_item_bytes(1).clamped();
/// assert_eq!(limits.item_bytes, 1_024);
/// assert_eq!(limits.call_bytes, MediaLimits::DEFAULT_CALL_BYTES);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MediaLimits {
    /// The decoded bytes of one image or document block (`media.item_bytes`).
    pub item_bytes: u64,
    /// The decoded bytes of all image and document blocks of one call (`media.call_bytes`).
    pub call_bytes: u64,
}

impl Default for MediaLimits {
    fn default() -> Self {
        Self {
            item_bytes: Self::DEFAULT_ITEM_BYTES,
            call_bytes: Self::DEFAULT_CALL_BYTES,
        }
    }
}

impl MediaLimits {
    /// Default of [`item_bytes`](Self::item_bytes): 5 MiB.
    pub const DEFAULT_ITEM_BYTES: u64 = 5_242_880;
    /// Bounds of [`item_bytes`](Self::item_bytes).
    pub const ITEM_BYTES: RangeInclusive<u64> = 1_024..=8_388_608;
    /// Default of [`call_bytes`](Self::call_bytes): 8 MiB.
    pub const DEFAULT_CALL_BYTES: u64 = 8_388_608;
    /// Bounds of [`call_bytes`](Self::call_bytes): base64 of 10 MiB stays under the line limit
    /// together with the rest of the request.
    pub const CALL_BYTES: RangeInclusive<u64> = 1_024..=10_485_760;
    /// The runtime setting of [`item_bytes`](Self::item_bytes), as `data.bound` names it.
    pub const ITEM_BOUND: &'static str = "media.item_bytes";
    /// The runtime setting of [`call_bytes`](Self::call_bytes).
    pub const CALL_BOUND: &'static str = "media.call_bytes";

    /// The same limits with `item_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_item_bytes(mut self, bytes: u64) -> Self {
        self.item_bytes = bytes;
        self
    }

    /// The same limits with `call_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_call_bytes(mut self, bytes: u64) -> Self {
        self.call_bytes = bytes;
        self
    }

    /// Every limit moved into its bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            item_bytes: self
                .item_bytes
                .clamp(*Self::ITEM_BYTES.start(), *Self::ITEM_BYTES.end()),
            call_bytes: self
                .call_bytes
                .clamp(*Self::CALL_BYTES.start(), *Self::CALL_BYTES.end()),
        }
    }
}

fn too_large(path: &str, limit: u64, bound: &str, size: u64) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("the media of the call exceed {bound} ({size} bytes, at most {limit})"),
    )
    .with_data("stage", "input")
    .with_data("path", path)
    .with_data("reason", "too_large")
    .with_data("limit", limit)
    .with_data("bound", bound)
    .with_data("size", size)
}

/// The decoded size of base64 `data`, when it is valid base64.
fn decoded_len(data: &str) -> Option<u64> {
    decode_base64(data).map(|bytes| bytes.len() as u64)
}

/// Check the media of `request` and replace each `artifact` source in `args` (the same request
/// as an object) with a `base64` source holding the artifact's bytes and media type, read
/// through `artifacts` (the run and its descendants). Members other than the sources are left as
/// they are. Fails with `validation_failed`, stage `input`:
///
/// * a block in an `assistant` message (`data.path` the block);
/// * a `base64` source with a media type its block does not accept, or a `text` source in an
///   image (`data.path` the source);
/// * a `base64` source whose data is not valid base64 (`data.path` its `data`);
/// * an artifact out of scope or missing (`data.cause` the `not_found` error, `data.path` the
///   source), or whose media type the block does not accept (`data.path` the source);
/// * a block over `item_bytes` or all blocks over `call_bytes` (`data.reason` `too_large`).
pub(crate) async fn resolve(
    request: &ChatRequest,
    args: &mut Map<String, Value>,
    artifacts: &Artifacts,
    limits: MediaLimits,
) -> Result<(), ErrorObject> {
    let media = request.media();
    for found in &media {
        if found.role == Role::Assistant {
            return Err(errors::validation_failed_at(
                "input",
                &found.path,
                format!(
                    "an assistant message cannot carry an {} block",
                    found.feature.as_str()
                ),
            ));
        }
    }
    let mut total = 0u64;
    let mut replacements: Vec<(String, MediaSource)> = Vec::new();
    for found in &media {
        let source_path = format!("{}/source", found.path);
        // A source as it is written: an image takes an image media type, a document a PDF or
        // plain text, and only a document a `text` source. An artifact's media type is checked
        // when it is read, below.
        if !found.source.accepted_by(found.feature) {
            return Err(errors::validation_failed_at(
                "input",
                &source_path,
                format!(
                    "an {} block does not accept this source (section 7.7)",
                    found.feature.as_str()
                ),
            ));
        }
        let size = match found.source {
            MediaSource::Base64 { data, .. } => decoded_len(data).ok_or_else(|| {
                errors::validation_failed_at(
                    "input",
                    &format!("{source_path}/data"),
                    "the data of a base64 source is not valid base64",
                )
            })?,
            MediaSource::Text { data, .. } => data.len() as u64,
            MediaSource::Artifact { reference, run } => {
                let record =
                    artifacts
                        .read_all(run.as_ref(), reference)
                        .await
                        .map_err(|cause| {
                            errors::validation_failed_at(
                                "input",
                                &source_path,
                                format!(
                                    "the artifact {reference} of an {} block cannot be read: {}",
                                    found.feature.as_str(),
                                    cause.message
                                ),
                            )
                            .with_cause(&cause)
                        })?;
                let size = record.content.len() as u64;
                if size > limits.item_bytes {
                    return Err(too_large(
                        &found.path,
                        limits.item_bytes,
                        MediaLimits::ITEM_BOUND,
                        size,
                    ));
                }
                let resolved = MediaSource::Base64 {
                    media_type: record.descriptor.media_type.clone().unwrap_or_default(),
                    data: crate::engine::base64(&record.content),
                };
                if !resolved.accepted_by(found.feature) {
                    return Err(errors::validation_failed_at(
                        "input",
                        &source_path,
                        format!(
                            "the artifact {reference} has the media type {:?}, which an {} block \
                             does not accept",
                            record.descriptor.media_type.as_deref().unwrap_or(""),
                            found.feature.as_str()
                        ),
                    ));
                }
                replacements.push((source_path, resolved));
                size
            }
        };
        if size > limits.item_bytes {
            return Err(too_large(
                &found.path,
                limits.item_bytes,
                MediaLimits::ITEM_BOUND,
                size,
            ));
        }
        total = total.saturating_add(size);
        if total > limits.call_bytes {
            return Err(too_large(
                &found.path,
                limits.call_bytes,
                MediaLimits::CALL_BOUND,
                total,
            ));
        }
    }
    if replacements.is_empty() {
        return Ok(());
    }
    let mut value = Value::Object(std::mem::take(args));
    for (path, source) in replacements {
        let replacement = serde_json::to_value(&source)
            .map_err(|error| errors::internal(format!("a media source: {error}")))?;
        match value.pointer_mut(&path) {
            Some(slot) => *slot = replacement,
            None => {
                return Err(errors::internal(format!(
                    "the media source at {path} is not in the request"
                )))
            }
        }
    }
    if let Value::Object(members) = value {
        *args = members;
    }
    Ok(())
}
