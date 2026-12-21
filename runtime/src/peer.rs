//! The runtime's side of the requests it sends on one connection: `decide` and `invoke` to a
//! host that serves extensions (section 8.12) or to a worker (section 7).
//!
//! A [`Peer`] keeps the requests in flight, routes replies and stream items to them, and
//! classifies what arrives for a request that is no longer in flight (section 10.7): a reply or
//! delta for a request closed by deadline or cancellation is *late* and discarded; a second
//! reply, or a reply whose `id` was never issued, is *mismatched*: it is discarded and every
//! `decide` request in flight on the connection is rejected with `mismatched_reply`
//! (section 6.5). The identifiers of closed and answered requests are remembered for as long as
//! the connection lives.
//!
//! A request is closed when the [`Call`] that waits for it is dropped before the reply arrived
//! (the engine drops calls at their deadline and when the run is cancelled): the peer then sends
//! the receiver a `cancel` notification (section 7.5).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use reins_core::artifacts::Artifacts;
use reins_core::call::DeltaSink;
use reins_protocol::adapter::{CancelNotification, WorkerArtifactParams};
use reins_protocol::codec::{self, Frame, MessageClass};
use reins_protocol::common::ArtifactPut;
use reins_protocol::ident::MessageId;
use reins_protocol::schema::{self, Definition};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Notify};

use crate::log::Log;

/// One line to write, and who wants to know that it was written.
#[derive(Debug)]
pub(crate) struct Outgoing {
    /// The line, with its line feed.
    pub line: String,
    /// Completed once the line was written and flushed.
    pub written: Option<oneshot::Sender<()>>,
}

/// How many bytes wait in a queue, and a signal for when that number falls.
#[derive(Debug, Default)]
struct Backlog {
    bytes: AtomicUsize,
    drained: Notify,
}

/// The sending half of a connection: lines are written in the order they are queued.
///
/// The queue itself is unbounded, so that queueing never blocks (the engine queues requests from
/// synchronous code); its size in bytes is counted instead ([`Outbox::backlog`]), so that whoever
/// produces the lines can stop when the other side does not read (see `serve_until`).
#[derive(Clone, Debug)]
pub(crate) struct Outbox {
    sender: mpsc::UnboundedSender<Outgoing>,
    backlog: Arc<Backlog>,
}

/// The receiving half of a connection's queue: the writer takes the lines from it.
#[derive(Debug)]
pub(crate) struct Queue {
    receiver: mpsc::UnboundedReceiver<Outgoing>,
    backlog: Arc<Backlog>,
}

impl Queue {
    fn taken(&self, outgoing: &Outgoing) {
        self.backlog
            .bytes
            .fetch_sub(outgoing.line.len(), Ordering::SeqCst);
        self.backlog.drained.notify_one();
    }

    /// The next line to write; `None` when every outbox is gone.
    pub(crate) async fn recv(&mut self) -> Option<Outgoing> {
        let outgoing = self.receiver.recv().await?;
        self.taken(&outgoing);
        Some(outgoing)
    }

    /// The next line to write if one is queued.
    pub(crate) fn try_recv(&mut self) -> Option<Outgoing> {
        let outgoing = self.receiver.try_recv().ok()?;
        self.taken(&outgoing);
        Some(outgoing)
    }
}

impl Outbox {
    /// An outbox and the queue its writer drains.
    pub(crate) fn new() -> (Self, Queue) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let backlog = Arc::new(Backlog::default());
        (
            Self {
                sender,
                backlog: backlog.clone(),
            },
            Queue { receiver, backlog },
        )
    }

    fn send(&self, outgoing: Outgoing) -> bool {
        let length = outgoing.line.len();
        self.backlog.bytes.fetch_add(length, Ordering::SeqCst);
        if self.sender.send(outgoing).is_ok() {
            return true;
        }
        self.backlog.bytes.fetch_sub(length, Ordering::SeqCst);
        false
    }

    /// How many bytes are queued and not yet taken by the writer.
    pub(crate) fn backlog(&self) -> usize {
        self.backlog.bytes.load(Ordering::SeqCst)
    }

    /// Wait until the writer took a line from the queue (or did so since the last wait).
    pub(crate) async fn drained(&self) {
        self.backlog.drained.notified().await;
    }

    /// Queue a line. False when the connection's writer is gone.
    pub(crate) fn line(&self, line: String) -> bool {
        self.send(Outgoing {
            line,
            written: None,
        })
    }

    /// Queue a line and get told when it was written; `None` when the writer is gone.
    pub(crate) fn line_acknowledged(&self, line: String) -> Option<oneshot::Receiver<()>> {
        let (sender, receiver) = oneshot::channel();
        self.send(Outgoing {
            line,
            written: Some(sender),
        })
        .then_some(receiver)
    }

    /// Encode and queue a message. False when it cannot be encoded or the writer is gone.
    pub(crate) fn message<T: serde::Serialize + ?Sized>(&self, message: &T) -> bool {
        match codec::encode(message) {
            Ok(line) => self.line(line),
            Err(_) => false,
        }
    }
}

/// How a request ended, as the peer saw it.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// The reply message (success or error reply), not yet validated against the schema of
    /// the reply the request expects: the caller does that (section 2.7 step 7).
    Reply(Value),
    /// The request was rejected before a usable reply arrived (`invalid_message`,
    /// `mismatched_reply`, `unsupported_version`, ...).
    Failed(ErrorObject),
    /// The connection ended while the request was in flight. A request without effects may be
    /// sent again on a new connection.
    Gone(ErrorObject),
}

struct Slot {
    decide: bool,
    reply: oneshot::Sender<Outcome>,
    deltas: Option<DeltaSink>,
    /// What the receiver may read and create while the request is in flight (section 7.10).
    artifacts: Option<Artifacts>,
}

#[derive(Default)]
struct State {
    inflight: HashMap<String, Slot>,
    answered: HashSet<String>,
    closed: HashSet<String>,
    gone: Option<ErrorObject>,
}

/// The requests the runtime has in flight on one connection.
pub(crate) struct Peer {
    label: String,
    outbox: Outbox,
    log: Log,
    state: Mutex<State>,
    /// Whether the other side negotiated the capability `artifacts` (worker capability, section
    /// 3.3, or host capability, section 3.2; revision 1.4).
    artifacts: AtomicBool,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Peer")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// A request in flight. Dropping it before [`Call::outcome`] returned closes the request and
/// sends a `cancel` notification.
pub(crate) struct Call {
    peer: Arc<Peer>,
    id: String,
    receiver: oneshot::Receiver<Outcome>,
    done: bool,
}

impl Call {
    /// Wait for the reply.
    pub(crate) async fn outcome(mut self) -> Outcome {
        let outcome = match (&mut self.receiver).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::Gone(gone_error(&self.peer.label)),
        };
        self.done = true;
        outcome
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.done {
            self.peer.close(&self.id);
        }
    }
}

fn gone_error(label: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::Internal,
        format!("the connection to {label} ended while the request was in flight"),
    )
}

impl Peer {
    /// A peer that writes through `outbox`. `label` names the other side in diagnostics.
    pub(crate) fn new(label: impl Into<String>, outbox: Outbox, log: Log) -> Arc<Self> {
        Arc::new(Self {
            label: label.into(),
            outbox,
            log,
            state: Mutex::new(State::default()),
            artifacts: AtomicBool::new(false),
        })
    }

    /// Who is on the other side.
    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether the connection ended.
    pub(crate) fn is_gone(&self) -> bool {
        self.lock().gone.is_some()
    }

    /// `base`, or `base~<n>` when `base` is in flight or was used on this connection before:
    /// identifiers of the runtime's requests stay unique for the life of the connection, so
    /// late and mismatched replies stay distinguishable.
    pub(crate) fn unique_id(&self, base: &str) -> String {
        let state = self.lock();
        let used = |id: &str| {
            state.inflight.contains_key(id)
                || state.answered.contains(id)
                || state.closed.contains(id)
        };
        if !used(base) && base.len() <= reins_protocol::ident::MAX_ID_LENGTH {
            return base.to_owned();
        }
        let stem: String = base.chars().take(180).collect();
        (1u64..)
            .map(|n| format!("{stem}~{n}"))
            .find(|candidate| !used(candidate))
            .expect("an unused identifier exists")
    }

    /// Send a request. `message` is the complete request with `id` equal to `id`. A `decide`
    /// request takes part in the mismatched-reply rule; `deltas` receives the stream items of an
    /// `invoke`.
    pub(crate) fn request(
        self: &Arc<Self>,
        id: &str,
        decide: bool,
        message: &Value,
        deltas: Option<DeltaSink>,
        artifacts: Option<Artifacts>,
    ) -> Result<Call, Outcome> {
        let line = codec::encode(message).map_err(|error| {
            Outcome::Failed(ErrorObject::new(
                ErrorCode::Internal,
                format!("the request cannot be written: {error}"),
            ))
        })?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.lock();
            if let Some(gone) = &state.gone {
                return Err(Outcome::Gone(gone.clone()));
            }
            if state.inflight.contains_key(id) {
                return Err(Outcome::Failed(ErrorObject::new(
                    ErrorCode::Internal,
                    format!(
                        "a request with the id {id:?} is already in flight to {}",
                        self.label
                    ),
                )));
            }
            // A decide request sent again (after a recovery in this process) reuses its id.
            state.answered.remove(id);
            state.closed.remove(id);
            state.inflight.insert(
                id.to_owned(),
                Slot {
                    decide,
                    reply: sender,
                    deltas,
                    artifacts,
                },
            );
        }
        if !self.outbox.line(line) {
            let gone = gone_error(&self.label);
            self.lock().inflight.remove(id);
            return Err(Outcome::Gone(gone));
        }
        Ok(Call {
            peer: self.clone(),
            id: id.to_owned(),
            receiver,
            done: false,
        })
    }

    /// The artifacts handle of the request `id` while it is in flight on this connection: the
    /// receiver's `artifact` and `put_artifact` requests naming it use it (section 7.10,
    /// revision 1.4). `None` once it was answered or closed, and for a request that allows
    /// neither (a model call, a policy query, a context builder or an observer).
    pub(crate) fn artifacts(&self, id: &str) -> Option<Artifacts> {
        self.lock()
            .inflight
            .get(id)
            .and_then(|slot| slot.artifacts.clone())
    }

    /// The other side negotiated the capability `artifacts`: its `artifact` and `put_artifact`
    /// requests are answered from now on.
    pub(crate) fn allow_artifacts(&self) {
        self.artifacts.store(true, Ordering::SeqCst);
    }

    /// Whether the other side negotiated the capability `artifacts`.
    pub(crate) fn artifacts_allowed(&self) -> bool {
        self.artifacts.load(Ordering::SeqCst)
    }

    /// The handle a request of the other side naming the request `invoke` uses (section 7.10):
    /// `unsupported_capability` without the capability `artifacts`, `conflict` with
    /// `data.reason` `not_in_flight` and `data.invoke` when `invoke` is not in flight or
    /// allows neither reads nor puts.
    pub(crate) fn artifact_handle(
        &self,
        invoke: &MessageId,
        what: &str,
    ) -> Result<Artifacts, ErrorObject> {
        if !self.artifacts_allowed() {
            return Err(ErrorObject::unsupported_capability("artifacts", what));
        }
        self.artifacts(invoke.as_str())
            .ok_or_else(|| not_in_flight(invoke))
    }

    /// The request `id` was closed on the runtime's side (deadline, cancellation): forget it,
    /// remember its id, and tell the receiver to stop.
    fn close(&self, id: &str) {
        let notify = {
            let mut state = self.lock();
            match state.inflight.remove(id) {
                Some(slot) => {
                    if let Some(deltas) = &slot.deltas {
                        deltas.close();
                    }
                    state.closed.insert(id.to_owned());
                    state.gone.is_none()
                }
                None => false,
            }
        };
        if notify {
            if let Ok(id) = MessageId::new(id) {
                self.outbox.message(&CancelNotification::new(id));
            }
        }
    }

    /// A reply or stream item arrived (steps 1 to 4 of section 2.7 passed).
    pub(crate) fn deliver(&self, frame: Frame) {
        let Some(id) = frame.id().map(|id| id.as_str().to_owned()) else {
            return;
        };
        let stream_item = frame.class() == MessageClass::StreamItem;
        let mut state = self.lock();
        if let Some(slot) = state.inflight.get(&id) {
            if stream_item {
                if slot.decide {
                    drop(state);
                    self.fail(
                        &id,
                        ErrorObject::invalid_message(
                            "a decide request has no stream items; only invoke streams deltas",
                            Some("/delta"),
                        ),
                    );
                    return;
                }
                if let Some(defect) = frame.defect() {
                    drop(state);
                    self.fail(&id, defect.clone());
                    return;
                }
                if let Err(issues) = Definition::INVOKE_DELTA.validate(frame.message()) {
                    drop(state);
                    self.fail(&id, schema::invalid_message(&issues));
                    return;
                }
                if let Some(deltas) = &slot.deltas {
                    deltas.send(frame.message()["delta"].clone());
                }
                return;
            }
            if let Some(defect) = frame.defect() {
                // A string of the reply holds an unpaired surrogate escape (section 2.6): the
                // request fails with `invalid_message`, the connection stays open.
                drop(state);
                self.fail(&id, defect.clone());
                return;
            }
            let slot = state.inflight.remove(&id).expect("the slot was just found");
            state.answered.insert(id);
            drop(state);
            if let Some(deltas) = &slot.deltas {
                deltas.close();
            }
            let _ = slot.reply.send(Outcome::Reply(frame.into_message()));
            return;
        }
        if state.closed.contains(&id) || (stream_item && state.answered.contains(&id)) {
            drop(state);
            self.log.say(format_args!(
                "discarded a late {} from {} for the closed request {id:?}",
                if stream_item { "stream item" } else { "reply" },
                self.label
            ));
            return;
        }
        // A second reply, or an id that was never issued: mismatched (section 10.7).
        let decides: Vec<String> = state
            .inflight
            .iter()
            .filter(|(_, slot)| slot.decide)
            .map(|(id, _)| id.clone())
            .collect();
        let mut rejected = Vec::new();
        for decide in decides {
            if let Some(slot) = state.inflight.remove(&decide) {
                state.closed.insert(decide.clone());
                rejected.push((decide, slot));
            }
        }
        drop(state);
        self.log.say(format_args!(
            "mismatched_reply: {} sent a {} for {id:?}, which is not in flight; rejecting {} decide request(s)",
            self.label,
            if stream_item { "stream item" } else { "reply" },
            rejected.len()
        ));
        for (decide, slot) in rejected {
            let error = ErrorObject::new(
                ErrorCode::MismatchedReply,
                format!(
                    "{} answered a request that is not in flight ({id:?}); the decide requests in flight on that connection are rejected",
                    self.label
                ),
            )
            .with_data("id", id.clone());
            let _ = slot.reply.send(Outcome::Failed(error));
            if let Ok(decide) = MessageId::new(decide) {
                self.outbox.message(&CancelNotification::new(decide));
            }
        }
    }

    /// The request `id` failed: a reply or stream item for it was rejected (section 2.7,
    /// disposition "fail the request"). Its receiver is told to stop.
    pub(crate) fn fail(&self, id: &str, error: ErrorObject) {
        let slot = {
            let mut state = self.lock();
            let slot = state.inflight.remove(id);
            if slot.is_some() {
                state.closed.insert(id.to_owned());
            }
            slot
        };
        match slot {
            Some(slot) => {
                if let Some(deltas) = &slot.deltas {
                    deltas.close();
                }
                let _ = slot.reply.send(Outcome::Failed(error));
                if let Ok(id) = MessageId::new(id) {
                    self.outbox.message(&CancelNotification::new(id));
                }
            }
            None => self.log.say(format_args!(
                "discarded a rejected message from {} for {id:?}, which is not in flight: {}",
                self.label, error.message
            )),
        }
    }

    /// A line that is not well-formed arrived: every request in flight fails with
    /// `invalid_message` and the connection is over.
    pub(crate) fn fault(&self, error: ErrorObject) {
        let slots = {
            let mut state = self.lock();
            if state.gone.is_none() {
                state.gone = Some(gone_error(&self.label));
            }
            state.inflight.drain().collect::<Vec<_>>()
        };
        for (_, slot) in slots {
            let _ = slot.reply.send(Outcome::Failed(error.clone()));
        }
    }

    /// The connection ended: every request in flight ends with [`Outcome::Gone`].
    pub(crate) fn end(&self, error: ErrorObject) {
        let slots = {
            let mut state = self.lock();
            if state.gone.is_none() {
                state.gone = Some(error.clone());
            }
            state.inflight.drain().collect::<Vec<_>>()
        };
        for (_, slot) in slots {
            let _ = slot.reply.send(Outcome::Gone(error.clone()));
        }
    }
}

/// The error an error reply carries, or `invalid_message` when it is not a valid error reply.
pub(crate) fn error_of(reply: &Value) -> ErrorObject {
    if let Err(issues) = Definition::ERROR_REPLY.validate(reply) {
        return schema::invalid_message(&issues);
    }
    serde_json::from_value::<ErrorObject>(reply["error"].clone())
        .unwrap_or_else(|error| ErrorObject::invalid_message(error.to_string(), Some("/error")))
}

/// The payload of a reply: an error reply becomes the error it carries (after validating it as
/// an error reply), anything else is validated against `definition`.
pub(crate) fn payload(reply: Value, definition: Definition) -> Result<Value, ErrorObject> {
    if reply.get("error").is_some() {
        return Err(error_of(&reply));
    }
    definition
        .validate(&reply)
        .map_err(|issues| schema::invalid_message(&issues))?;
    Ok(reply)
}

/// `conflict` with `data.reason` `not_in_flight`: the request `invoke` is not in flight on the
/// connection, or does not allow what was asked (section 7.10).
fn not_in_flight(invoke: &MessageId) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::Conflict,
        format!("the request {invoke} is not in flight on this connection, or does not allow this"),
    )
    .with_data("reason", "not_in_flight")
    .with_data("invoke", invoke.as_str())
}

/// An error of the handle, with `data.invoke` the id the other side named rather than the
/// engine's name of the call.
fn named(error: ErrorObject, invoke: &MessageId) -> ErrorObject {
    let reason = error
        .data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(Value::as_str);
    if error.code == ErrorCode::Conflict && reason == Some("not_in_flight") {
        not_in_flight(invoke)
    } else {
        error
    }
}

/// Answer an `artifact` request (section 7.10): the range of the artifact, read through the
/// handle of the request `params.invoke`.
pub(crate) async fn read_artifact(
    handle: &Artifacts,
    params: &WorkerArtifactParams,
) -> Result<Value, ErrorObject> {
    let result = handle
        .read(
            params.run.as_ref(),
            &params.reference,
            params.offset.unwrap_or(0),
            params.limit,
        )
        .await
        .map_err(|error| named(error, &params.invoke))?;
    serde_json::to_value(result)
        .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
}

/// Answer a `put_artifact` request (sections 7.10 and 8.16): store `put` through the handle of
/// the request `invoke`, durably, and answer its descriptor.
pub(crate) async fn put_artifact(
    handle: &Artifacts,
    invoke: &MessageId,
    put: &ArtifactPut,
) -> Result<Value, ErrorObject> {
    let reference = handle
        .put_wire(put)
        .await
        .map_err(|error| named(error, invoke))?;
    serde_json::to_value(reference)
        .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))
}

#[cfg(test)]
mod tests {
    use reins_protocol::codec::Receiver;
    use serde_json::json;

    use super::*;

    fn frame(value: Value) -> Frame {
        codec::decode(value.to_string().as_bytes(), Receiver::RuntimeFromWorker)
            .unwrap()
            .unwrap()
    }

    fn peer() -> (Arc<Peer>, Queue) {
        let (outbox, receiver) = Outbox::new();
        (Peer::new("a test peer", outbox, Log::off()), receiver)
    }

    fn sent(receiver: &mut Queue) -> Vec<Value> {
        let mut lines = Vec::new();
        while let Some(outgoing) = receiver.try_recv() {
            lines.push(serde_json::from_str(&outgoing.line).unwrap());
        }
        lines
    }

    #[tokio::test]
    async fn replies_reach_their_request() {
        let (peer, mut lines) = peer();
        let call = peer
            .request(
                "r/0",
                true,
                &json!({"v": 1, "id": "r/0", "op": "decide"}),
                None,
                None,
            )
            .unwrap();
        assert_eq!(sent(&mut lines)[0]["id"], "r/0");
        peer.deliver(frame(
            json!({"v": 1, "id": "r/0", "state": {}, "action": {"type": "finish"}}),
        ));
        match call.outcome().await {
            Outcome::Reply(reply) => assert_eq!(reply["action"]["type"], "finish"),
            other => panic!("{other:?}"),
        }
        assert!(
            sent(&mut lines).is_empty(),
            "an answered request is not cancelled"
        );
    }

    #[tokio::test]
    async fn a_dropped_call_is_closed_and_its_late_reply_discarded() {
        let (peer, mut lines) = peer();
        let other = peer
            .request(
                "r/1",
                true,
                &json!({"v": 1, "id": "r/1", "op": "decide"}),
                None,
                None,
            )
            .unwrap();
        let call = peer
            .request(
                "call_1",
                false,
                &json!({"v": 1, "id": "call_1", "op": "invoke"}),
                None,
                None,
            )
            .unwrap();
        sent(&mut lines);
        drop(call);
        assert_eq!(
            sent(&mut lines),
            [json!({"v": 1, "op": "cancel", "id": "call_1"})]
        );
        // Late: discarded, the decide in flight is untouched.
        peer.deliver(frame(json!({"v": 1, "id": "call_1", "value": null})));
        peer.deliver(frame(json!({"v": 1, "id": "call_1", "delta": {}})));
        peer.deliver(frame(
            json!({"v": 1, "id": "r/1", "state": {}, "action": {"type": "finish"}}),
        ));
        assert!(matches!(other.outcome().await, Outcome::Reply(_)));
    }

    #[tokio::test]
    async fn a_call_dropped_while_it_waits_is_closed() {
        let (peer, mut lines) = peer();
        let call = peer
            .request(
                "call_9",
                false,
                &json!({"v": 1, "id": "call_9", "op": "invoke"}),
                None,
                None,
            )
            .unwrap();
        let waiting = tokio::spawn(call.outcome());
        tokio::task::yield_now().await;
        waiting.abort();
        assert!(waiting.await.is_err());
        assert_eq!(
            sent(&mut lines).last().unwrap(),
            &json!({"v": 1, "op": "cancel", "id": "call_9"})
        );
    }

    #[tokio::test]
    async fn a_mismatched_reply_rejects_the_decides_in_flight() {
        let (peer, mut lines) = peer();
        let decide = peer
            .request(
                "r/2",
                true,
                &json!({"v": 1, "id": "r/2", "op": "decide"}),
                None,
                None,
            )
            .unwrap();
        let invoke = peer
            .request(
                "call_2",
                false,
                &json!({"v": 1, "id": "call_2", "op": "invoke"}),
                None,
                None,
            )
            .unwrap();
        sent(&mut lines);
        peer.deliver(frame(json!({"v": 1, "id": "never", "value": 1})));
        match decide.outcome().await {
            Outcome::Failed(error) => assert_eq!(error.code, ErrorCode::MismatchedReply),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            sent(&mut lines),
            [json!({"v": 1, "op": "cancel", "id": "r/2"})]
        );
        // The invoke is not a decide: it stays in flight. A second reply to it is mismatched
        // too, but there is no decide left to reject.
        peer.deliver(frame(json!({"v": 1, "id": "call_2", "value": 1})));
        assert!(matches!(invoke.outcome().await, Outcome::Reply(_)));
        peer.deliver(frame(json!({"v": 1, "id": "call_2", "value": 2})));
    }

    #[tokio::test]
    async fn deltas_stream_and_bad_deltas_fail_the_request() {
        let (peer, mut lines) = peer();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = DeltaSink::new({
            let seen = seen.clone();
            move |delta| seen.lock().unwrap().push(delta)
        });
        let call = peer
            .request(
                "call_3",
                false,
                &json!({"v": 1, "id": "call_3", "op": "invoke"}),
                Some(sink),
                None,
            )
            .unwrap();
        peer.deliver(frame(
            json!({"v": 1, "id": "call_3", "delta": {"text": "a"}}),
        ));
        peer.deliver(frame(
            json!({"v": 1, "id": "call_3", "delta": 1, "extra": true}),
        ));
        assert_eq!(*seen.lock().unwrap(), [json!({"text": "a"})]);
        match call.outcome().await {
            Outcome::Failed(error) => assert_eq!(error.code, ErrorCode::InvalidMessage),
            other => panic!("{other:?}"),
        }
        assert_eq!(sent(&mut lines).last().unwrap()["op"], "cancel");
    }

    #[tokio::test]
    async fn the_end_of_the_connection_ends_every_request() {
        let (peer, _lines) = peer();
        let call = peer
            .request(
                "call_4",
                false,
                &json!({"v": 1, "id": "call_4", "op": "invoke"}),
                None,
                None,
            )
            .unwrap();
        peer.end(ErrorObject::new(ErrorCode::Internal, "the worker exited"));
        assert!(matches!(call.outcome().await, Outcome::Gone(_)));
        assert!(peer.is_gone());
        assert!(matches!(
            peer.request(
                "call_5",
                false,
                &json!({"v": 1, "id": "call_5"}),
                None,
                None
            ),
            Err(Outcome::Gone(_))
        ));
    }

    #[tokio::test]
    async fn the_backlog_counts_the_bytes_the_writer_has_not_taken() {
        let (outbox, mut queue) = Outbox::new();
        assert_eq!(outbox.backlog(), 0);
        assert!(outbox.line("12345\n".to_owned()));
        let written = outbox.line_acknowledged("123\n".to_owned()).unwrap();
        assert_eq!(outbox.backlog(), 10);
        assert_eq!(queue.recv().await.unwrap().line, "12345\n");
        assert_eq!(outbox.backlog(), 4);
        // The writer's progress wakes whoever waits for it.
        tokio::time::timeout(std::time::Duration::from_secs(5), outbox.drained())
            .await
            .unwrap();
        let last = queue.try_recv().unwrap();
        assert_eq!(outbox.backlog(), 0);
        last.written.unwrap().send(()).unwrap();
        written.await.unwrap();
        drop(queue);
        assert!(!outbox.line("lost\n".to_owned()));
        assert_eq!(outbox.backlog(), 0);
    }

    #[test]
    fn identifiers_are_never_reused() {
        let (peer, _lines) = peer();
        let call = peer
            .request(
                "run/call_1",
                false,
                &json!({"v": 1, "id": "run/call_1"}),
                None,
                None,
            )
            .unwrap();
        assert_eq!(peer.unique_id("run/call_1"), "run/call_1~1");
        drop(call);
        assert_eq!(peer.unique_id("run/call_1"), "run/call_1~1");
        assert_eq!(peer.unique_id("run/call_2"), "run/call_2");
        let long = "x".repeat(199);
        assert!(peer.unique_id(&format!("{long}/call_1")).len() <= 200);
    }

    #[test]
    fn payloads_are_validated() {
        let error = payload(
            json!({"v": 1, "id": "c", "error": {"code": "x_custom", "message": "no"}}),
            Definition::INVOKE_REPLY,
        )
        .unwrap_err();
        assert_eq!(error.code.as_str(), "x_custom");
        let error = payload(
            json!({"v": 1, "id": "c", "error": {"code": "not a code", "message": "no"}}),
            Definition::INVOKE_REPLY,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidMessage);
        assert!(payload(json!({"v": 1, "id": "c"}), Definition::INVOKE_REPLY).is_err());
        assert!(payload(
            json!({"v": 1, "id": "c", "value": 1}),
            Definition::INVOKE_REPLY
        )
        .is_ok());
    }
}
