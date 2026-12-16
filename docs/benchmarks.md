# Benchmarks

What the benchmarks of this repository measure, how, and the numbers of one run on one machine. Every
benchmark uses deterministic fixtures: scripted or replayed models, tools that wait for cancellation and a small
corpus of disposable Python repositories. Nothing calls a live model or the network, and no API key is read. The
live evaluations of section 5 are described, not run.

The numbers in section 4 are **one run on one machine** (a shared virtual machine, while other builds ran on it).
They show orders of magnitude and the relative cost of each path. They are not a performance guarantee or a
comparison with other systems.

## 1. Running

```sh
bench/run.sh                 # release build of reins-runtime and reins-bench, then every bench
bench/run.sh --no-build      # use the binaries already built
bench/run.sh --out DIR       # write somewhere other than bench/out
```

What `run.sh` needs: cargo and rustc 1.88 or later, Go 1.24 or later (`/usr/local/go/bin/go` when it exists,
otherwise `GO` or `go` on `PATH`; it builds with `GOTOOLCHAIN=local GOFLAGS=-mod=mod`), Python 3.10 or later
(the binding is imported from `bindings/python/src`, and the corpus runs `python3 -m unittest`), and Node.js
22.18 or later (runs `bench/typescript/bench.ts` directly, with type stripping). `CARGO_TARGET_DIR` is
respected. The release build takes about 3.5 minutes from a cold cache on the machine of section 3, about 1.5
minutes after an edit to the runtime, and a few seconds when nothing changed. The benches take about 15 seconds.

`run.sh` writes the following files to `bench/out/`, which git ignores:

| File | Content |
|---|---|
| `machine.json` | The machine description that `run.sh` gathers: CPU model, logical CPUs and topology (`lscpu`), memory, OS, kernel, architecture, whether a hypervisor is reported, load averages before and after the benches, rustc, cargo, Go, Node.js and Python versions, build profile and git commit. No host name or user name. |
| `rust.json` | The `reins-bench` binary (`bench/src`): every benchmark except the bindings' decision latency. |
| `go.json`, `python.json`, `typescript.json` | The binding scripts (`bench/go/main.go`, `bench/python/bench.py`, `bench/typescript/bench.ts`): decision latency over pipes and over HTTP. |
| `results.json` | All of the above merged, with the statistics of every series and the raw samples. |
| `summary.md` | The tables of section 4. |

Every series in the bench outputs holds raw samples in microseconds, grouped by run. `bench/summarize.py`
computes all statistics in the same way for every language. The statistics of the run in section 4 (without
the raw samples) are kept in [`bench/results/2026-12-16.json`](../bench/results/2026-12-16.json).

`run.sh` runs every build and bench as a child it waits for. SIGTERM, SIGINT or SIGHUP to `run.sh` is passed on
to that child as SIGTERM, and `run.sh` waits for it before it exits (with 143, 130 or 129). The binding scripts
stop the HTTP runtime they started when they get one of these signals, and the Go script also starts it with
`PR_SET_PDEATHSIG` (Linux), so that it ends even when the script is killed with SIGKILL. A runtime on pipes ends
by itself when the standard input its host holds is closed.

`python3 -m pytest bench -q` checks the scripts themselves: the statistics of `summarize.py`, that the numbers
section 4 quotes are those of [`bench/results/2026-12-16.json`](../bench/results/2026-12-16.json), that `run.sh`
passes a signal on, and that each binding script, terminated while it measures over HTTP, leaves no runtime
behind. It needs `target/debug/reins-runtime` or `target/release/reins-runtime` (or `REINS_RUNTIME`) and skips
the script it cannot run (no `go`, `node`).

Single groups can be run directly, for example `target/release/reins-bench --only decide --only cancel`. The
groups are `decide`, `ttfmo`, `cancel`, `usage`, `memory` and `tasks`. The binding scripts take `--runtime PATH`,
`--out FILE`, `--steps N` (default 200) and `--runs N` (default 5).

### Why a plain binary and not criterion

The Rust bench is a workspace crate (`bench/`, `publish = false`) with a plain binary. Criterion was not used
for three reasons:

- It is not in this repository's offline crate cache, and it would bring plotters, rayon and their
  dependencies with it.
- Its model, one closure called many times in one process, does not fit these benchmarks. Most of them cross
  a process boundary (the runtime over standard input and output, or HTTP), need timestamps that a host takes
  at specific protocol messages, or measure state (RSS) rather than time.
- Its statistics would cover the Rust numbers only. Keeping one statistics script for the Rust bench and the
  binding scripts keeps every number comparable.

## 2. Method

### 2.1 Common rules

- **Fixed iteration counts.** They are constants in `bench/src/main.rs` (`counts`) and defaults in the binding
  scripts, and they are recorded in every output.

  | Benchmark | Warm-up (discarded) | Measured |
  |---|---|---|
  | Decision latency | 1 run of 200 decisions per path | 5 runs of 200 decisions (1,000 samples) |
  | Time to first model output | 10 runs | 50 runs (one sample each) |
  | Cancellation delay | 5 runs per path and effect kind | 30 runs (one sample of each span per run) |
  | Memory per session | 20 runs started and finished before the baseline | RSS at 100 and at 500 concurrent runs |
  | Usage accounting | none | 1 run of 6 model calls per path |
  | Verified task success | none | 6 tasks, 1 run each |

- **Clocks.** Every clock is monotonic: Rust `Instant`, Go `time.Now` (monotonic reading), Python
  `time.perf_counter_ns` and Node.js `process.hrtime.bigint`.
- **Statistics.** Each series reports:
  - the median of all its samples pooled (the mean of the two middle values when their count is even);
  - p95 by nearest rank (the smallest sample with at least 95 % of the samples at or below it);
  - min and max;
  - for decision latency, which has several runs, the range of the per-run medians. This range shows the
    variance from run to run within one invocation.

  Warm-up runs run the same workload in the same process or connection, and their samples are dropped.
- **Release builds.** Every number comes from `cargo build --release`. Debug builds were 2.5 to 4.5 times
  slower on these paths during development. For example, the debug build measured 365 µs for the in-process
  decision, against 108 µs for release.
- **Processes.** Each benchmark starts its own runtime processes and stops them before it ends:
  - the Rust bench closes standard input and waits, killing on timeout (`kill_on_drop` as a backstop);
  - the binding scripts close their clients, and send SIGTERM to the HTTP runtimes they started (SIGKILL after
    15 seconds), also when they are themselves stopped by a signal (section 1).

  An HTTP runtime's principal token is generated at random per run and written only to a 0600 file that the
  settings name.

### 2.2 Warm decision latency

**Workload.** A controller answers every decide request with a `checkpoint` action and the state `{"n": n+1}`.
At `n = 200` it answers `finish`. Each decision is therefore one decide round trip plus one journal commit,
with no model or tool in between. The budget is `max_steps` 210, and the decide deadline is 600 s.

**Sample.** One sample is the interval between two consecutive decide calls of the same run, as the controller
side sees them. The interval covers:

- the controller's reply going back;
- the engine accepting and committing the step;
- the next decide request reaching the controller.

In steady state this is one full round trip. 201 decide calls per run give 200 samples.

**Paths.**

| Path | Controller | What is between the controller and the engine |
|---|---|---|
| Rust, in-process | `FnController` in a `reins_core` `Engine` with the memory store (`bench/src/inprocess.rs`) | Nothing: the engine calls the controller directly. |
| Rust host, pipes, memory or SQLite store | The bench's minimal JSON Lines host (`bench/src/host.rs`) serves controller `bench`, answering decide requests on its reader task | `reins-runtime --store memory`, or `--store sqlite:PATH` (SQLite in WAL mode with `synchronous = FULL`, so one fsync per commit, on the ext4 virtual disk of section 3). The stamp is taken when the host reads the line, before parsing it. |
| Go binding, pipes | `ControllerFunc` served through `reins.Connect` | `reins-runtime --store memory`, started by the binding. |
| Go binding, HTTP | The same function served through `reins.ConnectHTTP` as remote worker `bench` | `reins-runtime --http 127.0.0.1:0` with the memory store and one principal with host and worker rights. Decide requests reach the worker through leases (long polls), and replies are separate HTTP requests over loopback, without TLS. |
| Python binding, pipes or HTTP | A coroutine controller served through `aio.connect` or `aio.connect_http`. It is a coroutine so that it runs on the event loop: a plain function would run in a thread. | As for Go. |
| TypeScript binding, pipes or HTTP | A function served through `Client.connect` or `Client.connectHTTP` | As for Go. |

In the binding paths the stamp is taken inside the controller function. Those numbers therefore include the
binding's decoding, dispatch and encoding, which is the intent: they are what a host written in that language
pays per decision.

### 2.3 Time to first model output

**Workload.** The first decision of a run is a `model` action. The model streams the deltas `{"text":"Hel"}`
and `{"text":"lo."}` immediately and then returns a canonical chat output `{"text":"Hello.", ..., "usage":
{"input_tokens":12,"output_tokens":2}}`.

**Paths.**

- **In-process.** A `ScriptedProvider` with a streaming response, in an `Engine`.
- **Pipes.** `reins-runtime` answers the model call from a replay provider (`models.replay.fixture` in its
  settings), which holds a recording of exactly that call with the same deltas. The delta therefore travels
  from the provider, through the engine and the runtime, to the host's standard input.

**The subscription gate.** `model.delta` is ephemeral: it is not journaled and reaches only live subscribers.
The controller's first decision is therefore held until the host has subscribed:

- in-process, a `Notify` released after `subscribe` returns;
- over pipes, the host answers the first decide request only after it has read the reply to its `subscribe`.

**Spans.**

| Span | In-process | Pipes |
|---|---|---|
| from-decision | The controller returns the model action, until the first `model.delta` reaches the subscriber. | The host writes the decide reply that holds the model action, until it reads the first `model.delta` event. |
| from-start | `start` is called, until the first `model.delta` reaches the subscriber. Includes `subscribe` and the first decision. | The host writes `start`, until it reads the first `model.delta`. Includes `subscribe` and the first decide round trip. |

### 2.4 Cancellation delay

**Workload.** A run's first decision starts an effect that only ends when it is cancelled:

- **tool in flight.** A tool `block` waits for its cancellation token.
- **model in flight.** A model sends one delta and then waits for its cancellation token. The bench waits
  until the delta has been observed (in-process, the provider's delta was sent; over pipes, the host read the
  `model.delta` event), so the stream is in flight.

**Paths.**

- **In-process.** An `FnTool` and a `ModelProvider` in the engine.
- **Pipes.** A host-served tool and model. The runtime sends `invoke` to the host, and the host never replies.

Then `cancel` is issued. One run gives one sample of each of these spans, all starting when `cancel` is issued
(over pipes, the timestamp is taken just before the request is written):

| Span | In-process | Pipes |
|---|---|---|
| final | `cancel` returns. The run is `cancelled` and that is committed. | The host reads the reply to `cancel`. |
| stop | The effect's cancellation token fires. | The host reads the runtime's `cancel` notification for the in-flight `invoke` id. |
| event | The `run.cancelled` event reaches a subscriber. | The host reads the `run.cancelled` event. |

The three spans of one cancellation are measured together, so the samples of the three series pair up by
position. `summarize.py` counts the cancellations in which the run was final before the effect was told to stop,
and those in which the effect was told to stop before `run.cancelled` arrived. Only these counts say anything
about the order of the spans; their medians do not.

These spans measure the framework's cancellation path only. A tool that does not observe cancellation, for
example a child process, takes as long as its own kill grace on top of this.

### 2.5 Memory per session

**Setup.** One fresh `reins-runtime` process is started per store (`--store memory`, or `--store sqlite:PATH`
with `--state-dir`) and per state. In it:

1. 20 warm-up runs start and finish.
2. The baseline RSS is read: `VmRSS` from `/proc/PID/status`.
3. Runs are started until 100 are concurrent, and RSS is read again.
4. Runs are started until 500 are concurrent, and RSS is read again.

Before each reading, every run must have reached its state.

**States.**

- **active.** The host holds each run's first decide request and never answers it, so every run is live with
  an outstanding request (deadline 600 s).
- **suspended.** The controller asks for a tool `gate` with the effect `net`. Under the policy `{"default":
  "defer"}` the run stops in `awaiting_approval`, which is checked with `result` for every run.

**Reported values.**

- KiB per run as the slope from 100 to 500 runs: (RSS at 500 − RSS at 100) / 400.
- KiB per run from the baseline: (RSS at 500 − baseline) / 500.

The runs carry an empty input and no transcript, so this is the runtime's fixed overhead per run, a lower bound
for a real session. RSS also includes what the allocator retains, so it is not an exact object size.

### 2.6 Usage accounting (correctness)

A run makes six model calls, each answered from a fixture with its own usage shape, and then finishes:

| Call | Usage of the fixture |
|---|---|
| 1 | 1,200 in, 340 out, $0.00573 |
| 2 | 800 in, 95 out, cache read 4,000, cache write 512, reasoning 64, $0.0021 |
| 3 | The primary provider fails (`model_failed`). The fallback answers with 640 in, 128 out, $0.0011. |
| 4 | 1 in, 1 out, no cost |
| 5 | 2,000,000,000 in, 3,000,000 out, $12.5 |
| 6 | 333 in, 77 out, $0.000999, carried only inside the output's `usage` member (`value.usage`) |

**Paths.**

- **In-process.** `ScriptedProvider`s for the primary and backup, with the run configuration's fallback.
- **Pipes.** Replay providers `fixture` and `backup` in the runtime's settings; the recording of call 3 on
  `fixture` is an error.

**Checks.** The bench compares 12 values with the fixture, exactly:

- the run's `usage.steps` (7), `input_tokens`, `output_tokens` and `cost_usd`. The cost is compared as `f64`
  equality with the sum taken in call order.
- the number of `model.completed` events (6);
- the usage on each of the six `model.completed` events, as JSON equality with the fixture's usage, every
  optional member included;
- the number of `model.failed` events (1, the failed primary).

The result is pass or fail. A failure makes `summarize.py`, and with it `run.sh`, exit with 1.

### 2.7 Verified task success over a fixed corpus

**Corpus.** `bench/corpus/` holds six tasks. Each is a small Python repository whose unittest suite fails, plus
a `task.json` with:

- the goal;
- `max_repairs`;
- the status the fixture expects;
- a note;
- the scripted model outputs: canonical chat outputs whose tool calls use `workspace.read`, `workspace.search`
  and `workspace.apply_patch`.

**Per task.**

1. The repository is copied to a scratch directory, and its tests are required to fail.
2. `reins-coding`'s `CodingAgent` runs on the copy. It uses:
   - the scripted outputs as its model;
   - the check profile `python.test` (`python3 -m unittest -q`);
   - `verify(require(["python.test"]))`;
   - the task's `max_repairs`;
   - `max_steps` 200.
3. If the run completes, its verified diff is applied to a fresh copy of the original, and the tests are run
   there again.

A task succeeds when the run completed and that re-run passes. The bench also reports:

- status and error;
- attempts and steps;
- model calls, tool calls and check runs;
- tokens;
- whether the run ended as the fixture expects.

| Task | What the script does | Expected |
|---|---|---|
| 01-add-sign | Read, patch, end. | completed |
| 02-reverse-words | A wrong patch. The failing tests start a repair attempt, whose patch is right. | completed, 2 attempts |
| 03-range-sum | Search, read, patch an off-by-one error, end. | completed |
| 04-slugify | Two wrong patches with `max_repairs` 1. | failed (`checks_failed`) |
| 05-stale-patch | A patch against content the file does not have is refused by the patch tool. The model reads the file, and the next patch applies. | completed |
| 06-refusal | The model refuses. | failed (`refusal`) |

**This is a fixture result, not a model evaluation.** The model outputs are fixed, so the success rate is
determined by the corpus. What the benchmark checks is that the repair loop, verification and diff application
behave as designed and how many steps they take. Two tasks are designed to fail.

## 3. Machine

Gathered by `run.sh` (`bench/out/machine.json`) for the run of section 4:

| | |
|---|---|
| CPU | Intel(R) Xeon(R) Processor @ 2.10GHz |
| Cores | 4 logical CPUs (1 socket x 4 cores x 1 thread) |
| Memory | 15.7 GiB |
| OS | Ubuntu 24.04.5 LTS, kernel 6.18.44, x86_64 |
| Virtualized | yes (the CPU reports the hypervisor flag): a shared cloud virtual machine with a virtio ext4 disk |
| Load average (1, 5, 15 min) | 3.34 2.70 1.85 before the benches, 3.10 2.68 1.86 after |
| Rust | rustc 1.97.0 (2d8144b78 2026-07-07), cargo 1.97.0 (c980f4866 2026-06-30) |
| Go | go1.24.7 linux/amd64 |
| Node.js | v22.23.5 |
| Python | 3.13.18 |
| Build | release |
| Commit | da82a9c, with uncommitted changes (the step-7 work in progress) |

The load average was about 3 on 4 CPUs because builds and test suites of other work ran on the same machine at
the time, and the release build ran just before the benches. Expect lower and steadier numbers on an idle
machine.

## 4. Results

**One machine (section 3), one run (2026-12-16T13:05:57Z).** Times are in microseconds. "Per-run medians" is
the range of the five runs' medians. The benches took 14 s of wall time (Rust 5.3 s, Go 1.6 s, Python 3.4 s,
TypeScript 2.9 s), and the whole `run.sh`, including an incremental release build, took 1 min 42 s.

### 4.1 Warm decision latency (one decide round trip, checkpoint actions)

| Controller | Transport | Store | Median | p95 | Per-run medians | Samples |
|---|---|---|---|---|---|---|
| Rust, in the engine (no runtime) | in-process | memory | 108.1 | 167.7 | 100.5 – 113.6 | 5 x 200 |
| Rust host (bench harness) | pipes (stdio) | memory | 197.4 | 314.7 | 187.3 – 211.0 | 5 x 200 |
| Rust host (bench harness) | pipes (stdio) | SQLite | 562.9 | 1,030.6 | 492.4 – 634.7 | 5 x 200 |
| Go binding | pipes (stdio) | memory | 379.9 | 630.9 | 352.3 – 419.1 | 5 x 200 |
| Go binding | HTTP (remote worker) | memory | 762.1 | 1,489.0 | 731.4 – 813.9 | 5 x 200 |
| Python binding | pipes (stdio) | memory | 909.1 | 1,340.9 | 808.2 – 972.6 | 5 x 200 |
| Python binding | HTTP (remote worker) | memory | 1,729.6 | 2,486.3 | 1,537.8 – 1,857.4 | 5 x 200 |
| TypeScript binding | pipes (stdio) | memory | 593.9 | 913.1 | 432.8 – 651.8 | 5 x 200 |
| TypeScript binding | HTTP (remote worker) | memory | 1,491.9 | 2,551.0 | 1,424.4 – 1,566.3 | 5 x 200 |

What the table shows:

- **Process boundary.** Moving the controller out of the engine and behind `reins-runtime` on pipes adds about
  90 µs per decision with a minimal Rust host.
- **Durable store.** The SQLite store adds about 365 µs on this disk: a SQLite transaction with an fsync per
  commit. The bench does not separate the fsync from the rest of the transaction.
- **Bindings over pipes.** The bindings add their own decode, dispatch and encode: about 180 µs (Go), 400 µs
  (TypeScript) and 710 µs (Python) over the Rust host.
- **HTTP.** HTTP with leases costs about 1.9 to 2.5 times the pipes path of the same binding (Python 1.9, Go
  2.0, TypeScript 2.5).

### 4.2 Time to first model output (scripted streaming provider)

| Path | Span | Median | p95 | Min | Max | Runs |
|---|---|---|---|---|---|---|
| in-process | from-decision | 200.2 | 321.3 | 131.3 | 428.9 | 50 |
| in-process | from-start | 292.0 | 388.3 | 201.5 | 821.1 | 50 |
| pipes (stdio) | from-decision | 604.4 | 926.8 | 407.6 | 991.4 | 50 |
| pipes (stdio) | from-start | 1,027.6 | 1,338.8 | 740.5 | 1,491.9 | 50 |

These figures are the framework's overhead only, because the scripted provider streams at once. A live model's
time to first token, typically hundreds of milliseconds, adds to them.

### 4.3 Cancellation delay (from issuing `cancel`)

| Path | Effect in flight | Run final: median / p95 | Effect stopped: median / p95 | `run.cancelled` seen: median / p95 | Final before stopped | Stopped before seen | Runs |
|---|---|---|---|---|---|---|---|
| in-process | tool | 70.1 / 131.8 | 93.0 / 160.5 | 149.9 / 236.1 | 29 of 30 | 30 of 30 | 30 |
| in-process | model stream | 62.5 / 90.6 | 79.8 / 146.5 | 135.7 / 245.0 | 30 of 30 | 30 of 30 | 30 |
| pipes (stdio) | tool | 225.2 / 342.9 | 306.7 / 496.6 | 419.5 / 621.0 | 29 of 30 | 23 of 30 | 30 |
| pipes (stdio) | model stream | 194.8 / 335.7 | 283.8 / 628.2 | 313.9 / 648.0 | 30 of 30 | 19 of 30 | 30 |

The last two columns count cancellations, each one paired across its spans (section 2.4). In 118 of the 120
cancellations, `cancel` returned before the in-flight effect was told to stop, and in two (one tool call
in-process, one over pipes) the order was the other way round. The run is cancelled and committed first and
the effect is told afterwards in most cancellations, not in all of them: the two are not ordered. Over pipes,
the `run.cancelled` event also reached the host before the `cancel` notification of the call in 18 of the 60
cancellations.

### 4.4 Memory per session (runtime RSS, concurrent runs)

| Store | Runs are | Baseline (MiB) | RSS at 100 runs (MiB) | RSS at 500 runs (MiB) | KiB per run (100 to 500) | KiB per run (from baseline) |
|---|---|---|---|---|---|---|
| memory | active | 22.1 | 25.9 | 42.0 | 41.0 | 40.7 |
| memory | suspended (awaiting approval) | 22.0 | 25.6 | 39.7 | 36.0 | 36.3 |
| SQLite | active | 24.0 | 26.8 | 38.7 | 30.6 | 30.1 |
| SQLite | suspended (awaiting approval) | 24.2 | 26.2 | 33.5 | 18.7 | 19.1 |

The per-run RSS is lower with the SQLite store, especially for suspended runs. The likely reason is that the
memory store keeps every run's records and events in the process, while the SQLite store keeps them in the
database file.

### 4.5 Usage accounting (correctness)

| Path | Model calls | Checks equal | Result |
|---|---|---|---|
| in-process | 6 | 12 of 12 | pass |
| pipes (stdio) | 6 | 12 of 12 | pass |

The reported usage equals the fixture usage exactly on both paths:

- run totals: 7 steps, 2,000,002,974 input tokens, 3,000,641 output tokens, $12.509929;
- each call's usage, including cache, reasoning, the fallback call and the usage carried in `value.usage`;
- one `model.failed` event.

### 4.6 Verified task success (fixture result, not a model evaluation)

| Task | Expected | Status | Verified success | As expected | Attempts | Steps | Model calls | Tool calls | Check runs |
|---|---|---|---|---|---|---|---|---|---|
| 01-add-sign | completed | completed | yes | yes | 1 | 8 | 3 | 4 | 2 |
| 02-reverse-words | completed | completed | yes | yes | 2 | 12 | 5 | 6 | 3 |
| 03-range-sum | completed | completed | yes | yes | 1 | 10 | 4 | 5 | 2 |
| 04-slugify | failed | failed (`blocked`: `checks_failed`) | no | yes | – | 10 | 4 | 5 | 3 |
| 05-stale-patch | completed | completed | yes | yes | 1 | 10 | 4 | 5 | 2 |
| 06-refusal | failed | failed (`blocked`: `refusal`) | no | yes | – | 3 | 1 | 1 | 1 |

4 of 6 tasks succeeded (success rate 0.667), every success confirmed by re-running the tests on a fresh copy
with the verified diff applied. 6 of 6 ended as the fixture expects. The successes took 8 to 12 steps
(median 10).

### 4.7 Variance

- **Within this run.** For decision latency (section 4.1), the per-run medians stay within about ±11 % of the
  pooled median on every path except two:
  - SQLite, at about ±13 %, from fsync timing on a shared disk;
  - TypeScript over pipes, where one run's median was 433 µs against 594 µs pooled.

  p95 is 1.4 to 2 times the median on every path. That is consistent with scheduler noise on a loaded 4-CPU
  virtual machine.
- **Across runs.** An earlier invocation of the same benches in this session ran under a similar load (load
  average 2.9 before it), with release binaries built from the working tree a few minutes earlier. Its medians, in µs, against those of section 4:

  | Path | Earlier invocation | Section 4 | Difference |
  |---|---|---|---|
  | Decide, Rust in-process | 112.4 | 108.1 | +4 % |
  | Decide, Rust host, pipes, memory | 222.5 | 197.4 | +13 % |
  | Decide, Rust host, pipes, SQLite | 684.5 | 562.9 | +22 % |
  | Decide, Go, pipes | 404.1 | 379.9 | +6 % |
  | Decide, Go, HTTP | 762.8 | 762.1 | 0 % |
  | Decide, Python, pipes | 1,055.1 | 909.1 | +16 % |
  | Decide, Python, HTTP | 1,994.0 | 1,729.6 | +15 % |
  | Decide, TypeScript, pipes | 694.5 | 593.9 | +17 % |
  | Decide, TypeScript, HTTP | 1,413.4 | 1,491.9 | −5 % |
  | Time to first output, from decision, in-process / pipes | 210.5 / 663.0 | 200.2 / 604.4 | +5 % / +10 % |
  | Cancel to final, in-process, tool / model | 109.1 / 90.9 | 70.1 / 62.5 | +56 % / +45 % |
  | Cancel to final, pipes, tool / model | 267.4 / 253.2 | 225.2 / 194.8 | +19 % / +30 % |

  Two invocations are too few to estimate the variance from one invocation to the next. What they show is that
  medians of the same path moved by up to 22 % on decision latency and time to first output, and by up to 56 %
  on the cancellation spans, whose medians are under 100 µs in-process. A difference of that size between paths
  or commits cannot be told from noise with this method; telling it apart needs repeated invocations on an
  idle machine.
- **Memory.** The per-run numbers were stable: the earlier invocation gave values within 0.5 KiB of section 4
  for every store and state.

## 5. Live evaluations (documented, not run)

`run.sh` never calls a live model, and the bench binary has no live mode. A live evaluation would run as
follows, opt-in only:

1. **Opt in.** Set a flag such as `REINS_BENCH_LIVE=1` together with the provider's key variable, for example
   `ANTHROPIC_API_KEY`. The key is read only by the provider, through its `api_key_env` option, as the live smoke
   tests of `reins-models` do (`REINS_LIVE_ANTHROPIC=1 ANTHROPIC_API_KEY=… cargo test -p reins-models --test
   anthropic live_smoke_test -- --ignored`). A key is never passed as an argument, never written to an output,
   and never committed.
2. **Same runner, different model.** Use the task runner of section 2.7 unchanged: the scratch copy, the
   required failing tests, the `CodingAgent` with `python.test` verification, and the re-run on a fresh copy.
   Only the `ScriptedProvider` is replaced with a live provider (`AnthropicProvider::new().model(…)
   .api_key_env("ANTHROPIC_API_KEY")`, or `OpenAiProvider` for a compatible endpoint). The corpus' scripted
   outputs are ignored; only its goals and repositories are used.
3. **Record for replay.** Wrap the provider in `reins_models::record::RecordingProvider::to_file`, so that every
   live run can be replayed offline later with `ReplayProvider` and its reported numbers audited.
4. **Hard limits.** Every run has a budget (`max_steps`, `max_tokens`, `max_cost_usd`, `max_elapsed_ms`) and
   deadlines. Network access is allowed only to the provider's host.
5. **Repeat and report.** Run each task k times (for example 5), because a live model is not deterministic.
   Report per task the successes out of k, and overall the mean success rate with its spread. Also report
   steps, tokens and cost from the runs' usage (section 2.6 shows that it equals what the provider reported),
   wall time, the model identifier, provider options, prices and the date.
6. **Label.** Label the result "live model evaluation (model, date, k trials)" and keep it apart from the
   fixture results. Six toy tasks are far too few for a model evaluation: a meaningful one needs a larger and
   more varied corpus.

## 6. Caveats

- **One machine, one run.** The machine is a shared virtual machine with 4 vCPUs, and other work ran during the
  benches (section 3). Timer readings at the microsecond scale include scheduler wake-ups and, on the pipes and
  HTTP paths, context switches between two or three processes. Medians are robust to this; p95 and max are not.
  The p95 of 30 or 50 samples (cancellation, time to first output) is the second- or third-largest sample, so
  it shows the order of magnitude of the tail, not a stable percentile.
- **Stamp points differ by path, as stated in section 2.** The Rust host stamps a line when it is read. The
  bindings stamp inside the controller, after their decoding. The in-process paths stamp inside the engine's
  callbacks.
- **The Rust host is a harness.** It is a minimal JSON Lines host written for the bench, not a binding. It
  answers decide requests on its reader task without validation, so it shows what the runtime costs, not what
  a full host library costs.
- **Python.** The controller is a coroutine, so it runs on the binding's event loop. A plain function runs in a
  worker thread and adds a thread hop per decision.
- **HTTP.** The bindings use HTTP/1.1 over loopback without TLS. Decide requests reach a remote worker through
  long-polled leases. A real deployment adds network latency and TLS.
- **SQLite.** The store fsyncs every commit (`synchronous = FULL`), and its numbers depend on the disk. Here
  that is a virtual disk whose flush behaviour is the hypervisor's.
- **Memory.** Memory is RSS of the runtime process, glibc's allocator included. The runs are minimal (section
  2.5), so a real session with transcripts, tool outputs and workspaces uses more.
- **Time to first model output and cancellation.** Both measure the framework's overhead with effects that
  stream and observe cancellation at once. A live model's latency, and the kill grace of tools that do not
  observe cancellation, add to them.
- **Task success.** These are fixture results. The success rate is fixed by the corpus' scripted outputs and
  says nothing about any model (section 5).
- **Binary used for the run.** The reference run used the release binaries that `run.sh` built from the working
  tree at the commit of section 3. One unused dependency line was removed from `bench/Cargo.toml` after the run;
  the code is unchanged.
