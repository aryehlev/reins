//! The Reins runtime process.
//!
//! `reins-runtime` serves one host over one JSON Lines connection (contract 1, protocol section
//! 8): the binary on its standard input and output, this library over any pair of byte streams.
//! It runs an [`Engine`](reins_core::Engine) with the built-ins of this repository registered,
//! serves the controllers, tools, models and policies the host provides on the same connection
//! (section 8.12), and starts, talks to and stops the worker processes run configurations name
//! (contract 3, sections 7 and 9).
//!
//! ```no_run
//! use reins_runtime::{serve, RuntimeOptions, Settings};
//!
//! # async fn run() -> Result<(), reins_runtime::RuntimeError> {
//! let (reader, writer) = (tokio::io::stdin(), tokio::io::stdout());
//! serve(reader, writer, RuntimeOptions::new(Settings::default())).await
//! # }
//! ```
//!
//! The runtime is machine-facing. The writer carries protocol messages only; diagnostics go to
//! standard error when the settings ask for them. See the crate README for every setting, flag
//! and guarantee.

mod allow;
pub mod builtins;
mod host;
mod log;
mod mcp;
mod peer;
mod remote;
mod resolver;
pub mod settings;
mod worker;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use reins_core::store::Store;
use reins_protocol::codec::LineBuffer;
use reins_protocol::{ErrorCode, ErrorObject};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

pub use crate::settings::{Invocation, Settings, StoreSetting};
#[cfg(target_os = "linux")]
pub use crate::worker::launch_worker;
pub use crate::worker::LAUNCH_WORKER;

use crate::allow::Allowlist;
use crate::builtins::StateDir;
use crate::host::Connection;
use crate::log::Log;
use crate::mcp::McpRegistry;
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

/// What [`serve`] needs.
#[derive(Clone, Default)]
pub struct RuntimeOptions {
    /// The settings.
    pub settings: Settings,
    /// A store to use instead of the one `settings.store` names: for embedding the runtime in a
    /// process that already has one, and for serving several connections, one after the other
    /// or at once, over one store.
    pub store: Option<Arc<dyn Store>>,
    /// On Linux, the program that starts each worker so that the kernel kills it when the
    /// runtime dies ([`launch_worker`]): a program that hands its arguments after
    /// [`LAUNCH_WORKER`] to [`launch_worker`]. `None` (the default, for a runtime embedded in a
    /// program that is no such launcher) starts workers directly; they then outlive a runtime
    /// that is killed, until they see their input end. The `reins-runtime` binary sets
    /// `/proc/self/exe`, itself. Ignored on other platforms.
    pub worker_launcher: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for RuntimeOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeOptions")
            .field("settings", &self.settings)
            .field("store", &self.store.as_ref().map(|_| "Store"))
            .field("worker_launcher", &self.worker_launcher)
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
        }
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
/// Runs that were active stay in the store in the state they had; nothing in flight is recorded
/// as failed by the shutdown itself, a connection fault included.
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
    let settings = options.settings;
    settings.check().map_err(RuntimeError::Setup)?;
    let log = Log::new(settings.log);
    let store = match options.store {
        Some(store) => store,
        None => builtins::open_store(&settings.store).await?,
    };
    let state = StateDir::new(settings.state_dir.as_deref())?;
    let (builder, builtin) = builtins::engine_builder(&settings, store.clone(), &state).await?;
    let launcher = options
        .worker_launcher
        .filter(|_| cfg!(target_os = "linux"));
    let mcp = McpRegistry::new(&settings.mcp, store.clone(), launcher.clone(), log)
        .map_err(RuntimeError::Setup)?;

    let (outbox, queue) = Outbox::new();
    let broken = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let writing = tokio::spawn(write(writer, queue, broken.clone(), finish.clone()));

    let host = HostLink::new(Peer::new("the host", outbox.clone(), log));
    let resolver = Arc::new(
        Resolver::new(
            host.clone(),
            store,
            builtin,
            Allowlist::new(&settings.models, &settings.workers),
            settings.workers.clone(),
            launcher,
            log,
        )
        .with_mcp(mcp),
    );
    let engine = builder
        .extensions(resolver.clone())
        .build()
        .map_err(|error| RuntimeError::Setup(error.object().message.clone()))?;
    let engine = Arc::new(engine);
    let connection = Connection::new(
        engine.clone(),
        outbox.clone(),
        host.clone(),
        settings.recover,
        log,
    );
    log.say(format_args!(
        "serving (store {}, state {})",
        settings.store,
        state.path().display()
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
            if let Err(error) = connection.line(line) {
                fault = Some(error);
                break 'reading;
            }
        }
    }

    // Teardown: the connection's tasks, then the engine (it releases the leases and closes the
    // runs' extensions), then whatever workers are left, then the writer.
    connection.close().await;
    engine.shutdown().await;
    drop(connection);
    resolver.stop_all().await;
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
    if tokio::time::timeout(DRAIN_TIMEOUT, writing).await.is_err() {
        log.say(format_args!(
            "the host did not read the remaining output within {} s",
            DRAIN_TIMEOUT.as_secs()
        ));
    }
    drop(state);
    log.say(format_args!("stopped"));
    Ok(())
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
