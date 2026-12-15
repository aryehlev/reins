//! Context builders: assemble the input of a model call (specification sections 9 and 10.13).
//!
//! **When the engine invokes a builder.** When the run configuration has a `context` member, the
//! engine calls a builder before every attempt of every `model` action: `context.builder` names
//! it, and when that is absent the runtime's default (section 9) is used: the builder registered
//! under the name `default`, which is [`WorkspaceFiles`] unless the application registers
//! another. A run whose configuration names a builder the engine does not have is refused at
//! `start` with `validation_failed` (stage `config`). Without a `context` member no builder is invoked and the
//! action's `args` go to the provider unchanged.
//!
//! The builder receives the action's `args`, the run's default workspace (and every other
//! workspace of the run) and the limits of the configuration, and returns the `args` to send plus one [`ContextItem`] per candidate item. The
//! engine records the items in `context.assembled`, in the same transaction as `model.started`;
//! the event carries provenance and sizes, never content. A builder error fails the model action
//! with that error (passed to the controller in the `model` event).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use reins_protocol::events::ContextItem;
use reins_protocol::ident::{EffectId, Name, RunId, WorkspaceId};
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};

use crate::workspace::Workspace;

/// What a builder is asked to assemble.
#[derive(Clone)]
pub struct ContextRequest {
    /// The run.
    pub run: RunId,
    /// The effect ID of the `model` action.
    pub effect: EffectId,
    /// The model role.
    pub role: Name,
    /// The `args` of the action.
    pub args: Map<String, Value>,
    /// The run's default workspace, when it has one.
    pub workspace: Option<Arc<dyn Workspace>>,
    /// Every workspace of the run, the default one and those tools forked from it (a controller
    /// that works in trials can name one in the action's `args`).
    pub workspaces: HashMap<WorkspaceId, Arc<dyn Workspace>>,
    /// `context.max_tokens` of the configuration.
    pub max_tokens: Option<u64>,
    /// `context.max_bytes` of the configuration.
    pub max_bytes: Option<u64>,
    /// `context.options` of the configuration.
    pub options: Option<Map<String, Value>>,
}

impl std::fmt::Debug for ContextRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContextRequest")
            .field("run", &self.run)
            .field("effect", &self.effect)
            .field("role", &self.role)
            .field("max_tokens", &self.max_tokens)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

/// What a builder assembled.
#[derive(Clone, Debug, PartialEq)]
pub struct AssembledContext {
    /// The arguments to send to the model provider.
    pub args: Map<String, Value>,
    /// Every candidate item with its provenance, size and whether it was selected.
    pub items: Vec<ContextItem>,
    /// The size of the assembled context in tokens, when known.
    pub tokens: Option<u64>,
}

impl AssembledContext {
    /// The bytes of the selected items, as `context.assembled` reports them.
    pub fn bytes(&self) -> u64 {
        self.items
            .iter()
            .filter(|item| item.selected)
            .map(|item| item.bytes)
            .sum()
    }
}

/// A context builder.
#[async_trait]
pub trait ContextBuilder: Send + Sync {
    /// Assemble the input of one model call.
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject>;
}

/// A builder that adds the files of the default workspace to the arguments, in path order,
/// until `max_bytes` would be exceeded.
///
/// The selected files go into the member `context` of the arguments as
/// `[{"path": …, "content": …}]` (files that are not UTF-8 are skipped with a reason). It is a
/// simple, deterministic builder for tests and small tasks; real repository builders rank and
/// trim, and come with the adapters.
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkspaceFiles;

#[async_trait]
impl ContextBuilder for WorkspaceFiles {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        let mut args = request.args.clone();
        let mut items = Vec::new();
        let mut selected = Vec::new();
        let mut used = 0u64;
        if let Some(workspace) = &request.workspace {
            for path in workspace.list().await? {
                let content = workspace.read(&path).await?.unwrap_or_default();
                let bytes = content.len() as u64;
                let mut item = ContextItem {
                    source: crate::ids::name("file"),
                    reference: Some(path.clone()),
                    bytes,
                    tokens: None,
                    selected: false,
                    reason: None,
                };
                match String::from_utf8(content) {
                    Err(_) => item.reason = Some("not UTF-8 text".into()),
                    Ok(_) if request.max_bytes.is_some_and(|limit| used + bytes > limit) => {
                        item.reason = Some("over max_bytes".into());
                    }
                    Ok(text) => {
                        used += bytes;
                        item.selected = true;
                        selected.push(json!({"path": path, "content": text}));
                    }
                }
                items.push(item);
            }
        }
        args.insert("context".into(), Value::Array(selected));
        Ok(AssembledContext {
            args,
            items,
            tokens: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::common::EffectClass;
    use reins_protocol::ident::WorkspaceId;

    use super::*;
    use crate::workspace::MemoryWorkspace;

    #[tokio::test]
    async fn workspace_files_selects_within_the_byte_limit() {
        let workspace = MemoryWorkspace::new(
            WorkspaceId::new("ws_1").unwrap(),
            &[("a.py", "aaaa"), ("b.py", "bbbbbbbb")],
            vec![EffectClass::FsRead],
        );
        let request = ContextRequest {
            run: RunId::new("run_1").unwrap(),
            effect: EffectId::new("run_1/0").unwrap(),
            role: Name::new("coder").unwrap(),
            args: Map::new(),
            workspace: Some(workspace),
            workspaces: HashMap::new(),
            max_tokens: None,
            max_bytes: Some(6),
            options: None,
        };
        let assembled = WorkspaceFiles.assemble(request).await.unwrap();
        assert_eq!(
            assembled.args["context"],
            json!([{"path": "a.py", "content": "aaaa"}])
        );
        assert_eq!(assembled.items.len(), 2);
        assert!(!assembled.items[1].selected);
        assert_eq!(assembled.bytes(), 4);
    }
}
