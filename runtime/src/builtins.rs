//! What the runtime registers on its engine: the store, directory workspaces, the repository
//! tools, the tools of the language servers, the model adapters, the reference and coding
//! controllers, the repository context builder and the isolation levels of this machine.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use reins_core::reference::{OnePass, Repair};
use reins_core::store::{MemoryStore, Store};
use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
use reins_core::{Engine, EngineBuilder};
use reins_lsp::LanguageServers;
use reins_models::{ReplayProvider, Router};
use reins_tools::{CheckTool, DirWorkspaces, ExecConfig, Executor, StoreArtifacts, Toolbox};

use crate::log::Log;
use crate::resolver::Builtin;
use crate::settings::{lsp_error, Settings, StoreSetting};
use crate::RuntimeError;

/// The name of the repository context builder (`config.context.builder`).
pub const REPO_CONTEXT: &str = "coding.repo";

/// The workspace state directory of one runtime: the configured one, or a private temporary
/// directory that is removed when the runtime stops.
#[derive(Debug)]
pub(crate) struct StateDir {
    path: PathBuf,
    temporary: bool,
}

impl StateDir {
    pub(crate) fn new(configured: Option<&Path>) -> Result<Self, RuntimeError> {
        if let Some(path) = configured {
            std::fs::create_dir_all(path).map_err(|error| {
                RuntimeError::Setup(format!(
                    "the state directory {} cannot be created: {error}",
                    path.display()
                ))
            })?;
            return Ok(Self {
                path: path.to_owned(),
                temporary: false,
            });
        }
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "reins-runtime-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let builder = std::fs::DirBuilder::new();
        // Readable by the runtime's user only, where modes exist.
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path).map_err(|error| {
            RuntimeError::Setup(format!(
                "a temporary state directory cannot be created at {}: {error}",
                path.display()
            ))
        })?;
        Ok(Self {
            path,
            temporary: true,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Open the store the settings name (`store`, with `sqlite` for an SQLite file).
pub(crate) async fn open_store(settings: &Settings) -> Result<Arc<dyn Store>, RuntimeError> {
    match &settings.store {
        StoreSetting::Memory => Ok(Arc::new(MemoryStore::new())),
        StoreSetting::Sqlite(path) => {
            reins_sqlite::SqliteStore::open_with(path.clone(), settings.sqlite.options())
                .await
                .map(|store| Arc::new(store) as Arc<dyn Store>)
                .map_err(|error| {
                    let reason = error
                        .data_member("reason")
                        .and_then(|reason| reason.as_str())
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default();
                    RuntimeError::Setup(format!(
                        "the store sqlite:{} cannot be opened: {}{reason}",
                        path.display(),
                        error.message
                    ))
                })
        }
    }
}

/// What [`engine_builder`] makes.
pub(crate) struct Built {
    /// The engine builder with every built-in registered.
    pub builder: EngineBuilder,
    /// What the resolver needs to know about the built-ins.
    pub builtin: Builtin,
    /// The directory workspaces.
    pub workspaces: DirWorkspaces,
    /// The same as the engine has them: a directory is removed only after the language servers in
    /// it have ended.
    pub provider: Arc<dyn WorkspaceProvider>,
    /// The language servers, when the settings name some.
    pub servers: Option<Arc<LanguageServers>>,
    /// The executor of the built-in tools: it knows whether the sandbox works here.
    pub executor: Arc<Executor>,
}

/// The language servers of `lsp.servers`, when there are some. Nothing is started yet.
fn language_servers(
    settings: &Settings,
    launcher: Option<PathBuf>,
) -> Result<Option<Arc<LanguageServers>>, RuntimeError> {
    if settings.lsp.servers.is_empty() {
        return Ok(None);
    }
    // Without the `tools.limits`, which are for commands that end: a server runs for hours, and
    // the runtimes of Node.js and Go reserve far more address space than they use.
    let executor = Executor::with_config(ExecConfig {
        launcher,
        ..ExecConfig::default()
    })
    .map_err(|error| RuntimeError::Setup(format!("lsp: {}", error.message)))?;
    let log = Log::new(settings.log);
    let servers =
        LanguageServers::with_log(settings.lsp.clone(), Arc::new(executor), move |text| {
            for line in text.lines() {
                log.say(format_args!("[language servers] {line}"));
            }
        });
    let servers = servers.map_err(|error| RuntimeError::Setup(lsp_error(&error)))?;
    Ok(Some(servers))
}

/// The engine builder with every built-in registered, and what goes with it. `launcher` is the
/// resident launcher (`reins_tools::launch`) the executor starts every command through, with
/// the `tools.limits`; without one, commands are started directly and the level `sandbox` is
/// not available.
pub(crate) async fn engine_builder(
    settings: &Settings,
    store: Arc<dyn Store>,
    state: &StateDir,
    launcher: Option<PathBuf>,
) -> Result<Built, RuntimeError> {
    let limits = settings.tools.limits.limits();
    let executor =
        match &launcher {
            Some(launcher) => Executor::with_config(ExecConfig {
                launcher: Some(launcher.clone()),
                limits,
                ..ExecConfig::default()
            })
            .map_err(|error| RuntimeError::Setup(format!("tools.limits: {}", error.message)))?,
            None if !limits.is_empty() => return Err(RuntimeError::Setup(
                "tools.limits: resource limits need the launcher (RuntimeOptions::worker_launcher)"
                    .to_owned(),
            )),
            None => Executor::new(),
        };
    let executor = Arc::new(executor);
    let isolation = executor.available().await;
    let workspaces = DirWorkspaces::builder(state.path().join("workspaces"))
        .executor(executor.clone())
        .fallback(Arc::new(MemoryWorkspaces::new()))
        .build()
        .map_err(|error| {
            RuntimeError::Setup(format!(
                "the workspace state directory cannot be prepared: {error}"
            ))
        })?;
    let servers = language_servers(settings, launcher)?;
    let mut provider: Arc<dyn WorkspaceProvider> = Arc::new(workspaces.clone());
    if let Some(servers) = &servers {
        provider = servers.guard(provider);
    }
    let mut toolbox = Toolbox::new(executor.clone())
        .artifacts(StoreArtifacts::new(store.clone()))
        .exec_rules(settings.tools.exec.clone());
    if let Some(checks) = &settings.tools.checks {
        let checks = CheckTool::from_options(executor.clone(), checks)
            .map_err(|error| RuntimeError::Setup(format!("tools.checks: {}", error.message)))?;
        toolbox = toolbox.checks(checks);
    }
    let mut builtin = Builtin::default();
    // The engine registers `default` itself (section 9).
    builtin.builders.insert("default".to_owned());
    builtin.builders.insert(REPO_CONTEXT.to_owned());
    let mut builder = Engine::builder()
        .store(store)
        .workspaces(provider.clone())
        .isolation(&isolation)
        .controller("one-pass", Arc::new(OnePass))
        .controller("repair", Arc::new(Repair))
        .context_builder(REPO_CONTEXT, Arc::new(reins_coding::RepoContext::new()));
    if let Some(lease_ms) = settings.lease_ms {
        builder = builder.lease_ms(lease_ms);
    }
    // The bounds of a run's result (`results.*`): the settings were checked against the same
    // bounds the engine clamps to.
    builder = builder.result_limits(settings.results.limits());
    // The bound of a run's `run_info` (`controllers.run_info_bytes`, revision 1.4), checked
    // against the same bounds, and with `children.join_bytes`, at load.
    builder = builder.run_info_limit(settings.controllers.run_info_bytes);
    // The bounds of context assembly, of artifacts and of the media of model calls (`context.items`,
    // `artifacts.*` and `media.*`, revision 1.4), checked against the same bounds at load.
    builder = builder
        .context_items(settings.context.items())
        .artifact_limits(settings.artifacts.limits())
        .media_limits(settings.media.limits());
    let code = servers.iter().flat_map(|servers| servers.tools());
    for tool in toolbox.tools().into_iter().chain(code) {
        let spec = tool.spec();
        builtin.tools.insert(spec.name.as_str().to_owned(), spec);
        builder = builder.tool(tool);
    }
    let router = Router::builtin();
    for name in router.providers().keys() {
        builtin.providers.insert(name.clone());
        builtin.live.insert(name.clone());
    }
    builder = router.register(builder);
    for (name, replay) in &settings.models.replay {
        let mut provider = ReplayProvider::from_file(&replay.file).map_err(|error| {
            RuntimeError::Setup(format!(
                "models.replay.{name}: {}: {error}",
                replay.file.display()
            ))
        })?;
        if replay.sequential {
            provider = provider.sequential();
        }
        if !builtin.providers.insert(name.clone()) {
            return Err(RuntimeError::Setup(format!(
                "models.replay.{name}: the provider {name} is built in"
            )));
        }
        builder = builder.model_provider(name, Arc::new(provider));
    }
    Ok(Built {
        builder,
        builtin,
        workspaces,
        provider,
        servers,
        executor,
    })
}
