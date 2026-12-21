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
//! workspace of the run), the limits of the configuration and what remains of the model call's
//! deadline ([`ContextRequest::deadline_ms`]), and returns the `args` to send plus one
//! [`ContextItem`] per candidate item. The engine records the items in `context.assembled`, in the
//! same transaction as `model.started`; the event carries provenance and sizes, never content. A
//! builder error fails the model action with that error (passed to the controller in the `model`
//! event).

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
    /// What remains of the model call's deadline when the builder is asked, in milliseconds: the
    /// role's `model_ms`, or less when the run's `budget.max_elapsed_ms` leaves less. The engine
    /// stops waiting for the builder then, and the model attempt fails. A builder served on the
    /// wire is sent it as the `deadline_ms` of its `invoke` (section 7.9). The engine always
    /// sets it; `None` when the request was built elsewhere with no deadline.
    pub deadline_ms: Option<u64>,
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
            .field("deadline_ms", &self.deadline_ms)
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
/// until `max_bytes` would be exceeded (files that are not UTF-8 are skipped with a reason).
///
/// Where the files go depends on the shape of the arguments:
///
/// * **A canonical chat request** (specification section 7.7: `args` has an array `messages`).
///   The request stays canonical, so every adapter of section 7.7 accepts it: the selected files
///   are appended to `system` (after a blank line when there is one) as
///   [`files_section`] writes them, one `<file path="…">` element per file inside a
///   `<workspace_files>` element. With no file selected the arguments are unchanged.
/// * **Any other arguments** (a provider with its own argument shape, such as the scripted
///   providers of the reference controllers). The files go into the member `context` as
///   `[{"path": …, "content": …}]`.
///
/// It is a simple, deterministic builder for tests and small tasks; real repository builders
/// rank and trim.
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkspaceFiles;

/// The text [`WorkspaceFiles`] appends to the `system` prompt of a chat request: the files in
/// the given order, each as `<file path="PATH">` + newline + content + `</file>`, inside
/// `<workspace_files>` … `</workspace_files>`. `&`, `<`, `>` and `"` in a path are written as
/// character references; contents are written as they are.
pub fn files_section(files: &[(String, String)]) -> String {
    let mut section = String::from("<workspace_files>\n");
    for (path, content) in files {
        let path = path
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;");
        section.push_str(&format!("<file path=\"{path}\">\n{content}"));
        if !content.ends_with('\n') {
            section.push('\n');
        }
        section.push_str("</file>\n");
    }
    section.push_str("</workspace_files>");
    section
}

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
                        selected.push((path.clone(), text));
                    }
                }
                items.push(item);
            }
        }
        if matches!(args.get("messages"), Some(Value::Array(_))) {
            if !selected.is_empty() {
                let section = files_section(&selected);
                let system = match args.get("system").and_then(Value::as_str) {
                    Some(system) if !system.is_empty() => format!("{system}\n\n{section}"),
                    _ => section,
                };
                args.insert("system".into(), Value::String(system));
            }
        } else {
            let files = selected
                .into_iter()
                .map(|(path, content)| json!({"path": path, "content": content}))
                .collect();
            args.insert("context".into(), Value::Array(files));
        }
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
            deadline_ms: None,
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

    /// A canonical chat request stays canonical: the files go into `system`, and the result
    /// validates against `ChatRequest`, so the live adapters accept it.
    #[tokio::test]
    async fn chat_requests_get_the_files_in_the_system_prompt() {
        use reins_protocol::schema::Definition;

        let workspace = MemoryWorkspace::new(
            WorkspaceId::new("ws_1").unwrap(),
            &[("a.py", "print(1)\n"), ("b \"q\".txt", "no newline")],
            vec![EffectClass::FsRead],
        );
        let request = |args: Value| ContextRequest {
            run: RunId::new("run_1").unwrap(),
            effect: EffectId::new("run_1/0").unwrap(),
            role: Name::new("coder").unwrap(),
            args: args.as_object().unwrap().clone(),
            workspace: Some(workspace.clone()),
            workspaces: HashMap::new(),
            max_tokens: None,
            max_bytes: None,
            options: None,
            deadline_ms: None,
        };
        let section = "<workspace_files>\n<file path=\"a.py\">\nprint(1)\n</file>\n<file path=\"b &quot;q&quot;.txt\">\nno newline\n</file>\n</workspace_files>";

        let with_system =
            json!({"system": "You fix bugs.", "messages": [{"role": "user", "content": "go"}]});
        let assembled = WorkspaceFiles.assemble(request(with_system)).await.unwrap();
        assert_eq!(
            assembled.args["system"],
            json!(format!("You fix bugs.\n\n{section}"))
        );
        assert!(!assembled.args.contains_key("context"));
        let value = Value::Object(assembled.args.clone());
        assert!(Definition::CHAT_REQUEST.validate(&value).is_ok(), "{value}");
        assert_eq!(assembled.bytes(), 19);

        let without_system = json!({"messages": [{"role": "user", "content": "go"}]});
        let assembled = WorkspaceFiles
            .assemble(request(without_system))
            .await
            .unwrap();
        assert_eq!(assembled.args["system"], json!(section));

        // Nothing selected: the request is unchanged.
        let mut limited = request(json!({"messages": [{"role": "user", "content": "go"}]}));
        limited.max_bytes = Some(1);
        let assembled = WorkspaceFiles.assemble(limited).await.unwrap();
        assert_eq!(
            Value::Object(assembled.args),
            json!({"messages": [{"role": "user", "content": "go"}]})
        );
        assert!(assembled.items.iter().all(|item| !item.selected));
    }
}
