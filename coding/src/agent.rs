//! [`CodingAgent`] and [`ReviewAgent`]: an `Agent` from parts (feature `tools`).
//!
//! A thin layer over [`reins_core::agent::Agent`] and `reins-tools`: it builds the agent
//! configuration (model provider for the role, [`DirWorkspaces`] in a state directory, the
//! [`Toolbox`] with a [`CheckTool`], the loop or the reviewer, the verification preset, the
//! policy, the store and the step limit) and starts tasks on a repository directory. Everything
//! else goes through the `Agent` ([`CodingAgent::agent`]) and its engine.
//!
//! **Per-task verification.** [`Verify::detected_tests`] chooses checks per repository. The
//! agent registers its controller once, without per-run options (the `Agent` offers no
//! controller factory; see `docs/missing-primitives.md`), so [`CodingAgent::start`] builds each
//! run's configuration itself: it clones [`Agent::run_config`], adds the detected names to
//! `verify.require`, passes them to the loop in the input member `checks`, starts the run on the
//! agent's engine and wraps it with [`Agent::run`].
//!
//! **Applying the result.** A coding run works on a disposable copy of the repository by
//! default, so the original checkout is unchanged until the host applies the verified diff:
//! [`CodingAgent::diff`] fetches `result.diffs[0]` as a [`VerifiedDiff`], and
//! [`VerifiedDiff::apply_to`] applies it to the checkout only when every file it touches still
//! has the content the diff was made from.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Run, Task};
use reins_core::context::ContextBuilder;
use reins_core::error::errors;
use reins_core::ids::IdSource;
use reins_core::model::ModelProvider;
use reins_core::observer::Observer;
use reins_core::store::{MemoryStore, Store};
use reins_core::time::Clock;
use reins_core::tool::Tool;
use reins_core::workspace::WorkspaceProvider;
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::config::{StaticPolicy, Verify as VerifyConfig};
use reins_protocol::host::{ResultResult, StartParams};
use reins_protocol::{ErrorObject, Name};
use reins_tools::filter::{self, EntryKind, Rules};
use reins_tools::{
    fetch, profiles, CheckProfile, CheckTool, DirWorkspaces, Executor, StoreArtifacts, Toolbox,
    VerifiedDiff,
};
use serde_json::{json, Value};

use crate::checks::Verify;
use crate::repair::Repair;
use crate::review::Review;

/// The names of the `*.test` profiles `reins-tools` detects in a repository directory: the
/// files a directory workspace over `repo` would count (default ignore rules and `.gitignore`)
/// go through [`profiles::detect`].
pub fn detected_test_profiles(repo: &Path) -> Result<Vec<String>, ErrorObject> {
    let walk = filter::walk(repo, &Rules::default()).map_err(|reason| {
        errors::validation_failed_at(
            "task",
            "/workspace",
            format!("the repository {} cannot be read: {reason}", repo.display()),
        )
    })?;
    let files: Vec<String> = walk
        .entries
        .into_iter()
        .filter(|entry| matches!(entry.kind, EntryKind::File | EntryKind::Link))
        .map(|entry| entry.path)
        .collect();
    Ok(profiles::detect(&files)
        .into_iter()
        .map(|profile| profile.name)
        .filter(|name| name.ends_with(".test"))
        .collect())
}

fn io_error(what: &str, error: std::io::Error) -> ErrorObject {
    errors::internal(format!("{what}: {error}"))
}

fn policy_from(value: Value) -> Result<AgentPolicy, ErrorObject> {
    serde_json::from_value::<StaticPolicy>(value)
        .map(AgentPolicy::Rules)
        .map_err(|error| errors::internal(format!("a built-in policy does not parse: {error}")))
}

/// The parts both agents share.
#[derive(Clone)]
struct Parts {
    model: Arc<dyn ModelProvider>,
    role: String,
    state_dir: PathBuf,
    executor: Option<Arc<Executor>>,
    store: Option<Arc<dyn Store>>,
    policy: Option<AgentPolicy>,
    grants: Option<Vec<EffectClass>>,
    kind: Option<WorkspaceKind>,
    max_steps: Option<u64>,
    context: Option<Arc<dyn ContextBuilder>>,
    tools: Vec<Arc<dyn Tool>>,
    observers: Vec<Arc<dyn Observer>>,
    clock: Option<Arc<dyn Clock>>,
    ids: Option<Arc<dyn IdSource>>,
}

impl Parts {
    fn new(model: Arc<dyn ModelProvider>, role: &str, state_dir: PathBuf) -> Self {
        Self {
            model,
            role: role.to_owned(),
            state_dir,
            executor: None,
            store: None,
            policy: None,
            grants: None,
            kind: None,
            max_steps: None,
            context: None,
            tools: Vec::new(),
            observers: Vec::new(),
            clock: None,
            ids: None,
        }
    }

    /// Replace tools of `base` by name with the added ones, and append the others.
    fn merge_tools(&self, mut base: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
        for tool in &self.tools {
            let name = tool.spec().name;
            match base.iter_mut().find(|known| known.spec().name == name) {
                Some(known) => *known = tool.clone(),
                None => base.push(tool.clone()),
            }
        }
        base
    }

    /// The executor, the isolation levels it provides, the workspaces, the store and the
    /// artifact sink.
    async fn infrastructure(
        &self,
    ) -> Result<
        (
            Arc<Executor>,
            Vec<reins_protocol::common::IsolationLevel>,
            Arc<DirWorkspaces>,
            Arc<dyn Store>,
        ),
        ErrorObject,
    > {
        let executor = self
            .executor
            .clone()
            .unwrap_or_else(|| Arc::new(Executor::new()));
        let isolation = executor.available().await;
        let workspaces = DirWorkspaces::builder(self.state_dir.clone())
            .executor(executor.clone())
            .build()
            .map_err(|error| io_error("the workspace state directory cannot be used", error))?;
        let store = self
            .store
            .clone()
            .unwrap_or_else(|| Arc::new(MemoryStore::new()));
        Ok((executor, isolation, Arc::new(workspaces), store))
    }

    fn config(
        &self,
        tools: Vec<Arc<dyn Tool>>,
        isolation: Vec<reins_protocol::common::IsolationLevel>,
        workspaces: Arc<DirWorkspaces>,
        store: Arc<dyn Store>,
        policy: AgentPolicy,
        grants: Vec<EffectClass>,
    ) -> AgentConfig {
        AgentConfig {
            models: [(self.role.clone(), self.model.clone())].into(),
            context: self.context.clone(),
            tools,
            policy,
            grants,
            max_steps: self.max_steps,
            store: Some(store),
            workspaces: Some(workspaces as Arc<dyn WorkspaceProvider>),
            observers: self.observers.clone(),
            clock: self.clock.clone(),
            ids: self.ids.clone(),
            isolation,
            ..AgentConfig::default()
        }
    }
}

macro_rules! common_methods {
    () => {
        /// The model role (default `coder` for the coding agent, `reviewer` for the reviewer).
        #[must_use]
        pub fn role(mut self, role: impl Into<String>) -> Self {
            self.parts.role = role.into();
            self
        }

        /// The executor of the tools (default: [`Executor::new`]); its available isolation
        /// levels become the agent's.
        #[must_use]
        pub fn executor(mut self, executor: Arc<Executor>) -> Self {
            self.parts.executor = Some(executor);
            self
        }

        /// Durable state (default: a new [`MemoryStore`]); artifacts (logs, diffs) go there too.
        #[must_use]
        pub fn store(mut self, store: Arc<dyn Store>) -> Self {
            self.parts.store = Some(store);
            self
        }

        /// Who decides about tool calls (replaces the default policy).
        #[must_use]
        pub fn policy(mut self, policy: AgentPolicy) -> Self {
            self.parts.policy = Some(policy);
            self
        }

        /// The side-effect classes the run may use, also the workspace's grants.
        #[must_use]
        pub fn grants(mut self, grants: Vec<EffectClass>) -> Self {
            self.parts.grants = Some(grants);
            self
        }

        /// The kind of the task workspace over the repository.
        #[must_use]
        pub fn workspace_kind(mut self, kind: WorkspaceKind) -> Self {
            self.parts.kind = Some(kind);
            self
        }

        /// The step limit (`budget.max_steps`).
        #[must_use]
        pub fn max_steps(mut self, steps: u64) -> Self {
            self.parts.max_steps = Some(steps);
            self
        }

        /// A context builder for every model call, such as [`RepoContext`](crate::RepoContext).
        #[must_use]
        pub fn context(mut self, builder: Arc<dyn ContextBuilder>) -> Self {
            self.parts.context = Some(builder);
            self
        }

        /// Add a tool, or replace the toolbox's tool of the same name (a custom
        /// `workspace.search`, a `check` of your own).
        #[must_use]
        pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
            self.parts.tools.push(tool);
            self
        }

        /// Receive every event, redacted.
        #[must_use]
        pub fn observer(mut self, observer: Arc<dyn Observer>) -> Self {
            self.parts.observers.push(observer);
            self
        }

        /// Time (default: the system clock).
        #[must_use]
        pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
            self.parts.clock = Some(clock);
            self
        }

        /// Run IDs (default: random).
        #[must_use]
        pub fn ids(mut self, ids: Arc<dyn IdSource>) -> Self {
            self.parts.ids = Some(ids);
            self
        }
    };
}

// ---------------------------------------------------------------------------------------------
// The coding agent

/// Builds a [`CodingAgent`].
#[derive(Clone)]
pub struct CodingAgentBuilder {
    parts: Parts,
    repair: Repair,
    verify: Verify,
    profiles: Vec<CheckProfile>,
    detect: Option<bool>,
    /// Whether the loop given to `repair` came with a preset that detects tests per task.
    loop_detects: bool,
}

impl std::fmt::Debug for CodingAgentBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodingAgentBuilder")
            .field("role", &self.parts.role)
            .field("state_dir", &self.parts.state_dir)
            .field("repair", &self.repair)
            .field("verify", &self.verify)
            .finish_non_exhaustive()
    }
}

impl CodingAgentBuilder {
    common_methods!();

    /// The loop (default [`Repair::new`]); its model role is replaced by the agent's role. Its
    /// checks add to those of the agent's preset ([`verify`](Self::verify)). A preset that
    /// detects tests per task, given to the loop with [`Repair::verify`], moves to the agent:
    /// only the agent knows each task's repository, and it then detects the tests of each one
    /// in addition to its own checks.
    #[must_use]
    pub fn repair(mut self, mut repair: Repair) -> Self {
        self.loop_detects = repair.take_detection();
        self.repair = repair;
        self
    }

    /// The verification preset (default: none). With [`Verify::detected_tests`] the checks are
    /// chosen per task from the repository.
    #[must_use]
    pub fn verify(mut self, verify: Verify) -> Self {
        self.verify = verify;
        self
    }

    /// Add a profile to the `check` tool.
    #[must_use]
    pub fn profile(mut self, profile: CheckProfile) -> Self {
        self.profiles.push(profile);
        self
    }

    /// Whether the `check` tool detects profiles from the workspace's files (default: true
    /// without explicit profiles, false with them).
    #[must_use]
    pub fn detect(mut self, detect: bool) -> Self {
        self.detect = Some(detect);
        self
    }

    /// Build the agent: open the state directory, detect the isolation the executor provides,
    /// build the tools and the loop.
    pub async fn build(self) -> Result<CodingAgent, ErrorObject> {
        let parts = &self.parts;
        let (executor, isolation, workspaces, store) = parts.infrastructure().await?;
        let mut check = CheckTool::new(executor.clone())
            .detect(self.detect.unwrap_or(self.profiles.is_empty()));
        for profile in &self.profiles {
            check = check.profile(profile.clone())?;
        }
        let toolbox = Toolbox::new(executor)
            .artifacts(StoreArtifacts::new(store.clone()))
            .checks(check);
        let tools = parts.merge_tools(toolbox.tools());
        let policy = match &parts.policy {
            Some(policy) => policy.clone(),
            None => policy_from(json!({"default": "allow"}))?,
        };
        let grants = parts
            .grants
            .clone()
            .unwrap_or_else(|| vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec]);
        let mut config = parts.config(
            tools,
            isolation,
            workspaces.clone(),
            store,
            policy,
            grants.clone(),
        );
        let verify = if self.loop_detects {
            self.verify.clone().detecting()
        } else {
            self.verify.clone()
        };
        let repair = self
            .repair
            .clone()
            .model(parts.role.clone())
            .verify(verify.fixed());
        repair.configure(&mut config)?;
        let agent = Agent::new(config).map_err(|error| error.into_object())?;
        Ok(CodingAgent {
            agent,
            verify,
            kind: parts.kind.clone().unwrap_or(WorkspaceKind::Disposable),
            grants,
            workspaces,
        })
    }
}

/// The default coding loop as an agent. See the [module documentation](self).
pub struct CodingAgent {
    agent: Agent,
    verify: Verify,
    kind: WorkspaceKind,
    grants: Vec<EffectClass>,
    workspaces: Arc<DirWorkspaces>,
}

impl std::fmt::Debug for CodingAgent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodingAgent")
            .field("agent", &self.agent)
            .field("verify", &self.verify)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl CodingAgent {
    /// A builder: `model` answers the role `coder`; workspaces keep their state in `state_dir`.
    ///
    /// Defaults: grants `fs.read`, `fs.write` and `exec`; a policy that allows every tool call
    /// the grants permit; disposable workspaces (a copy of the repository); the toolbox's tools
    /// with a `check` tool that detects profiles; the loop [`Repair::new`]; no checks.
    pub fn builder(
        model: Arc<dyn ModelProvider>,
        state_dir: impl Into<PathBuf>,
    ) -> CodingAgentBuilder {
        CodingAgentBuilder {
            parts: Parts::new(model, "coder", state_dir.into()),
            repair: Repair::new(),
            verify: Verify::none(),
            profiles: Vec::new(),
            detect: None,
            loop_detects: false,
        }
    }

    /// The agent: its engine and run configuration.
    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// The workspaces, to look at a run's workspace.
    pub fn workspaces(&self) -> &Arc<DirWorkspaces> {
        &self.workspaces
    }

    /// The verification preset of one repository: the fixed checks plus, with
    /// [`Verify::detected_tests`], the test profiles detected in `repo`.
    pub fn verify_for(&self, repo: &Path) -> Result<Verify, ErrorObject> {
        self.verify.for_repository(repo)
    }

    /// Start a task on the repository at `repo` (unless `task.workspace` names a workspace).
    pub async fn start(&self, task: Task, repo: impl AsRef<Path>) -> Result<Run, ErrorObject> {
        let repo = repo.as_ref();
        let verify = self.verify_for(repo)?;
        let mut config = self.agent.run_config().clone();
        let mut require = config
            .verify
            .as_ref()
            .map(|verify| verify.require.clone())
            .unwrap_or_default();
        let mut extra = Vec::new();
        for name in verify.names() {
            let name = Name::new(name.as_str()).map_err(|error| {
                errors::validation_failed("task", format!("bad check name {name}: {error}"))
            })?;
            if !require.contains(&name) {
                require.push(name.clone());
                extra.push(Value::String(name.to_string()));
            }
        }
        if !require.is_empty() {
            config.verify = Some(VerifyConfig { require });
        }
        let mut input = task
            .controller_input()
            .map_err(|error| error.into_object())?;
        if !extra.is_empty() {
            if let Value::Object(members) = &mut input {
                // The task's own checks come first; a member that is not an array is left as
                // it is, for the loop to refuse (validation_failed at /checks), rather than
                // replaced without a word.
                match members.get_mut("checks") {
                    None | Some(Value::Null) => {
                        members.insert("checks".into(), Value::Array(extra));
                    }
                    Some(Value::Array(items)) => items.extend(extra),
                    Some(_) => {}
                }
            }
        }
        let mut start = reins_protocol::host::Task::new(input);
        start.workspace =
            Some(task.workspace.unwrap_or_else(|| {
                DirWorkspaces::spec(self.kind.clone(), repo, self.grants.clone())
            }));
        let snapshot = self
            .agent
            .engine()
            .start(StartParams {
                task: start,
                config,
                run: None,
            })
            .await
            .map_err(|error| error.into_object())?;
        Ok(self.agent.run(snapshot.run))
    }

    /// The verified diff of a finished run (`result.diffs[0]`), to apply to the checkout with
    /// [`VerifiedDiff::apply_to`].
    pub async fn diff(
        &self,
        run: &Run,
        result: &ResultResult,
    ) -> Result<VerifiedDiff, ErrorObject> {
        let diff = result.diffs.first().ok_or_else(|| {
            ErrorObject::new(
                reins_protocol::ErrorCode::NotFound,
                format!("the run {} produced no diff", run.id()),
            )
        })?;
        fetch(self.agent.engine(), run.id(), diff).await
    }
}

// ---------------------------------------------------------------------------------------------
// The reviewer

/// Builds a [`ReviewAgent`].
#[derive(Clone)]
pub struct ReviewAgentBuilder {
    parts: Parts,
    review: Review,
}

impl std::fmt::Debug for ReviewAgentBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReviewAgentBuilder")
            .field("role", &self.parts.role)
            .field("state_dir", &self.parts.state_dir)
            .field("review", &self.review)
            .finish_non_exhaustive()
    }
}

/// The names of the tools the reviewer gets from the toolbox: those of
/// `reins_tools::Toolbox::fs_read_tools`, the tools that only read the workspace's content.
pub const REVIEW_TOOLS: [&str; 4] = crate::review::DEFAULT_TOOLS;

impl ReviewAgentBuilder {
    common_methods!();

    /// The reviewer (default [`Review::new`]); its model role is replaced by the agent's role.
    #[must_use]
    pub fn review(mut self, review: Review) -> Self {
        self.review = review;
        self
    }

    /// Build the agent.
    pub async fn build(self) -> Result<ReviewAgent, ErrorObject> {
        let parts = &self.parts;
        let (executor, isolation, workspaces, store) = parts.infrastructure().await?;
        let toolbox = Toolbox::new(executor).artifacts(StoreArtifacts::new(store.clone()));
        // The tools that only read the workspace's content (each declares `fs.read` alone);
        // the reviewer still refuses any tool that declares more.
        let base: Vec<Arc<dyn Tool>> = toolbox.fs_read_tools();
        let tools = parts.merge_tools(base);
        let specs: Vec<_> = tools.iter().map(|tool| tool.spec()).collect();
        let controller = self
            .review
            .clone()
            .model(parts.role.clone())
            .tools(&specs)
            .build()?;
        let policy = match &parts.policy {
            Some(policy) => policy.clone(),
            None => policy_from(json!({
                "default": "deny",
                "rules": [
                    {"effect": "fs.write", "decision": "deny"},
                    {"effect": "exec", "decision": "deny"},
                    {"effect": "fs.read", "decision": "allow"}
                ]
            }))?,
        };
        let grants = parts
            .grants
            .clone()
            .unwrap_or_else(|| vec![EffectClass::FsRead]);
        let mut config = parts.config(
            tools,
            isolation,
            workspaces.clone(),
            store,
            policy,
            grants.clone(),
        );
        config.controller = controller;
        let agent = Agent::new(config).map_err(|error| error.into_object())?;
        Ok(ReviewAgent {
            agent,
            kind: parts.kind.clone().unwrap_or(WorkspaceKind::Local),
            grants,
            workspaces,
        })
    }
}

/// The read-only reviewer as an agent. See the [module documentation](self).
pub struct ReviewAgent {
    agent: Agent,
    kind: WorkspaceKind,
    grants: Vec<EffectClass>,
    workspaces: Arc<DirWorkspaces>,
}

impl std::fmt::Debug for ReviewAgent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReviewAgent")
            .field("agent", &self.agent)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl ReviewAgent {
    /// A builder: `model` answers the role `reviewer`; workspaces keep their state in
    /// `state_dir`.
    ///
    /// Defaults: grants `fs.read` only; a policy that denies `fs.write` and `exec`, allows
    /// `fs.read` and denies anything else; a local workspace over the repository (nothing
    /// writes to it); the tools `workspace.read`, `workspace.list`, `workspace.search` and
    /// `workspace.diff`; the reviewer [`Review::new`].
    pub fn builder(
        model: Arc<dyn ModelProvider>,
        state_dir: impl Into<PathBuf>,
    ) -> ReviewAgentBuilder {
        ReviewAgentBuilder {
            parts: Parts::new(model, "reviewer", state_dir.into()),
            review: Review::new(),
        }
    }

    /// The agent: its engine and run configuration.
    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// The workspaces.
    pub fn workspaces(&self) -> &Arc<DirWorkspaces> {
        &self.workspaces
    }

    /// Start a review of the repository at `repo` (unless `task.workspace` names a workspace).
    /// `task.input` may carry `changes`, `from` and `paths`.
    pub async fn start(&self, task: Task, repo: impl AsRef<Path>) -> Result<Run, ErrorObject> {
        let mut task = task;
        if task.workspace.is_none() {
            task.workspace = Some(DirWorkspaces::spec(
                self.kind.clone(),
                repo.as_ref(),
                self.grants.clone(),
            ));
        }
        self.agent
            .start(task)
            .await
            .map_err(|error| error.into_object())
    }
}
