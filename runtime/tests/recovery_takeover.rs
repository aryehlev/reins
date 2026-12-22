//! Recovery at startup finishes its job (section 10.3, revision 1.4): a runtime started with
//! `--recover` takes over at once the runs of a process that is proven to have ended (the owner
//! locks of SQLite), retries once, when their leases lapse, the runs of an owner whose state is
//! unknown, and leaves the runs of a live owner to it. `conflict` `run_owned` carries
//! `data.retry_after_ms`.

mod support;

use std::sync::Arc;
use std::time::Duration;

use reins_core::store::{MemoryStore, Store};
use reins_core::time::{Clock, ManualClock, SystemClock};
use reins_protocol::ident::RunId;
use reins_runtime::{serve, RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The engine's watch interval: how long after a lease's expiry the retry reads the run again.
const MARGIN_MS: u64 = reins_core::engine::DEFAULT_WATCH_MS;

/// The lease the tests leave behind for an owner whose state the memory store cannot know.
const LEASE_MS: u64 = 5_000;

fn controller() -> Value {
    json!({"controllers": [{"name": "ctl"}]})
}

fn host_run(run: &str) -> Value {
    start_params(
        run,
        json!({}),
        json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}}),
        None,
    )
}

/// A run `r1` that waits for its first decision in `store`, held by the owner `engine_gone`
/// until `LEASE_MS` after `now`: the lease a process leaves behind when it dies without a proof.
async fn run_of_a_vanished_owner(store: &Arc<dyn Store>, now: u64) {
    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello(controller()).await;
    first.ok("start", host_run("r1")).await;
    let decide = first.next_request().await;
    assert_eq!(decide["op"], "decide");
    first.close().await;
    let run: RunId = "r1".parse().unwrap();
    store
        .acquire(&run, "engine_gone", now, now + LEASE_MS)
        .await
        .unwrap();
}

fn options(store: &Arc<dyn Store>, clock: &Arc<ManualClock>, recover: bool) -> RuntimeOptions {
    let settings = Settings {
        recover,
        ..Settings::default()
    };
    RuntimeOptions::new(settings)
        .with_store(store.clone())
        .with_clock(clock.clone())
}

#[tokio::test]
async fn a_run_held_by_an_owner_of_unknown_state_is_recovered_once_its_lease_lapses() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let now = SystemClock.now_ms();
    run_of_a_vanished_owner(&store, now).await;
    let clock = Arc::new(ManualClock::new(now));
    let host = Host::with(options(&store, &clock, true));
    host.hello(controller()).await;
    // The lease is honoured while it lasts.
    assert!(host
        .try_next_request(Duration::from_millis(300))
        .await
        .is_none());
    clock.advance(LEASE_MS - 1);
    assert!(host
        .try_next_request(Duration::from_millis(200))
        .await
        .is_none());
    // Then the run is recovered without anyone calling `resume`.
    clock.advance(1 + MARGIN_MS);
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide");
    assert_eq!(decide["run"], "r1");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "late"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    let types = Host::types(&host.events("r1").await);
    assert_eq!(
        types.iter().filter(|kind| *kind == "run.resumed").count(),
        1,
        "{types:?}"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_run_whose_owner_renews_its_lease_is_left_to_it() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let now = SystemClock.now_ms();
    run_of_a_vanished_owner(&store, now).await;
    let clock = Arc::new(ManualClock::new(now));
    let host = Host::with(options(&store, &clock, true));
    host.hello(controller()).await;
    // The owner is alive after all: it renews before its lease lapses.
    let run: RunId = "r1".parse().unwrap();
    store
        .acquire(&run, "engine_gone", now, now + 60_000)
        .await
        .unwrap();
    clock.advance(LEASE_MS + MARGIN_MS);
    assert!(host
        .try_next_request(Duration::from_millis(500))
        .await
        .is_none());
    let head = store.head(&run).await.unwrap().unwrap();
    assert_eq!(head.lease.unwrap().owner, "engine_gone");
    // A host that asks is told when to ask again.
    let error = host.err("resume", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["data"]["reason"], "run_owned");
    assert_eq!(
        error["data"]["retry_after_ms"],
        60_000 - LEASE_MS - MARGIN_MS
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_run_another_process_took_meanwhile_is_left_to_it() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let now = SystemClock.now_ms();
    run_of_a_vanished_owner(&store, now).await;
    let clock = Arc::new(ManualClock::new(now));
    let host = Host::with(options(&store, &clock, true));
    host.hello(controller()).await;
    clock.advance(LEASE_MS);
    let run: RunId = "r1".parse().unwrap();
    store
        .acquire(
            &run,
            "engine_other",
            now + LEASE_MS,
            now + LEASE_MS + 60_000,
        )
        .await
        .unwrap();
    clock.advance(MARGIN_MS);
    assert!(host
        .try_next_request(Duration::from_millis(500))
        .await
        .is_none());
    let head = store.head(&run).await.unwrap().unwrap();
    assert_eq!(head.lease.unwrap().owner, "engine_other");
    host.close().await;
    host.assert_clean();
}

/// `hello` is the first exchange of the connection (section 3.2): a recovered run asks the host
/// only after the reply, however fast the recovery is. The connection is served on the thread of
/// the test, as the program serves it on its main thread, so that the recovery begins on another
/// one at once; the cores are busy, so that this thread is interrupted anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reply_to_hello_comes_before_the_requests_of_recovered_runs() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let base = json!(["model", "tool", "finish", "fail"]);
    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello_with(base.clone(), controller()).await;
    first.ok("start", host_run("r1")).await;
    first.next_request().await;
    first.close().await;
    let busy = Arc::new(());
    for _ in 0..std::thread::available_parallelism().map_or(4, usize::from) {
        let busy = Arc::downgrade(&busy);
        std::thread::spawn(move || while busy.strong_count() > 0 {});
    }
    for _ in 0..100 {
        let settings = Settings {
            recover: true,
            ..Settings::default()
        };
        let options = RuntimeOptions::new(settings).with_store(store.clone());
        let (host, runtime) = tokio::io::duplex(1 << 20);
        let (reader, writer) = tokio::io::split(runtime);
        let capabilities = base.clone();
        let asking = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(host);
            let hello = json!({"v": 1, "id": "h1", "op": "hello", "params": {
                "protocol": {"min": 1, "max": 1},
                "host": {"name": "test-host", "version": "0.0.1"},
                "capabilities": capabilities,
                "provides": controller(),
            }});
            let hello = format!("{hello}\n");
            writer.write_all(hello.as_bytes()).await.unwrap();
            let mut lines = BufReader::new(reader).lines();
            let one = lines.next_line().await.unwrap().unwrap();
            let two = lines.next_line().await.unwrap().unwrap();
            [one, two].map(|line| serde_json::from_str::<Value>(&line).unwrap())
        });
        let (_, lines) = tokio::join!(serve(reader, writer, options), asking);
        let [reply, decide] = lines.unwrap();
        assert!(reply.get("result").is_some(), "{reply}");
        assert_eq!(decide["op"], "decide", "{decide}");
    }
}

#[tokio::test]
async fn run_owned_carries_retry_after_ms() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let now = SystemClock.now_ms();
    run_of_a_vanished_owner(&store, now).await;
    let clock = Arc::new(ManualClock::new(now));
    let host = Host::with(options(&store, &clock, false));
    host.hello(controller()).await;
    let error = host.err("resume", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["data"]["reason"], "run_owned");
    assert_eq!(error["data"]["run"], "r1");
    assert_eq!(error["data"]["retry_after_ms"], LEASE_MS);
    clock.advance(1_500);
    let error = host
        .err("signal", json!({"run": "r1", "input": {"nudge": true}}))
        .await;
    assert_eq!(error["data"]["reason"], "run_owned", "{error}");
    assert_eq!(error["data"]["retry_after_ms"], LEASE_MS - 1_500);
    // Once the lease lapsed, the run is this process's to take.
    clock.advance(LEASE_MS);
    host.ok("resume", json!({"run": "r1"})).await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide");
    host.close().await;
    host.assert_clean();
}

/// The runtime binary on SQLite with the default lease: a run blocked in a host tool, the
/// process killed, and a new process with `--recover` that takes the run over at once, because
/// the owner lock proves its owner ended.
#[cfg(unix)]
mod binary {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use reins_protocol::codec::{self, Receiver};
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
    use tokio::process::{Child, ChildStdin, ChildStdout, Command};

    /// The bound of the takeover: well below the default lease of 60 s.
    const TAKEOVER: Duration = Duration::from_secs(3);
    const WAIT: Duration = Duration::from_secs(20);

    struct Process {
        child: Child,
        stdin: ChildStdin,
        stdout: Lines<BufReader<ChildStdout>>,
        counter: u64,
        /// Where its diagnostics go.
        log: std::path::PathBuf,
        /// The lines it wrote.
        lines: Vec<String>,
    }

    impl Process {
        fn spawn(store: &str, state: &str, recover: bool) -> Process {
            let mut command = Command::new(env!("CARGO_BIN_EXE_reins-runtime"));
            command.args(["--store", store, "--state-dir", state, "--log"]);
            if recover {
                command.arg("--recover");
            }
            let log = std::path::PathBuf::from(format!("{state}.log"));
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(&log).unwrap())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
            Process {
                child,
                stdin,
                stdout,
                counter: 0,
                log,
                lines: Vec::new(),
            }
        }

        /// What the process wrote so far, for a failure.
        fn said(&self) -> String {
            let log = std::fs::read_to_string(&self.log).unwrap();
            format!("{:#?}\n{log}", self.lines)
        }

        async fn send(&mut self, message: Value) {
            self.stdin
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
            self.stdin.flush().await.unwrap();
        }

        async fn next_within(&mut self, wait: Duration) -> Option<Value> {
            let line = tokio::time::timeout(wait, self.stdout.next_line())
                .await
                .ok()?
                .unwrap()
                .expect("the output is open");
            self.lines.push(line.clone());
            match codec::decode(line.as_bytes(), Receiver::Host) {
                Ok(Some(_)) => Some(serde_json::from_str(&line).unwrap()),
                other => panic!("not a protocol message: {line:?} ({:?})", other.err()),
            }
        }

        async fn next(&mut self) -> Value {
            self.next_within(WAIT)
                .await
                .expect("a line from the runtime")
        }

        /// The next request of the runtime about `run` (a decide or an invoke), if one comes
        /// within `wait`.
        async fn request_within(&mut self, run: &str, wait: Duration) -> Option<Value> {
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                let message = self.next_within(left).await?;
                if message.get("op").is_some() && message["op"] != "event" && message["run"] == run
                {
                    return Some(message);
                }
            }
        }

        async fn call(&mut self, op: &str, params: Value) -> Value {
            self.counter += 1;
            let id = format!("h{}", self.counter);
            self.send(json!({"v": 1, "id": id, "op": op, "params": params}))
                .await;
            loop {
                let message = self.next().await;
                if message["id"] == id && message.get("op").is_none() {
                    return message;
                }
            }
        }

        async fn hello(&mut self) {
            let reply = self
                .call(
                    "hello",
                    json!({
                        "protocol": {"min": 1, "max": 1},
                        "host": {"name": "test-host", "version": "0.0.1"},
                        "capabilities": ["model", "tool", "finish", "fail"],
                        "provides": {
                            "controllers": [{"name": "ctl"}],
                            "tools": [{
                                "name": "slow",
                                "description": "A host tool that takes its time.",
                                "input_schema": {"type": "object"},
                                "effects": [],
                                "idempotent": false,
                            }],
                        },
                    }),
                )
                .await;
            assert_eq!(reply["result"]["protocol"], 1, "{reply}");
        }

        async fn kill(mut self) {
            self.child.start_kill().unwrap();
            let _ = tokio::time::timeout(WAIT, self.child.wait()).await;
        }

        /// Answer what the runtime asks about `run` until it ends; `request` is the first
        /// question. The tool answers, the controller finishes as soon as it is asked.
        async fn complete(&mut self, run: &str, mut request: Value) -> Value {
            loop {
                if request["op"] == "decide" {
                    self.send(json!({"v": 1, "id": request["id"], "state": {}, "action": {"type": "finish", "output": "done"}}))
                        .await;
                    break;
                }
                assert_eq!(request["op"], "invoke", "{request}");
                self.send(json!({"v": 1, "id": request["id"], "value": {"ok": true}}))
                    .await;
                request = self.request_within(run, WAIT).await.expect("a request");
            }
            let result = self
                .call("result", json!({"run": run, "wait_ms": 10_000}))
                .await;
            result["result"].clone()
        }

        async fn events(&mut self, run: &str) -> Vec<Value> {
            let reply = self
                .call("events", json!({"run": run, "after": 0, "limit": 1000}))
                .await;
            reply["result"]["events"].as_array().unwrap().clone()
        }
    }

    fn start(run: &str) -> Value {
        json!({
            "run": run,
            "task": {"input": {"goal": "test"}},
            "config": {
                "version": 1,
                "controller": {"kind": "host", "name": "ctl"},
                "tools": ["slow"],
                "policy": {"default": "allow"},
            },
        })
    }

    /// Where the first process is killed: with the tool call in flight (the decision and the
    /// call's start are durable), with the next decide in flight (the tool's completion is
    /// durable), and right after the controller's answer was written (the decide commit may or
    /// may not be durable).
    #[derive(Clone, Copy, Debug)]
    enum KillAt {
        Invoke,
        NextDecide,
        AfterAnswer,
    }

    struct Dir {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        store: String,
        state: String,
    }

    fn dir() -> Dir {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runs.db");
        let store = format!("sqlite:{}", db.display());
        let state = dir.path().join("state").to_str().unwrap().to_owned();
        Dir {
            _dir: dir,
            db,
            store,
            state,
        }
    }

    /// Start `r1` in a first process and kill it at `at`.
    async fn killed(dir: &Dir, at: KillAt) {
        let mut first = Process::spawn(&dir.store, &dir.state, false);
        first.hello().await;
        let started = first.call("start", start("r1")).await;
        assert!(started.get("result").is_some(), "{started}");
        let decide = first.request_within("r1", WAIT).await.unwrap();
        assert_eq!(decide["op"], "decide");
        first
            .send(json!({"v": 1, "id": decide["id"], "state": {}, "action": {"type": "tool", "name": "slow", "args": {}}}))
            .await;
        let invoke = first.request_within("r1", WAIT).await.unwrap();
        assert_eq!(invoke["op"], "invoke", "{invoke}");
        match at {
            KillAt::Invoke => {}
            KillAt::NextDecide | KillAt::AfterAnswer => {
                first
                    .send(json!({"v": 1, "id": invoke["id"], "value": {"ok": true}}))
                    .await;
                let next = first.request_within("r1", WAIT).await.unwrap();
                assert_eq!(next["op"], "decide", "{next}");
                if let KillAt::AfterAnswer = at {
                    first
                        .send(json!({"v": 1, "id": next["id"], "state": {}, "action": {"type": "finish", "output": "done"}}))
                        .await;
                }
            }
        }
        first.kill().await;
    }

    async fn taken_over_at_once(at: KillAt) {
        let dir = dir();
        killed(&dir, at).await;
        let started = Instant::now();
        let mut second = Process::spawn(&dir.store, &dir.state, true);
        second.hello().await;
        let request = second.request_within("r1", TAKEOVER).await;
        let result = match request {
            Some(request) => {
                assert!(started.elapsed() < TAKEOVER);
                let events = second.events("r1").await;
                assert!(
                    events.iter().any(|event| event["type"] == "run.resumed"),
                    "{at:?}: {events:?}"
                );
                second.complete("r1", request).await
            }
            // Only the answer of the last kill point can have ended the run before the kill.
            None => {
                let ended = matches!(at, KillAt::AfterAnswer);
                assert!(ended, "{at:?}: not taken over: {}", second.said());
                second.call("result", json!({"run": "r1"})).await["result"].clone()
            }
        };
        assert_eq!(result["status"], "completed", "{at:?}: {result}");
        assert_eq!(result["output"], "done");
        second.kill().await;
    }

    #[tokio::test]
    async fn a_killed_runtime_s_run_is_taken_over_at_once() {
        taken_over_at_once(KillAt::Invoke).await;
    }

    #[tokio::test]
    async fn the_takeover_completes_the_run_wherever_the_tool_step_was_killed() {
        for at in [KillAt::NextDecide, KillAt::AfterAnswer] {
            taken_over_at_once(at).await;
        }
    }

    /// Without the proof (the owner locks are gone), the lease of the killed process is
    /// honoured: nothing is taken over within the bound. This is what the takeover saves.
    #[tokio::test]
    async fn without_the_owner_locks_the_lease_is_honoured() {
        let dir = dir();
        killed(&dir, KillAt::Invoke).await;
        let mut owners = std::fs::canonicalize(&dir.db).unwrap().into_os_string();
        owners.push(".owners");
        let owners = std::path::PathBuf::from(owners);
        assert!(owners.is_dir(), "{}", owners.display());
        std::fs::remove_dir_all(&owners).unwrap();
        let mut second = Process::spawn(&dir.store, &dir.state, true);
        second.hello().await;
        assert!(second.request_within("r1", TAKEOVER).await.is_none());
        let resumed = second.call("resume", json!({"run": "r1"})).await;
        assert_eq!(resumed["error"]["data"]["reason"], "run_owned", "{resumed}");
        let retry = resumed["error"]["data"]["retry_after_ms"].as_u64().unwrap();
        assert!(retry > 50_000 && retry <= 60_000, "{retry}");
        second.kill().await;
    }
}
