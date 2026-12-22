//! The HTTP binding of the host API and of remote workers (protocol section 11).
//!
//! One endpoint per runtime process, served by hyper's HTTP/1.1 server on a loopback address.
//! Every request is examined in the order of section 11.3 by [`handle`]: limits of the HTTP
//! layer, the bearer token, the version, the route, the permission, the body, the parameters,
//! and only then the operation, which is the same code as on a pipe ([`Ops`](crate::ops::Ops)) or
//! a step of the remote-worker registry ([`Remote`](crate::lease::Remote)).
//!
//! Bounds (section 11.7): connections, requests in flight, waiting requests and event streams
//! per principal, the time to send a request's head (which is also how long an idle
//! connection stays open) and its body, the size of a body, a request target and a header
//! section, and the queue of each event stream. The numbers are in docs/reference/runtime.md
//! ("HTTP limits", "Order of checks").
//!
//! Shutting down stops accepting connections, answers every waiting request at once, closes
//! every event stream, lets the requests in flight finish for a moment, those whose clients left
//! included, and ends what is left. Nothing of a run is recorded by it: runs stay in the store as
//! they were, and a client repeats what it did not see answered (section 10.3).

mod auth;
mod handle;
mod sse;

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::Body as _;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::lease::Remote;
use crate::log::Log;
use crate::ops::Ops;
use crate::settings::HttpSettings;
use crate::tasks::{self, Tasks};

pub(crate) use auth::Principals;

/// How long the requests in flight have to finish when the endpoint shuts down.
const DRAIN: Duration = Duration::from_secs(5);

/// How long a connection that ends after a request refused before the end of its body goes on
/// reading that body, which it drops, before it closes.
const LINGER: Duration = Duration::from_secs(2);

/// The most bytes hyper buffers for one request head. A head beyond it is refused by hyper
/// with 431.
const MAX_HEAD_BUFFER: usize = 64 * 1024;

/// The body of a response: nothing, one chunk, or the messages of an event stream.
pub(crate) enum Body {
    Empty,
    Full(Option<Bytes>),
    Stream(mpsc::Receiver<Bytes>),
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            Body::Empty => Poll::Ready(None),
            Body::Full(chunk) => {
                Poll::Ready(chunk.take().map(|chunk| Ok(http_body::Frame::data(chunk))))
            }
            Body::Stream(receiver) => receiver
                .poll_recv(context)
                .map(|chunk| chunk.map(|chunk| Ok(http_body::Frame::data(chunk)))),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Body::Empty => true,
            Body::Full(chunk) => chunk.is_none(),
            Body::Stream(_) => false,
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match self {
            Body::Empty => http_body::SizeHint::with_exact(0),
            Body::Full(Some(chunk)) => http_body::SizeHint::with_exact(chunk.len() as u64),
            Body::Full(None) => http_body::SizeHint::with_exact(0),
            Body::Stream(_) => http_body::SizeHint::default(),
        }
    }
}

/// The body of a request, which says whether part of it is still unread.
pub(crate) struct Received {
    body: hyper::body::Incoming,
    unread: Arc<AtomicBool>,
}

impl Received {
    fn new(body: hyper::body::Incoming, unread: Arc<AtomicBool>) -> Self {
        unread.store(!body.is_end_stream(), Ordering::Relaxed);
        Self { body, unread }
    }
}

impl hyper::body::Body for Received {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, hyper::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.body).poll_frame(context);
        if matches!(polled, Poll::Ready(None)) || this.body.is_end_stream() {
            this.unread.store(false, Ordering::Relaxed);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// Counts of what principals hold, for the per-principal limits.
#[derive(Default)]
struct Counts {
    waits: HashMap<String, usize>,
    streams: HashMap<String, usize>,
}

/// What every request of the endpoint shares.
pub(crate) struct Shared {
    ops: Arc<Ops>,
    remote: Arc<Remote>,
    principals: Principals,
    settings: HttpSettings,
    log: Log,
    inflight: Arc<Semaphore>,
    counts: Mutex<Counts>,
    /// The host operations at work, which outlive their connections.
    tasks: Tasks,
    shutdown: watch::Receiver<bool>,
}

/// What a principal holds of a per-principal limit, given back when dropped.
pub(crate) struct Held {
    shared: Arc<Shared>,
    principal: String,
    stream: bool,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut counts = self.shared.counts();
        let map = if self.stream {
            &mut counts.streams
        } else {
            &mut counts.waits
        };
        if let Some(count) = map.get_mut(&self.principal) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.principal);
            }
        }
    }
}

impl Shared {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take a place among the waiting requests (`stream` false) or event streams of
    /// `principal`, if it has one left.
    fn hold(self: &Arc<Self>, principal: &str, stream: bool) -> Option<Held> {
        let limit = if stream {
            self.settings.limits.streams_per_principal
        } else {
            self.settings.limits.waits_per_principal
        };
        let mut counts = self.counts();
        let map = if stream {
            &mut counts.streams
        } else {
            &mut counts.waits
        };
        let count = map.entry(principal.to_owned()).or_default();
        if *count >= limit {
            return None;
        }
        *count += 1;
        drop(counts);
        Some(Held {
            shared: self.clone(),
            principal: principal.to_owned(),
            stream,
        })
    }

    /// Whether the endpoint is shutting down.
    fn stopping(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// Completes when the endpoint shuts down.
    async fn stopped(&self) {
        let mut shutdown = self.shutdown.clone();
        let _ = shutdown.wait_for(|stopping| *stopping).await;
    }
}

/// A running endpoint.
pub(crate) struct Endpoint {
    address: SocketAddr,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Endpoint {
    /// Serve the endpoint on `listener`.
    pub(crate) fn start(
        listener: std::net::TcpListener,
        settings: HttpSettings,
        principals: Principals,
        ops: Arc<Ops>,
        remote: Arc<Remote>,
        log: Log,
    ) -> Result<Self, String> {
        let address = listener
            .local_addr()
            .map_err(|error| format!("the HTTP listener has no address: {error}"))?;
        // The endpoint is plain HTTP with bearer tokens: on loopback only (section 12, rule 10),
        // whether the settings name the address or an embedder hands over a listener.
        if !address.ip().is_loopback() {
            return Err(format!(
                "the HTTP listener is bound to {address}, which is not a loopback address; the endpoint has no TLS and serves loopback only"
            ));
        }
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("the HTTP listener cannot be used: {error}"))?;
        let listener = TcpListener::from_std(listener)
            .map_err(|error| format!("the HTTP listener cannot be used: {error}"))?;
        let (stop, shutdown) = watch::channel(false);
        let shared = Arc::new(Shared {
            inflight: Arc::new(Semaphore::new(settings.limits.requests_in_flight)),
            ops,
            remote,
            principals,
            settings,
            log,
            counts: Mutex::new(Counts::default()),
            tasks: Tasks::default(),
            shutdown,
        });
        let task = tokio::spawn(accept(listener, shared));
        Ok(Self {
            address,
            stop,
            task,
        })
    }

    /// The address the endpoint listens on.
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    /// Stop: no new connections, every wait answered, every stream closed, the requests in
    /// flight given [`DRAIN`] to finish.
    pub(crate) async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
    }
}

/// Bind the listener of `settings`: a loopback address only (checked by the settings).
pub(crate) fn bind(settings: &HttpSettings) -> Result<std::net::TcpListener, String> {
    if !settings.listen.ip().is_loopback() {
        return Err(format!(
            "http.listen: {} is not a loopback address",
            settings.listen
        ));
    }
    std::net::TcpListener::bind(settings.listen)
        .map_err(|error| format!("cannot listen on {}: {error}", settings.listen))
}

async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    let connections = Arc::new(Semaphore::new(shared.settings.limits.connections));
    let mut tasks = JoinSet::new();
    let mut shutdown = shared.shutdown.clone();
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = shutdown.wait_for(|stopping| *stopping) => break,
        };
        while tasks.try_join_next().is_some() {}
        let (stream, _) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                shared
                    .log
                    .say(format_args!("accepting an HTTP connection failed: {error}"));
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            // Over the limit of connections: closed at once, a transport failure for the client.
            drop(stream);
            continue;
        };
        let _ = stream.set_nodelay(true);
        let shared = shared.clone();
        tasks.spawn(async move {
            serve(stream, shared).await;
            drop(permit);
        });
    }
    drop(listener);
    // Every connection is told to finish its current request and close; what is still open
    // after the drain time is closed. The operations whose clients left get what is left of the
    // same time: the engine's shutdown waits for one that holds its run.
    let deadline = Instant::now() + DRAIN;
    tasks::end(&mut tasks, deadline).await;
    shared.tasks.end(deadline).await;
    shared.remote.end(deadline).await;
}

/// A connection whose writes wait at most `stall` for the client to take bytes. hyper bounds
/// the time to read a request head and the runtime the time to read a body, but nothing bounds
/// a write: a client that pipelines requests and reads none of the answers, or stops reading an
/// event stream, would otherwise keep its connection (and its place among the connections)
/// forever, without even a token.
struct Guarded {
    stream: tokio::net::TcpStream,
    stall: Duration,
    /// Set while a write waits; reset by every write that makes progress.
    waiting: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Whether part of the last request's body is unread: it was refused before its end.
    unread: Arc<AtomicBool>,
    /// Set once the write side is shut down after such a refusal, for [`LINGER`].
    lingering: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Guarded {
    fn new(stream: tokio::net::TcpStream, stall: Duration, unread: Arc<AtomicBool>) -> Self {
        Self {
            stream,
            stall,
            waiting: None,
            unread,
            lingering: None,
        }
    }

    /// The outcome of a write that made progress, or the end of the connection once its
    /// writes have waited `stall`.
    fn guard<T>(
        &mut self,
        context: &mut Context<'_>,
        polled: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if polled.is_ready() {
            self.waiting = None;
            return polled;
        }
        let stall = self.stall;
        let waiting = self
            .waiting
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(stall)));
        match waiting.as_mut().poll(context) {
            Poll::Ready(()) => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the client took nothing of the answer in time",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl tokio::io::AsyncRead for Guarded {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(context, buffer)
    }
}

impl tokio::io::AsyncWrite for Guarded {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.stream).poll_write(context, buffer);
        this.guard(context, polled)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.stream).poll_write_vectored(context, buffers);
        this.guard(context, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.stream).poll_flush(context);
        this.guard(context, polled)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.lingering.is_none() {
            let polled = Pin::new(&mut this.stream).poll_shutdown(context);
            match this.guard(context, polled) {
                Poll::Ready(Ok(())) if this.unread.load(Ordering::Relaxed) => {}
                polled => return polled,
            }
        }
        // Closing a socket with unread bytes resets the connection, and a client that is still
        // sending the refused body may then lose the answer (Windows drops what it has not read
        // yet). So what still comes is read and dropped until the client closes.
        let lingering = this
            .lingering
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(LINGER)));
        let mut dropped = [0; 8 * 1024];
        while lingering.as_mut().poll(context).is_pending() {
            let mut buffer = tokio::io::ReadBuf::new(&mut dropped);
            match tokio::io::AsyncRead::poll_read(Pin::new(&mut this.stream), context, &mut buffer)
            {
                Poll::Ready(Ok(())) if !buffer.filled().is_empty() => {}
                Poll::Ready(_) => break,
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(()))
    }
}

async fn serve(stream: tokio::net::TcpStream, shared: Arc<Shared>) {
    let limits = &shared.settings.limits;
    let unread = Arc::new(AtomicBool::new(false));
    let stall = Duration::from_millis(limits.write_stall_ms);
    let stream = Guarded::new(stream, stall, unread.clone());
    let service_shared = shared.clone();
    let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
        let request = request.map(|body| Received::new(body, unread.clone()));
        handle::handle(service_shared.clone(), request)
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_millis(limits.header_read_ms))
        .max_buf_size(MAX_HEAD_BUFFER)
        .max_headers(256)
        .keep_alive(true);
    let connection = builder.serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = connection.as_mut() => {}
        () = shared.stopped() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}
