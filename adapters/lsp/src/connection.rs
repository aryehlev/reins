//! JSON-RPC over a server's standard streams. A reader task takes what comes, a writer task writes
//! what is queued; the ids of our requests and of the server's are apart, because both sides count
//! from the same numbers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::events::Events;
use crate::frame;
use crate::session::lock;
use crate::text::one_line;

/// How many messages wait to be written before a sender waits.
const QUEUE: usize = 64;
/// How many answers to the server's own requests may wait. One that sends requests and does not
/// read the answers is stopped.
const ANSWERS: usize = 1024;
/// A server that takes nothing for that long is stopped: whoever tells it of a change would wait
/// for ever, and everybody else for them.
const STUCK: Duration = Duration::from_secs(60);

/// Why a session ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum End {
    /// The program is not installed.
    Missing(String),
    /// It could not be started.
    Start(String),
    /// It ran, but did not get as far as an answer to `initialize`.
    Mute(String),
    /// The process exited.
    Exited,
    /// It broke the protocol; completes "the server ...".
    Fault(String),
    /// We stopped it.
    Stopped,
}

impl End {
    /// What became of the server `name`.
    pub fn what(&self, name: &str) -> String {
        match self {
            End::Missing(program) => format!("{program} is not installed"),
            End::Start(why) | End::Mute(why) => format!("{name} cannot be started: {why}"),
            End::Exited => format!("{name} exited"),
            End::Fault(what) => format!("{name} {what}; it was stopped"),
            End::Stopped => format!("{name} was stopped"),
        }
    }

    /// The error of a call that needed the server `name`.
    pub fn into_error(self, name: &str) -> ErrorObject {
        let what = self.what(name);
        let log = match self {
            End::Mute(_) => "; what it wrote is in the log",
            _ => "",
        };
        let message = format!("{what}{log}; use workspace.search instead");
        let error = ErrorObject::new(ErrorCode::ToolFailed, message);
        let reason = match self {
            End::Missing(program) => return error.with_data("program", program),
            End::Start(_) | End::Mute(_) => "server_unavailable",
            End::Exited | End::Fault(_) => "server_exited",
            End::Stopped => "server_stopped",
        };
        error.with_data("reason", reason).with_retryable(true)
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
    /// The requests that are not cancelled when they are given up.
    kept: &'static [&'static str],
}

/// A connection and its tasks.
pub(crate) struct Opened {
    pub connection: Arc<Connection>,
    /// Ends with the server's output, or at the first thing in it that is not a message.
    pub reader: JoinHandle<End>,
    /// Ends when the server takes no more.
    pub writer: JoinHandle<End>,
}

impl Connection {
    pub fn open<R, W>(
        output: R,
        input: W,
        events: Arc<Events>,
        kept: &'static [&'static str],
    ) -> Opened
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let table = Arc::new(Mutex::new(Table::default()));
        let (queue, ours) = mpsc::channel(QUEUE);
        let (answers, theirs) = mpsc::channel(ANSWERS);
        let writer = tokio::spawn(write(input, ours, theirs));
        let reader = tokio::spawn(read(output, table.clone(), answers, events));
        let connection = Arc::new(Self { table, queue, kept });
        Opened {
            connection,
            reader,
            writer,
        }
    }

    /// Ask the server. A request that is given up is cancelled, if the server can take that, and
    /// its answer dropped.
    pub async fn request(&self, method: &str, params: Value) -> Reply {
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
                cancels: false,
            }
        };
        let mut message = json!({"jsonrpc": "2.0", "id": waiting.id, "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        // Fails when the writer has ended; the reader or the process will say why.
        let sent = self.queue.send(Some(message)).await.is_ok();
        waiting.cancels = sent && !self.kept.contains(&method);
        let ended = || Err(Failure::Over(End::Exited));
        reply.await.unwrap_or_else(|_| ended())
    }

    /// Tell the server something. Whoever sends several messages that belong together does so in a
    /// task that is not given up.
    pub async fn notify(&self, method: &str, params: Value) {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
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
    /// Whether the server is told when it is given up.
    cancels: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let given_up = lock(&self.connection.table).pending.remove(&self.id);
        if given_up.is_some() && self.cancels {
            let params = json!({"id": self.id});
            let cancel = json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": params});
            let _ = self.connection.queue.try_send(Some(cancel));
        }
    }
}

/// Write what is queued.
async fn write<W: AsyncWrite + Unpin>(
    mut input: W,
    mut ours: mpsc::Receiver<Option<Value>>,
    mut answers: mpsc::Receiver<Value>,
) -> End {
    loop {
        let message = tokio::select! {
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
        let Ok(mut message) = serde_json::from_slice::<Value>(&message) else {
            let what = "sent a message that is not JSON or is nested too deeply";
            return End::Fault(what.to_owned());
        };
        if !message.is_object() {
            return End::Fault("sent a message that is not an object".to_owned());
        }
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
            if events.overflows() {
                return End::Fault("reports more than can be kept".to_owned());
            }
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
        let opened = Connection::open(output, input, events, &["kept"]);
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
        // The server is not told that this one is given up: the next message is another one.
        let kept = asks(&opened.connection, "kept");
        assert_eq!(next(&mut reads).await["method"], "kept");
        kept.abort();
        assert!(kept.await.unwrap_err().is_cancelled());
        let first = asks(&opened.connection, "first");
        let request = next(&mut reads).await;
        assert_eq!(request["method"], "first");
        let id = request["id"].clone();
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
            ("Content-Length: 2\r\n\r\n[]", "not an object"),
            ("Content-Length: 1\r\n\r\n1", "not an object"),
            ("Content-Length: 4\r\n\r\nnull", "not an object"),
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
        let opened = Connection::open(output, input, events, &["kept"]);
        let asking = async {
            for id in 0..2 * ANSWERS {
                let request = json!({"id": id, "method": "window/showDocument"});
                if writes.write_all(&frame::encode(&request)).await.is_err() {
                    break;
                }
            }
            opened.reader.await.unwrap()
        };
        let end = tokio::time::timeout(Duration::from_secs(30), asking).await;
        let end = end.expect("it is stopped");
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

    #[tokio::test]
    async fn a_server_that_reports_without_end_is_stopped() {
        let (opened, _reads, mut writes) = pair();
        let reports = async {
            for token in 0.. {
                let work = json!({"token": token, "value": {"kind": "begin"}});
                let report = json!({"method": "$/progress", "params": work});
                if writes.write_all(&frame::encode(&report)).await.is_err() {
                    break;
                }
            }
            opened.reader.await.unwrap()
        };
        let end = tokio::time::timeout(Duration::from_secs(60), reports).await;
        assert!(matches!(end, Ok(End::Fault(what)) if what.contains("more than can be kept")));
    }

    #[test]
    fn an_error_says_what_to_do_instead() {
        let why = || "no reason".to_owned();
        for (end, what) in [
            (End::Missing("x".to_owned()), "x is not installed"),
            (End::Start(why()), "toy cannot be started: no reason"),
            (
                End::Mute(why()),
                "toy cannot be started: no reason; what it wrote is in the log",
            ),
            (End::Exited, "toy exited"),
            (End::Fault("broke".to_owned()), "toy broke; it was stopped"),
            (End::Stopped, "toy was stopped"),
        ] {
            let retry = !matches!(end, End::Missing(_));
            let error = end.into_error("toy");
            assert_eq!(
                error.message,
                format!("{what}; use workspace.search instead")
            );
            assert_eq!(error.retryable == Some(true), retry);
        }
    }
}
