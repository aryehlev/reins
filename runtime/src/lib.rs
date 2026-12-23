//! The Reins runtime process.
//!
//! `reins-runtime` serves one host over one JSON Lines connection (contract 1, protocol section
//! 8): the binary on its standard input and output, this library over any pair of byte streams.
//! It runs an [`Engine`](reins_core::Engine) with the built-ins of this repository registered,
//! serves the controllers, tools, models and policies the host provides on the same connection
//! (section 8.12), and starts, talks to and stops the worker processes run configurations name
//! (contract 3, sections 7 and 9).
//!
//! With `http` in its settings it also serves the HTTP binding (section 11) on a loopback
//! address: the host operations for the principals of the settings, and remote workers that
//! lease requests (section 11.6). [`serve_http_until`] serves HTTP alone; [`serve_until`] serves
//! the pipe and, when the settings ask for it, HTTP next to it, over one engine.
//!
//! ```no_run
//! use reins_runtime::{serve, RuntimeError, RuntimeOptions, Settings};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), RuntimeError> {
//!     let settings = Settings::from_json(r#"{"store": "sqlite:runs.db", "state_dir": "state"}"#)
//!         .map_err(RuntimeError::Setup)?;
//!     serve(tokio::io::stdin(), tokio::io::stdout(), RuntimeOptions::new(settings)).await
//! }
//! ```
//!
//! The runtime is machine-facing. The writer carries protocol messages only; diagnostics go to
//! standard error when the settings ask for them. `docs/reference/runtime.md` in the repository
//! lists every setting, flag, limit and error.

mod allow;
pub mod builtins;
mod host;
mod http;
mod lease;
mod log;
mod mcp;
mod observe;
mod ops;
mod peer;
mod recovery;
mod remote;
mod resolver;
mod retention;
pub mod settings;
mod supervise;
mod tasks;
mod worker;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::store::Store;
use reins_core::time::{Clock, SystemClock};
use reins_protocol::codec::LineBuffer;
use reins_protocol::{ErrorCode, ErrorObject};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub use crate::settings::{
    ArtifactSettings, ContextSettings, ControllerSettings, HostSettings, HttpSettings, Invocation,
    MediaSettings, ObserverSettings, ResultSettings, Settings, StoreSetting,
};
pub use crate::supervise::{plan as supervision_plan, Os, Supervision};
pub use crate::worker::SANDBOX_MEMO;

use crate::allow::Allowlist;
use crate::builtins::StateDir;
use crate::host::Connection;
use crate::http::{Endpoint, Principals};
use crate::lease::{Remote, RemoteSettings};
use crate::log::Log;
use crate::mcp::McpRegistry;
use crate::ops::Ops;
use crate::peer::{Outbox, Peer, Queue};
use crate::resolver::{HostLink, Resolver};

/// How long the runtime keeps writing what is queued after the connection closed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// While more than this many bytes wait to be written to the host, the runtime reads nothing
/// from it: a host that does not read its input cannot make the runtime buffer without bound.
/// The size of the largest line, so that one reply of the largest size never stops the reading
/// alone.
pub const OUTPUT_BACKLOG_BYTES: usize = reins_protocol::codec::MAX_LINE_BYTES;

/// Why the runtime could not serve.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// The process could not be set up: the store, the state directory, the built-ins.
    #[error("{0}")]
    Setup(String),
}

/// A listening socket for the HTTP endpoint, handed to the runtime instead of the address of
/// `http.listen` (see [`RuntimeOptions::with_http_listener`]). It is used once.
#[derive(Clone, Debug, Default)]
pub struct HttpListener(Arc<Mutex<Option<std::net::TcpListener>>>);

impl HttpListener {
    fn take(&self) -> Option<std::net::TcpListener> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// What [`serve`] needs.
#[derive(Clone, Default)]
pub struct RuntimeOptions {
    /// The settings.
    pub settings: Settings,
    /// A store to use instead of the one `settings.store` names: for embedding the runtime in a
    /// process that already has one, and for serving several connections, one after the other
    /// or at once, over one store.
    pub store: Option<Arc<dyn Store>>,
    /// The resident launcher (`reins_tools::launch`): a program that calls
    /// `reins_tools::launch::dispatch()` first in its `main`, usually the program itself. Every
    /// worker, MCP server started with a `command`, language server and command of the built-in
    /// tools is started through it: it applies `workers.limits` or `tools.limits` (none to a
    /// language server), disables core dumps, and kills the whole process group when the runtime
    /// is gone (on Windows it holds a kill-on-close job object); on Linux it also provides the
    /// level `sandbox`. `None` (the default, for a runtime embedded in a program that is no
    /// launcher) starts them directly: they then outlive a runtime that is killed until they see
    /// their input end, limits are refused, and `sandbox` is not available. The `reins-runtime`
    /// binary sets itself (`/proc/self/exe` on Linux, `std::env::current_exe()` elsewhere).
    pub worker_launcher: Option<std::path::PathBuf>,
    /// On Windows, put the runtime process in a kill-on-close job object when it starts
    /// (`reins_sys::job::contain_current_process`), so that every process it starts, and
    /// theirs, dies with it however it ends. If that fails (an outer job forbids it), one line
    /// is written to standard error and the runtime goes on: workers then end when their input
    /// closes. Ignored on other platforms, where the launcher's parent watch does the same. The
    /// `reins-runtime` binary sets it; default false.
    pub kill_on_exit_job: bool,
    /// A socket to serve the HTTP endpoint on, already bound to a loopback address, instead of
    /// binding `http.listen`. The endpoint is served only when the settings have `http`; a
    /// listener bound to any other address refuses to serve ([`RuntimeError::Setup`]), as
    /// `http.listen` does.
    pub http_listener: Option<HttpListener>,
    /// The clock of the engine, the startup recovery and the retention sweeper. `None` (the
    /// default) is the system clock; tests set a [`ManualClock`](reins_core::time::ManualClock).
    pub clock: Option<Arc<dyn Clock>>,
}

impl std::fmt::Debug for RuntimeOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeOptions")
            .field("settings", &self.settings)
            .field("store", &self.store.as_ref().map(|_| "Store"))
            .field("worker_launcher", &self.worker_launcher)
            .field("kill_on_exit_job", &self.kill_on_exit_job)
            .field("http_listener", &self.http_listener.is_some())
            .field("clock", &self.clock.as_ref().map(|_| "Clock"))
            .finish()
    }
}

impl RuntimeOptions {
    /// Options with these settings.
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            store: None,
            worker_launcher: None,
            kill_on_exit_job: false,
            http_listener: None,
            clock: None,
        }
    }

    /// Put the runtime in a kill-on-close job object on Windows (see
    /// [`RuntimeOptions::kill_on_exit_job`]).
    #[must_use]
    pub fn with_kill_on_exit_job(mut self, enabled: bool) -> Self {
        self.kill_on_exit_job = enabled;
        self
    }

    /// Measure time with `clock` (see [`RuntimeOptions::clock`]).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Serve the HTTP endpoint on `listener` (see [`RuntimeOptions::http_listener`]).
    #[must_use]
    pub fn with_http_listener(mut self, listener: std::net::TcpListener) -> Self {
        self.http_listener = Some(HttpListener(Arc::new(Mutex::new(Some(listener)))));
        self
    }

    /// Start workers through `launcher` (see [`RuntimeOptions::worker_launcher`]).
    #[must_use]
    pub fn with_worker_launcher(mut self, launcher: impl Into<std::path::PathBuf>) -> Self {
        self.worker_launcher = Some(launcher.into());
        self
    }

    /// Use `store` instead of the store the settings name.
    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn Store>) -> Self {
        self.store = Some(store);
        self
    }
}

/// Serve one host connection until the host closes it (end of input), then shut down cleanly.
/// See [`serve_until`].
pub async fn serve<R, W>(reader: R, writer: W, options: RuntimeOptions) -> Result<(), RuntimeError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_until(reader, writer, options, std::future::pending()).await
}

/// Serve one host connection until the host closes it, a line that is not well-formed arrives
/// (a connection fault, section 2.7), the writer fails, or `shutdown` completes. Then shut down
/// cleanly: stop every operation and subscription of the connection, shut the engine down (the
/// leases of active runs are released, so another process can recover them at once), stop
/// every worker, write what is still queued, and remove the temporary state directory.
///
/// When the settings have `http`, the HTTP endpoint is served next to the connection, over the
/// same engine, for as long as the connection lasts; the host's `hello` then offers the host
/// capability `remote_workers`.
///
/// Runs that were active stay in the store in the state they had; nothing in flight is recorded
/// as failed by the shutdown itself, a connection fault included.
///
/// Dropping the future ends what the runtime started as well, but nothing waits for it, and the
/// leases of active runs lapse on their own.
pub async fn serve_until<R, W, F>(
    mut reader: R,
    writer: W,
    options: RuntimeOptions,
    shutdown: F,
) -> Result<(), RuntimeError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = ()> + Send,
{
    let (outbox, queue) = Outbox::new();
    let broken = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let process = Process::start(options, outbox.clone()).await?;
    let log = process.log;
    let mut writing = JoinSet::new();
    writing.spawn(write(writer, queue, broken.clone(), finish.clone()));
    let connection = Served(Connection::new(
        process.ops.clone(),
        outbox.clone(),
        process.host.clone(),
        process.recover,
        process.remote.enabled(),
        process.host_limits,
        log,
    ));

    let mut buffer = LineBuffer::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut fault = None;
    tokio::pin!(shutdown);
    'reading: loop {
        // Back-pressure: a host that does not read what the runtime writes is not read from
        // either, until it catches up.
        while outbox.backlog() > OUTPUT_BACKLOG_BYTES {
            tokio::select! {
                () = outbox.drained() => {}
                () = &mut shutdown => {
                    log.say(format_args!("shutting down on request"));
                    break 'reading;
                }
                () = broken.notified() => {
                    log.say(format_args!("the output to the host failed; shutting down"));
                    break 'reading;
                }
            }
        }
        let read = tokio::select! {
            read = reader.read(&mut chunk) => read,
            () = &mut shutdown => {
                log.say(format_args!("shutting down on request"));
                break;
            }
            () = broken.notified() => {
                log.say(format_args!("the output to the host failed; shutting down"));
                break;
            }
        };
        let count = match read {
            Ok(0) => {
                if buffer.pending() > 0 {
                    log.say(format_args!(
                        "the input ended in the middle of a line; the partial line is discarded"
                    ));
                }
                break;
            }
            Ok(count) => count,
            Err(error) => {
                log.say(format_args!("reading from the host failed: {error}"));
                break;
            }
        };
        buffer.push(&chunk[..count]);
        while let Some(line) = buffer.next_line() {
            if let Err(error) = connection.0.line(line) {
                fault = Some(error);
                break 'reading;
            }
        }
    }

    // Teardown: the HTTP endpoint and the connection's tasks, then the engine (it releases the
    // leases and closes the runs' extensions), then whatever workers are left, then the writer.
    process.stop_endpoint().await;
    connection.0.close().await;
    drop(connection);
    let host = process.host.clone();
    process.stop_engine().await;
    // Only now, with the engine stopped, the requests still in flight to the host end: after a
    // connection fault with invalid_message (section 2.7). No run records it.
    match fault {
        Some(error) => host.channel.peer.fault(error),
        None => host.channel.peer.end(ErrorObject::new(
            ErrorCode::Internal,
            "the runtime is shutting down",
        )),
    }
    finish.notify_one();
    if tokio::time::timeout(DRAIN_TIMEOUT, writing.join_next())
        .await
        .is_err()
    {
        writing.shutdown().await;
        log.say(format_args!(
            "the host did not read the remaining output within {} s",
            DRAIN_TIMEOUT.as_secs()
        ));
    }
    log.say(format_args!("stopped"));
    Ok(())
}

/// The host connection of a [`serve_until`]. When that future is dropped instead of completed, the
/// tasks of the connection are aborted, or they would keep it, and the engine with its runs.
struct Served(Arc<Connection>);

impl Drop for Served {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Serve the HTTP endpoint of the settings (`http`, which must be set) until `shutdown`
/// completes, without a host on a pipe. Then shut down as [`serve_until`] does: every waiting
/// request is answered, every event stream closed, the requests in flight are given a moment,
/// and runs stay in the store as they are. With `recover`, the non-final runs of the store are
/// recovered at startup.
pub async fn serve_http_until<F>(options: RuntimeOptions, shutdown: F) -> Result<(), RuntimeError>
where
    F: Future<Output = ()> + Send,
{
    if options.settings.http.is_none() {
        return Err(RuntimeError::Setup(
            "serving HTTP needs the http settings (--http ADDR or \"http\" in the settings file)"
                .to_owned(),
        ));
    }
    // There is no host connection: nothing is ever written to this outbox, and the host serves
    // no extension.
    let (outbox, queue) = Outbox::new();
    drop(queue);
    let process = Process::start(options, outbox).await?;
    let log = process.log;
    // The recovery and its retries end with the process: before the engine shuts down.
    let mut recovery = JoinSet::new();
    if process.recover {
        recovery.spawn(process.ops.recover(log));
    }
    shutdown.await;
    recovery.shutdown().await;
    log.say(format_args!("shutting down on request"));
    process.stop_endpoint().await;
    let host = process.host.clone();
    process.stop_engine().await;
    host.channel.peer.end(ErrorObject::new(
        ErrorCode::Internal,
        "the runtime is shutting down",
    ));
    log.say(format_args!("stopped"));
    Ok(())
}

/// What one runtime process runs, whatever serves its hosts.
struct Process {
    log: Log,
    recover: bool,
    /// The retention sweeper, when `retention` asks for one.
    sweeper: JoinSet<()>,
    state: StateDir,
    host: Arc<HostLink>,
    resolver: Arc<Resolver>,
    ops: Arc<Ops>,
    remote: Arc<Remote>,
    endpoint: Mutex<Option<Endpoint>>,
    address_file: Option<std::path::PathBuf>,
    /// The bounds of what a host on a pipe provides (`host.*`).
    host_limits: settings::HostSettings,
}

impl Process {
    /// Set up the store, the built-ins, the engine and, with `http`, the endpoint. `outbox`
    /// carries the runtime's requests to a host on a pipe.
    async fn start(options: RuntimeOptions, outbox: Outbox) -> Result<Self, RuntimeError> {
        let settings = options.settings;
        settings.check().map_err(RuntimeError::Setup)?;
        let log = Log::new(settings.log);
        // The tokens are read before anything is started, so that a bad one stops nothing.
        let principals = match &settings.http {
            Some(http) => Some(
                Principals::load(http, &|key| std::env::var_os(key))
                    .map_err(RuntimeError::Setup)?,
            ),
            None => None,
        };
        let store = match options.store {
            Some(store) => store,
            None => builtins::open_store(&settings).await?,
        };
        if options.kill_on_exit_job {
            supervise::contain_runtime(log);
        }
        let state = StateDir::new(settings.state_dir.as_deref())?;
        let clock = options.clock.unwrap_or_else(|| Arc::new(SystemClock));
        let launcher = options.worker_launcher;
        let worker_limits = settings.workers.limits.limits();
        if launcher.is_none() && !worker_limits.is_empty() {
            return Err(RuntimeError::Setup(
                "workers.limits: resource limits need the launcher (RuntimeOptions::worker_launcher)"
                    .to_owned(),
            ));
        }
        let builtins::Built {
            builder,
            builtin,
            workspaces,
            provider,
            servers,
            executor,
        } = builtins::engine_builder(&settings, store.clone(), &state, launcher.clone()).await?;
        let containment =
            supervise::containment(launcher.clone(), worker_limits, &executor, &workspaces).await;
        let mcp_launcher = launcher.clone().map(|program| reins_mcp::Launcher {
            program,
            args: reins_tools::launch::Launch::new(worker_limits).args(),
            terminate: Some(reins_tools::launch::terminate_program),
            end_descendants: Some(reins_tools::launch::end_descendants),
        });
        let mcp =
            McpRegistry::new(&settings.mcp, mcp_launcher, log).map_err(RuntimeError::Setup)?;
        let remote = match &settings.http {
            Some(http) => Remote::new(
                true,
                RemoteSettings {
                    lease_ms: http.lease_ms,
                    max_wait_ms: http.max_wait_ms,
                    leases_per_principal: http.limits.leases_per_principal,
                    leases_total: http.limits.leases_total,
                    queued_per_worker: http.limits.queued_per_worker,
                    children: settings.children.enabled,
                },
                store.clone(),
                log,
            ),
            None => Remote::disabled(store.clone(), log),
        };
        let host = HostLink::new(Peer::new("the host", outbox, log));
        let resolver = Arc::new(
            Resolver::new(
                host.clone(),
                store.clone(),
                builtin,
                Allowlist::new(&settings.models, &settings.workers),
                settings.workers.clone(),
                containment,
                log,
            )
            .with_policy(settings.isolation.peer_claims, settings.children.enabled)
            .with_observers(settings.observers)
            .with_mcp(mcp)
            .with_lsp(servers)
            .with_remote(remote.clone()),
        );
        let engine = builder
            .clock(clock.clone())
            .children(settings.children.engine())
            .inherited_marks(Arc::new(ops::inherited_marks))
            .extensions(resolver.clone())
            .build()
            .map_err(|error| RuntimeError::Setup(error.object().message.clone()))?;
        // Retention: the sweeper starts with the process and is stopped before its engine.
        let mut sweeper = JoinSet::new();
        if settings.retention.enabled() {
            sweeper.spawn(
                retention::Sweeper::new(
                    settings.retention,
                    store.clone(),
                    provider,
                    Some(workspaces),
                    clock.clone(),
                    log,
                )
                .run(),
            );
        }
        let ops = Arc::new(Ops::new(Arc::new(engine), store, remote.clone(), clock));
        let mut process = Self {
            log,
            recover: settings.recover,
            sweeper,
            state,
            host,
            resolver,
            ops,
            remote,
            endpoint: Mutex::new(None),
            address_file: None,
            host_limits: settings.host,
        };
        if let (Some(http), Some(principals)) = (settings.http, principals) {
            // Durable leases are restored before the endpoint serves, so that the first step of a
            // worker that kept a lease's work through the restart finds its lease (section 11.6,
            // revision 1.4), and before any run is recovered.
            process.remote.restore().await;
            let listener = match options.http_listener.as_ref().and_then(HttpListener::take) {
                Some(listener) => Ok(listener),
                None => http::bind(&http),
            };
            let address_file = http.address_file.clone();
            let endpoint = listener.and_then(|listener| {
                Endpoint::start(
                    listener,
                    http,
                    principals,
                    process.ops.clone(),
                    process.remote.clone(),
                    log,
                )
            });
            let endpoint = match endpoint {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    process.stop_engine().await;
                    return Err(RuntimeError::Setup(error));
                }
            };
            let address = endpoint.address();
            if let Some(file) = &address_file {
                if let Err(error) = write_address(file, address) {
                    endpoint.stop().await;
                    process.stop_engine().await;
                    return Err(RuntimeError::Setup(error));
                }
            }
            process.address_file = address_file;
            log.say(format_args!("serving HTTP on {address}"));
            *process
                .endpoint
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(endpoint);
        }
        log.say(format_args!(
            "serving (store {}, state {})",
            settings.store,
            process.state.path().display()
        ));
        Ok(process)
    }

    /// Stop the HTTP endpoint, if there is one: remote workers' waits end, then requests.
    async fn stop_endpoint(&self) {
        self.remote.stop();
        let endpoint = self
            .endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(endpoint) = endpoint {
            endpoint.stop().await;
        }
        if let Some(file) = &self.address_file {
            let _ = std::fs::remove_file(file);
        }
    }

    /// Shut the engine down, then stop the workers and servers that are left and remove the
    /// temporary state directory.
    async fn stop_engine(mut self) {
        self.sweeper.shutdown().await;
        // What the endpoint left of it, or all of it when the endpoint never served.
        self.remote.end(Instant::now()).await;
        self.ops.engine().shutdown().await;
        self.resolver.stop_all().await;
        drop(self.ops);
        drop(self.state);
    }
}

/// Write the bound address to `file`, whole or not at all.
fn write_address(file: &std::path::Path, address: SocketAddr) -> Result<(), String> {
    let mut partial = file.as_os_str().to_owned();
    partial.push(".partial");
    let partial = std::path::PathBuf::from(partial);
    std::fs::write(&partial, format!("{address}\n"))
        .and_then(|()| std::fs::rename(&partial, file))
        .map_err(|error| {
            format!(
                "cannot write the HTTP address to {}: {error}",
                file.display()
            )
        })
}

/// Write queued lines in order, flushing after each, until told to finish (then write what is
/// queued) or the writer fails.
async fn write<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut queue: Queue,
    broken: Arc<Notify>,
    finish: Arc<Notify>,
) {
    let mut finishing = false;
    loop {
        let outgoing = if finishing {
            match queue.try_recv() {
                Some(outgoing) => outgoing,
                None => break,
            }
        } else {
            tokio::select! {
                biased;
                outgoing = queue.recv() => match outgoing {
                    Some(outgoing) => outgoing,
                    None => break,
                },
                () = finish.notified() => {
                    finishing = true;
                    continue;
                }
            }
        };
        if writer.write_all(outgoing.line.as_bytes()).await.is_err()
            || writer.flush().await.is_err()
        {
            broken.notify_one();
            return;
        }
        if let Some(written) = outgoing.written {
            let _ = written.send(());
        }
    }
    let _ = writer.shutdown().await;
}
