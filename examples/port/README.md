# port

The Go-to-Rust migration harness of the Reins plan, as a working example. A Go host ports a small
Go package to Rust. Its controller is written in Go with [`bindings/go`](../../bindings/go). A Python
worker checks parity between the two implementations, and a scripted model stands in for the editor.
It runs offline and deterministically, and needs no credentials.

```sh
cargo build -p reins-runtime                        # at the repository root
cd examples/port
go run . -runtime ../../target/debug/reins-runtime -out /tmp/ported
go test ./...                                       # everything, including the two-process exit test
```

`go run` ports the package and applies the verified result to a copy of the project in
`/tmp/ported`.

## What is ported

[`testdata/project`](testdata/project) is the workspace of every run:

| Path | What it is |
|---|---|
| `go/` | The Go module `example.com/ini`. The package `ini` parses an INI dialect (sections, keys, quoted values with escapes, comments, line numbers in errors). The command `go/cmd/inidump` prints a document in canonical form, or `error: line N: message` and exit status 1. |
| `rust/` | The target crate, a skeleton. `src/main.rs` (the command `inidump`) is complete. `src/lib.rs` has the interface `render` and reports every input as not ported. Its own empty `[workspace]` table keeps it out of the repository's Cargo workspace. It has no dependencies and builds with `--offline --locked`. |
| `corpus/` | 22 inputs: valid documents, edge cases (CRLF, Unicode, control characters, duplicates) and one file per kind of error. |
| `port.json` | Tells the parity worker where the module, the command, the crate and the corpus are. |

[`testdata/editor`](testdata/editor) holds the scripted editor's two answers. `attempt1.rs` is a
complete port that quotes values with Rust's `{:?}`, so it differs from Go on control characters
(`"\u{7}"` instead of `"\x07"`). `attempt2.rs` is the correct port.

## What runs where

```
go host (this module)                    reins-runtime (child of the host)          parity worker (child of the runtime)
-----------------------------------      ---------------------------------------    ------------------------------------
main.go: flags, summary, delivery        engine, store (memory or SQLite)           parity/parity_worker.py (stdlib)
harness.Controller: the migration        workspaces: a disposable copy of           capture_go: build the Go command,
  loop, a Go script served to the          testdata/project and one fork per          run it over the corpus
  runtime on the host's connection         trial, under --state-dir                 parity: build the Rust crate, run it
harness.ScriptedEditor: the model        built-in tools workspace.read, .list,        over the corpus, compare byte for
  role "editor", served by the host        .fork, .apply_patch                        byte, report the smallest mismatch
harness.Drive: approvals in code         static policy, verification gate
harness.Deliver: applies the verified    (verify.require ["parity"])
  diff to a copy of the project
```

- **The host** composes the agent with `reins.New`. It serves the controller `port.package`
  (`reins.Hosted` plus `Serve`) and the editor model (`reins.ServedModel`) on its connection to the
  runtime. Both are answered in the host process. It decides approval requests in code
  (`ApproveCrateEdits`). It reads the verified diff of a completed run and applies it to a copy of
  the project with the binding's verified-diff applier (`Run.VerifiedDiff`, then
  `VerifiedDiff.ApplyTo`, protocol section 5.6), which checks the digest, the revisions, every
  path, every base and every result before it writes (`Deliver`). The project directory itself is
  never written.
- **The runtime** (`reins-runtime`, started by the binding) runs the engine. Static policy allows
  reads and the parity worker's tools. It defers `workspace.apply_patch` when every path is under
  `rust/`, and denies everything else. The run can finish only with `parity` evidence that passed at
  exactly the candidate revision.
- **The parity worker** is declared in the run's config (`tools.Worker` → `config.workers`). The
  runtime starts it per run, with a cleared environment plus the variables the host names:
  `PORT_GO`, `PORT_CARGO`, the toolchains' cache variables and `PORT_CACHE`. The toolchains' variables
  are copied from the runtime's environment (`{"from": NAME}`), which the runtime does only for names
  its settings allow, so the harness starts it with `--allow-env-from` for each of them (`GOCACHE`,
  `GOPATH`, `GOMODCACHE`, `CARGO_HOME`, `RUSTUP_HOME`, and on Windows the profile and program folders the compilers
  look in; none is a secret). It copies the module or
  the crate out of the workspace handle's root into a temporary directory and builds there. It runs
  each program under test with an empty environment, a time limit and an output cap, in its own
  process group (on Windows as a process tree, which `taskkill` ends); on Linux every command it starts gets SIGKILL when the worker dies, so a worker
  killed with its host leaves no build running. It refuses corpus files that are links, special
  files, larger than 1 MiB or named in bytes that are not UTF-8. Results are kept per effect,
  revision and arguments, so an effect the runtime sends again after a restart is answered from the
  record. The program paths are part of the run's configuration: a process that resumes the run uses
  the ones the starting host found.

## The flow of a run

1. `capture_go` builds the Go command and runs it over the corpus. Its value is the baseline: per
   input, its digest, the expected output and the exit status. When the runtime negotiates the
   worker capability `artifacts` with the parity worker (protocol section 7.10, revision 1.4), the
   worker also puts the baseline as a `json` artifact during the call and adds its reference
   (`ref`) to the value.
2. The controller reads `port.json`, lists the workspace and reads the Go and Rust sources.
3. It asks the role `editor` for a port, offering the tool `propose_port`. The editor proposes whole
   files. The controller treats them as untrusted: only files under `rust/`, each once, bounded in
   size. It computes the patch against the base content it read.
4. It forks a trial workspace from the base and proposes `workspace.apply_patch` there. The policy
   defers it, so the run waits in `awaiting_approval` until the host allows. The approval is bound
   to the patch's hash and the base hashes of the files.
5. It runs `parity` in the trial against the baseline, and emits the custom event `parity.checked`.
   It passes the baseline's reference (`baseline_ref`) when `capture_go` returned one, and the parity
   worker reads the artifact; otherwise it passes the baseline itself (`baseline`).
6. On a mismatch, the smallest mismatched input, with both outputs (each cut to its first 16 KiB),
   goes back to the editor as the result of its `propose_port` call; a crate that does not build
   sends the end of the build log instead. A proposal outside the crate is refused before any patch
   and becomes feedback too. The next attempt starts from a fresh fork of the same base.
   With the scripted editor, the first attempt mismatches on `controls.ini` (byte 9 differs) and
   `controls_more.ini`. The second passes all 22 inputs.
7. On a pass, the controller finishes in the trial (`SuccessIn`). The gate checks the evidence at
   that revision, and the result carries one verified diff, from the base to the candidate.
8. If the attempts run out (`-max-attempts`, default 3), the run fails with `blocked`. Its data
   holds `reason: parity_failed`, the unresolved inputs and the smallest mismatch. A denied patch
   gives `reason: patch_not_approved`.

## Running it

```sh
go run . [-out DIR] [-store memory|sqlite:PATH] [-state-dir DIR] [-run ID] [-max-attempts N] [-lease-ms N] [-log]
go run . -store sqlite:/tmp/p/runs.db -state-dir /tmp/p/state -run port-ini -stop-at-approval
go run . -store sqlite:/tmp/p/runs.db -state-dir /tmp/p/state -run port-ini -resume -out /tmp/p/ported
```

The command prints one JSON object: status, output, usage, the verified diff, the evidence at the
candidate revision, and, with `-out`, where the diff was applied. The `-out` directory must not
exist; the command checks that before it starts the run. The directory of a `sqlite:` file is
created when it is missing (the runtime itself only opens the file). `TestTheReadmeCommands` runs
the last two commands above as written. With `-stop-at-approval` it
prints the first pending approval request and exits; `-hold` makes it wait to be killed instead.
`-resume` continues such a run in a new process. That needs the same SQLite file and the same
`-state-dir`: the store keeps the run and the state directory keeps its workspaces. A host that died
while its run was running (killed, not stopped at an approval) still owns the run until its
runtime's lease ends; `-resume` waits for that within `-timeout`, and `-lease-ms` sets the lease of
the runtime a command starts. While it waits it resumes again after the `data.retry_after_ms` of
the `conflict` (`run_owned`) answer (protocol revision 1.4, read with `reins.RetryAfter`), or every
250 ms from a runtime that does not give one. The controller's journal is bounded to 6 MiB (the baseline, with every
Go output, is in it). Exit status is 0
on success, 3 when the run failed or was cancelled, 1 on an error and 2 for bad arguments.

The runtime is found through `-runtime`, then `REINS_RUNTIME`, then `PATH`. Build it with
`cargo build -p reins-runtime` at the repository root (`target/debug/reins-runtime`).

**Live mode** is opt-in and not used by any test. `-live MODEL` binds the role `editor` to the
runtime's Anthropic adapter with that model instead of the scripted editor. The adapter reads
`ANTHROPIC_API_KEY` from the runtime's environment, which the binding passes through from the host.
The key never appears in the config, the events or the result. Without the key, the run fails with
`blocked` and the adapter's `model_failed` (reason `credentials`) as its cause.

## Tests

`go test ./...` in this directory runs everything offline. It needs **Go**, **Cargo with rustc**
and **python3** (the parity worker) on `PATH`. A test that needs a missing one fails and names it; tests do not skip. The exit test and the
worker tests use process groups and build only on Unix.
The runtime is `REINS_RUNTIME` when set; otherwise the tests build it with
`cargo build -p reins-runtime` in the repository (once per test binary).

| Test | What it checks |
|---|---|
| `TestResumeInAnotherProcess` (`exit_test.go`) | The exit test of weeks 4-5, below. |
| `TestPortsThePackage` | The whole flow in one host: two approvals in two forks of one base, two `parity.checked` events (20 of 22, then 22 of 22), the feedback in the editor's second request, evidence at the candidate revision, delivery to a copy equal to the project except for `rust/src/lib.rs` (= `attempt2.rs`), and the project directory unchanged. |
| `TestBlocksWhenParityKeepsFailing` | The editor repeats the first proposal: `blocked` with `parity_failed`, the unresolved inputs and the smallest mismatch. |
| `TestBlocksWhenThePatchIsDenied` | A denied patch: `blocked` with `patch_not_approved`; the patch never starts and no parity check runs. |
| `TestParityWorker`, `TestParityWorkerCancelAndDeadline` | The worker over its pipes: hello, error codes, the baseline, parity of the skeleton and of both proposals, an effect answered from its record, tampered baselines and changed corpora refused, cancel killing the build's process group without a reply, a deadline. |
| `TestParityWorkerBaselineByReference` | With the worker capability `artifacts`: `capture_go` puts the baseline and returns its reference, `parity` reads it by `baseline_ref` in two pages; an unknown reference, both forms at once and an artifact over 8 MiB are refused; a put the runtime refuses as too large leaves the baseline inline; `baseline_ref` without the capability is refused. `TestPortsThePackage` checks that both parity checks of a real run get the reference. |
| `TestKillTheHostAtOtherPoints` (`exit_kill_test.go`) | A host killed with its process group while the worker builds: before any approval (during the capture) and in the middle of a resume (during the first parity check, after the first patch). The next process waits for the lease and completes the run; each patch effect starts and completes once, and the events the killed host wrote (those before the next `run.resumed`) hold no patch effect (killed before the approval) or one, completed (killed in the resume), all checked with the event audit; no process of a killed host is left: not its group, and (Linux) not the parity worker in its own group or the stalled build in its own session. |
| `TestEffectAudit` (`audit_test.go`) | The audit of section 10.3 that the exit tests apply to the event log: it accepts a patch started again after `effect.reconciled` `not_applied`, and refuses a second result, a second `applied` or `unknown` reconciliation, a second start without `not_applied`, a result without a start, and events of an effect no `step.decided` announced. |
| `TestTheEditorsMistakesAreFedBack`, `TestApproveCrateEditsOnlyAllowsTheCrate` | Proposals outside the crate (refused before any patch), a crate that does not compile and a port that writes megabytes, each fed back, then the port; only crate paths reach (and pass) the host's approval. |
| `TestAParityWorkerThatCrashes` | The worker killed in every capture (the runtime gives up after its restarts; `blocked`, `baseline_failed`) and once in a parity check (restarted, the call sent again, the run completes with each patch once). |
| `TestACorpusWithLargeOutputs`, `TestParityWorkerOnTrickyCorpora`, `TestParityReportsStayBounded`, `TestParityWorkerBuildsDieWithTheWorker` | A corpus whose Go output exceeds a script's default journal; corpora with non-UTF-8 names, links, pipes, oversized and odd files; reports bounded for runaway output and large inputs; builds that die with a killed worker. |
| `TestTheReadmeCommands`, `TestBadArguments` | The two commands of "Running it" as written, in a directory that does not exist yet (stop at the approval, then resume and deliver); contradictory flags and an existing `-out` refused before anything starts. |
| `TestOwnedWaitUsesRetryAfter` (`owned_test.go`) | How long `-resume` waits before it resumes again when another process owns the run: the answer's `retry_after_ms` (at least 10 ms), 250 ms without one; other errors are not waited for. |
| `TestLogWait` (`internal/porttest`) | The log of a child process's standard error: a line that reaches it after the test read the reply it preceded (the two pipes are copied by different goroutines) is waited for, also in pieces, within a bound. `TestParityWorker` checks the "answered from the record" line this way. |
| `TestWholeFilePatch*`, `TestApply*`, `TestProposal*`, `TestDescribeMismatch` | The patch the controller writes, the binding's verified-diff applier on the diffs this example produces (stale bases with their paths, deletions, modes, refused paths and links, each with its reason) and the checks on the editor's output. The applier itself plays every case of `protocol/fixtures/vdiff` in the Go binding's tests. |

### The exit test

`TestResumeInAnotherProcess` runs two OS processes on one SQLite store, in two variants. The test
binary re-executes itself as the command.

1. **Process A**, a Go host with its own runtime on `sqlite:<tmp>/runs.db`, starts the run
   `port-ini` and stops at `approval.requested` for `workspace.apply_patch`. In the variant
   `killed` it then gets `SIGKILL` with its process group: the host and its runtime. The parity
   worker runs in a process group of its own, which that kill does not reach; on Linux the kernel
   kills it when its runtime dies (the runtime starts workers with `PR_SET_PDEATHSIG`). In the
   variant `closed` it closes the runtime and exits. Either way the test waits until no process of
   the group runs and, on Linux, until every process A started (found through `/proc` before the
   kill, the parity worker included) has ended. The patch effect is decided but not started: the
   events before B's `run.resumed`, which are what A wrote, hold its `step.decided` and its
   `approval.requested` and no `tool.started`.
2. **Process B**, a new host with a new runtime on the same file and state directory, calls
   `resume`, then `resolve(allow)` for each request (the flow asks twice, once per proposal). The
   run completes, and B applies the verified diff to a copy of the project.
3. **The test** connects a third runtime to the same store and checks, from the events alone
   (the store is never opened):
   - the patches were applied exactly once:
     - the audit of protocol section 10.3 ("Auditing exactly-once execution") holds for every
       effect: at most one result (`tool.completed`, or a `tool.failed`), at most one
       `effect.reconciled` with outcome `applied` or `unknown`, and a second `tool.started` of
       `workspace.apply_patch`, which is not idempotent, only after `effect.reconciled`
       `not_applied`. The audit rebuilds the effect records (action, started calls, result) the
       store keeps, which is all the test needs from it;
     - per `workspace.apply_patch` effect, exactly one `tool.started` (after `run.resumed`, so in
       B) and one `tool.completed` with a value;
     - no `tool.failed` and no `effect.reconciled`;
     - one `run.resumed`, and two `approval.resolved` with `allow` and the host's identity;
     - the files of the base and of both trials in the state directory hold the skeleton, the
       first proposal and the second proposal;
     - the delivered copy holds the second proposal;
   - a second `resolve` with the same decision gets `already_resolved`. A different decision gets
     `request_not_pending` (state `resolved`). Neither adds an event or changes the effect records
     rebuilt from the events;
   - the result, the events and B's summary are identical in both variants, apart from times
     (`ts`, `elapsed_ms`, `duration_ms`) and the temporary delivery directory.

## Limits

- The worker's isolation is process isolation. The Rust code under test is model output in live
  mode, and it can still reach the file system and the network. The runtime takes the worker's
  declared `isolation` at its word.
- The baseline travels by reference only when the runtime negotiates the worker capability
  `artifacts` and the baseline fits one put (`artifacts.put_bytes`, at most 8 MiB). Otherwise it
  travels inline, as the whole `capture_go` value passed to `parity`, which bounds the corpus by the
  message size. The `capture_go` value (and so the controller's journal) holds the baseline either
  way.
- Parity is byte-for-byte on standard output plus the exit status. Standard error is reported but
  not compared.
- The parity worker builds both implementations on every call that is not answered from its record.
  A build takes about a second here.
