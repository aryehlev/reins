//! JSON-RPC over a server's standard streams. A reader task takes what comes, a writer task writes
//! what is queued; the ids of our requests and of the server's are apart, because both sides count
//! from the same numbers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinHandle;

use crate::events::Events;
use crate::frame;
use crate::text::one_line;

/// How many messages wait to be written before a sender waits.
const QUEUE: usize = 64;
/// How many answers to the server's own requests may wait. One that sends requests and does not
/// read the answers is stopped.
const ANSWERS: usize = 1024;
/// How many requests wait for an answer before the next one waits to be sent.
const PENDING: usize = 64;
/// A server that takes nothing for that long is stopped: whoever tells it of a change would wait
/// for ever, and everybody else for them.
const STUCK: Duration = Duration::from_secs(60);
/// A message longer than this is parsed off the async threads.
const LONG_BYTES: usize = 1 << 20;

/// Why a session ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum End {
    /// The program is not installed.
    Missing(String),
    /// It did not get as far as an answer to `initialize`.
    Start(String),
    /// The process exited.
    Exited,
    /// It broke the protocol; completes "the server ...".
    Fault(String),
    /// We stopped it.
    Stopped,
}

impl End {
    /// The error of a call that needed the server `name`.
    pub fn into_error(self, name: &str) -> ErrorObject {
        let failed = |message| ErrorObject::new(ErrorCode::ToolFailed, message);
        let retry = |message, reason: &str| {
            failed(message)
                .with_data("reason", reason)
                .with_retryable(true)
        };
        match self {
            End::Missing(program) => failed(format!(
                "{program} is not installed; use workspace.search instead"
            ))
            .with_data("program", program),
            End::Start(why) => retry(
                format!("{name} cannot be started: {why}"),
                "server_unavailable",
            ),
            End::Exited => retry(format!("{name} exited"), "server_exited"),
            End::Fault(what) => retry(format!("{name} {what}; it was stopped"), "server_exited"),
            End::Stopped => retry(format!("{name} was stopped"), "server_stopped"),
        }
    }
}

/// Why a request has no answer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Failure {
    /// The server answered with an error.
    Refused {
        code: i64,
        message: String,
    },
    Over(End),
}

type Reply = Result<Value, Failure>;

#[derive(Default)]
struct Table {
    next: i64,
    pending: HashMap<i64, oneshot::Sender<Reply>>,
    over: Option<End>,
}

/// A connection to a server.
pub(crate) struct Connection {
    table: Arc<Mutex<Table>>,
    /// `None` closes the server's standard input.
    queue: mpsc::Sender<Option<Value>>,
    permits: Semaphore,
}

/// A connection and its tasks.
pub(crate) struct Opened {
    pub connection: Arc<Connection>,
    /// Ends with the server's output, or at the first thing in it that is not a message.
    pub reader: JoinHandle<End>,
    /// Ends when the server takes no more.
    pub writer: JoinHandle<End>,
}

fn lock(table: &Mutex<Table>) -> MutexGuard<'_, Table> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Connection {
    pub fn open<R, W>(output: R, input: W, events: Arc<Events>) -> Opened
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let table = Arc::new(Mutex::new(Table::default()));
        let (queue, ours) = mpsc::channel(QUEUE);
        let (answers, theirs) = mpsc::channel(ANSWERS);
        let writer = tokio::spawn(write(input, ours, theirs));
        let reader = tokio::spawn(read(output, table.clone(), answers, events));
        let connection = Arc::new(Self {
            table,
            queue,
            permits: Semaphore::new(PENDING),
        });
        Opened {
            connection,
            reader,
            writer,
        }
    }

    /// Ask the server. A request that is given up is cancelled, and its answer dropped.
    pub async fn request(&self, method: &str, params: Value) -> Reply {
        let _permit = self.permits.acquire().await.expect("it is never closed");
        self.ask(method, params, false).await
    }

    async fn ask(&self, method: &str, params: Value, over: bool) -> Reply {
        let (sender, reply) = oneshot::channel();
        let mut waiting = {
            let mut table = lock(&self.table);
            if let Some(end) = table.over.as_ref().filter(|_| !over) {
                return Err(Failure::Over(end.clone()));
            }
            table.next += 1;
            let id = table.next;
            table.pending.insert(id, sender);
            Waiting {
                connection: self,
                id,
                sent: false,
            }
        };
        let mut message = json!({"jsonrpc": "2.0", "id": waiting.id, "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        // Fails when the writer has ended; the reader or the process will say why.
        waiting.sent = self.queue.send(Some(message)).await.is_ok();
        let ended = || Err(Failure::Over(End::Exited));
        reply.await.unwrap_or_else(|_| ended())
    }

    /// Tell the server something. Whoever sends several messages that belong together does so in a
    /// task that is not given up.
    pub async fn notify(&self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = self.queue.send(Some(message)).await;
    }

    /// The session is over: every request fails with `end`, now and from now on.
    pub fn end(&self, end: &End) {
        let pending = {
            let mut table = lock(&self.table);
            table.over.get_or_insert_with(|| end.clone());
            std::mem::take(&mut table.pending)
        };
        for (_, reply) in pending {
            let _ = reply.send(Err(Failure::Over(end.clone())));
        }
    }

    /// After [`end`](Self::end): ask the server to shut down, and when it has answered tell it to
    /// exit and close its input.
    pub async fn shut_down(&self) {
        let _ = self.ask("shutdown", Value::Null, true).await;
        let exit = json!({"jsonrpc": "2.0", "method": "exit"});
        let _ = self.queue.send(Some(exit)).await;
        let _ = self.queue.send(None).await;
    }
}

/// A request in flight.
struct Waiting<'a> {
    connection: &'a Connection,
    id: i64,
    sent: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let given_up = lock(&self.connection.table).pending.remove(&self.id);
        if given_up.is_some() && self.sent {
            let params = json!({"id": self.id});
            let cancel = json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": params});
            let _ = self.connection.queue.try_send(Some(cancel));
        }
    }
}

/// Write what is queued, answers first: a server may wait for one before it reads on.
async fn write<W: AsyncWrite + Unpin>(
    mut input: W,
    mut ours: mpsc::Receiver<Option<Value>>,
    mut answers: mpsc::Receiver<Value>,
) -> End {
    loop {
        let message = tokio::select! {
            biased;
            Some(answer) = answers.recv() => Some(answer),
            message = ours.recv() => message.flatten(),
        };
        let Some(message) = message else {
            return End::Exited;
        };
        let message = frame::encode(&message);
        let written = async {
            input.write_all(&message).await?;
            input.flush().await
        };
        match tokio::time::timeout(STUCK, written).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return End::Exited,
            Err(_) => return End::Fault("does not take what it is sent".to_owned()),
        }
    }
}

async fn read<R: AsyncRead + Unpin>(
    output: R,
    table: Arc<Mutex<Table>>,
    answers: mpsc::Sender<Value>,
    events: Arc<Events>,
) -> End {
    let mut output = BufReader::new(output);
    loop {
        let message = match frame::read(&mut output).await {
            Ok(Some(message)) => message,
            Ok(None) => return End::Exited,
            Err(reason) => return End::Fault(reason),
        };
        // The parser refuses what is nested deeper than 128 levels, so nothing here can overflow
        // the stack.
        let parsed = if message.len() > LONG_BYTES {
            let parsed = tokio::task::spawn_blocking(move || serde_json::from_slice(&message));
            parsed.await.unwrap_or(Ok(Value::Null))
        } else {
            serde_json::from_slice(&message)
        };
        let Ok(mut message) = parsed else {
            let what = "sent a message that is not JSON or is nested too deeply";
            return End::Fault(what.to_owned());
        };
        let id = message["id"].take();
        let Some(method) = message["method"].as_str() else {
            let waiting = id.as_i64().and_then(|id| lock(&table).pending.remove(&id));
            // Nobody waits for an answer that comes after its request was given up.
            if let Some(waiting) = waiting {
                let _ = waiting.send(outcome(&mut message));
            }
            continue;
        };
        if id.is_null() {
            events.told(method, &message["params"]);
            continue;
        }
        let answer = match events.asked(method, &message["params"]) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, reason)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": reason}})
            }
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = answers.try_send(answer) {
            return End::Fault("sends requests and does not read the answers".to_owned());
        }
    }
}

fn outcome(message: &mut Value) -> Reply {
    let error = &message["error"];
    if error.is_null() {
        return Ok(message["result"].take());
    }
    Err(Failure::Refused {
        code: error["code"].as_i64().unwrap_or(0),
        message: one_line(error["message"].as_str().unwrap_or("no reason given")),
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;

    use super::*;

    /// A connection and the streams of its server.
    fn pair() -> (Opened, BufReader<DuplexStream>, DuplexStream) {
        let (input, reads) = tokio::io::duplex(1 << 16);
        let (writes, output) = tokio::io::duplex(1 << 16);
        let events = Arc::new(Events::new(Value::Null));
        let opened = Connection::open(output, input, events);
        (opened, BufReader::new(reads), writes)
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_takes_nothing_is_not_waited_for_for_ever() {
        let (opened, _reads, _writes) = pair();
        let text = "x".repeat(1 << 17);
        opened.connection.notify("told", text.into()).await;
        let end = opened.writer.await.unwrap();
        assert!(matches!(end, End::Fault(what) if what.contains("does not take")));
    }

    async fn next(reads: &mut BufReader<DuplexStream>) -> Value {
        serde_json::from_slice(&frame::read(reads).await.unwrap().unwrap()).unwrap()
    }

    async fn send(writes: &mut DuplexStream, message: Value) {
        writes.write_all(&frame::encode(&message)).await.unwrap();
    }

    fn asks(connection: &Arc<Connection>, method: &'static str) -> JoinHandle<Reply> {
        let connection = connection.clone();
        tokio::spawn(async move { connection.request(method, json!({"a": 1})).await })
    }

    #[tokio::test]
    async fn the_ids_of_both_sides_are_apart() {
        let (opened, mut reads, mut writes) = pair();
        let reply = asks(&opened.connection, "ours");
        let ours = next(&mut reads).await;
        assert_eq!(
            (&ours["method"], &ours["params"]),
            (&json!("ours"), &json!({"a": 1}))
        );
        // The server asks something with the id of our request, before it answers that.
        send(
            &mut writes,
            json!({"id": ours["id"], "method": "window/showDocument"}),
        )
        .await;
        let answer = next(&mut reads).await;
        assert_eq!(
            (&answer["id"], &answer["result"]["success"]),
            (&ours["id"], &json!(false))
        );
        assert!(!reply.is_finished());
        send(&mut writes, json!({"id": ours["id"], "result": [1]})).await;
        assert_eq!(reply.await.unwrap(), Ok(json!([1])));
        send(&mut writes, json!({"id": "s1", "method": "unknown"})).await;
        let answer = next(&mut reads).await;
        assert_eq!(
            (&answer["id"], &answer["error"]["code"]),
            (&json!("s1"), &json!(-32601))
        );
    }

    #[tokio::test]
    async fn a_request_that_is_given_up_is_cancelled_and_its_answer_dropped() {
        let (opened, mut reads, mut writes) = pair();
        let first = asks(&opened.connection, "first");
        let id = next(&mut reads).await["id"].clone();
        first.abort();
        let cancel = next(&mut reads).await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], id);
        // Some servers answer all the same, with a result.
        send(&mut writes, json!({"id": id, "result": ["late"]})).await;
        let second = asks(&opened.connection, "second");
        let id = next(&mut reads).await["id"].clone();
        let error = json!({"code": -32801, "message": "content\nmodified"});
        send(&mut writes, json!({"id": id, "error": error})).await;
        let refused = Failure::Refused {
            code: -32801,
            message: "content modified".to_owned(),
        };
        assert_eq!(second.await.unwrap(), Err(refused));
    }

    #[tokio::test]
    async fn what_is_not_a_message_ends_the_reading() {
        let deep = "[".repeat(100_000);
        let deep = format!("Content-Length: {}\r\n\r\n{deep}", deep.len());
        for (text, reason) in [
            ("hello\r\n\r\n", "not a message of the protocol"),
            (&*deep, "nested too deeply"),
        ] {
            let (opened, _reads, mut writes) = pair();
            let text = text.to_owned();
            tokio::spawn(async move { writes.write_all(text.as_bytes()).await });
            let End::Fault(what) = opened.reader.await.unwrap() else {
                panic!("it is not a fault");
            };
            assert!(what.contains(reason), "{what}");
        }
    }

    #[tokio::test]
    async fn a_server_that_reads_no_answers_is_not_waited_for() {
        let (input, _reads) = tokio::io::duplex(64);
        let (mut writes, output) = tokio::io::duplex(1 << 16);
        let events = Arc::new(Events::new(Value::Null));
        let opened = Connection::open(output, input, events);
        for id in 0..2 * ANSWERS {
            let request = json!({"id": id, "method": "window/showDocument"});
            if writes.write_all(&frame::encode(&request)).await.is_err() {
                break;
            }
        }
        let end = opened.reader.await.unwrap();
        assert_eq!(
            end,
            End::Fault("sends requests and does not read the answers".to_owned())
        );
    }

    #[tokio::test]
    async fn every_request_fails_when_the_session_is_over() {
        let (opened, mut reads, mut writes) = pair();
        let reply = asks(&opened.connection, "a");
        next(&mut reads).await;
        opened.connection.end(&End::Stopped);
        assert_eq!(reply.await.unwrap(), Err(Failure::Over(End::Stopped)));
        let late = asks(&opened.connection, "b").await.unwrap();
        assert_eq!(late, Err(Failure::Over(End::Stopped)));
        // Then the server is told to go.
        let connection = opened.connection.clone();
        let stop = tokio::spawn(async move { connection.shut_down().await });
        let shutdown = next(&mut reads).await;
        assert_eq!(shutdown["method"], "shutdown");
        assert!(shutdown.get("params").is_none());
        send(&mut writes, json!({"id": shutdown["id"], "result": null})).await;
        assert_eq!(next(&mut reads).await["method"], "exit");
        stop.await.unwrap();
        assert_eq!(
            frame::read(&mut reads).await,
            Ok(None),
            "its input is closed"
        );
    }
}
