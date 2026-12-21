//! The diff of a joined child run that a call of a patch tool names instead of its text
//! (revision 1.4; `workspace.apply_patch` with `diff_ref`).
//!
//! The driver resolves the reference ([`Tool::patch_ref`]) before the policy is asked, in this
//! order: the child must be a child that the run has joined, its result must list a diff under
//! the reference, and the artifact must be stored, be UTF-8 text with the digest the result
//! names, and be a diff. Then the overlap check: when the call's workspace changed since the
//! diff's base revision, a path that both the workspace and the diff changed makes the call
//! `stale_revision`. Each refusal rejects the call (nothing runs, the policy is not asked).
//! Afterwards the call is a patch like any other, with the resolved text: its paths, the digests
//! the approval is bound to, the diff as the approval's `patch_ref`, and [`ToolCall::patch`].
//!
//! Every part read is final or immutable once the child is joined (a joined child's record and
//! its artifacts are kept until the parent is final), so resolving again at the execution of an
//! approved call, or at a recovery, gives the same text.
//!
//! [`ToolCall::patch`]: crate::tool::ToolCall::patch

use std::collections::BTreeSet;

use reins_protocol::common::DiffRef;
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

use super::Inner;
use crate::error::errors;
use crate::record::{ChildState, RunRecord};
use crate::store::StoreError;
use crate::tool::{PatchRef, Tool};
use crate::workspace::Workspace;

/// `data.reason` of a `diff_ref` that names a run the calling run has not joined as its child.
pub const NOT_JOINED: &str = "not_joined";
/// `data.reason` of a `diff_ref` whose reference is not a diff of the child's result.
pub const UNKNOWN_DIFF: &str = "unknown_diff";
/// `data.reason` of a `diff_ref` whose artifact is missing, is not UTF-8 text, does not have the
/// digest the child's result names, or is not a diff.
pub const NOT_A_DIFF: &str = "not_a_diff";

/// The largest diff of a child run a call can name: 16 MiB, one protocol message line, which
/// also bounds a diff given inline. A larger one is refused with `validation_failed`
/// (`data.reason` `too_large`, `data.limit`, `data.size`).
pub const MAX_DIFF_BYTES: u64 = 16 * 1024 * 1024;

/// Why a reference was not resolved.
pub(crate) enum Unresolved {
    /// The call is rejected with this error.
    Refused(ErrorObject),
    /// The store failed reading the child (`run` is the run it failed for).
    Store(StoreError, RunId),
}

impl From<ErrorObject> for Unresolved {
    fn from(error: ErrorObject) -> Self {
        Unresolved::Refused(error)
    }
}

/// A resolved reference.
pub(crate) struct Resolved {
    /// The `DiffRef` the child's result lists.
    pub diff: DiffRef,
    /// The diff's text.
    pub text: String,
    /// The paths it touches (both sides of a rename), as the tool reads them.
    pub touched: Vec<String>,
}

/// The paths `tool` reads from the diff `text`: [`Tool::patch_paths`], else
/// [`crate::diff::paths`]. `None` when the text is not a diff.
pub(crate) fn patch_paths(tool: &dyn Tool, text: &str) -> Option<Vec<String>> {
    tool.patch_paths(text).or_else(|| crate::diff::paths(text))
}

fn refused(path: &str, reason: &str, message: String) -> ErrorObject {
    errors::action_refused(path, reason, message)
}

impl Inner {
    /// Resolve the diff `reference` of a call of `tool` in the run `run`, whose record gives the
    /// child the state `state` (`None`: not a child of the run). The checks of the module, in
    /// their order; the overlap check is [`overlap`].
    pub(crate) async fn resolve_patch_ref(
        &self,
        run: &RunId,
        state: Option<ChildState>,
        reference: &PatchRef,
        tool: &dyn Tool,
    ) -> Result<Resolved, Unresolved> {
        let child = &reference.run;
        if state != Some(ChildState::Joined) {
            return Err(refused(
                "/diff_ref/run",
                NOT_JOINED,
                format!("the run {child} is not a child run that the run {run} has joined"),
            )
            .into());
        }
        let unknown = || {
            Unresolved::Refused(refused(
                "/diff_ref/ref",
                UNKNOWN_DIFF,
                format!(
                    "the result of the child run {child} has no diff {}",
                    reference.artifact
                ),
            ))
        };
        let stored = self
            .store
            .load(child)
            .await
            .map_err(|error| Unresolved::Store(error, child.clone()))?
            .ok_or_else(unknown)?;
        let record: RunRecord = serde_json::from_value(stored.record).map_err(|error| {
            Unresolved::Refused(errors::internal(format!(
                "the record of the child run {child} cannot be read: {error}"
            )))
        })?;
        let diff = record
            .result
            .and_then(|result| {
                result
                    .diffs
                    .into_iter()
                    .find(|diff| diff.reference == reference.artifact)
            })
            .ok_or_else(unknown)?;
        let not_a_diff = |why: &str| {
            Unresolved::Refused(refused(
                "/diff_ref/ref",
                NOT_A_DIFF,
                format!(
                    "the diff {} of the child run {child} {why}",
                    reference.artifact
                ),
            ))
        };
        if let Some(bytes) = diff.bytes.filter(|bytes| *bytes > MAX_DIFF_BYTES) {
            return Err(too_large(child, bytes).into());
        }
        let artifact = match self
            .store
            .artifact(child, reference.artifact.as_str())
            .await
        {
            Ok(Some(artifact)) => artifact,
            Ok(None) | Err(StoreError::NotFound(_)) => return Err(not_a_diff("is not stored")),
            Err(error) => return Err(Unresolved::Store(error, child.clone())),
        };
        let size = artifact.content.len() as u64;
        if size > MAX_DIFF_BYTES {
            return Err(too_large(child, size).into());
        }
        if let Some(expected) = &diff.digest {
            if crate::hash::digest(&artifact.content) != *expected {
                return Err(not_a_diff("does not have the digest its result names"));
            }
        }
        let text =
            String::from_utf8(artifact.content).map_err(|_| not_a_diff("is not UTF-8 text"))?;
        let touched = patch_paths(tool, &text).ok_or_else(|| not_a_diff("is not a diff"))?;
        Ok(Resolved {
            diff,
            text,
            touched,
        })
    }
}

/// `validation_failed` with `data.reason` `too_large`, `data.limit` and `data.size` for a diff
/// of `size` bytes of the child run `child`.
fn too_large(child: &RunId, size: u64) -> ErrorObject {
    refused(
        "/diff_ref/ref",
        "too_large",
        format!(
            "the diff of the child run {child} has {size} bytes, more than the {MAX_DIFF_BYTES} \
             a diff may have"
        ),
    )
    .with_data("limit", MAX_DIFF_BYTES)
    .with_data("size", size)
}

/// The overlap check of a resolved diff against the call's `workspace`: when its revision is
/// not the diff's base revision, the paths the diff touches that the workspace changed since
/// then (both sides of each rename) make the call `stale_revision`, with those paths sorted
/// (`data.paths`), the base revision (`data.expected`) and the current one (`data.actual`). A
/// workspace that cannot diff against the base revision (another lineage) counts every path
/// the diff touches. A file both sides changed is a conflict even when the changes are equal:
/// the controller decides.
pub(crate) async fn overlap(
    workspace: &dyn Workspace,
    child: &RunId,
    resolved: &Resolved,
) -> Result<(), ErrorObject> {
    let base = &resolved.diff.base_revision;
    let current = workspace.revision().await?;
    if current == *base || resolved.touched.is_empty() {
        return Ok(());
    }
    let changed: BTreeSet<String> = match workspace.diff(base).await {
        Ok(diff) => diff
            .files
            .into_iter()
            .flat_map(|file| [Some(file.path), file.from])
            .flatten()
            .collect(),
        Err(error) if error.code == ErrorCode::NotFound => {
            resolved.touched.iter().cloned().collect()
        }
        Err(error) => return Err(error),
    };
    let paths: BTreeSet<&String> = resolved
        .touched
        .iter()
        .filter(|path| changed.contains(*path))
        .collect();
    if paths.is_empty() {
        return Ok(());
    }
    let paths: Vec<&String> = paths.into_iter().collect();
    let listed: Vec<&str> = paths.iter().map(|path| path.as_str()).collect();
    Err(ErrorObject::new(
        ErrorCode::StaleRevision,
        format!(
            "the diff of child {child} overlaps changes made since its base revision: {}",
            listed.join(", ")
        ),
    )
    .with_data(
        "paths",
        paths
            .into_iter()
            .map(|path| Value::from(path.as_str()))
            .collect::<Vec<_>>(),
    )
    .with_data("expected", base.as_str())
    .with_data("actual", current.as_str()))
}
