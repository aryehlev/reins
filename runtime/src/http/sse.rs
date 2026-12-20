//! The event stream of `subscribe` over HTTP (protocol section 11.5).
//!
//! Each stream is a task that follows the engine's subscription and puts the messages into a
//! bounded queue the response body takes them from. When the queue is full, an ephemeral event
//! or a heartbeat is dropped, and a durable event waits up to `http.limits.stream_stall_ms`; a
//! reader that is still that slow is disconnected and reconnects with `Last-Event-ID`, which
//! loses nothing, because durable events are read from the log.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Response, StatusCode};
use reins_core::engine::{Notification, Subscription};
use reins_protocol::events::AnyEvent;
use reins_protocol::ident::RunId;
use serde_json::Value;
use tokio::sync::mpsc;

use super::auth::Principal;
use super::handle::{error_response, retry_after};
use super::{Body, Held, Shared};

/// The reconnection delay a stream sets first (`retry:`), in milliseconds.
const RETRY_MS: u64 = 1000;

/// The `Retry-After` and `retry:` of a principal that has as many streams as it may.
const BUSY_RETRY_SECONDS: u64 = 5;

fn stream_response(body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
}

/// `subscribe` from `after`.
pub(super) async fn subscribe(
    shared: &Arc<Shared>,
    principal: &Principal,
    run: RunId,
    after: u64,
) -> Response<Body> {
    let Some(held) = shared.hold(&principal.name, true) else {
        let body = format!("retry: {}\n\n", BUSY_RETRY_SECONDS * 1000);
        let mut response = stream_response(Body::Full(Some(Bytes::from(body))));
        retry_after(&mut response, BUSY_RETRY_SECONDS);
        return response;
    };
    // A run the principal may not name does not exist for it (section 11.2).
    let origin = crate::ops::Origin::Http(principal.caller.clone());
    if let Err(error) = shared.ops.check_owner(&run, &origin).await {
        return error_response(error);
    }
    let subscription = match shared.ops.engine().subscribe(&run, after).await {
        Ok(subscription) => subscription,
        Err(error) => return error_response(error.into_object()),
    };
    let (sender, receiver) = mpsc::channel(shared.settings.limits.stream_queue);
    let _ = sender.try_send(Bytes::from(format!("retry: {RETRY_MS}\n\n")));
    tokio::spawn(follow(shared.clone(), subscription, sender, held));
    stream_response(Body::Stream(receiver))
}

/// One SSE message, and whether its event is durable.
fn message(event: &AnyEvent) -> Option<(Bytes, bool)> {
    let value = serde_json::to_value(event).ok()?;
    let ephemeral = value.get("ephemeral") == Some(&Value::Bool(true));
    let data = serde_json::to_string(&value).ok()?;
    let event_type: String = event
        .event_type()
        .chars()
        .map(|character| {
            if character == '\n' || character == '\r' {
                ' '
            } else {
                character
            }
        })
        .collect();
    let mut text = String::with_capacity(data.len() + event_type.len() + 32);
    if !ephemeral {
        text.push_str(&format!("id: {}\n", event.seq()));
    }
    text.push_str(&format!("event: {event_type}\ndata: {data}\n\n"));
    Some((Bytes::from(text), !ephemeral))
}

/// Write the messages of `subscription` until the run's last event, the client leaves, the
/// reader is too slow, or the endpoint shuts down. Dropping `sender` ends the response.
async fn follow(
    shared: Arc<Shared>,
    mut subscription: Subscription,
    sender: mpsc::Sender<Bytes>,
    _held: Held,
) {
    let heartbeat = Duration::from_millis(shared.settings.heartbeat_ms);
    let stall = Duration::from_millis(shared.settings.limits.stream_stall_ms);
    loop {
        let next = tokio::select! {
            next = subscription.next() => next,
            () = tokio::time::sleep(heartbeat) => {
                // A heartbeat is dropped when the queue is full: the reader is behind anyway.
                let _ = sender.try_send(Bytes::from_static(b": keep-alive\n\n"));
                continue;
            }
            () = sender.closed() => return,
            () = shared.stopped() => return,
        };
        let event = match next {
            Some(Notification::Event(event)) => event,
            Some(Notification::End) | None => return,
        };
        let Some((message, durable)) = message(&event) else {
            continue;
        };
        if durable {
            let sent = tokio::select! {
                sent = tokio::time::timeout(stall, sender.send(message)) => sent,
                () = shared.stopped() => return,
            };
            match sent {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                Err(_) => {
                    shared.log.say(format_args!(
                        "an event stream of {} was closed: its reader did not keep up",
                        event.run()
                    ));
                    return;
                }
            }
        } else {
            // An ephemeral event is merged away when the reader is behind (section 8.13).
            let _ = sender.try_send(message);
        }
    }
}
