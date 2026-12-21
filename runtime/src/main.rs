//! The `reins-runtime` binary: serves one host on standard input and output, or the HTTP
//! endpoint of its settings (`--http`), or both (`--http` with `--stdio`).
//!
//! With `--compact` it compacts the SQLite store file of `--store` instead, prints its size
//! before and after, and exits.
//!
//! Exit status: 0 after a clean shutdown (end of input, or for HTTP alone SIGTERM or SIGINT;
//! SIGTERM and SIGINT end a pipe as well; or `--help` and
//! `--version`; or a compaction), 1 when the runtime could not be set up (or the store not
//! compacted), 2 for bad arguments. Standard output
//! carries protocol messages only (or the text `--help` and `--version` ask for); everything
//! else goes to standard error, and only with `--log`, except the one line that explains a
//! failure to start.

use std::future::Future;
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use reins_runtime::settings::{SqliteSettings, USAGE};
use reins_runtime::{serve_http_until, serve_until, Invocation, RuntimeOptions, Settings};

fn main() -> ExitCode {
    // Started by a runtime (or its executor, or the MCP adapter) as the resident launcher of a
    // worker, a server or a command (`--launch`), or as one of its exec stages
    // (`--limit-exec`, `--sandbox-exec`): this process then never returns from here. It must
    // come first, before any thread, the async runtime or `PR_SET_DUMPABLE`.
    reins_tools::launch::dispatch();
    // Workers run as the runtime's user. Without this, any of them could read the runtime's
    // environment, credentials included, from /proc/<pid>/environ; a process that is not
    // dumpable has its /proc entries readable only with CAP_SYS_PTRACE. Workers are dumpable
    // again after exec, so this concerns the runtime alone.
    #[cfg(target_os = "linux")]
    let dumpable =
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let mut compact = None;
    let settings = match Settings::from_args(std::env::args().skip(1)) {
        Ok(Invocation::Serve(settings)) => *settings,
        Ok(Invocation::Compact { path, sqlite }) => {
            compact = Some((path, sqlite));
            Settings::default()
        }
        Ok(Invocation::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Invocation::Version) => {
            println!("reins-runtime {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("reins-runtime: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    #[cfg(target_os = "linux")]
    if let (Err(error), true) = (dumpable, settings.log) {
        eprintln!(
            "reins-runtime: cannot make the process undumpable ({error}); workers may read its environment"
        );
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("reins-runtime: cannot start the async runtime: {error}");
            return ExitCode::from(1);
        }
    };
    if let Some((path, sqlite)) = compact {
        return runtime.block_on(compact_store(&path, sqlite));
    }
    let http_only = settings.http.as_ref().is_some_and(|http| !http.stdio);
    let result = runtime.block_on(async {
        // The handlers are installed before anything else happens, so a signal that arrives
        // while the runtime is being set up is not lost.
        let shutdown = termination();
        if http_only {
            // HTTP alone: standard input is not read, and the process runs until it is
            // terminated.
            serve_http_until(options(settings), shutdown).await
        } else {
            serve_until(
                tokio::io::stdin(),
                tokio::io::stdout(),
                options(settings),
                shutdown,
            )
            .await
        }
    });
    // Reading standard input blocks a thread that only returns with the next line; do not wait
    // for it.
    runtime.shutdown_timeout(Duration::from_millis(100));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reins-runtime: {error}");
            ExitCode::from(1)
        }
    }
}

/// `--compact`: compact the SQLite store file at `path` and print its size before and after.
/// Exit status 1 when it cannot be compacted, a runtime using it included (`data.reason`
/// `in_use`).
async fn compact_store(path: &std::path::Path, sqlite: SqliteSettings) -> ExitCode {
    match reins_sqlite::SqliteStore::compact(path, sqlite.options()).await {
        Ok(report) => {
            println!(
                "compacted sqlite:{}: {} bytes before, {} bytes after",
                path.display(),
                report.bytes_before,
                report.bytes_after
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            let reason = error
                .data_member("reason")
                .and_then(|reason| reason.as_str())
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            eprintln!(
                "reins-runtime: the store sqlite:{} cannot be compacted: {}{reason}",
                path.display(),
                error.message
            );
            ExitCode::from(1)
        }
    }
}

/// The options of the binary. It is its own resident launcher (`reins_tools::launch`): it
/// starts its workers, MCP servers and tool commands through itself, so that they end with it
/// and run under the limits of the settings. On Linux it names itself `/proc/self/exe`, which
/// names this program even after its file is replaced; elsewhere (or without `/proc`) the path
/// of its executable. On Windows it also puts itself in a kill-on-close job object.
fn options(settings: Settings) -> RuntimeOptions {
    let options = RuntimeOptions::new(settings).with_kill_on_exit_job(true);
    let proc_self = std::path::Path::new("/proc/self/exe");
    let launcher = if cfg!(target_os = "linux") && proc_self.exists() {
        Some(proc_self.to_path_buf())
    } else {
        std::env::current_exe().ok()
    };
    match launcher {
        Some(launcher) => options.with_worker_launcher(launcher),
        None => {
            if options.settings.log {
                eprintln!(
                    "reins-runtime: the path of this program is unknown; workers are started \
                     directly and are not killed when the runtime dies"
                );
            }
            options
        }
    }
}

/// Install the handlers of SIGTERM and SIGINT (on Windows: Ctrl-C, Ctrl-Break, closing the
/// console, logoff and shutdown) and return what completes when one of them arrives.
fn termination() -> Pin<Box<dyn Future<Output = ()> + Send>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(mut term), Ok(mut interrupt)) => Box::pin(async move {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = interrupt.recv() => {}
                }
            }),
            _ => Box::pin(std::future::pending()),
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_logoff, ctrl_shutdown};
        // Each handler waits for its event, or forever when it could not be installed. Windows
        // allows about 5 s after a close event: the shutdown is the usual one, and the
        // runtime's kill-on-close job ends whatever is left.
        macro_rules! event {
            ($handler:expr) => {
                async move {
                    match $handler {
                        Ok(mut handler) => {
                            handler.recv().await;
                        }
                        Err(_) => std::future::pending::<()>().await,
                    }
                }
            };
        }
        let (breaks, closes, shutdowns, logoffs) =
            (ctrl_break(), ctrl_close(), ctrl_shutdown(), ctrl_logoff());
        Box::pin(async move {
            tokio::select! {
                () = async {
                    if tokio::signal::ctrl_c().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                } => {}
                () = event!(breaks) => {}
                () = event!(closes) => {}
                () = event!(shutdowns) => {}
                () = event!(logoffs) => {}
            }
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        Box::pin(async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }
}
