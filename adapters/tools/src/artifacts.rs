//! Where tools put large outputs: full command logs and diffs travel as artifact references,
//! never inline (specification section 5.3).
//!
//! Core's `ToolCall` carries no artifact store, so tools that produce artifacts are given an
//! [`ArtifactSink`] when they are built. [`StoreArtifacts`] writes into the engine's own
//! [`Store`] (`Store::put_artifact`, content-addressed), so the references the tools return are
//! readable through `Engine::artifact` like the engine's own artifacts.

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::store::{ArtifactRecord, Store};
use reins_protocol::common::{ArtifactKind, ArtifactRef};
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;

/// Stores artifacts of a run.
#[async_trait]
pub trait ArtifactSink: Send + Sync {
    /// Store `content` and return its reference.
    async fn put(&self, run: &RunId, artifact: ArtifactRecord) -> Result<ArtifactRef, ErrorObject>;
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
