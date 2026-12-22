//! Where tools put large outputs: full command logs and diffs travel as artifact references,
//! never inline (specification section 5.3).
//!
//! The tools of this crate that produce artifacts are given an [`ArtifactSink`] when they are
//! built; they do not use `ToolCall::artifacts`, the engine's own handle for a call.
//! [`StoreArtifacts`] writes into the engine's own [`Store`] (`Store::put_artifact`,
//! content-addressed), so the references the tools return are readable through
//! `Engine::artifact` like the engine's own artifacts.
//!
//! The sink is also how `workspace.apply_patch` reads the diff of a child run that its run
//! joined (`diff_ref`, revision 1.4): [`ArtifactSink::joined_diff`]. [`StoreArtifacts`] reads it
//! from the same store; another sink refuses it unless it implements the method.

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::error::errors;
use reins_core::record::{ChildState, RunRecord};
use reins_core::store::{ArtifactRecord, Store};
use reins_protocol::common::{ArtifactKind, ArtifactRef, DiffRef};
use reins_protocol::ident::{ArtifactId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};

/// The largest diff of a child run that `workspace.apply_patch` reads through `diff_ref`:
/// 16 MiB, the size of one protocol message line, which also bounds a diff given inline as
/// `patch`. A larger one is refused with `validation_failed` (`data.reason` `too_large`,
/// `data.limit`, `data.size`).
pub const MAX_JOINED_DIFF_BYTES: usize = 16 * 1024 * 1024;

/// `data.reason` of a `diff_ref` that names a run the calling run has not joined as its child.
pub const NOT_JOINED: &str = "not_joined";
/// `data.reason` of a `diff_ref` whose `ref` is not a diff of the child's result.
pub const UNKNOWN_DIFF: &str = "unknown_diff";
/// `data.reason` of a `diff_ref` whose artifact is missing, is not UTF-8 text, does not have the
/// digest the child's result names, or is not a diff.
pub const NOT_A_DIFF: &str = "not_a_diff";

/// The diff of a child run that a run joined (revision 1.4): what `workspace.apply_patch` with
/// `diff_ref` applies.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct JoinedDiff {
    /// The `DiffRef` of the child's result: its workspace, base revision, revision and digest.
    /// The base revision is the parent's revision the child was opened from.
    pub diff: DiffRef,
    /// The diff text.
    pub text: String,
}

impl JoinedDiff {
    /// The diff `diff` with its text.
    pub fn new(diff: DiffRef, text: String) -> Self {
        Self { diff, text }
    }
}

/// Stores artifacts of a run.
#[async_trait]
pub trait ArtifactSink: Send + Sync {
    /// Store `content` and return its reference.
    async fn put(&self, run: &RunId, artifact: ArtifactRecord) -> Result<ArtifactRef, ErrorObject>;

    /// The diff `reference` of the child run `child`, which `run` has joined (revision 1.4): the
    /// `DiffRef` the child's result lists under that reference, and the artifact's text. The
    /// refusals are `validation_failed` (`data.stage` `input`) with `data.path` and
    /// `data.reason`: [`NOT_JOINED`] at `/diff_ref/run` when `child` is not a child that `run`
    /// joined; [`UNKNOWN_DIFF`] at `/diff_ref/ref` when the child's result lists no such diff;
    /// [`NOT_A_DIFF`] at `/diff_ref/ref` when the artifact is missing, not UTF-8 text, or does
    /// not have the digest the `DiffRef` names; `too_large` past [`MAX_JOINED_DIFF_BYTES`].
    ///
    /// The default cannot read the diffs of other runs: `tool_failed`.
    async fn joined_diff(
        &self,
        run: &RunId,
        child: &RunId,
        reference: &ArtifactId,
    ) -> Result<JoinedDiff, ErrorObject> {
        let _ = (run, reference);
        Err(ErrorObject::new(
            ErrorCode::ToolFailed,
            format!(
                "the diffs of the child run {child} cannot be read here: the tool's artifact \
                 sink does not read the store"
            ),
        ))
    }
}

/// `validation_failed` with `data.reason` `too_large`, `data.limit` and `data.size` for a
/// joined diff of `size` bytes.
pub(crate) fn joined_diff_too_large(child: &RunId, size: u64) -> ErrorObject {
    errors::action_refused(
        "/diff_ref/ref",
        "too_large",
        format!(
            "the diff of the child run {child} has {size} bytes, more than the \
             {MAX_JOINED_DIFF_BYTES} a diff may have"
        ),
    )
    .with_data("limit", MAX_JOINED_DIFF_BYTES as u64)
    .with_data("size", size)
}

/// The record of `run`, `None` when the store has no such run.
async fn record(store: &dyn Store, run: &RunId) -> Result<Option<RunRecord>, ErrorObject> {
    let stored = match store.load(run).await {
        Ok(stored) => stored,
        Err(error) => return Err(error.to_error(run)),
    };
    stored
        .map(|stored| {
            serde_json::from_value::<RunRecord>(stored.record).map_err(|error| {
                errors::internal(format!(
                    "the record of the run {run} cannot be read: {error}"
                ))
            })
        })
        .transpose()
}

/// An [`ArtifactSink`] over a core [`Store`]: give it the store the engine uses.
#[derive(Clone)]
pub struct StoreArtifacts {
    store: Arc<dyn Store>,
}

impl StoreArtifacts {
    /// A sink writing into `store`.
    pub fn new(store: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self { store })
    }
}

impl std::fmt::Debug for StoreArtifacts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("StoreArtifacts")
    }
}

#[async_trait]
impl ArtifactSink for StoreArtifacts {
    async fn put(&self, run: &RunId, artifact: ArtifactRecord) -> Result<ArtifactRef, ErrorObject> {
        let descriptor = artifact.descriptor.clone();
        self.store
            .put_artifact(run, artifact)
            .await
            .map_err(|error| error.to_error(run))?;
        Ok(descriptor)
    }

    /// Reads the parent's record (the child must be [`ChildState::Joined`]), the child's final
    /// result (the `DiffRef` under `reference`) and the artifact from the store. Every part is
    /// final or immutable once the child is joined, so a call executed again after a restart
    /// resolves the same text.
    async fn joined_diff(
        &self,
        run: &RunId,
        child: &RunId,
        reference: &ArtifactId,
    ) -> Result<JoinedDiff, ErrorObject> {
        let parent = record(self.store.as_ref(), run)
            .await?
            .ok_or_else(|| errors::not_found("run", "run", run.as_str()))?;
        let joined = parent
            .children
            .iter()
            .any(|known| known.run == *child && known.state == ChildState::Joined);
        if !joined {
            return Err(errors::action_refused(
                "/diff_ref/run",
                NOT_JOINED,
                format!("the run {child} is not a child run that the run {run} has joined"),
            ));
        }
        let diff = record(self.store.as_ref(), child)
            .await?
            .and_then(|record| record.result)
            .and_then(|result| {
                result
                    .diffs
                    .into_iter()
                    .find(|diff| diff.reference == *reference)
            })
            .ok_or_else(|| {
                errors::action_refused(
                    "/diff_ref/ref",
                    UNKNOWN_DIFF,
                    format!("the result of the child run {child} has no diff {reference}"),
                )
            })?;
        if let Some(bytes) = diff
            .bytes
            .filter(|bytes| *bytes > MAX_JOINED_DIFF_BYTES as u64)
        {
            return Err(joined_diff_too_large(child, bytes));
        }
        let not_a_diff = |why: &str| {
            errors::action_refused(
                "/diff_ref/ref",
                NOT_A_DIFF,
                format!("the diff {reference} of the child run {child} {why}"),
            )
        };
        let artifact = match self.store.artifact(child, reference.as_str()).await {
            Ok(Some(artifact)) => artifact,
            Ok(None) | Err(reins_core::store::StoreError::NotFound(_)) => {
                return Err(not_a_diff("is not stored"))
            }
            Err(error) => return Err(error.to_error(child)),
        };
        if artifact.content.len() > MAX_JOINED_DIFF_BYTES {
            return Err(joined_diff_too_large(child, artifact.content.len() as u64));
        }
        if let Some(expected) = &diff.digest {
            if reins_core::hash::digest(&artifact.content) != *expected {
                return Err(not_a_diff("does not have the digest its result names"));
            }
        }
        let text =
            String::from_utf8(artifact.content).map_err(|_| not_a_diff("is not UTF-8 text"))?;
        Ok(JoinedDiff::new(diff, text))
    }
}

/// Store `content` when a sink is configured; `None` without a sink or when storing fails
/// (artifacts are best effort: the inline part of a result never depends on them).
pub(crate) async fn store(
    sink: Option<&Arc<dyn ArtifactSink>>,
    run: &RunId,
    kind: ArtifactKind,
    media_type: &str,
    content: Vec<u8>,
) -> Option<ArtifactRef> {
    let sink = sink?;
    sink.put(run, ArtifactRecord::new(kind, Some(media_type), content))
        .await
        .ok()
}
