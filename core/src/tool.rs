//! Tools: the adapters behind `tool` actions (specification sections 5.2 and 7.6).
//!
//! A tool is declared by its [`ToolSpec`]: typed input, optional typed output, every side-effect
//! class it can cause and whether executing the same call again is harmless. For every `tool`
//! action the engine performs, in this order: lookup, argument validation against
//! `input_schema`, the isolation check, the permission check (grants, then policy, possibly an
//! approval by the host), the started mark, the invocation, validation of the value against
//! `output_schema`, and the binding of evidence to the call and the workspace revision.
//!
//! A tool returns evidence as plain observations ([`Evidence`]); it cannot state or alter the
//! binding. A tool that is not idempotent can implement [`Tool::reconcile`] so that the engine
//! can tell, after a crash between the started mark and the result, whether the effect happened.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use reins_protocol::common::{
    BaseHashes, EffectClass, Evidence, IsolationLevel, JsonSchema, ToolSpec, WorkspaceHandle,
};
use reins_protocol::ident::{ArtifactId, CallId, EffectId, Name, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};
use tokio::sync::Notify;

use crate::artifacts::Artifacts;
use crate::call::{CancelToken, ProgressSink};
use crate::error::errors;
use crate::time::BoxFuture;
use crate::workspace::{ConfirmFork, Workspace, WorkspaceProvider};

/// One invocation of a tool. The engine creates it; tests create one with
/// [`ToolCall::for_test`] and set the members they need.
#[derive(Clone)]
#[non_exhaustive]
pub struct ToolCall {
    /// The call ID of this attempt.
    pub call: CallId,
    /// The effect ID of the `tool` action; the same in every attempt. A tool that is not
    /// naturally idempotent can use it as a deduplication key.
    pub effect: EffectId,
    /// The run.
    pub run: RunId,
    /// The tool's name.
    pub tool: Name,
    /// Arguments, validated against `input_schema`. Untrusted: they often come from a model.
    pub args: Map<String, Value>,
    /// Milliseconds the tool has; the engine enforces it.
    pub deadline_ms: u64,
    /// The scoped workspace handle: identifier, kind, root, the revision at dispatch and the
    /// grants of this call (the intersection of the run's grants, the workspace's grants and
    /// the tool's declared effects). The call must stay within it.
    pub handle: Option<WorkspaceHandle>,
    /// The workspace itself, for tools linked into the engine.
    pub workspace: Option<Arc<dyn Workspace>>,
    /// For a patch tool: the diff the call applies, the one the engine bound the call to (its
    /// approval's `patch_ref` and [`base_hashes`](ToolCall::base_hashes)). It is
    /// [`Tool::patch`]'s text, or, for a call that names the diff of a joined child run instead
    /// ([`Tool::patch_ref`]), the diff the engine resolved before the policy was asked (revision
    /// 1.4). A patch tool applies this text, not one it reads itself. `None` for other tools and
    /// for calls made outside an engine.
    pub patch: Option<String>,
    /// For a tool that declares a [`patch`](Tool::patch): the digest every file the patch touches
    /// had when the call was authorized (`None`: the file did not exist), which an approval was
    /// bound to. A patch tool passes them to [`Workspace::apply_diff`], so the patch applies
    /// only on the content that was approved and fails with `stale_revision` otherwise
    /// (section 10.10). `None` for other tools.
    pub base_hashes: Option<BaseHashes>,
    /// Creates further workspaces of the run (section 10.10). Only tools linked into the engine
    /// can create workspaces.
    pub forks: Option<Forks>,
    /// Discards workspaces of the run (section 10.10, revision 1.4). Only tools linked into the
    /// engine can discard workspaces.
    pub discards: Option<Discards>,
    /// The run's artifacts, for tools linked into the engine (revision 1.4, section 5.5): put
    /// content and read artifacts of this run and its descendants, within the call's bounds.
    /// The handle is closed when the call ends; later use answers `conflict` `not_in_flight`.
    /// `None` for calls made outside an engine and for [`Tool::reconcile`].
    pub artifacts: Option<Artifacts>,
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCall")
            .field("call", &self.call)
            .field("effect", &self.effect)
            .field("run", &self.run)
            .field("tool", &self.tool)
            .field("args", &self.args)
            .field("deadline_ms", &self.deadline_ms)
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}

impl ToolCall {
    /// A call of `tool` with `args`, for tests: call `call_1`, effect `run_1/1`, run `run_1`,
    /// a deadline of 60 000 ms, and no handle, workspace, patch, base hashes, forks, discards or
    /// artifacts. Set the members a test needs on the result.
    pub fn for_test(tool: Name, args: Map<String, Value>) -> Self {
        Self {
            call: crate::ids::id("call_1"),
            effect: crate::ids::id("run_1/1"),
            run: crate::ids::id("run_1"),
            tool,
            args,
            deadline_ms: 60_000,
            handle: None,
            workspace: None,
            patch: None,
            base_hashes: None,
            forks: None,
            discards: None,
            artifacts: None,
        }
    }

    /// Whether the call's grants include `effect`.
    pub fn granted(&self, effect: EffectClass) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| handle.grants.contains(&effect))
    }
}

/// The diff of a child run that a call of a patch tool names instead of the diff's text
/// (revision 1.4): `workspace.apply_patch` with `diff_ref`. See [`Tool::patch_ref`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PatchRef {
    /// The child run. It must be a child that the calling run has joined.
    pub run: RunId,
    /// The reference of a diff of the child's result (`DiffRef.ref`).
    pub artifact: ArtifactId,
}

impl PatchRef {
    /// The diff `artifact` of the child run `run`.
    pub fn new(run: RunId, artifact: ArtifactId) -> Self {
        Self { run, artifact }
    }
}

/// What a tool returns.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    /// The result, validated against `output_schema` when the tool declares one.
    pub value: Value,
    /// Observations. The engine binds them.
    pub evidence: Vec<Evidence>,
}

impl ToolOutput {
    /// A value without evidence.
    pub fn new(value: Value) -> Self {
        Self {
            value,
            evidence: Vec::new(),
        }
    }

    /// Add one observation.
    #[must_use]
    pub fn with_evidence(mut self, name: Name, passed: bool, summary: Option<&str>) -> Self {
        let mut evidence = Evidence::new(name, passed);
        evidence.summary = summary.map(str::to_owned);
        self.evidence.push(evidence);
        self
    }
}

/// What happened to an interrupted effect of a tool that is not idempotent (section 10.3).
#[derive(Clone, Debug, PartialEq)]
pub enum Reconciliation {
    /// The effect happened; this is its result.
    Applied(ToolOutput),
    /// The effect did not happen; the engine executes it.
    NotApplied,
    /// It cannot be determined; the controller receives `unknown_outcome`.
    Unknown,
}

/// A tool.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The declaration. Its `name` is the name under which the engine registers the tool.
    fn spec(&self) -> ToolSpec;

    /// The workspace-relative paths a call with `args` touches, when the tool can tell. Policy
    /// rules with `paths` and approvals are bound to them. The default reads the `path_args` of
    /// the [declaration](Tool::spec) ([`ToolSpec::paths_in`]): unknown when it has none.
    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        self.spec().paths_in(args)
    }

    /// Why no call with `args` can succeed, when the tool can tell from them alone: a patch that
    /// is not a diff, for example. The engine then rejects the call with this error, without
    /// asking the policy, so that nobody is asked to approve it, and a mistake of a model is not
    /// answered with `denied` because no rule with `paths` matches. The default finds nothing.
    ///
    /// # Errors
    /// What is wrong with the arguments: `validation_failed` at stage `input`.
    fn check(&self, _args: &Map<String, Value>) -> Result<(), ErrorObject> {
        Ok(())
    }

    /// The unified diff a call with `args` would apply to its workspace, when the tool is a
    /// patch. The engine then stores it as the approval's `patch_ref` and binds the approval to
    /// the digest of every file in [`paths`](Tool::paths) (`base_hashes`).
    fn patch(&self, _args: &Map<String, Value>) -> Option<String> {
        None
    }

    /// The diff of a joined child run a call with `args` applies instead of a text of its own
    /// (revision 1.4; `workspace.apply_patch` with `diff_ref`). The default, `None`: the call
    /// names none.
    ///
    /// For such a call the engine resolves the reference before the policy is asked. The child
    /// must be a child of the run that the run has joined (else `validation_failed` at
    /// `/diff_ref/run` with `data.reason` `not_joined`), its result must list a diff under that
    /// reference (`/diff_ref/ref`, `unknown_diff`), and the artifact must be stored, be UTF-8
    /// text with the digest the result names, and be a diff (`/diff_ref/ref`, `not_a_diff`).
    /// When the call's workspace changed since the diff's base revision, the paths both changed
    /// make it `stale_revision` (`data.paths`, `data.expected`, `data.actual`). Each refusal is
    /// a rejected call: nothing runs and the policy is not asked. Then the call is a patch like
    /// any other: its [`paths`](Tool::paths) are the diff's ([`patch_paths`](Tool::patch_paths)),
    /// the diff is stored as the approval's `patch_ref`, the approval is bound to the digest of
    /// each file, and the tool receives the text in [`ToolCall::patch`].
    fn patch_ref(&self, _args: &Map<String, Value>) -> Option<PatchRef> {
        None
    }

    /// The workspace-relative paths the diff `text` touches (both sides of a rename), for a
    /// patch tool that understands more than unified diffs. The default, `None`, means
    /// [`crate::diff::paths`].
    fn patch_paths(&self, _text: &str) -> Option<Vec<String>> {
        None
    }

    /// Execute. Errors are restricted as section 4.4 says: codes other than `tool_failed`,
    /// `validation_failed`, `stale_revision`, `not_found`, `cancelled`, `isolation_unavailable`,
    /// `internal` and `x_...` reach the controller wrapped in `tool_failed`, unless the tool
    /// [restricts its errors](Tool::restricts_errors) itself.
    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject>;

    /// Whether the errors of [`invoke`](Tool::invoke) are already restricted. A tool that relays
    /// another party's error replies (one a host or a worker serves) restricts those itself with
    /// [`ErrorObject::from_tool`](reins_protocol::ErrorObject::from_tool), and can then report
    /// what only the runtime knows, such as `unknown_outcome` when the process serving a call of
    /// a tool that is not idempotent exited during it (section 10.3). The default, `false`: the
    /// engine restricts every error the tool returns.
    fn restricts_errors(&self) -> bool {
        false
    }

    /// The isolation levels at which the process that serves this tool is contained (section
    /// 10.12, revision 1.4). The engine checks the level the tool requires against the levels
    /// the machine provides ([`EngineBuilder::isolation`](crate::engine::EngineBuilder::isolation))
    /// and, when this returns `Some`, against these too: a level the machine provides but this
    /// list lacks disables the tool with `isolation_unavailable` and `data.reason`
    /// `not_contained` ([`IsolationReason::NotContained`]).
    ///
    /// The default, `None`, means the machine's levels: right for a tool linked into the
    /// engine, which runs where the engine runs it, and for a tool of a peer whose claim the
    /// runtime accepts. A tool of a process worker returns the levels the runtime started that
    /// worker at; a tool served by a host or a remote worker returns
    /// `Some(vec![IsolationLevel::None])` when the runtime refuses peer claims. The engine asks
    /// before every call, so the answer may change while the tool is registered.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        None
    }

    /// Determine whether an interrupted call took effect. The engine asks once the future of
    /// `invoke` has ended or was dropped, as far as it can tell, and executes the call again after
    /// `not_applied`. An engine that takes the run over because the lease of another one ran out
    /// (a process that stood still, a call that no abort ends) asks although that future may still
    /// be at work there. A tool whose work may go on, in that future or without it (on a blocking
    /// thread, in another process, at a server), therefore answers `not_applied` only when the
    /// effect cannot happen any more, and `unknown` while it still can. Asked only for tools that
    /// are not idempotent: after a restart, and also when [`invoke`](Tool::invoke) reports
    /// `unknown_outcome` (revision 1.4), at once and within what is left of the call's deadline.
    /// During the call, `not_applied` ends the call retryably instead of executing it again, and
    /// `unknown` keeps the error of `invoke` as the cause (section 10.3). The default cannot tell.
    async fn reconcile(&self, _call: ToolCall) -> Reconciliation {
        Reconciliation::Unknown
    }

    /// [`reconcile`](Tool::reconcile) with the token of the reconciliation (revision 1.4): it is
    /// cancelled when the engine stops waiting, and its [`reason`](CancelToken::reason) says
    /// why, [`StopReason::DeadlineExceeded`](crate::call::StopReason::DeadlineExceeded) when the
    /// deadline passed, set before the call is dropped. A tool that hands the reconciliation to
    /// another party (a lease that a worker answers) tells that party why it ended. The engine
    /// always calls this method; the default calls `reconcile`.
    async fn reconcile_within(&self, call: ToolCall, cancel: CancelToken) -> Reconciliation {
        let _ = cancel;
        self.reconcile(call).await
    }
}

/// A workspace created by a tool during a call.
#[derive(Clone)]
pub struct Forked {
    /// The new workspace.
    pub workspace: Arc<dyn Workspace>,
    /// The workspace it was forked from.
    pub parent: WorkspaceId,
}

/// Creates workspaces of a run on behalf of a tool. The engine records them together with the
/// result of the call; a controller then addresses them with the `workspace` member of `tool`
/// and `finish` (capability `workspaces`).
#[derive(Clone)]
pub struct Forks {
    sources: Arc<HashMap<WorkspaceId, Arc<dyn Workspace>>>,
    allocate: Arc<dyn Fn() -> WorkspaceId + Send + Sync>,
    created: Arc<Mutex<Vec<Forked>>>,
    /// Set when the outcome of the call is decided.
    closed: Arc<AtomicBool>,
    confirm: Option<ConfirmFork>,
}

impl Forks {
    /// A registry over the run's workspaces; `allocate` returns fresh workspace identifiers.
    pub fn new(
        sources: HashMap<WorkspaceId, Arc<dyn Workspace>>,
        allocate: Arc<dyn Fn() -> WorkspaceId + Send + Sync>,
    ) -> Self {
        Self {
            sources: Arc::new(sources),
            allocate,
            created: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::default(),
            confirm: None,
        }
    }

    /// Ask `confirm` before each fork; its error is that of the fork, which is then not made.
    pub(crate) fn confirmed_by(mut self, confirm: ConfirmFork) -> Self {
        self.confirm = Some(confirm);
        self
    }

    /// Fork the workspace `from` at its current revision. In an engine this fails, and makes
    /// nothing, once another engine has the run or the call has ended.
    pub async fn fork(&self, from: &WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        let source = self.sources.get(from).cloned().or_else(|| {
            self.created()
                .into_iter()
                .find(|forked| forked.workspace.id() == from)
                .map(|forked| forked.workspace)
        });
        let source =
            source.ok_or_else(|| errors::not_found("workspace", "workspace", from.as_str()))?;
        let workspace = source
            .fork_confirmed((self.allocate)(), &self.confirmation())
            .await?;
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Forked {
                workspace: workspace.clone(),
                parent: from.clone(),
            });
        Ok(workspace)
    }

    /// What a fork asks before it makes something.
    fn confirmation(&self) -> ConfirmFork {
        let (closed, confirm) = (self.closed.clone(), self.confirm.clone());
        Arc::new(move || {
            let (closed, confirm) = (closed.clone(), confirm.clone());
            Box::pin(async move {
                if let Some(confirm) = confirm {
                    confirm().await?;
                }
                // Looked at last: the confirmation may have waited, and the call ended meanwhile.
                if closed.load(Ordering::SeqCst) {
                    return Err(errors::internal(
                        "the call has ended: it forks no workspace",
                    ));
                }
                Ok(())
            })
        })
    }

    /// The call is over: no further fork is made. A later call of the run allocates the same
    /// identifier, and a fork replaces what it finds under it.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// The workspaces created so far.
    pub fn created(&self) -> Vec<Forked> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Discards workspaces of a run on behalf of a tool (section 10.10, revision 1.4). The engine
/// marks them in the run's record together with the result of the call; from then on an action
/// that names one fails with `not_found`, and a recovery does not reopen it.
///
/// Only a workspace the run had when the call started can be discarded, and never the run's
/// default workspace.
#[derive(Clone)]
pub struct Discards {
    run: RunId,
    default: Option<WorkspaceId>,
    known: Arc<BTreeSet<WorkspaceId>>,
    provider: Arc<dyn WorkspaceProvider>,
    discarded: Arc<Mutex<Vec<WorkspaceId>>>,
}

impl fmt::Debug for Discards {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Discards")
            .field("run", &self.run)
            .field("default", &self.default)
            .field("known", &self.known)
            .field("discarded", &self.discarded())
            .finish_non_exhaustive()
    }
}

impl Discards {
    /// A registry for the run `run`, whose default workspace is `default` and whose workspaces
    /// are `known`; `provider` discards them.
    pub fn new(
        run: RunId,
        default: Option<WorkspaceId>,
        known: impl IntoIterator<Item = WorkspaceId>,
        provider: Arc<dyn WorkspaceProvider>,
    ) -> Self {
        Self {
            run,
            default,
            known: Arc::new(known.into_iter().collect()),
            provider,
            discarded: Arc::default(),
        }
    }

    /// The run's default workspace, which cannot be discarded.
    pub fn default_workspace(&self) -> Option<&WorkspaceId> {
        self.default.as_ref()
    }

    /// Discard the workspace `id` through the run's workspace provider, and register it. Fails
    /// with `validation_failed` (stage `input`, reason `default_workspace`) for the default
    /// workspace and with `not_found` (`data.workspace`) for a workspace the run does not have;
    /// the provider's error otherwise. Discarding a workspace again succeeds.
    pub async fn discard(&self, id: &WorkspaceId) -> Result<(), ErrorObject> {
        self.check(id)?;
        self.provider.discard(&self.run, id).await?;
        self.push(id);
        Ok(())
    }

    /// Register a workspace the tool discarded by other means, with the checks of
    /// [`discard`](Self::discard).
    pub fn register(&self, id: &WorkspaceId) -> Result<(), ErrorObject> {
        self.check(id)?;
        self.push(id);
        Ok(())
    }

    /// The workspaces discarded so far, in order.
    pub fn discarded(&self) -> Vec<WorkspaceId> {
        self.discarded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn check(&self, id: &WorkspaceId) -> Result<(), ErrorObject> {
        if self.default.as_ref() == Some(id) {
            return Err(ErrorObject::new(
                ErrorCode::ValidationFailed,
                format!("{id} is the run's default workspace, which cannot be discarded"),
            )
            .with_data("stage", "input")
            .with_data("reason", "default_workspace"));
        }
        if !self.known.contains(id) {
            return Err(errors::not_found("workspace", "workspace", id.as_str()));
        }
        Ok(())
    }

    fn push(&self, id: &WorkspaceId) {
        let mut discarded = self
            .discarded
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !discarded.contains(id) {
            discarded.push(id.clone());
        }
    }
}

/// One scripted outcome of a [`ScriptedTool`].
#[derive(Clone, Debug, PartialEq)]
pub enum ScriptedOutcome {
    /// Return this output.
    Output(ToolOutput),
    /// Fail with this error.
    Error(ErrorObject),
    /// Never return, until the call is cancelled.
    Hang,
}

impl From<ToolOutput> for ScriptedOutcome {
    fn from(output: ToolOutput) -> Self {
        ScriptedOutcome::Output(output)
    }
}

type PathsFn = dyn Fn(&Map<String, Value>) -> Option<Vec<String>> + Send + Sync;

#[derive(Default)]
struct ScriptedState {
    next: usize,
    by_effect: HashMap<String, ScriptedOutcome>,
    executions: Vec<ToolCall>,
    calls: Vec<ToolCall>,
    reconciled: Vec<EffectId>,
}

/// A tool with fixed outcomes.
///
/// The first execution of an effect takes the next outcome (or the outcome whose arguments
/// match exactly); executing the same effect again returns the same outcome, so an idempotent
/// tool that is re-executed after a recovery behaves like the first time. Every invocation is
/// recorded, and [`executions`](ScriptedTool::executions) counts how often an effect ran.
///
/// [`crash_after_effect`](ScriptedTool::crash_after_effect) makes the n-th execution record its
/// effect and then never return, as if the process died right after the effect happened.
/// Reconciliation reports `applied` with the recorded outcome for an effect that executed,
/// `not_applied` otherwise; [`reconcile_unknown`](ScriptedTool::reconcile_unknown) makes it
/// report `unknown`.
pub struct ScriptedTool {
    spec: ToolSpec,
    outcomes: Vec<ScriptedOutcome>,
    by_args: Vec<(Map<String, Value>, ScriptedOutcome)>,
    paths: Option<Box<PathsFn>>,
    progress: Vec<Value>,
    crash_after: Option<usize>,
    reconcile_unknown: bool,
    crashed: Arc<Notify>,
    state: Mutex<ScriptedState>,
}

impl ScriptedTool {
    /// A tool named `name` with an open input schema, the given effects and idempotence.
    pub fn new(name: &str, effects: Vec<EffectClass>, idempotent: bool) -> Self {
        let spec = ToolSpec {
            name: Name::new(name).expect("a scripted tool needs a valid name"),
            description: format!("Scripted tool {name}."),
            input_schema: JsonSchema::new(serde_json::json!({"type": "object"}))
                .expect("an object schema"),
            output_schema: None,
            effects,
            idempotent,
            isolation: None,
            path_args: None,
        };
        Self::with_spec(spec)
    }

    /// A tool with a complete declaration.
    pub fn with_spec(spec: ToolSpec) -> Self {
        Self {
            spec,
            outcomes: Vec::new(),
            by_args: Vec::new(),
            paths: None,
            progress: Vec::new(),
            crash_after: None,
            reconcile_unknown: false,
            crashed: Arc::new(Notify::new()),
            state: Mutex::new(ScriptedState::default()),
        }
    }

    /// Append an outcome, used by execution order.
    #[must_use]
    pub fn then(mut self, outcome: impl Into<ScriptedOutcome>) -> Self {
        self.outcomes.push(outcome.into());
        self
    }

    /// Use `outcome` for any execution whose arguments equal `args`.
    #[must_use]
    pub fn when(mut self, args: Value, outcome: impl Into<ScriptedOutcome>) -> Self {
        let args = args.as_object().cloned().unwrap_or_default();
        self.by_args.push((args, outcome.into()));
        self
    }

    /// Tell the engine which paths a call touches.
    #[must_use]
    pub fn with_paths(
        mut self,
        paths: impl Fn(&Map<String, Value>) -> Option<Vec<String>> + Send + Sync + 'static,
    ) -> Self {
        self.paths = Some(Box::new(paths));
        self
    }

    /// Send these progress deltas during every execution.
    #[must_use]
    pub fn with_progress(mut self, deltas: Vec<Value>) -> Self {
        self.progress = deltas;
        self
    }

    /// The `n`-th execution (1-based) records its effect and then never returns.
    #[must_use]
    pub fn crash_after_effect(mut self, n: usize) -> Self {
        self.crash_after = Some(n);
        self
    }

    /// Reconciliation reports `unknown`.
    #[must_use]
    pub fn reconcile_unknown(mut self) -> Self {
        self.reconcile_unknown = true;
        self
    }

    /// Completes when the crash of [`crash_after_effect`](ScriptedTool::crash_after_effect) has
    /// happened.
    pub fn crashed(&self) -> Arc<Notify> {
        self.crashed.clone()
    }

    fn lock(&self) -> MutexGuard<'_, ScriptedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every invocation, including those that only replayed a recorded outcome.
    pub fn calls(&self) -> Vec<ToolCall> {
        self.lock().calls.clone()
    }

    /// How many times the effect `effect` was executed.
    pub fn executions(&self, effect: &str) -> usize {
        self.lock()
            .executions
            .iter()
            .filter(|call| call.effect == effect)
            .count()
    }

    /// How many executions there were in total.
    pub fn total_executions(&self) -> usize {
        self.lock().executions.len()
    }

    /// The effects the engine asked to reconcile.
    pub fn reconciled(&self) -> Vec<EffectId> {
        self.lock().reconciled.clone()
    }

    fn outcome_for(&self, state: &mut ScriptedState, call: &ToolCall) -> ScriptedOutcome {
        if let Some(outcome) = state.by_effect.get(call.effect.as_str()) {
            return outcome.clone();
        }
        let outcome = match self.by_args.iter().find(|(args, _)| *args == call.args) {
            Some((_, outcome)) => outcome.clone(),
            None => {
                let outcome = self.outcomes.get(state.next).cloned().unwrap_or_else(|| {
                    ScriptedOutcome::Error(ErrorObject::new(
                        ErrorCode::ToolFailed,
                        "the scripted tool has no outcome left",
                    ))
                });
                state.next += 1;
                outcome
            }
        };
        state
            .by_effect
            .insert(call.effect.to_string(), outcome.clone());
        outcome
    }
}

impl fmt::Debug for ScriptedTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScriptedTool")
            .field("spec", &self.spec.name)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Tool for ScriptedTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        match &self.paths {
            Some(paths) => paths(args),
            None => self.spec.paths_in(args),
        }
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let (outcome, crash) = {
            let mut state = self.lock();
            state.calls.push(call.clone());
            let outcome = self.outcome_for(&mut state, &call);
            state.executions.push(call.clone());
            let crash = self.crash_after == Some(state.executions.len());
            (outcome, crash)
        };
        for delta in &self.progress {
            progress.send(delta.clone());
            tokio::task::yield_now().await;
        }
        if crash {
            self.crashed.notify_waiters();
            self.crashed.notify_one();
            std::future::pending::<()>().await;
        }
        match outcome {
            ScriptedOutcome::Output(output) => Ok(output),
            ScriptedOutcome::Error(error) => Err(error),
            ScriptedOutcome::Hang => {
                cancel.cancelled().await;
                Err(errors::cancelled("the tool call"))
            }
        }
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        let mut state = self.lock();
        state.reconciled.push(call.effect.clone());
        if self.reconcile_unknown {
            return Reconciliation::Unknown;
        }
        let executed = state
            .executions
            .iter()
            .any(|done| done.effect == call.effect);
        match state.by_effect.get(call.effect.as_str()) {
            Some(ScriptedOutcome::Output(output)) if executed => {
                Reconciliation::Applied(output.clone())
            }
            Some(_) if executed => Reconciliation::Unknown,
            _ => Reconciliation::NotApplied,
        }
    }
}

type InvokeFn = dyn Fn(ToolCall, ProgressSink, CancelToken) -> BoxFuture<Result<ToolOutput, ErrorObject>>
    + Send
    + Sync;

/// A tool made of a specification and an async function.
pub struct FnTool {
    spec: ToolSpec,
    invoke: Box<InvokeFn>,
    paths: Option<Box<PathsFn>>,
    patch: Option<Box<PatchFn>>,
    patch_ref: Option<Box<PatchRefFn>>,
}

type PatchFn = dyn Fn(&Map<String, Value>) -> Option<String> + Send + Sync;
type PatchRefFn = dyn Fn(&Map<String, Value>) -> Option<PatchRef> + Send + Sync;

impl FnTool {
    /// A tool that runs `invoke`.
    pub fn new<F, Fut>(spec: ToolSpec, invoke: F) -> Self
    where
        F: Fn(ToolCall, ProgressSink, CancelToken) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<ToolOutput, ErrorObject>> + Send + 'static,
    {
        Self {
            spec,
            invoke: Box::new(move |call, progress, cancel| {
                Box::pin(invoke(call, progress, cancel))
            }),
            paths: None,
            patch: None,
            patch_ref: None,
        }
    }

    /// Tell the engine which paths a call touches.
    #[must_use]
    pub fn with_paths(
        mut self,
        paths: impl Fn(&Map<String, Value>) -> Option<Vec<String>> + Send + Sync + 'static,
    ) -> Self {
        self.paths = Some(Box::new(paths));
        self
    }

    /// Tell the engine the diff a call applies (the tool is a patch).
    #[must_use]
    pub fn with_patch(
        mut self,
        patch: impl Fn(&Map<String, Value>) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.patch = Some(Box::new(patch));
        self
    }

    /// Tell the engine the diff of a joined child run a call applies (revision 1.4): the engine
    /// resolves it and gives the text in [`ToolCall::patch`] (see [`Tool::patch_ref`]).
    #[must_use]
    pub fn with_patch_ref(
        mut self,
        patch_ref: impl Fn(&Map<String, Value>) -> Option<PatchRef> + Send + Sync + 'static,
    ) -> Self {
        self.patch_ref = Some(Box::new(patch_ref));
        self
    }
}

impl fmt::Debug for FnTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FnTool")
            .field("spec", &self.spec.name)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Tool for FnTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        match &self.paths {
            Some(paths) => paths(args),
            None => self.spec.paths_in(args),
        }
    }

    fn patch(&self, args: &Map<String, Value>) -> Option<String> {
        self.patch.as_ref().and_then(|patch| patch(args))
    }

    fn patch_ref(&self, args: &Map<String, Value>) -> Option<PatchRef> {
        self.patch_ref
            .as_ref()
            .and_then(|patch_ref| patch_ref(args))
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        (self.invoke)(call, progress, cancel).await
    }
}

/// Whether a tool's required isolation is among `available`.
pub fn isolation_available(spec: &ToolSpec, available: &[IsolationLevel]) -> bool {
    let required = spec.required_isolation();
    required == IsolationLevel::None || available.contains(&required)
}

/// Why the isolation level a tool requires is not provided: `data.reason` of
/// `isolation_unavailable` (section 4.3, revision 1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IsolationReason {
    /// The level is not available on this machine.
    Machine,
    /// The machine provides the level, but the process that serves the tool is not contained
    /// at it (section 10.12): a tool of a host or a remote worker whose claim the runtime
    /// refuses, or a process worker started at a lower level.
    NotContained,
    /// The kind of workspace a `start` asks for is not available (section 8.3); `isolation` and
    /// `tool` are then absent.
    Workspace,
}

impl IsolationReason {
    /// The wire value of `data.reason`.
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationReason::Machine => "machine",
            IsolationReason::NotContained => "not_contained",
            IsolationReason::Workspace => "workspace",
        }
    }
}

impl fmt::Display for IsolationReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The isolation check of a tool call (section 10.12, revision 1.4). The level `spec` requires
/// must be among `available`, the levels the machine provides (else
/// [`IsolationReason::Machine`]), and, when the tool's server says at which levels it is
/// contained ([`Tool::contained`]), among those too (else [`IsolationReason::NotContained`]).
/// The level `none` always passes.
pub fn isolation_check(
    spec: &ToolSpec,
    available: &[IsolationLevel],
    contained: Option<&[IsolationLevel]>,
) -> Result<(), IsolationReason> {
    let required = spec.required_isolation();
    if required == IsolationLevel::None {
        return Ok(());
    }
    if !available.contains(&required) {
        return Err(IsolationReason::Machine);
    }
    match contained {
        Some(levels) if !levels.contains(&required) => Err(IsolationReason::NotContained),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(effect: &str, args: Value) -> ToolCall {
        let mut call = ToolCall::for_test("t".parse().unwrap(), args.as_object().cloned().unwrap());
        call.effect = effect.parse().unwrap();
        call.run = "r".parse().unwrap();
        call.deadline_ms = 1000;
        call
    }

    #[tokio::test]
    async fn scripted_tools_replay_by_effect_and_reconcile_from_their_log() {
        let tool = ScriptedTool::new("t", vec![EffectClass::FsWrite], false)
            .then(ToolOutput::new(json!(1)))
            .then(ToolOutput::new(json!(2)))
            .when(
                json!({"special": true}),
                ScriptedOutcome::Error(errors::internal("no")),
            );
        let sink = ProgressSink::discard;
        assert_eq!(
            tool.invoke(call("r/1", json!({})), sink(), CancelToken::new())
                .await
                .unwrap()
                .value,
            json!(1)
        );
        assert_eq!(
            tool.invoke(call("r/1", json!({})), sink(), CancelToken::new())
                .await
                .unwrap()
                .value,
            json!(1)
        );
        assert_eq!(
            tool.invoke(call("r/3", json!({})), sink(), CancelToken::new())
                .await
                .unwrap()
                .value,
            json!(2)
        );
        assert!(tool
            .invoke(
                call("r/5", json!({"special": true})),
                sink(),
                CancelToken::new()
            )
            .await
            .is_err());
        assert_eq!(tool.executions("r/1"), 2);
        assert_eq!(
            tool.reconcile(call("r/3", json!({}))).await,
            Reconciliation::Applied(ToolOutput::new(json!(2)))
        );
        assert_eq!(
            tool.reconcile(call("r/7", json!({}))).await,
            Reconciliation::NotApplied
        );
        assert_eq!(tool.reconciled().len(), 2);
    }

    #[test]
    fn isolation_levels() {
        let mut spec = ScriptedTool::new("t", vec![], true).spec();
        assert!(isolation_available(&spec, &[]));
        spec.isolation = Some(IsolationLevel::Sandbox);
        assert!(!isolation_available(
            &spec,
            &[IsolationLevel::None, IsolationLevel::Process]
        ));
        assert!(isolation_available(&spec, &[IsolationLevel::Sandbox]));
    }

    #[test]
    fn the_isolation_check_tells_the_machine_from_the_server() {
        use IsolationLevel::{None as Plain, Process, Sandbox};
        let mut spec = ScriptedTool::new("t", vec![], true).spec();
        let machine = [Plain, Process];
        // `none` passes whatever the server says.
        assert_eq!(isolation_check(&spec, &[], Some(&[])), Ok(()));
        spec.isolation = Some(Process);
        assert_eq!(isolation_check(&spec, &machine, None), Ok(()));
        assert_eq!(
            isolation_check(&spec, &machine, Some(&[Plain, Process])),
            Ok(())
        );
        assert_eq!(
            isolation_check(&spec, &machine, Some(&[Plain])),
            Err(IsolationReason::NotContained)
        );
        // The machine is checked first: a level it lacks is `machine` even for a contained
        // server.
        spec.isolation = Some(Sandbox);
        assert_eq!(
            isolation_check(&spec, &machine, Some(&[Sandbox])),
            Err(IsolationReason::Machine)
        );
        assert_eq!(
            isolation_check(&spec, &[Plain, Process, Sandbox], Some(&[Plain, Process])),
            Err(IsolationReason::NotContained)
        );
        assert_eq!(IsolationReason::NotContained.as_str(), "not_contained");
        assert_eq!(IsolationReason::Machine.to_string(), "machine");
        assert_eq!(IsolationReason::Workspace.as_str(), "workspace");
    }
}
