//! A host that misbehaves on its own connection (protocol sections 2, 8 and 10.7): lines that are
//! not messages, lines at and past the size limit, the end of input in the middle of a request,
//! ids reused while in flight, more requests or subscriptions than a connection serves, many
//! requests at once, and a host that writes without reading what the runtime writes. Every error
//! code section 8 names is produced where the spec says.
//!
//! The tests drive [`reins_runtime::serve`] over an in-memory pipe through [`Wire`], which reads
//! only when a test asks it to, so a host that does not read is a test that does not call it.

mod support;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reins_core::store::{ArtifactRecord, MemoryStore, Store};
use reins_protocol::codec::{self, Receiver, MAX_LINE_BYTES};
use reins_protocol::common::ArtifactKind;
use reins_runtime::{RuntimeOptions, Settings, OUTPUT_BACKLOG_BYTES};
use serde_json::{json, Value};
use support::wire::*;
use support::WAIT;
use tokio::io::AsyncWriteExt;

/// The most replies to `events` and `artifact` the runtime prepares at once (host.rs).
const LARGE_REPLIES: usize = 16;
/// The most requests in flight and subscriptions open on one connection (host.rs).
const MAX_IN_FLIGHT: usize = 4096;

#[tokio::test]
async fn a_host_that_does_not_read_is_not_read_from_until_it_catches_up() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 64 * 1024);
    wire.hello_ctl().await;
    // Every reply to `result` carries this output: about 256 KiB.
    let output = "o".repeat(256 * 1024);
    wire.finished_run("r1", json!(output)).await;

    // Requests of 16 KiB each: the pipe and the runtime's read buffer hold a few of them, so
    // whatever the runtime does not read stays with the host's writer.
    const REQUESTS: usize = 400;
    let pad = "p".repeat(16 * 1024);
    let mut writer = wire.writer.take().unwrap();
    let written = Arc::new(AtomicUsize::new(0));
    let flood = tokio::spawn({
        let written = written.clone();
        async move {
            for index in 0..REQUESTS {
                let line = json!({"v": 1, "id": format!("f{index}"), "op": "result", "params": {"run": "r1"}, "x_pad": pad});
                writer
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
                written.fetch_add(1, Ordering::SeqCst);
            }
            writer
        }
    });
    // The host reads nothing. The runtime stops reading once about OUTPUT_BACKLOG_BYTES of
    // replies are queued, and the host's writes stop with it.
    let stalled = settled(&written, Duration::from_millis(600)).await;
    let reply_size = output.len();
    let bound = OUTPUT_BACKLOG_BYTES / reply_size + 24;
    assert!(
        stalled < REQUESTS && stalled <= bound,
        "the runtime read {stalled} requests of a host that reads nothing (bound {bound})"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(written.load(Ordering::SeqCst), stalled);

    // Once the host reads, everything is answered, each request once.
    let mut answered = HashSet::new();
    while answered.len() < REQUESTS {
        let message = wire.read_line().await.expect("the output is open");
        let id = message["id"].as_str().unwrap().to_owned();
        assert_eq!(message["result"]["status"], "completed", "{id}");
        assert_eq!(
            message["result"]["output"].as_str().unwrap().len(),
            reply_size
        );
        assert!(answered.insert(id.clone()), "{id} was answered twice");
    }
    wire.writer = Some(tokio::time::timeout(WAIT, flood).await.unwrap().unwrap());
    let rest = wire.close().await;
    assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test]
async fn replies_whose_size_the_host_chooses_are_prepared_a_few_at_a_time() {
    let probe = Probe::new();
    let store: Arc<dyn Store> = probe.clone();
    let mut wire = Wire::with_store(&store);
    wire.hello_ctl().await;
    wire.finished_run("r1", json!(1)).await;
    let content: Vec<u8> = (0..1usize << 20)
        .map(|index| b'a' + (index % 26) as u8)
        .collect();
    let artifact = ArtifactRecord::new(ArtifactKind::Log, Some("text/plain"), content.clone());
    let reference = artifact.descriptor.reference.as_str().to_owned();
    store.put_artifact(&run_id("r1"), artifact).await.unwrap();

    // 200 reads of 1 MiB in one write that the pipe holds, and the host reads nothing.
    const READS: usize = 200;
    let mut lines = String::new();
    for index in 0..READS {
        let request = json!({"v": 1, "id": format!("a{index}"), "op": "artifact", "params": {"run": "r1", "ref": reference, "limit": 1_048_576}});
        lines.push_str(&format!("{request}\n"));
    }
    wire.write(lines.as_bytes()).await;
    let reads = settled(&probe.artifact_reads, Duration::from_millis(500)).await;
    assert!(
        (1..=LARGE_REPLIES).contains(&reads),
        "{reads} artifacts of 1 MiB were read for a host that reads nothing"
    );

    let mut answered = HashSet::new();
    while answered.len() < READS {
        let message = wire.read_line().await.expect("the output is open");
        let result = &message["result"];
        assert_eq!(result["eof"], true, "{}", message["id"]);
        assert_eq!(result["content"].as_str().unwrap().as_bytes(), &content[..]);
        assert!(answered.insert(message["id"].as_str().unwrap().to_owned()));
    }
    assert_eq!(probe.artifact_reads.load(Ordering::SeqCst), READS);
    wire.close().await;
}

#[tokio::test]
async fn a_long_wait_for_events_does_not_take_a_place_from_other_reads() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let decide = wire.start_ctl("r1").await;
    // More waiting reads than there are places for large replies.
    let waits: Vec<String> = (0..LARGE_REPLIES * 2)
        .map(|index| format!("wait{index}"))
        .collect();
    for id in &waits {
        wire.send(&json!({"v": 1, "id": id, "op": "events", "params": {"run": "r1", "after": 1, "wait_ms": 30_000}}))
            .await;
    }
    // Reads of what exists are answered at once.
    let page = wire.ok("events", json!({"run": "r1", "after": 0})).await;
    assert_eq!(page["events"][0]["type"], "run.started");
    // The waits are answered when the next event exists.
    wire.decide(&decide, json!({"type": "finish", "output": 1}))
        .await;
    for id in &waits {
        let reply = wire.reply(id).await;
        let events = reply["result"]["events"].as_array().unwrap();
        assert!(!events.is_empty(), "{reply}");
        assert_eq!(events[0]["seq"], 2, "{reply}");
    }
    wire.close().await;
}

#[tokio::test]
async fn an_id_still_in_flight_is_refused_and_the_request_not_executed() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let decide = wire.start_ctl("r1").await;
    wire.send(
        &json!({"v": 1, "id": "dup", "op": "result", "params": {"run": "r1", "wait_ms": 30_000}}),
    )
    .await;
    wire.send(&json!({"v": 1, "id": "dup", "op": "start", "params": hosted("r2", json!({}))}))
        .await;
    let refused = wire.reply("dup").await;
    assert_eq!(refused["error"]["code"], "invalid_message", "{refused}");
    assert_eq!(refused["error"]["data"]["path"], "/id");
    let error = wire.err("result", json!({"run": "r2"})).await;
    assert_eq!(error["code"], "not_found", "r2 was started: {error}");
    // The first request is still served.
    wire.decide(&decide, json!({"type": "finish", "output": 7}))
        .await;
    let answer = wire.reply("dup").await;
    assert_eq!(answer["result"]["status"], "completed", "{answer}");
    assert_eq!(answer["result"]["output"], 7);
    // Requests that are not executed have no id to protect: a refused hello, a bad request.
    let rest = wire.close().await;
    assert!(
        rest.iter().all(|message| message["id"] != "dup"),
        "{rest:?}"
    );
}

#[tokio::test]
async fn requests_in_flight_are_bounded_and_the_bound_is_retryable() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let decide = wire.start_ctl("r1").await;
    let mut lines = String::new();
    for index in 0..MAX_IN_FLIGHT {
        let request = json!({"v": 1, "id": format!("l{index}"), "op": "result", "params": {"run": "r1", "wait_ms": 60_000}});
        lines.push_str(&format!("{request}\n"));
    }
    wire.write(lines.as_bytes()).await;
    let error = wire.err("result", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "internal", "{error}");
    assert_eq!(error["retryable"], true);
    assert_eq!(error["data"]["reason"], "too_many_requests");
    assert_eq!(error["data"]["limit"], MAX_IN_FLIGHT);
    // Replies to the runtime's requests are not requests: the run can still finish, and every
    // waiting request is answered.
    wire.decide(&decide, json!({"type": "finish", "output": "done"}))
        .await;
    let mut answered = HashSet::new();
    while answered.len() < MAX_IN_FLIGHT {
        let message = wire.read_line().await.expect("the output is open");
        if message.get("op").is_some() {
            continue;
        }
        assert_eq!(message["result"]["status"], "completed", "{message}");
        assert!(answered.insert(message["id"].as_str().unwrap().to_owned()));
    }
    // Room again.
    assert_eq!(
        wire.ok("result", json!({"run": "r1"})).await["status"],
        "completed"
    );
    wire.close().await;
}

#[tokio::test]
async fn subscriptions_are_bounded_closed_ones_are_forgotten_and_unsubscribe_is_idempotent() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let decide = wire.start_ctl("r1").await;
    let mut lines = String::new();
    for index in 0..MAX_IN_FLIGHT {
        let request = json!({"v": 1, "id": format!("s{index}"), "op": "subscribe", "params": {"run": "r1", "after": 0}});
        lines.push_str(&format!("{request}\n"));
    }
    wire.write(lines.as_bytes()).await;
    let mut subs = HashSet::new();
    for index in 0..MAX_IN_FLIGHT {
        let reply = wire.reply(&format!("s{index}")).await;
        subs.insert(reply["result"]["sub"].as_str().unwrap().to_owned());
    }
    assert_eq!(subs.len(), MAX_IN_FLIGHT, "sub ids are unique");
    let error = wire
        .err("subscribe", json!({"run": "r1", "after": 0}))
        .await;
    assert_eq!(error["code"], "internal", "{error}");
    assert_eq!(error["retryable"], true);
    assert_eq!(error["data"]["reason"], "too_many_subscriptions");

    // The run ends: every subscription gets its end and is over.
    wire.decide(&decide, json!({"type": "finish", "output": 1}))
        .await;
    let mut ended = HashSet::new();
    while ended.len() < MAX_IN_FLIGHT {
        let message = wire.take(|message| message["op"] == "end").await;
        assert!(ended.insert(message["sub"].as_str().unwrap().to_owned()));
    }
    assert_eq!(ended, subs);
    wire.stash.clear();
    // Closed subscriptions do not count: there is room for new ones.
    let sub = wire.ok("subscribe", json!({"run": "r1", "after": 0})).await["sub"].clone();
    wire.take(|message| message["op"] == "end" && message["sub"] == sub)
        .await;
    // Unsubscribing from one that ended, twice, changes nothing; a sub never issued is unknown.
    let some = subs.iter().next().unwrap().clone();
    assert_eq!(
        wire.ok("unsubscribe", json!({"sub": some})).await,
        json!({})
    );
    assert_eq!(
        wire.ok("unsubscribe", json!({"sub": some})).await,
        json!({})
    );
    let error = wire.err("unsubscribe", json!({"sub": "sub_never"})).await;
    assert_eq!(error["code"], "not_found");
    assert_eq!(error["data"]["sub"], "sub_never");

    // An open subscription unsubscribed twice: both succeed, nothing follows the first reply.
    let decide = wire.start_ctl("r2").await;
    let open = wire.ok("subscribe", json!({"run": "r2", "after": 0})).await["sub"].clone();
    assert_eq!(
        wire.ok("unsubscribe", json!({"sub": open})).await,
        json!({})
    );
    assert_eq!(
        wire.ok("unsubscribe", json!({"sub": open})).await,
        json!({})
    );
    wire.stash.clear();
    wire.decide(&decide, json!({"type": "finish", "output": 2}))
        .await;
    assert_eq!(
        wire.ok("result", json!({"run": "r2", "wait_ms": 10_000}))
            .await["status"],
        "completed"
    );
    let rest = wire.close().await;
    assert!(
        rest.iter().all(|message| message.get("sub") != Some(&open)),
        "{rest:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_interleaved_requests_each_get_exactly_one_reply() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    const RUNS: usize = 40;
    const STEPS: usize = 3;
    // Start every run and ask about each of them at once, without waiting for any reply.
    let mut lines = String::new();
    let mut expected = HashSet::new();
    for run in 0..RUNS {
        let id = format!("start{run}");
        let start = json!({"v": 1, "id": id, "op": "start", "params": hosted(&format!("r{run}"), json!({}))});
        lines.push_str(&format!("{start}\n"));
        expected.insert(id);
    }
    wire.write(lines.as_bytes()).await;
    // The operations are independent (section 8.1): a read sent with the start could be served
    // before the run exists. Wait for every start, answering nothing yet.
    for run in 0..RUNS {
        let reply = wire.reply(&format!("start{run}")).await;
        assert_eq!(reply["result"]["status"], "running", "{reply}");
    }
    let mut lines = String::new();
    for run in 0..RUNS {
        for (op, params) in [
            (
                "result",
                json!({"run": format!("r{run}"), "wait_ms": 20_000}),
            ),
            (
                "events",
                json!({"run": format!("r{run}"), "after": 0, "wait_ms": 20_000}),
            ),
            ("subscribe", json!({"run": format!("r{run}"), "after": 0})),
        ] {
            let id = format!("{op}{run}");
            lines.push_str(&format!(
                "{}\n",
                json!({"v": 1, "id": id, "op": op, "params": params})
            ));
            expected.insert(id);
        }
    }
    wire.write(lines.as_bytes()).await;

    // Answer every decide as it comes, in whatever order; count every reply.
    let mut replies: HashMap<String, usize> = HashMap::new();
    for run in 0..RUNS {
        replies.insert(format!("start{run}"), 1);
    }
    let stashed: Vec<Value> = wire.stash.drain(..).collect();
    for decide in stashed {
        assert_eq!(decide["op"], "decide", "{decide}");
        wire.decide(&decide, json!({"type": "checkpoint", "label": "step 1"}))
            .await;
    }
    let mut steps: HashMap<String, usize> = (0..RUNS).map(|run| (format!("r{run}"), 1)).collect();
    let mut finished = 0;
    let mut ends = 0;
    while finished < RUNS || ends < RUNS || replies.len() < expected.len() {
        let message = wire.read_line().await.expect("the output is open");
        match message["op"].as_str() {
            Some("decide") => {
                let run = message["run"].as_str().unwrap().to_owned();
                let step = steps.entry(run.clone()).or_default();
                *step += 1;
                let action = if *step < STEPS {
                    json!({"type": "checkpoint", "label": format!("step {step}")})
                } else {
                    finished += 1;
                    json!({"type": "finish", "output": run})
                };
                wire.decide(&message, action).await;
            }
            Some("end") => ends += 1,
            Some(_) => {}
            None => {
                let id = message["id"].as_str().unwrap().to_owned();
                assert!(message.get("result").is_some(), "{message}");
                *replies.entry(id).or_default() += 1;
            }
        }
    }
    assert_eq!(replies.keys().cloned().collect::<HashSet<_>>(), expected);
    assert!(replies.values().all(|count| *count == 1), "{replies:?}");
    for run in 0..RUNS {
        let run = format!("r{run}");
        let result = wire.ok("result", json!({"run": run})).await;
        assert_eq!(result["output"], run.as_str());
        let page = wire
            .ok("events", json!({"run": run, "after": 0, "limit": 1000}))
            .await;
        let seqs: Vec<u64> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    }
    wire.close().await;
}

#[tokio::test]
async fn the_end_of_input_inside_a_request_executes_nothing() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    for cut in [
        // In the middle of the line.
        {
            let line =
                json!({"v": 1, "id": "s", "op": "start", "params": hosted("cut", json!({}))})
                    .to_string();
            line[..line.len() / 2].to_owned()
        },
        // A whole request without its line feed.
        json!({"v": 1, "id": "s", "op": "start", "params": hosted("cut", json!({}))}).to_string(),
    ] {
        let mut wire = Wire::with_store(&store);
        wire.hello_ctl().await;
        wire.write(cut.as_bytes()).await;
        let rest = wire.close().await;
        assert!(rest.iter().all(|message| message["id"] != "s"), "{rest:?}");
        assert!(store.load(&run_id("cut")).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn a_line_of_the_largest_size_is_served_and_a_longer_one_closes_the_connection() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    wire.finished_run("r1", json!(1)).await;
    let padded = |id: &str, total: usize, ending: &str| {
        let head = json!({"v": 1, "id": id, "op": "result", "params": {"run": "r1"}, "x_pad": ""})
            .to_string();
        let pad = total - head.len() - ending.len();
        let mut line = head[..head.len() - 2].to_owned();
        line.push_str(&"p".repeat(pad));
        line.push_str("\"}");
        line.push_str(ending);
        assert_eq!(line.len(), total);
        line
    };
    // Exactly the limit, line feed included; and with a carriage return before it.
    wire.write(padded("max", MAX_LINE_BYTES, "\n").as_bytes())
        .await;
    assert_eq!(wire.reply("max").await["result"]["status"], "completed");
    wire.write(padded("crlf", MAX_LINE_BYTES, "\r\n").as_bytes())
        .await;
    assert_eq!(wire.reply("crlf").await["result"]["status"], "completed");
    // One byte more is a connection fault: nothing of it is executed and the runtime stops.
    let mut writer = wire.writer.take().unwrap();
    let line = padded("over", MAX_LINE_BYTES + 1, "\n");
    let writing = tokio::spawn(async move {
        let _ = writer.write_all(line.as_bytes()).await;
        writer
    });
    let rest = wire.ended().await;
    assert!(
        rest.iter().all(|message| message["id"] != "over"),
        "{rest:?}"
    );
    drop(writing);
}

#[tokio::test]
async fn input_without_a_line_feed_is_not_buffered_past_the_limit() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let mut writer = wire.writer.take().unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let writing = tokio::spawn({
        let sent = sent.clone();
        async move {
            let chunk = vec![b'a'; 1 << 20];
            for _ in 0..64 {
                if writer.write_all(&chunk).await.is_err() {
                    break;
                }
                sent.fetch_add(chunk.len(), Ordering::SeqCst);
            }
        }
    });
    // The runtime closes the connection once the line is longer than the limit, without
    // waiting for a line feed that never comes.
    wire.ended().await;
    tokio::time::timeout(WAIT, writing).await.unwrap().unwrap();
    let sent = sent.load(Ordering::SeqCst);
    assert!(
        sent <= MAX_LINE_BYTES + (4 << 20),
        "the runtime accepted {sent} bytes of one line"
    );
}

/// What the runtime does with a line: answer it with an error of this code, answer it with a
/// result, ignore it, or close the connection.
#[derive(Debug)]
enum Expect {
    Error(&'static str),
    Ignored,
    Fault,
}

#[tokio::test]
async fn lines_that_are_not_messages_are_answered_ignored_or_close_the_connection() {
    let deep = format!(
        "{{\"v\":1,\"id\":\"deep\",\"op\":\"result\",\"params\":{{\"run\":\"r1\",\"x\":{}{}}}}}",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    let deep_anonymous = format!(
        "{{\"v\":1,\"op\":\"result\",\"params\":{{\"run\":\"r1\",\"x\":{}{}}}}}",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    let cases: Vec<(&str, Vec<u8>, Expect)> = vec![
        ("empty line", b"".to_vec(), Expect::Ignored),
        ("whitespace", b" \t ".to_vec(), Expect::Ignored),
        ("not JSON", b"hello".to_vec(), Expect::Fault),
        ("a JSON array", b"[1,2]".to_vec(), Expect::Fault),
        ("a JSON string", b"\"text\"".to_vec(), Expect::Fault),
        ("invalid UTF-8", b"{\"v\":1,\"id\":\"u\",\"op\":\"result\",\"params\":{\"run\":\"\xff\"}}".to_vec(), Expect::Fault),
        ("a byte order mark", b"\xef\xbb\xbf{\"v\":1,\"id\":\"bom\",\"op\":\"result\",\"params\":{\"run\":\"r1\"}}".to_vec(), Expect::Fault),
        // An unpaired surrogate escape is a JSON text with an id: its request fails at step 7
        // (section 2.6), unless the escape is in the id itself.
        ("an unpaired surrogate", br#"{"v":1,"id":"sur","op":"result","params":{"run":"\ud800"}}"#.to_vec(), Expect::Error("invalid_message")),
        ("an unpaired surrogate in the id", br#"{"v":1,"id":"s\udc00","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Fault),
        ("a raw control character", b"{\"v\":1,\"id\":\"nul\",\"op\":\"result\",\"params\":{\"run\":\"a\x00b\"}}".to_vec(), Expect::Fault),
        ("a number id", br#"{"v":1,"id":5,"op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Fault),
        ("no id", br#"{"v":1,"op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Fault),
        ("a member twice", br#"{"v":1,"id":"twice","id":"other","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Fault),
        // A JSON text, too deep to be a message (section 12, rule 8): its request fails at step 7.
        ("nesting 100 000 deep", deep.into_bytes(), Expect::Error("invalid_message")),
        ("nesting 100 000 deep without an id", deep_anonymous.into_bytes(), Expect::Fault),
        // A missing `v` is a schema violation (`data.path` `/v`), as runtime/tests/host.rs has it.
        ("no v", br#"{"id":"nov","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Error("invalid_message")),
        ("v 2", br#"{"v":2,"id":"v2","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Error("unsupported_version")),
        ("v as a string", br#"{"v":"1","id":"vs","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Error("invalid_message")),
        ("an unknown op", br#"{"v":1,"id":"op","op":"__proto__","params":{}}"#.to_vec(), Expect::Error("unsupported_op")),
        ("an op that is a number", br#"{"v":1,"id":"opn","op":7,"params":{}}"#.to_vec(), Expect::Error("invalid_message")),
        ("no params", br#"{"v":1,"id":"np","op":"result"}"#.to_vec(), Expect::Error("invalid_message")),
        ("params null", br#"{"v":1,"id":"pn","op":"result","params":null}"#.to_vec(), Expect::Error("invalid_message")),
        ("an unknown member", br#"{"v":1,"id":"um","op":"result","params":{"run":"r1"},"extra":1}"#.to_vec(), Expect::Error("invalid_message")),
        ("an unknown param", br#"{"v":1,"id":"up","op":"result","params":{"run":"r1","extra":1}}"#.to_vec(), Expect::Error("invalid_message")),
        ("a huge integer", br#"{"v":1,"id":"hi","op":"events","params":{"run":"r1","after":123456789012345678901234567890}}"#.to_vec(), Expect::Error("invalid_message")),
        ("a negative cursor", br#"{"v":1,"id":"neg","op":"events","params":{"run":"r1","after":-1}}"#.to_vec(), Expect::Error("invalid_message")),
        ("a fractional limit", br#"{"v":1,"id":"frac","op":"events","params":{"run":"r1","after":0,"limit":1.5}}"#.to_vec(), Expect::Error("invalid_message")),
        // An identifier has 1 to 200 printable characters: an empty one cannot be answered.
        ("an empty id", br#"{"v":1,"id":"","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Fault),
        ("an id with a space", br#"{"v":1,"id":"a b","op":"result","params":{"run":"r1"}}"#.to_vec(), Expect::Fault),
        // Identifiers are opaque: one that looks like a path is just an unknown run.
        ("a run id that looks like a path", br#"{"v":1,"id":"slash","op":"result","params":{"run":"../r1"}}"#.to_vec(), Expect::Error("not_found")),
        // A host sends requests only: an `event` from it is a request without an id.
        ("an event from the host", br#"{"v":1,"op":"event","sub":"sub_1","event":{"type":"x_y","run":"r1","seq":1,"ts":"2026-01-01T00:00:00Z"}}"#.to_vec(), Expect::Fault),
        ("a cancel from the host", br#"{"v":1,"id":"c","op":"cancel"}"#.to_vec(), Expect::Error("invalid_message")),
    ];
    let mut failures = Vec::new();
    for (name, line, expect) in cases {
        let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
        wire.hello_ctl().await;
        wire.finished_run("r1", json!(1)).await;
        // The line, then a request that shows whether the connection still serves.
        let mut bytes = line.clone();
        bytes.push(b'\n');
        bytes.extend_from_slice(
            b"{\"v\":1,\"id\":\"probe\",\"op\":\"result\",\"params\":{\"run\":\"r1\"}}\n",
        );
        let writer = wire.writer.as_mut().unwrap();
        let _ = writer.write_all(&bytes).await;
        let _ = writer.flush().await;
        // Read until the probe is answered or the runtime closes the connection.
        let mut output = Vec::new();
        let mut probe = false;
        while let Some(message) = wire.read_line().await {
            probe = message["id"] == "probe";
            output.push(message);
            if probe {
                break;
            }
        }
        if probe {
            output.extend(wire.close().await);
        } else {
            wire.ended().await;
        }
        let others: Vec<&Value> = output
            .iter()
            .filter(|message| message["id"] != "probe")
            .collect();
        let outcome = match (&expect, probe, others.as_slice()) {
            (Expect::Fault, false, []) | (Expect::Ignored, true, []) => None,
            (Expect::Error(code), true, [reply]) => {
                let id = id_of(&line);
                (reply["error"]["code"] != *code || reply["id"] != id).then(|| format!("{reply}"))
            }
            _ => Some(format!("probe answered: {probe}, other output: {others:?}")),
        };
        if let Some(outcome) = outcome {
            failures.push(format!("{name}: expected {expect:?}, got {outcome}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The `id` of a line that has a readable one, as the runtime reads it.
fn id_of(line: &[u8]) -> Value {
    match codec::decode(line, Receiver::RuntimeFromHost) {
        Ok(Some(frame)) => json!(frame.id().unwrap().as_str()),
        Err(rejection) => json!(rejection.reply().expect("an answerable line").id.as_str()),
        Ok(None) => panic!("a blank line has no id"),
    }
}

/// The failure of a run whose `finish` was refused because its result would not fit in one
/// message (section 8.10, revision 1.4): `data.size`, after checking every other member.
fn result_too_large(result: &Value, limit: u64, run: &str) -> u64 {
    assert_eq!(result["status"], "failed", "{run}: {}", result["error"]);
    let error = &result["error"];
    assert_eq!(error["code"], "controller_failed", "{run}: {error}");
    assert_eq!(
        error["data"]["reason"], "result_too_large",
        "{run}: {error}"
    );
    assert_eq!(error["data"]["limit"], limit, "{run}: {error}");
    assert_eq!(
        error["data"]["bound"], "results.result_bytes",
        "{run}: {error}"
    );
    assert_eq!(error["data"]["cause"]["code"], "internal", "{run}: {error}");
    let size = error["data"]["size"].as_u64().expect("data.size");
    assert!(size > limit, "{run}: {error}");
    size
}

/// The result of a run of `ctl` on `wire` that finishes with a JSON string of `bytes` bytes,
/// quotes included.
async fn finish_on_pipe(wire: &mut Wire, run: &str, bytes: usize) -> Value {
    let decide = wire.start_ctl(run).await;
    let output = "x".repeat(bytes - 2);
    wire.decide(&decide, json!({"type": "finish", "output": output}))
        .await;
    wire.ok("result", json!({"run": run, "wait_ms": 30_000}))
        .await
}

/// As [`finish_on_pipe`], over HTTP with a remote controller.
async fn finish_over_http(server: &support::http::Server, run: &str, bytes: usize) -> Value {
    use support::http::{decision, remote_run};
    let started = server.post("/v1/runs", remote_run(run, false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let lease = server.leased().await;
    assert_eq!(lease["request"]["run"], run, "{lease}");
    let output = "x".repeat(bytes - 2);
    let reply = server
        .on_lease(
            lease["lease"].as_str().unwrap(),
            "reply",
            Some(decision(
                &lease["request"],
                json!({"type": "finish", "output": output}),
            )),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    server.settle(run).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_always_fits_the_line_limit_on_both_transports() {
    // The result and the final event carry the output inline, in a line (or body) of at most
    // 16 MiB. An output that fills a decide reply would complete a run whose result could never
    // be read; the engine refuses it at the decision instead, with `controller_failed` and
    // `data.reason` `result_too_large` (section 8.10, revision 1.4), at `results.result_bytes`,
    // which by default is 64 KiB short of a line. The runtime's own output-only check is gone:
    // the engine's bound, measured on the `run.completed` event, decides on both transports.
    let limit = reins_core::engine::ResultLimits::DEFAULT_RESULT_BYTES;
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    // What the result adds to the output: measured once, with an output far over the bound.
    let probe = MAX_LINE_BYTES - 200;
    let size = result_too_large(&finish_on_pipe(&mut wire, "p0", probe).await, limit, "p0");
    let fits = usize::try_from(limit - (size - probe as u64)).unwrap();
    let result = finish_on_pipe(&mut wire, "p1", fits).await;
    assert_eq!(result["status"], "completed", "{}", result["error"]);
    assert_eq!(result["output"].as_str().map(str::len), Some(fits - 2));
    let size = result_too_large(
        &finish_on_pipe(&mut wire, "p2", fits + 1).await,
        limit,
        "p2",
    );
    assert_eq!(size, limit + 1);
    for run in ["p0", "p1", "p2"] {
        // The final event can be read too, in a page of its own if need be.
        let events = wire.ok("events", json!({"run": run, "after": 0})).await;
        let mut after = 0;
        let mut last = Value::Null;
        let mut page = events;
        loop {
            let batch = page["events"].as_array().unwrap().clone();
            if batch.is_empty() {
                break;
            }
            after = batch.last().unwrap()["seq"].as_u64().unwrap();
            last = batch.last().unwrap()["type"].clone();
            page = wire.ok("events", json!({"run": run, "after": after})).await;
        }
        assert!(after > 0, "{run}");
        let expected = if run == "p1" {
            "run.completed"
        } else {
            "run.failed"
        };
        assert_eq!(last, expected, "{run}");
    }

    // The same bound over HTTP, where a reply to a lease and a response body have the limit of
    // a line.
    let server = support::http::Server::start().await;
    server.announce(support::http::worker_provides()).await;
    let size = result_too_large(&finish_over_http(&server, "h0", probe).await, limit, "h0");
    let fits = usize::try_from(limit - (size - probe as u64)).unwrap();
    let result = finish_over_http(&server, "h1", fits).await;
    assert_eq!(result["status"], "completed", "{}", result["error"]);
    assert_eq!(result["output"].as_str().map(str::len), Some(fits - 2));
    let size = result_too_large(
        &finish_over_http(&server, "h2", fits + 1).await,
        limit,
        "h2",
    );
    assert_eq!(size, limit + 1);
    let completed = server.wait_event("h1", "run.completed").await;
    assert_eq!(completed["output"].as_str().map(str::len), Some(fits - 2));
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_always_fits_the_line_limit_on_both_transports() {
    // The error of a `fail` action, or of a controller's error reply, goes into the result and
    // into `run.failed`. A decide reply that fills a line would otherwise end the run with a
    // result and a final event that could never be written, and a host reading `events` until
    // the run ends would never see it end. The engine bounds the failure as it bounds a `finish`
    // (section 8.10, revision 1.4): `controller_failed`, `data.reason` `result_too_large`, and as
    // `data.cause` the controller's error without its data.
    let limit = reins_core::engine::ResultLimits::DEFAULT_RESULT_BYTES;
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let decide = wire.start_ctl("f1").await;
    wire.decide(&decide, line_filling_fail()).await;
    let result = wire
        .ok("result", json!({"run": "f1", "wait_ms": 30_000}))
        .await;
    failure_too_large(&result, limit, "f1", "x_big");
    let decide = wire.start_ctl("f2").await;
    wire.send(&line_filling_error(&decide["id"])).await;
    let result = wire
        .ok("result", json!({"run": "f2", "wait_ms": 30_000}))
        .await;
    failure_too_large(&result, limit, "f2", "internal");
    for run in ["f1", "f2"] {
        // A host that reads events until the run ends sees it end.
        let mut after = 0;
        let mut last = Value::Null;
        loop {
            let page = wire.ok("events", json!({"run": run, "after": after})).await;
            let batch = page["events"].as_array().unwrap().clone();
            if batch.is_empty() {
                break;
            }
            after = batch.last().unwrap()["seq"].as_u64().unwrap();
            last = batch.last().unwrap()["type"].clone();
        }
        assert_eq!(last, "run.failed", "{run}");
    }

    // The same over HTTP, where a reply to a lease has the limit of a line.
    let server = support::http::Server::start().await;
    server.announce(support::http::worker_provides()).await;
    for (run, code) in [("h1", "x_big"), ("h2", "internal")] {
        let started = server
            .post("/v1/runs", support::http::remote_run(run, false))
            .await;
        assert_eq!(started.status, 200, "{:?}", started.json());
        let lease = server.leased().await;
        assert_eq!(lease["request"]["run"], run, "{lease}");
        let body = if code == "x_big" {
            support::http::decision(&lease["request"], line_filling_fail())
        } else {
            line_filling_error(&lease["request"]["id"])
        };
        let reply = server
            .on_lease(lease["lease"].as_str().unwrap(), "reply", Some(body))
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        failure_too_large(&server.settle(run).await, limit, run, code);
        let failed = server.wait_event(run, "run.failed").await;
        assert_eq!(
            failed["error"]["data"]["reason"], "result_too_large",
            "{run}"
        );
    }
    server.stop().await;
}

/// A `fail` action whose error data fills a decide reply to about 100 bytes short of a line.
fn line_filling_fail() -> Value {
    json!({"type": "fail", "error": {
        "code": "x_big", "message": "m",
        "data": {"s": "A".repeat(MAX_LINE_BYTES - 200)}
    }})
}

/// An error reply to the decide request `id` whose message fills it to about 100 bytes short
/// of a line.
fn line_filling_error(id: &Value) -> Value {
    json!({"v": 1, "id": id, "error": {
        "code": "internal", "message": "M".repeat(MAX_LINE_BYTES - 200)
    }})
}

/// The failure of a run whose controller's failure was replaced because its result would not
/// fit in one message (section 8.10, revision 1.4); `code` is the controller's error code.
fn failure_too_large(result: &Value, limit: u64, run: &str, code: &str) {
    assert_eq!(result["status"], "failed", "{run}: {}", result["error"]);
    let error = &result["error"];
    assert_eq!(error["code"], "controller_failed", "{run}");
    assert_eq!(error["data"]["reason"], "result_too_large", "{run}");
    assert_eq!(error["data"]["limit"], limit, "{run}");
    assert_eq!(error["data"]["bound"], "results.result_bytes", "{run}");
    assert!(error["data"]["size"].as_u64().unwrap() > limit, "{run}");
    let cause = &error["data"]["cause"];
    assert_eq!(cause["code"], code, "{run}");
    assert!(cause.get("data").is_none(), "{run}");
    assert!(cause["message"].as_str().unwrap().len() <= 4_096, "{run}");
    assert!(result.to_string().len() < 65_536, "{run}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_result_bound_of_the_settings_reaches_the_engine() {
    // `results.result_bytes` at its lowest, 1 MiB: an output of 1 MiB no longer fits.
    let mut settings = Settings::default();
    settings.results.result_bytes = 1_048_576;
    let mut wire = Wire::open(RuntimeOptions::new(settings), 1 << 20);
    wire.hello_ctl().await;
    let result = finish_on_pipe(&mut wire, "small", 64 * 1024).await;
    assert_eq!(result["status"], "completed", "{}", result["error"]);
    let result = finish_on_pipe(&mut wire, "large", 1_048_576).await;
    result_too_large(&result, 1_048_576, "large");
}

#[tokio::test]
async fn a_message_nests_128_levels_and_a_deeper_request_fails_alone() {
    // Section 12, rule 8: a free-form value may nest 100 levels, the value itself included, and
    // a message 128, the message itself included. A `start` nests three levels (the message,
    // `params`, `task`) around its input, so an input of 125 levels makes a message of 128.
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    for (levels, outcome) in [
        (99, "accepted"),
        (100, "accepted"),
        (101, "too_deep"),
        (125, "too_deep"),
        (126, "not_read"),
        (127, "not_read"),
    ] {
        let mut params = hosted(&format!("deep{levels}"), json!({}));
        params["task"]["input"] = json!("INPUT");
        let line = json!({"v": 1, "id": format!("s{levels}"), "op": "start", "params": params})
            .to_string()
            .replace(
                "\"INPUT\"",
                &format!("{}{}", "[".repeat(levels), "]".repeat(levels)),
            );
        wire.write(format!("{line}\n").as_bytes()).await;
        let reply = wire.reply(&format!("s{levels}")).await;
        match outcome {
            "accepted" => assert!(reply.get("result").is_some(), "{levels}: {reply}"),
            "too_deep" => {
                // Refused where the value enters: the path is within the params, at the first
                // array of level 101.
                let error = &reply["error"];
                assert_eq!(error["code"], "invalid_message", "{levels}: {reply}");
                assert_eq!(error["data"]["reason"], "too_deep", "{levels}: {reply}");
                assert_eq!(error["data"]["limit"], 100, "{levels}: {reply}");
                assert_eq!(
                    error["data"]["path"],
                    json!(format!("/task/input{}", "/0".repeat(100))),
                    "{levels}"
                );
            }
            _ => {
                // A message deeper than 128 levels is not read: the path is within the message,
                // at the first array of level 129 (the input is level 4).
                let (code, path) = code_and(&reply["error"], "path");
                assert_eq!(code, "invalid_message", "{levels}: {reply}");
                assert_eq!(
                    path,
                    json!(format!("/params/task/input{}", "/0".repeat(125))),
                    "{levels}"
                );
            }
        }
    }
    // The connection goes on.
    for refused in ["deep101", "deep126"] {
        let error = wire.err("result", json!({"run": refused})).await;
        assert_eq!(error["code"], "not_found", "{error}");
    }
    let result = wire.ok("result", json!({"run": "deep100"})).await;
    assert_eq!(result["status"], "running", "{result}");
}

#[tokio::test]
async fn a_string_with_an_unpaired_surrogate_fails_its_request_and_the_connection_stays() {
    let mut wire = Wire::open(RuntimeOptions::new(Settings::default()), 1 << 20);
    wire.hello_ctl().await;
    let decide = wire.start_ctl("r1").await;
    // What `JSON.stringify` writes for a string that ends inside a surrogate pair.
    wire.write(
        b"{\"v\":1,\"id\":\"g1\",\"op\":\"signal\",\"params\":{\"run\":\"r1\",\"input\":{\"text\":\"abc\\ud83d\"}}}\n",
    )
    .await;
    let reply = wire.reply("g1").await;
    let (code, path) = code_and(&reply["error"], "path");
    assert_eq!(
        (code.as_str(), path),
        ("invalid_message", json!("/params/input/text")),
        "{reply}"
    );
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unpaired surrogate"),
        "{reply}"
    );
    // The connection, and the run, go on.
    wire.decide(&decide, json!({"type": "finish", "output": "still here"}))
        .await;
    let result = wire
        .ok("result", json!({"run": "r1", "wait_ms": 10_000}))
        .await;
    assert_eq!(result["output"], "still here", "{result}");
    let events = wire.ok("events", json!({"run": "r1", "after": 0})).await;
    assert!(
        !events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["type"] == "signal.accepted"),
        "{events}"
    );
    wire.close().await;
}

fn code_and(error: &Value, member: &str) -> (String, Value) {
    (
        error["code"].as_str().unwrap_or_default().to_owned(),
        error["data"][member].clone(),
    )
}

fn plain_tool(name: &str) -> Value {
    json!({
        "name": name,
        "description": "A test tool.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": true,
    })
}

#[tokio::test]
async fn every_error_of_section_8_is_produced_where_the_spec_says() {
    let probe = Probe::new();
    let store: Arc<dyn Store> = probe.clone();
    let mut wire = Wire::with_store(&store);
    let hello = |protocol: Value, capabilities: Value| {
        json!({
            "protocol": protocol,
            "host": {"name": "adversarial-host", "version": "0.0.1"},
            "capabilities": capabilities,
            "provides": {"controllers": [{"name": "ctl"}], "tools": [plain_tool("t")]},
        })
    };

    // 8.1: everything before hello.
    let error = wire.err("result", json!({"run": "r1"})).await;
    assert_eq!(
        code_and(&error, "reason"),
        ("conflict".into(), json!("hello_required"))
    );
    // 8.2: no common version; then a hello without `signal`; then a second hello.
    let error = wire
        .err("hello", hello(json!({"min": 2, "max": 3}), json!([])))
        .await;
    assert_eq!(
        code_and(&error, "supported"),
        ("unsupported_version".into(), json!({"min": 1, "max": 1}))
    );
    let without_signal = json!([
        "model",
        "tool",
        "finish",
        "fail",
        "input",
        "checkpoint",
        "emit",
        "verify",
        "workspaces",
        "budget"
    ]);
    wire.ok(
        "hello",
        hello(json!({"min": 1, "max": 1}), without_signal.clone()),
    )
    .await;
    let error = wire
        .err("hello", hello(json!({"min": 1, "max": 1}), without_signal))
        .await;
    assert_eq!(
        code_and(&error, "reason"),
        ("conflict".into(), json!("hello_repeated"))
    );

    // 8.1: the errors common to every operation.
    let error = wire.err("frobnicate", json!({})).await;
    assert_eq!(
        code_and(&error, "op"),
        ("unsupported_op".into(), json!("frobnicate"))
    );
    let error = wire.err("start", json!({"run": "r0"})).await;
    assert_eq!(error["code"], "invalid_message", "{error}");
    for (op, params) in [
        ("events", json!({"run": "nothing", "after": 0})),
        ("subscribe", json!({"run": "nothing", "after": 0})),
        ("signal", json!({"run": "nothing", "input": 1})),
        (
            "resolve",
            json!({"run": "nothing", "request": "req_1", "response": {"decision": "allow"}}),
        ),
        ("cancel", json!({"run": "nothing"})),
        ("resume", json!({"run": "nothing"})),
        ("result", json!({"run": "nothing"})),
        ("artifact", json!({"run": "nothing", "ref": "log_1"})),
    ] {
        let error = wire.err(op, params).await;
        assert_eq!(
            code_and(&error, "run"),
            ("not_found".into(), json!("nothing")),
            "{op}: {error}"
        );
    }

    // 8.3: start.
    let first = wire.start_ctl("r1").await;
    // 8.1: internal, when the store fails.
    probe.fail_events.store(true, Ordering::SeqCst);
    let error = wire.err("events", json!({"run": "r1", "after": 0})).await;
    probe.fail_events.store(false, Ordering::SeqCst);
    assert_eq!(error["code"], "internal", "{error}");
    assert_eq!(error["retryable"], true, "{error}");
    let error = wire.err("start", hosted("r1", json!({}))).await;
    assert_eq!(
        code_and(&error, "reason"),
        ("conflict".into(), json!("run_exists"))
    );
    let mut unknown = hosted("r2", json!({}));
    unknown["config"]["controller"]["name"] = json!("nobody");
    let error = wire.err("start", unknown).await;
    assert_eq!(
        code_and(&error, "stage"),
        ("validation_failed".into(), json!("config")),
        "{error}"
    );
    let mut container = hosted("r3", json!({}));
    container["task"]["workspace"] = json!({"kind": "x_container", "options": {"image": "none"}});
    let error = wire.err("start", container).await;
    assert_eq!(error["code"], "isolation_unavailable", "{error}");
    let mut missing = hosted("r4", json!({}));
    missing["task"]["workspace"] =
        json!({"kind": "local", "root": "/nonexistent/reins-adversarial-host"});
    let error = wire.err("start", missing).await;
    assert_eq!(
        code_and(&error, "stage"),
        ("validation_failed".into(), json!("config")),
        "{error}"
    );
    for run in ["r2", "r3", "r4"] {
        assert!(
            store.load(&run_id(run)).await.unwrap().is_none(),
            "{run} exists"
        );
    }

    // 8.6: signal to a run whose controller did not negotiate `signal`.
    let error = wire.err("signal", json!({"run": "r1", "input": 1})).await;
    assert_eq!(error["code"], "unsupported_capability", "{error}");

    // 8.7: resolve, every row of the table.
    wire.send(&json!({"v": 1, "id": first["id"], "state": {}, "action": {"type": "input", "prompt": "A number?", "schema": {"type": "integer"}}}))
        .await;
    let pending = wire
        .ok("result", json!({"run": "r1", "wait_ms": 10_000}))
        .await["pending"][0]["id"]
        .clone();
    let resolve =
        |value: Value| json!({"run": "r1", "request": pending, "response": {"value": value}});
    let error = wire.err("resolve", resolve(json!("three"))).await;
    assert_eq!(
        code_and(&error, "stage"),
        ("validation_failed".into(), json!("response")),
        "{error}"
    );
    let error = wire
        .err(
            "resolve",
            json!({"run": "r1", "request": pending, "response": {"decision": "allow"}}),
        )
        .await;
    assert_eq!(
        code_and(&error, "stage"),
        ("validation_failed".into(), json!("response")),
        "{error}"
    );
    wire.ok("resolve", resolve(json!(3))).await;
    let error = wire.err("resolve", resolve(json!(3))).await;
    assert_eq!(error["code"], "already_resolved", "{error}");
    let error = wire.err("resolve", resolve(json!(4))).await;
    assert_eq!(
        code_and(&error, "state"),
        ("request_not_pending".into(), json!("resolved")),
        "{error}"
    );
    let error = wire
        .err(
            "resolve",
            json!({"run": "r1", "request": "req_none", "response": {"value": 1}}),
        )
        .await;
    assert_eq!(error["code"], "not_found", "{error}");
    // An input that expires.
    let second = wire
        .take(|message| message["op"] == "decide" && message["run"] == "r1")
        .await;
    wire.send(&json!({"v": 1, "id": second["id"], "state": {}, "action": {"type": "input", "prompt": "Quick?", "deadline_ms": 1}}))
        .await;
    let expiring = loop {
        let result = wire.ok("result", json!({"run": "r1"})).await;
        if let Some(request) = result["pending"]
            .as_array()
            .and_then(|pending| pending.first())
        {
            break request["id"].clone();
        }
        let events = wire
            .ok("events", json!({"run": "r1", "after": 0, "limit": 1000}))
            .await;
        if let Some(event) = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "input.requested" && event["id"] != pending)
        {
            break event["id"].clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let error = wire
        .err(
            "resolve",
            json!({"run": "r1", "request": expiring, "response": {"value": 1}}),
        )
        .await;
    assert_eq!(
        code_and(&error, "state"),
        ("request_not_pending".into(), json!("expired")),
        "{error}"
    );
    // An approval whose run ended.
    let config = json!({"tools": ["t"], "policy": {"default": "deny", "rules": [{"tool": "t", "decision": "defer"}]}});
    wire.ok("start", hosted("r5", config)).await;
    let decide = wire
        .take(|message| message["op"] == "decide" && message["run"] == "r5")
        .await;
    wire.decide(&decide, json!({"type": "tool", "name": "t", "args": {}}))
        .await;
    let approval = loop {
        let result = wire
            .ok("result", json!({"run": "r5", "wait_ms": 200}))
            .await;
        if result["status"] == "awaiting_approval" {
            break result["pending"][0]["id"].clone();
        }
    };
    wire.ok("cancel", json!({"run": "r5"})).await;
    let error = wire
        .err(
            "resolve",
            json!({"run": "r5", "request": approval, "response": {"decision": "allow"}}),
        )
        .await;
    assert_eq!(
        code_and(&error, "state"),
        ("request_not_pending".into(), json!("invalidated")),
        "{error}"
    );

    // 8.11: artifact.
    let artifact = ArtifactRecord::new(ArtifactKind::Text, None, b"0123456789".to_vec());
    let reference = artifact.descriptor.reference.as_str().to_owned();
    store.put_artifact(&run_id("r1"), artifact).await.unwrap();
    let end = wire
        .ok(
            "artifact",
            json!({"run": "r1", "ref": reference, "offset": 10}),
        )
        .await;
    assert_eq!(
        (end["eof"].clone(), end["content"].clone()),
        (json!(true), json!(""))
    );
    let error = wire
        .err(
            "artifact",
            json!({"run": "r1", "ref": reference, "offset": 11}),
        )
        .await;
    assert_eq!(error["code"], "invalid_message", "{error}");
    let error = wire
        .err("artifact", json!({"run": "r5", "ref": reference}))
        .await;
    assert_eq!(
        error["code"], "not_found",
        "another run's artifact: {error}"
    );
    let error = wire
        .err(
            "artifact",
            json!({"run": "r1", "ref": "text_0000000000000000"}),
        )
        .await;
    assert_eq!(error["code"], "not_found", "{error}");

    // 8.5: unsubscribe of a sub never issued.
    let error = wire.err("unsubscribe", json!({"sub": "sub_none"})).await;
    assert_eq!(
        code_and(&error, "sub"),
        ("not_found".into(), json!("sub_none"))
    );

    // A second connection on the same store, with `signal`.
    let mut other = Wire::with_store(&store);
    other.hello_ctl().await;
    // 8.9: resume of a run another live process owns.
    let error = other.err("resume", json!({"run": "r1"})).await;
    assert_eq!(
        code_and(&error, "reason"),
        ("conflict".into(), json!("run_owned")),
        "{error}"
    );
    // 8.6: signal to a run in a final state.
    other.finished_run("r6", json!(6)).await;
    let error = other.err("signal", json!({"run": "r6", "input": 1})).await;
    assert_eq!(
        code_and(&error, "reason"),
        ("conflict".into(), json!("run_final")),
        "{error}"
    );
    assert_eq!(error["data"]["status"], "completed");
    let accepted = other.ok("start", hosted("r7", json!({}))).await;
    assert_eq!(accepted["status"], "running");
    other
        .ok("signal", json!({"run": "r7", "input": {"stop": true}}))
        .await;
    other.close().await;
    wire.close().await;
}
