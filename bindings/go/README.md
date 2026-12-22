# Reins for Go

`github.com/aryehlev/reins/bindings/go` is the Go binding of Reins. It starts a `reins-runtime` process and
speaks the Reins protocol ([`protocol/README.md`](../../protocol/README.md), version 1) with it over standard
input and output, or connects to a runtime's HTTP endpoint (section 11, [`ConnectHTTP`](#over-http)). It uses
the standard library only. Go 1.24 or later.

| Package | What it holds |
|---|---|
| `reins` | The connection (`Connect`, `Attach`, `ConnectHTTP`), every host operation, typed messages and events, errors, served controllers, tools, models and policies, the script controller (`Script`), and the composition layer (`New`, `Config`, `Agent`). |
| `reins/tools` | Names of the runtime's built-in tools, the sets `ReadOnly` and `Editing`, and `Combine` for built-in, host and worker tools. |
| `reins/worker` | Workers: `Serve` answers hello, decide and invoke on the pipes of a process the runtime starts, `ServeHTTP` serves a remote worker over the HTTP endpoint ([Workers](#workers)). |
| `reins/coding` | The built-in coding controllers: `Repair` (`coding.repair`), `Review` (`coding.review`), their options, `Require` for the verification gate, and `RepoContext` (`coding.repo`). |

## Finding the runtime

`Connect` starts `Options.Runtime`; when it is empty, the path in `REINS_RUNTIME`; otherwise `reins-runtime` from
`PATH` (`FindRuntime`). Build it from this repository with `cargo build -p reins-runtime` (the binary is
`target/debug/reins-runtime`). `Options.Args` are its flags, for example `--store sqlite:/path/runs.db`,
`--state-dir /path/state`, `--settings /path/settings.json`, `--lease-ms 30000` (see
[`runtime/README.md`](../../runtime/README.md)). The runtime is silent on standard error unless `--log` is given;
`Options.Stderr` receives what it writes, and the last 8 KiB are quoted in the error when it exits unexpectedly.

Model credentials are never part of a configuration, an event or a result. The runtime's adapters read them from
the runtime's environment, which is this process's environment unless `Options.Env` sets another one. The
runtime's settings decide which variable may be sent where: a binding with a `base_url` (`reins.OpenAI`) needs
`--allow-endpoint URL`, or `--allow-endpoint-key NAME=URL` when it names a credential with `api_key_env`; any
other `api_key_env` for a provider's own endpoint needs `--allow-key-env NAME`; and a worker variable copied with
`reins.EnvFrom(NAME)` needs `--allow-env-from NAME`. Otherwise `start` fails with `denied` (see
[`runtime/README.md`](../../runtime/README.md)).

## Host operations

```go
client, err := reins.Connect(ctx, reins.Options{
	Controllers: map[string]reins.Controller{"mine": mine},
	Tools:       []reins.Tool{lint},
	Policies:    map[string]reins.Policy{"gate": gate},
})
if err != nil { ... }
defer client.Close()

run, err := client.Start(ctx, reins.StartParams{
	Task:   reins.Task{Goal: "Fix the failing test", Workspace: reins.Disposable("/src/app", reins.EffectFSRead, reins.EffectFSWrite)},
	Config: reins.RunConfig{Controller: reins.Hosted("mine"), Tools: []string{"lint"}, Policy: reins.HostPolicy("gate")},
})
events, next, err := client.Events(ctx, run.Run, 0, reins.Limit(100), reins.Wait(time.Second))
sub, err := client.Subscribe(ctx, run.Run, next)
for event := range sub.Events() {
	switch e, _ := event.Decode(); e := e.(type) {
	case *reins.ApprovalRequested:
		client.Resolve(ctx, run.Run, e.ID, reins.Allow().WithReason("reviewed"))
	case *reins.InputRequested:
		client.Resolve(ctx, run.Run, e.ID, reins.Value("yes"))
	}
}
result, err := client.Result(ctx, run.Run, reins.Wait(time.Minute))
```

| Operation (section) | Method |
|---|---|
| `hello` (3.1) | `Connect` / `Attach`; `Hello()`, `Capabilities()`, `HasCapability()` |
| `start` (8.3) | `Start(ctx, StartParams{Task, Config, Run})` |
| `events` (8.4) | `Events(ctx, run, after, Limit(n), Wait(d))` returns events and the next cursor; `EventsPage` also returns `status` and `done` |
| `subscribe`, `unsubscribe` (8.5) | `Subscribe(ctx, run, after)` returns a `*Subscription` (`Events()`, `Done()`, `Ended()`, `Err()`, `Cursor()`, `Dropped()`, `Close()`); `Unsubscribe(ctx, sub)` |
| `signal` (8.6) | `Signal(ctx, run, input)` |
| `resolve` (8.7) | `Resolve(ctx, run, request, Allow() / Deny() / Value(v))`, with `WithReason`, `WithIdentity` |
| `cancel` (8.8) | `Cancel(ctx, run, Reason("..."))`, idempotent: a final run returns its snapshot |
| `resume` (8.9) | `Resume(ctx, run)`, idempotent; `conflict` with `data.reason` `run_owned` while another process holds the lease |
| `result` (8.10) | `Result(ctx, run, Wait(d))`; `Wait(ctx, run)` waits until the run is final or waits for the host (within 50 ms of `ctx`'s deadline it asks once without a wait, then waits for the deadline instead of polling) |
| `artifact` (8.11) | `Artifact(ctx, run, ref, Offset(n), Limit(n))`, with `ArtifactChunk.Bytes()` decoding each chunk as its `encoding` says (a text artifact whose bytes are not UTF-8 comes as `base64`); `ReadArtifact(ctx, run, ref)` reads all of it and checks it against the descriptor: each chunk spans `offset` to `next`, and the whole has the descriptor's `bytes` and `digest` (otherwise `internal`, `data.reason` `artifact_mismatch`) |

**Contexts.** Every method returns when its context ends, with `ctx.Err()`; the reply, when it comes, is
discarded. Abandoning a wait never cancels a run; only `Cancel` does. A `Wait` option is capped by the context's
deadline (less 50 ms), so the result arrives before the deadline. A subscribe that is abandoned is unsubscribed as
soon as its reply arrives.

**Subscriptions** deliver events in order on a channel fed from a queue that never blocks the connection. An
ephemeral event (`model.delta`, `tool.progress`) that arrives while 1024 or more events are undelivered is dropped
and counted in `Dropped()`. Durable events are never lost, and the queue is bounded: beyond `MaxQueuedEvents`
(4096) undelivered durable events or `MaxQueuedBytes` (32 MiB) of them, the subscription unsubscribes, and once
the consumer has read what it holds it subscribes again after the last event it holds, so the runtime sends the
rest again (the same bounds as the Python and TypeScript bindings). The channel closes when the run ends
(`Ended()` is true), when `Close` is called, when a notification does not validate, or when the connection ends
(`Err()` says why).

**Events** are `reins.Event` values with the type, run, seq, timestamp, the ephemeral flag and the raw JSON.
`Decode()` returns a typed struct for each of the 33 event types (`*reins.RunCompleted`, `*reins.ToolFailed`, ...)
and `*reins.UnknownEvent` with every member for a type this version does not know. Marshalling an event writes the
raw object unchanged.

## Applying the change

A completed run that changed a workspace carries one verified diff per workspace (`RunResult.Diffs`, protocol
section 5.6): a header with the base and result revisions, one `reins-file:` line per path with the base and result
digests and modes, then the git sections. `Run.VerifiedDiff` reads it (`ReadArtifact`, then the reference's size,
digest and revisions) and `ApplyTo` writes it to a checkout:

```go
run, err := agent.Start(ctx, task)
result, err := run.Wait(ctx)
diff, err := run.VerifiedDiff(ctx, result.Diffs[0])
if err != nil { ... }
if err := diff.ApplyTo("/src/app"); reins.IsCode(err, reins.CodeStaleRevision) { ... }
```

`ParseVerifiedDiff(text)` checks steps 1 to 3 of section 5.6 (header, paths, body) without touching a file system;
`Check(dir)` also checks the directory (steps 4 to 8: what is at each path, every base, every result in memory, and that
no path goes through a file or link and no link points out of the directory) and writes nothing. `ApplyTo` checks the
same, then writes: new content to temporary files flushed with their mode, links as temporary links, each renamed over
its path, deletions last, directories synced; a failure part of the way leaves no temporary file, and the paths already
written are the ones applying again reports as stale. Besides `.git`, every name NTFS or HFS+ reads as `.git` (`GIT~1`,
`.git.`, `.git:x`, `.g\u200cit`) is refused as `bad_path`, as a path segment and in a link's target, on every platform,
as reins-tools refuses it; so is a link target with a NUL byte. Just before each write the directories above its path
are checked again: one that another process replaced by a link or a file meanwhile stops the application there with
`bad_path` rather than being written through. The first failing step decides the refusal: `stale_revision` (`data.paths`
in the diff's order, `data.expected` the base revision) when a base differs, otherwise `validation_failed` with
`data.stage` `input` and `data.reason` `bad_format`, `bad_path` (`data.file`), `not_regular` (`data.file`),
`digest_mismatch` (`data.file`), and for this host `too_large` (a file over `MaxVerifiedFile`, 1 GiB: `data.limit`,
`data.size`, `data.file`) and, on Windows, `windows_name` (a path Windows cannot hold, checked before the directory is
read) and `links_unsupported` (a diff that creates a link). On Windows a file reads as mode `100644`. An empty diff (no
change) applies to anything. The tests play every case of `protocol/fixtures/vdiff`.

## Errors

Protocol errors are `*reins.Error{Code, Message, Retryable, Data}`, with a `Code` constant for every registered
code (section 4.2). They work with `errors.As`, and `errors.Is` compares codes:

```go
var failure *reins.Error
if errors.As(err, &failure) && failure.Code == reins.CodeConflict && failure.DataString("reason") == "run_owned" { ... }
if reins.IsCode(err, reins.CodeNotFound) { ... }
```

`reins.IsRunOwned(err)` reports the `conflict` whose `data.reason` is `run_owned`: another live process owns the run
(section 10.3). `reins.RetryAfter(err)` reads its `data.retry_after_ms` (revision 1.4) as a `time.Duration`, clamped
to `reins.MaxRetryAfter` (1 h): how long, as the answering runtime sees it, until the owner's lease expires and a
`resume` can take the run over. It reports `false` for any other error and when the member is absent (a runtime
that does not know, or one older than 1.4) or is not a non-negative integer; then poll. `examples/port` resumes
again after that wait.

When the connection ends, every pending and later call fails with an error that wraps `reins.ErrClosed` and the
cause (for example `invalid_message` for a malformed line, or how the process exited and its last diagnostics).
`Close` is bounded by `Options.ShutdownTimeout`: it cancels the contexts of served handlers, waits for them and for
the runtime within that time, and returns even when a handler ignores its context (the handler is left running).
With `Attach`, a reader or writer that is an `io.Closer` is closed when the peer does not end its output in time;
when the handshake itself fails, `Attach` closes them at once instead of waiting. A `hello` reply that chooses a
protocol version outside the offered range fails `Connect` and `Attach` with `unsupported_version` (`data.received`,
`data.supported`).
A served handler that panics, calls `runtime.Goexit`, returns an error code outside the registry (not `x_`) or a
value or error data that cannot be encoded, or returns an error whose `Error` method panics (it is described by its
type instead), gets exactly one error reply; the connection carries on. A reply from the runtime without `v` fails
its call with `invalid_message` (`data.path` `/v`, a missing member), one framed with another integer version with
`unsupported_version` (`data.received`, `data.supported`), as the Rust codec and the other bindings report them.

The composition layer (`reins.New`, `Agent`, the `coding` options) refuses a configuration with a `*reins.Error`
whose code is `validation_failed`, as the Python and TypeScript bindings do.

## Over HTTP

```go
token, err := os.ReadFile("/run/secrets/reins-host.token") // never in code, a configuration or a log
client, err := reins.ConnectHTTP(ctx, "http://127.0.0.1:8411", strings.TrimSpace(string(token)), reins.HTTPOptions{
	Controllers: map[string]reins.Controller{"mine": mine},
	Tools:       []reins.Tool{lint},
	Worker:      "harness",
})
defer client.Close()
snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("mine"), Tools: []string{"lint"}}})
```

`ConnectHTTP(ctx, endpoint, token, opts)` returns a `*Client` of a runtime started with `--http` (see
[`runtime/README.md`](../../runtime/README.md)), on `net/http`. Plain `http://` is accepted only for a loopback
address; any other host needs `https://`. The token goes in the `Authorization` header of every request and
nowhere else: it never appears in an error or in `HTTPOptions.Logf`. Redirects are never followed: the client
uses a copy of an `HTTPOptions.HTTPClient` it is given (its transport, timeout and cookie jar) whose
`CheckRedirect` is replaced, so a redirect answer fails the request with `ErrTransport` whatever the given client
would do. A path in the endpoint prefixes every request path.

Every host operation of `Client` works as on a pipe, with the same types and `*Error` codes: `Events` with
`Wait` is a long poll whose `wait_ms` is shortened to the context's deadline, and `Subscribe` is an event stream
reconnected with `Last-Event-ID` after a dropped connection or a restarted runtime (for `ReconnectTimeout`), with
the same bounded queue and resubscription as on a pipe; durable events arrive once, in order. `Unsubscribe` is
local (it closes the stream); unsubscribing a stream that already ended or was unsubscribed succeeds, as on a pipe
(section 8.5), for the last 4096 of them, and one the client never had is `not_found`. A cancelled
context closes its request; `Close` closes every request in flight and stops the served handlers (the runtime and
its runs go on). An answer the protocol does not define (a status outside section 11.3, a body that is not JSON,
a status that does not match its error code, a redirect, a connection that closed, a timeout) is an error that
wraps `ErrTransport`: its outcome is unknown, as for a lost reply, and the client stays usable. A request the
runtime refused before it ran (`too_many_requests`) is sent again after its `Retry-After`, at most five times.

An HTTP request cannot carry the runtime's requests to the host, so `HTTPOptions.Controllers`, `Tools` and
`Models` are served over the remote-worker lease protocol (section 11.6) as the remote worker
`HTTPOptions.Worker` (a name the token's principal may serve): `ConnectHTTP` announces them before it returns
(`Hello` is the runtime's answer), and a loop leases their requests, at most `Leases` (16) at a time, and runs
the same handler code as on a pipe: deltas are posted as they come, a lease is renewed at half its time (at most
every 100 ms, whatever `expires_in_ms` the runtime answers; its time counts from the head of the answer that
granted or renewed it, so reading a large request never delays the first renewal past half the lease), a renewal that fails (the run was cancelled, the
deadline passed) or has no answer by the time the lease expires (at least 1 s) cancels the handler's context,
and the reply is posted again when the connection drops. A renewal, delta or reply that fails at the transport
level (the runtime restarting) keeps the work and is tried again 50 ms later, the delay doubling up to 1 s, until
the lease would have expired by its last renewal: the announcement lists the worker capability `durable_leases`
(revision 1.4, `reins.CapDurableLeases`, which is never part of `Capabilities()`), so the runtime may restore the
lease of a call of a tool that is not idempotent across its restart. Deltas stay in order: a later one waits for
the one being sent again, and at most 64 deltas of at most 1 MiB together wait behind it; beyond either bound the
oldest waiting deltas are dropped (a delta is progress; the dropping is logged once per outage), and the reply is
never dropped. `Start` turns a controller of kind `host` that
the client serves into the remote worker's and adds the worker to the configuration's `Workers` as
`reins.RemoteWorker()` (`{"kind": "remote"}`). When the runtime restarts, the loop announces the worker again.
`HTTPOptions.Policies` serves policies as the remote worker's (revision 1.4, H1): the announcement lists the
worker capability `policies` (`reins.CapPolicies`) without `provides.policies`, and once the runtime's answer lists
`policies` a second announcement provides them; only then are policy queries (`invoke` `policy:<name>`, leased,
with the query's `deadline_ms`) answered, and until then they get `unsupported_capability`. Both announcements go
again whenever the runtime asks for one. `Start` does not rewrite a policy of kind `host`, which the runtime
refuses over HTTP: a run names the remote worker's policy with `reins.WorkerPolicy(opts.Worker, name)`. Over HTTP
every host capability is in effect, so `HasCapability(reins.CapWorkerPolicies)` reports true.

## Workers

The package `github.com/aryehlev/reins/bindings/go/worker` serves the same handlers as a worker: a process the
runtime starts from `config.workers` (`worker.Serve`, protocol sections 7 and 13), or a remote worker that leases
its requests from the runtime's HTTP endpoint (`worker.ServeHTTP`, section 11.6). It is the Go counterpart of the
Python `reins.worker` and the TypeScript `reins/worker`.

```go
words := reins.NewTool(reins.ToolSpec{Name: "text.words", Description: "Count words.", Idempotent: true},
	func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		var args struct{ Text string `json:"text"` }
		if err := call.Decode(&args); err != nil {
			return reins.ToolResult{}, err
		}
		return reins.ToolResult{Value: map[string]any{"words": len(strings.Fields(args.Text))}}, nil
	})
err := worker.Serve(ctx, worker.Options{Tools: []reins.Tool{words}})
```

`Serve` answers `hello` with protocol 1, the worker's `Name` and `Version` (default `reins-go-worker` and the
binding's version), its capabilities (default: every capability, narrowed to what served scripts handle) and
what it provides; a hello whose range does not hold version 1 gets `unsupported_version` with `received` and
`supported`; a malformed hello gets `invalid_message` with `data.path`; a request without a string `id` cannot be
answered and is logged. `decide` and `invoke` run each in its own goroutine as on a host connection (deadlines
from `deadline_ms`, `cancel`, deltas, the mapping of errors). Unless `Options.Output` is given, `Serve` moves the
process's standard output to a private descriptor and points descriptor 1 and `os.Stdout` at standard error, so
that a stray `fmt.Println`, C code or a child process given `os.Stdout` cannot corrupt the protocol
(`ProtectStdout` overrides it). On Windows this covers Go code and child processes, not C code linked into the
worker: moving the C library's output takes a foreign call, which the binding does not make. At the end of the input, or of `ctx`, the handlers' contexts are cancelled and
they get `Options.Grace` (default 5 s, at most 10 min); `Serve` returns `nil`, `worker.ErrHandlersRunning` when
one did not return in time, or the connection's fault.

`Options.ContextBuilders` and `Options.Observers` serve context builders and observers, listed under the worker
capability `provide` (revision 1.4) together with each controller's capabilities and each model's chat features;
the worker capability `artifacts` lets tools create and read artifacts (`reins.ArtifactsFrom(ctx)`). Both are
listed in the hello reply only when the runtime's hello offers them (by default, with `Options.Capabilities`
nil). `worker.ServeHTTP` and `HTTPOptions` take the same members: the remote worker announces itself plainly,
then once more with them when the answer lists `provide` (and again plainly if a runtime refuses the members).
`Options.Policies` serves policies under the worker capability `policies` (revision 1.4, H1): the hello reply
lists it, with `provides.policies`, only when the runtime's hello offered it, and a later hello without it
withdraws them; a policy query before then gets `unsupported_capability`. A policy's context ends at the query's
`deadline_ms` and on `cancel`; an error or no answer in time counts as `deny` in the runtime. A run names such a
policy with `reins.WorkerPolicy(worker, name)`, where `worker` is the key of the worker in `Workers`.

`ServeHTTP` takes `HTTPOptions` (`Options.Policies` included, announced twice as for `ConnectHTTP`, see
[Over HTTP](#over-http)): the endpoint (`URL`, else `$REINS_URL`), the token (`Token`, else the file
`TokenFile` or `$REINS_TOKEN_FILE` names, at most 4096 bytes and trimmed, else `$REINS_TOKEN`), the worker's name
(`Worker`, else `$REINS_WORKER`), `Leases` (default 16, at most 1024), `RequestTimeout`, `HTTPClient` and
`Ready`, called once the runtime accepted the announcement. It removes `REINS_TOKEN` from the environment first,
so that processes the handlers start do not inherit it, and never puts the token or a token file's content in an
error. It serves until `ctx` ends or the process gets SIGINT or SIGTERM, then cancels the leases and gives the
handlers `Grace`. On Windows the Go runtime delivers the console's Ctrl-C and Ctrl-Break as `os.Interrupt` and its
close, logoff and shutdown events as `syscall.SIGTERM`, so the same two stop it there. The leases are durable (`durable_leases`, see [Over HTTP](#over-http)).

The runtime starts a process worker with a cleared environment: it gets only the runtime's baseline (`PATH`,
`HOME`, `LANG`, `LC_ALL`, `TZ` and `TMPDIR`; on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP` and
`USERPROFILE`) plus the worker's `env` in the run configuration (protocol section 9). A variable a worker needs,
such as `GOFLAGS` or a toolchain path, is a literal value of `env`; a credential is `reins.EnvFrom("NAME")`, which
the runtime passes only when it was started with `--allow-env-from NAME`. A worker built into a binary needs
nothing more. This is by design: inheriting the runtime's environment would hand its credentials to every
worker (docs/missing-primitives.md, S3).

**Isolation.** A tool declares the isolation it requires with `ToolSpec.Isolation` (`reins.IsolationProcess`,
`reins.IsolationSandbox`), and since revision 1.4 the runtime contains a process worker as a whole, at the highest
level that the tools it serves declare (protocol section 10.12). **A worker that serves a `sandbox` tool takes the
network away from all of its tools**: they all run without network, with a file system that is read-only except
the run's workspaces (those that exist when the worker starts) and a private temporary directory, and with an
empty home directory. Put tools that need the network (a download, a module proxy, a web API) in another worker.
The runtime learns the level from the worker's `hello`: it starts the worker at `process`, and when the answer
lists a `sandbox` tool it starts the worker again in the sandbox and requires the same answer, so the worker's
code before `worker.Serve` runs once outside the sandbox and must not depend on where it runs. The home and
temporary directories are empty there, so the worker's binary, and any program it runs, must be elsewhere, or in
the root of the run's `local` workspace; `go run` does not do, since it builds in the temporary directory.
`sandbox` is provided on Linux only; elsewhere such a worker's start fails with `isolation_unavailable`. A remote worker
(`worker.ServeHTTP`) runs in a process the runtime did not start: its tools' levels are its own claims, which a
runtime may refuse (`not_contained`). So are the levels of tools this host serves: a runtime started with
`Options.Args` `--isolation-claims refuse` disables them with `isolation_unavailable` and `data.reason`
`not_contained` before its policy is asked, and never invokes them.

## Serving controllers, tools, models and policies

```go
mine := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		return reins.Decision{Action: reins.CallTool("lint", map[string]any{})}, nil
	}
	return reins.Decision{Action: reins.Finish(call.Event.Value)}, nil
})
lint := reins.NewTool(reins.ToolSpec{Name: "lint", Description: "Lint.", Effects: []string{reins.EffectFSRead}},
	func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		progress(map[string]any{"files": 3})
		return reins.ToolResult{Value: map[string]any{"warnings": 0},
			Evidence: []reins.Evidence{{Name: "lint", Passed: true}}}, nil
	})
gate := reins.PolicyFunc(func(ctx context.Context, q reins.PolicyQuery) (reins.PolicyDecision, error) {
	if q.Tool == "workspace.apply_patch" {
		return reins.PolicyDefer("patches need review", 0), nil
	}
	return reins.PolicyAllow(""), nil
})
```

A tool that names paths in its arguments lists JSON Pointers to them in `ToolSpec.PathArgs` (protocol 1.3,
section 5.2), for example `PathArgs: []string{"/path"}`: the runtime reads the paths of each call from them, so
`paths` policy rules match the call, approvals carry and are bound to the paths, and a path outside the workspace
is refused with `validation_failed` before the tool runs.

Actions are built with `CallModel`, `CallTool`, `CallToolIn`, `Finish`, `FinishIn`, `Fail`, `FailWith`, `Blocked`,
`AskInput`, `Checkpoint`, `Spawn` and `Join`. A model is a `reins.Model` (`ModelFunc`) whose `Call` receives the
canonical `ChatRequest` (`call.Chat()`) and returns a `ChatOutput`; its delta function streams `model.delta`
events. Every request runs in its own goroutine, so implementations must be safe for concurrent use. The context
of a request is cancelled by the runtime's `cancel` notification (deadline passed, run cancelled, reply no longer
wanted) and when the connection ends; tool, model and policy contexts carry the request's `deadline_ms` (one beyond
what a `time.Duration` holds, about 292 years, is clamped to it rather than wrapping into the past). So does a
controller's context when the capability `deadline` is negotiated (revision 1.4, offered by default): the decide
request then carries `deadline_ms`, which `DecideCall.DeadlineMS` and `DecideCall.Deadline` give too, and a
controller that is still deciding when it passes gets `deadline_exceeded` from its context.

What a handler returns is mapped as follows: a `*reins.Error` is sent as it is; `context.Canceled` becomes
`cancelled`, `context.DeadlineExceeded` `deadline_exceeded`; any other error `tool_failed` (tools),
`model_failed` (models) or `internal` (controllers, policies); a panic `internal`. The runtime then restricts what
each extension may report (section 4.4): a tool error with a code a tool may not use reaches the controller as
`tool_failed` with the original as `data.cause`, a controller error fails the run with `controller_failed`, and a
policy that fails denies.

The binding also answers what a correct runtime never sends: requests of another version get
`unsupported_version`, unknown ops `unsupported_op`, requests that do not match the schema `invalid_message` with
`data.path`, invokes of a capability nobody serves `unsupported_capability`. A line that is not a JSON object, or
has no usable `id`, is a connection fault.

## Revision 1.4: run information, provide, context builders, observers, artifacts and media

These are the types and calls of the protocol's revision 1.4 for served extensions (sections 3.3, 6.1, 7.7, 7.9,
8.11, 8.15 and 11.6). Each is checked against the protocol's schemas and fixtures and against fake runtimes.

* **Run information** (capability `run_info`, `reins.CapRunInfo`, offered by default and declared by scripts).
  `DecideCall.RunInfo` is the run as the runtime resolved it, or `nil` when the capability was not negotiated:
  `Tools` (the `ToolSpec` of every tool of the run), `Models` (`RoleFeatures`: each model role with the chat
  features every binding of the role supports), `Verify`, `Grants` and `Options` (the controller's options;
  `DecodeOptions`). `Tool`, `HasTool`, `ToolNames`, `Features`, `Supports` and `VerifyRequire` read it and are
  safe on `nil`.
* **Provide** (host operation `provide`, host capability `reins.CapProvide`, pipes only).
  `client.Provide(ctx, reins.Provision{...}, reins.Withdrawal{...})` adds or replaces items (controllers with the
  capabilities each handles, `ProvidedController`; tools; models with their chat features, `ProvidedModel`;
  policies; context builders; observers) and withdraws names, and answers `ProvidedNames`, what the connection
  provides afterwards. A request with nothing to change is `invalid_message`. `Connect` with
  `Options.Capabilities` nil offers the host capabilities `provide` and `artifacts` (a given set as it is), and
  when the runtime lists `provide` it sends one `provide` right after `hello` with what `hello` cannot carry: each
  controller that implements `reins.CapabilityDeclarer` with the capabilities it handles (scripts declare theirs),
  each model that implements `reins.FeatureDeclarer` with its chat features, and the context builders and
  observers (nothing is sent when there is none; a failure fails `Connect`). Over HTTP a remote worker announces
  again instead.
* **Update** (G2). `client.Update(ctx, reins.Handlers{...}, reins.Withdrawal{...})` changes what a client serves
  and tells the runtime: on a pipe with `provide` it installs the added handlers, sends `provide` (undone when the
  runtime refuses it) and removes the withdrawn ones once the runtime took the withdrawal; over HTTP
  (`ConnectHTTP` with a `Worker`) it announces the remote worker again; a worker on a pipe cannot. A name both
  added and withdrawn, or withdrawn twice, is `invalid_message` (`data.path` `/params/withdraw/<kind>/<i>`)
  before anything is sent. An `Agent` given a `Config.Client` that does not serve its loop's controller, tools,
  models or policies adds them with `Update` when the client can, and refuses the client otherwise.
  `client.ControllerCapabilities(name)` is the capability set that governs the runs of a served controller
  (section 3.3, G3): the controller's declared set intersected with what the runtime offered, plus the base set,
  once declared; the connection's set otherwise. An agent compares a declaring loop controller with it.
* **Context builders and observers** (section 7.9). `Options.ContextBuilders` serves each
  `reins.ContextBuilder` (`ContextBuilderFunc`) as the adapter capability `context:<name>`: `Assemble` gets a
  `ContextRequest` (the role, the model call's `Args`, `Chat()` for the `ChatRequest`, `MaxTokens`, `MaxBytes`)
  and returns a `ContextValue` (the args the model gets, the items it considered, the tokens). `Options.Observers`
  serves each `reins.Observer` (`ObserverFunc`) as `observer:<name>`: `Observe` gets an `ObserverBatch` (the
  events and how many were dropped). `hello` does not list them; the runtime learns of them through the
  `provide` that follows `hello`, `Provide` or `Update`, and a worker or remote worker lists them under the
  worker capability `provide`. A request for one that arrives before that is `unsupported_capability`.
* **Artifacts of a call** (host capability `artifacts`). In a served tool, model or controller,
  `reins.ArtifactsFrom(ctx)` is the request's `*CallArtifacts`. In a tool, `Put(ctx, kind, mediaType, content)`
  (or `PutArtifact` with a `reins.NewArtifactPut`) creates an artifact of the run while the call is in flight and
  returns its `ArtifactRef`; elsewhere (a decide request, a model, a context builder) it fails with `conflict` and
  `not_in_flight` without sending anything, and on a host connection that did not negotiate the host capability
  `artifacts` (or a worker that did not negotiate the worker capability) with `unsupported_capability`.
  `Read(ctx, run, ref, reins.Offset(n), reins.Limit(n))` reads one of the run, or of a descendant run;
  `ReadAll(ctx, run, ref, limit)` reads a whole artifact of at most `limit` bytes in pages (`validation_failed`,
  `too_large`, with `limit` and `size`, above it). A process worker uses the worker requests `artifact` and
  `put_artifact`, a remote worker the lease steps `artifact_read` and `artifact_put`. Kinds are
  `ArtifactJSON` (must parse), `ArtifactText` and `ArtifactLog` (UTF-8) and `ArtifactBinary` (sent in base64).
* **Structured output and media** (section 7.7). `ChatRequest.Structured` (`StructuredRequest{Name,
  Description, Schema}`, not with tools) asks for a value that satisfies a JSON Schema, and `ChatOutput.Structured`
  carries it. `ImageBlock`, `ImageFromBytes`, `DocumentBlock` and `UserBlocks` build media blocks over a
  `MediaSource` (`Base64Source`, `ArtifactSource`, `ArtifactSourceIn`, `TextSource`); `ToolResultParts` builds a
  tool result of text and image blocks, and `ContentBlock.ResultParts` reads one.

## Script controllers

```go
fix := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
	reply, err := ctx.Model("coder", reins.ChatRequest{Messages: []reins.Message{reins.UserText("...")}})
	if err != nil { return reins.Outcome{}, err }
	checked, err := ctx.Tool("check", map[string]any{"name": "tests"})
	if err != nil { return reins.Outcome{}, err }
	ctx.Emit("checked", map[string]any{"passed": len(checked.Evidence)})
	return ctx.Success(map[string]any{"reply": reply})
})
client, err := reins.Connect(ctx, reins.Options{
	Controllers: map[string]reins.Controller{"fix": fix},
})
```

Each controller that declares the capabilities it handles (`CapabilityDeclarer`) has its own capability set
(revision 1.4, G3). A script declares `ScriptCapabilities`: the set of the Rust script controller with `children`,
not `signal`, `verify` or `budget`, plus `run_info` and `deadline`, whose member a script ignores but whose
deadline ends its decide context. When the runtime lists the host capability `provide`, `Connect` sends each
declaring controller's set in the `provide` that follows `hello` (a worker lists it in its hello reply, a remote
worker in its second announcement), and the runtime governs that controller's runs with the base set plus what it
declared and the runtime offered: `client.ControllerCapabilities(name)` reads that set, which may be wider than
the connection's. Two controllers on one connection therefore get different sets: a signal to a script's run fails
with `unsupported_capability`, while the run of a controller that declares `signal` accepts it (conformance
scenarios `host-extensions-controller-capabilities` and `workers-controller-capabilities`). The connection's own
set still governs controllers that declare nothing, and every run on a runtime without `provide`; so `Connect`
with `Options.Capabilities` nil still offers in `hello` only what every declaring controller handles, which keeps
a script safe on an older runtime. A host that sets `Options.Capabilities` gets exactly that set for its
connection; on a wider set without `provide` a Go script ignores signals and budgets, and fails the run with the
gate's error when a `finish` is rejected. An `Agent` refuses a connection, its own or a `Config.Client`, whose set
for a script of its loop (the per-controller set once declared, the connection's otherwise) holds more than the
script handles.

Host capabilities (`reins.CapRemoteWorkers` and `reins.CapWorkerPolicies`, section 3.3) are negotiated in the
host hello only and never govern a run, so they are never part of `Capabilities()`. `Connect` with
`Options.Capabilities` nil also offers `worker_policies` (revision 1.4), so that a run may name a policy a worker
serves (`reins.WorkerPolicy(worker, name)`, `{"kind": "worker", ...}`); `HasCapability` reports a host capability
that was offered and answered, and over HTTP every host capability.

A script runs again from the start at each decision; the outcomes of its earlier actions come from a journal in the
controller state. The journal is the one of section 6.8 of the specification, which every implementation shares
(the Rust reference `core/src/script.rs`, Python and TypeScript): `{"journal": [...], "pending": {...}}`, each
entry the controller event without its `null` members plus `"args": "sha256:<hex>"` of the RFC 8785 form of what
the script asked with. `InputWith(prompt, schema)` asks for input that satisfies a JSON Schema, and the schema is
part of the digest. The state a decision writes is bounded by its RFC 8785 length: 1 MiB by default,
`WithJournalLimit` clamps another bound into 1 KiB to 8 MiB (`MinJournalLimit`, `MaxJournalLimit`). The results of
a `Join` count in full, with the children's outputs, diffs and evidence.

**Child runs** (capability `children`, sections 6.8.9 and 10.11). `ctx.Spawn(children ...reins.ChildSpec)` creates
child runs and returns a `[]reins.SpawnedChild` (key and run ID, `<effect>/<key>`, in the order given); it does not
wait. `ctx.Join(runs ...string)` waits for the runs named, or with no argument (`Join()`, a nil slice) for every
child not yet joined, and returns their `[]reins.ChildResult` (status, output, diffs, evidence, error) in the order
of their spawns. A child that failed is a result; a refusal (`validation_failed` with `data.reason`
`duplicate_key`, `not_a_child`, `fan_out` and so on) is the error, which the script may handle. Both are journaled
like the other actions: the digest of a spawn is over `{"children": [...]}` as the action carries them, the
digest of a join over `{"runs": [...]}`, or `{}` without runs. A `ChildSpec` with `Grants: nil` takes the parent's
grants and one with `Grants: []string{}` none; a decoded `ChildSpec` holds its input as a `json.RawMessage`.

```go
spawned, err := ctx.Spawn(
	reins.ChildSpec{Key: "lexer", Input: map[string]any{"part": "lexer"}},
	reins.ChildSpec{Key: "ast", Controller: "reviewer", Input: map[string]any{"part": "ast"}, Grants: []string{"fs.read"}},
)
if err != nil { return reins.Outcome{}, err }
results, err := ctx.Join() // every child: results[0].Status, results[0].Output, results[0].Diffs
```

**Tools of MCP servers that ask for input** (section 6.8.8). `ctx.MCPCall(server, tool, args)` calls the tool
`mcp.<server>.<tool>` and, while it fails with `tool_failed` and `data.reason` `input_required`, answers the
server's requests in RFC 8785 order of their keys (UTF-16 code units): an elicitation with `Input` (or `InputWith`
and its schema), a sampling request with `Model` on its role, then the companion tool `mcp.<server>` with the
continuation and the responses. It returns the tool's `ToolOutcome`, its error (also an `input_required` whose
requests cannot be read), or the error of an `Input` or `Model` action. After `DefaultMCPRounds` (8) rounds a server
that still asks ends the call with `blocked`; `MCPCallWithRounds` sets another number, clamped into
1..`MaxMCPRounds` (64). Every step is an ordinary journaled action.

**Run information** (revision 1.4). `ctx.RunInfo()` is the decide request's run information (`nil` without the
capability `run_info`); `ctx.Tools()`, `ctx.VerifyRequire()` and `ctx.Features(role)` read it. It is not journaled:
a request sent again after a recovery may carry another, so a script that branches on it must branch the same way
on the replay of earlier steps.

**Structured model calls** (section 6.8, revision 1.4). `ctx.Structured(role, name, fields, schema)` asks the role
for a value that satisfies `schema` (an object or a boolean) through `ChatRequest.Structured`: one user message
whose content is the RFC 8785 form of `fields`, and `{"name", "schema"}`. It is an ordinary journaled model action
(the digest of `StructuredRequestArgs`, the same as Rust's `ctx.structured`) and returns the model's structured
value. A model that answers without one fails with `model_failed` and `data.reason` `no_structured_output`; a bad
name, schema or fields is `bad_arguments`. `StructuredInto` decodes the value into a Go value.

**The tool convention** (`Ask`, the Python `_structured` and the TypeScript `ask`). For a model without the
feature `structured`, `ctx.Ask(role, method, fields)` sends the same user message with one tool, `method`,
described as "Answer the request by calling `<method>` with the result.", and returns the arguments of the
model's first call of it; a model that does not call it fails with `validation_failed`. Its requests are
byte-for-byte those of Python and TypeScript, so their journals replay across bindings. `AskInto` decodes.

**Trials** (revision 1.4). `ctx.Trial(patch)` forks the run's workspace (`workspace.fork`) and applies `patch` in
the fork (`workspace.apply_patch`); `trial.Tool` calls tools there and `trial.Success(output)` finishes with the
fork's revision. `defer trial.Close()` discards the fork (`workspace.discard`) unless it was selected, when the
run information lists `workspace.discard`; without run information it does nothing, and the fork lives until the
run's workspaces are released. While the journal still records later steps, `Close` follows it (it discards
exactly when the next recorded step is `workspace.discard`), and while the script is being suspended at an action
it does nothing, so a deferred `Close` never asks for an action of its own then. `trial.Discard()` discards at
once; after it, or after the script calls the tool `workspace.discard` on the trial's workspace itself
(`trial.Tool` or `ctx.ToolIn`, answered or failed), `Close` asks for no second discard, as the Python and
TypeScript trials do, so the three write the same journal for the same script.

A decide request the script controller cannot answer fails with `internal` and `data.reason`
(`ScriptErrorReason(err)` reads it), so the run fails with `controller_failed`:

| `data.reason` | When |
|---|---|
| `not_deterministic` (`ScriptNotDeterministic`), with `data.step` | A replayed action differs from journal entry `step`, or the script ended after `step` actions while the journal records more. |
| `unexpected_event` | The event does not answer the pending action. |
| `bad_journal` | The state is not a script's state: another member than `journal` and `pending`, an entry or a pending action without a journaled type or an `args` digest, an error or evidence that cannot be read. |
| `bad_arguments` | The script asked for an action it cannot describe: arguments that are neither an object nor `nil`, a name that is not a name, a workspace that is not a workspace ID, an input schema that is neither an object nor a boolean, a custom event with a bad name or data, a `Spawn` without children or with a child that is not a child specification (a bad key, controller, budget or grant, an input that is not JSON), or a `Join` whose runs are given but empty, name a run twice or hold a value that is not a run ID. The script does not get an error for it: its code after the call does not run. |
| `awaited_outside` | The script ended its goroutine itself (`runtime.Goexit`) without asking for an action or returning, or it stayed blocked on something other than its context for the blocked limit (below). |
| `journal_limit`, with `data.limit` and `data.size` | The state of the reply would be longer than the bound. |

Programs branch on the code and the reason; messages are for people. `script_fixtures_test.go` plays every
conversation of `protocol/fixtures/journal` (the reference script `journal-echo`) through a served script and
recomputes the digests of `args-digests.json`; `script_journal_test.go` builds a small Rust program against
`reins-core` and checks, step by step, that Rust and Go make the same decisions from journals written by either.

A script must be deterministic and must reach the outside world only through its `ScriptContext`. **A script that
waits on something else** (a channel, a lock, a sleep, the network) is detected (G7), as Python and TypeScript
detect a foreign await. In the replay a `ScriptContext` call returns at once or ends the script's goroutine, so a
correct script never waits. While a decision runs longer than 10 ms, a watcher samples the goroutine dump
(`runtime.Stack`, every `min(limit/4, 100ms)`); when the script's goroutine and every live goroutine it created,
directly or not, stay parked (a channel, `select`, a sleep, `IO wait`, a semaphore, a `sync` primitive, a system
call) for the blocked limit, the decide call fails with `internal` and `awaited_outside`: "the script awaited
something other than its context; scripts may only await ctx calls (it was blocked in `chan receive` for 1s)". The
runtime then fails the run with `controller_failed`. A script that computes, or waits on a goroutine of its own that
computes, is not blocked.

| Setting | Default | Bounds |
|---|---|---|
| `WithBlockedLimit(d)` | `DefaultBlockedLimit` (1 s) | 0 turns detection off; others are clamped into 10 ms (`MinBlockedLimit`) to 10 min (`MaxBlockedLimit`) |

Its limits: a goroutine whose creator has ended is no longer known as the script's, so a script that waits on such a
goroutine while it computes can be taken for blocked; a dump the binding cannot read (longer than 16 MiB, or a
format of a future Go release, which `TestDumpFormatOfThisToolchain` catches) detects nothing, and the decide
request then waits until its context ends, at the request's `deadline_ms`, and fails with the context's error. Go
cannot stop a goroutine: the blocked one stays parked, at most one per failed run. A script that panics, or returns
the zero `Outcome`, fails the decision with `internal` and no `data.reason`: these are programming errors of Go
scripts, outside the reasons of section 6.8.7.

## Composing an agent

```go
toolSet := tools.Combine(tools.Editing(), tools.Host(parity))
agent := reins.New(reins.Config{
	Model:    reins.Anthropic("model-name"),
	Context:  coding.RepoContext(),
	Tools:    toolSet,
	Loop:     coding.Repair(coding.MaxRepairs(2)),
	Verify:   coding.Require("parity"),
	Policy:   reins.StaticPolicy(reins.DecisionAllow),
	Grants:   tools.Grants(toolSet),
	Store:    reins.SQLiteStore("/var/lib/app/runs.db"),
	MaxSteps: 24,
})
defer agent.Close()
run, err := agent.Start(ctx, reins.Task{Goal: "Make add() add.", Workspace: reins.Disposable("/src/calc",
	reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec)})
result, err := run.Wait(ctx)
```

`Agent.RunConfig()` is the run configuration the agent sends: the loop's controller and options, the model bound to
the loop's role (`coder` for `Repair`, `reviewer` for `Review`), the tools, workers, policy, gate, context builder,
grants and budget (`MaxSteps`). `coding.Repair` keeps its checks and the gate in step as the Rust
`Repair::configure` does: a gate name whose check tool is a tool of the run becomes a check of the loop, and every
check's evidence joins the gate. `Agent.Start` starts the runtime on first use (`Config.Runtime`) and serves what the
configuration needs: host controllers of the loop (`HostLoop`), host tools, `ServedModel` models and `ServedPolicy`
policies. `Agent.StartWith(ctx, task, reins.StartOptions{Run: id})` starts a run with an ID the host chose, so a
host that lost a `start` reply can send it again (`conflict`, `run_exists`, starts nothing twice). The runtime the
agent starts offers only the capabilities the loop's served controllers handle (a `Script` loop: no `signal`, `verify` or `budget`), and
an agent refuses a connection that negotiated more. A `*Run` handle carries every host operation for its run.

Two parts of the plan's sketch are not settings of a run, and the binding does not pretend they are:

* `Store` is a setting of the runtime process (`--store`). The agent passes it to the runtime it starts; combined
  with an existing `Config.Client` it is an error.
* What a host serves belongs to its connection, not to a run. Since revision 1.4 it can change after `hello` (G2):
  an agent given an existing `Config.Client` that does not serve the configuration's controllers, tools, models
  or policies adds them with `client.Update` (the host operation `provide` on a pipe that negotiated it, a second
  announcement of the remote worker over HTTP; conformance scenarios `host-extensions-provide` and
  `workers-update`), and refuses the client only when it cannot change what it serves: a runtime without
  `provide` (`host-extensions-provide-not-negotiated`) or a worker on a pipe.

## Tests

`go test ./...` runs everything; `go test -race ./...` too. The tests need a runtime: `REINS_RUNTIME` when it is set;
otherwise they run `cargo build -p reins-runtime --bin reins-runtime` in the repository root and use
`target/debug/reins-runtime`; without cargo they use that binary if it exists. They skip, saying why, only when
there is no cargo and no binary; a build that fails, or a `REINS_RUNTIME` that does not exist, fails them. The
cross-language journal test also builds `testdata/scriptjournal` (a Rust program against `reins-core`, built into
`target/` with `--offline`) and skips only without cargo.

Everything runs offline, without credentials or a terminal. Every line the binding sends is validated against the
protocol's schemas. The embedded schemas (`internal/schema/v1`) are copies of `protocol/schema`; a test fails when
they drift, and `go generate ./internal/schema` copies them again.

| File | What it covers |
|---|---|
| `client_test.go` | `hello`, capabilities, `start`, `events`, typed events, idempotent `cancel`, `run_exists`, `not_found`; `PendingRequest` keeps the wire form of `effects`, `paths` and `base_hashes` (absent, empty or set). |
| `run_test.go` | A Go script served through the runtime with host tools (progress), a host model (deltas), a host policy that defers, approval and input resolution, checkpoints, emits, subscriptions with ephemeral events; closing and abandoning subscriptions; `signal` and `cancel` (the tool's context is cancelled), abandoned and deadline-bounded waits; `unsupported_capability` for signals; scripts with and without `verify`; finding the runtime; concurrent runs on one connection. |
| `recovery_test.go` | `resume` in a second process after `Close`, and after `Kill` once the lease expires (SQLite store, state directory); artifacts of values beyond the inline limit. |
| `errors_test.go` | How handler errors, panics and extension codes reach the run; `invalid_message` with `data.path`; `validation_failed`; a runtime that refuses its arguments or its store, its exit described once. |
| `fake_test.go` | A fake runtime through `Attach`: a `hello` reply that chooses a version outside the offered range (refused at once), `unsupported_version`, `unsupported_op`, `invalid_message`, `unsupported_capability`, decide requests without `op`, unknown cancels and replies, connection faults, unknown event types, no deltas after `cancel`; a handler error whose `Error` method panics; a `deadline_ms` of 2^53-1. |
| `agent_test.go`, `compose_test.go` | The composed configuration of the plan's sketch (validated against the schema), composition errors (`validation_failed`), a given client that negotiated `provide` getting the loop's controller with `provide` (G2) and one that did not refused, an agent that repairs a file in a disposable workspace with `coding.Repair`, a served model and a host `parity` check; `coding.Repair` whose only option is a check, or whose gate names a check of the run; `Agent.StartWith` with a host-chosen run ID (`run_exists` the second time). |
| `script_journal_test.go` | Rust and Go script controllers on the same journals, and the recorded exchanges of `protocol/fixtures`. |
| `script_fixtures_test.go` | Every conversation of `protocol/fixtures/journal` played to a served `journal-echo` script, each reply compared as a JSON value and each error by code and `data`; the digests of `args-digests.json` recomputed by asking for each action. |
| `children_test.go` | Child runs against the runtime, over a pipe and over HTTP: a script spawns two script children that each ask the host for an input and joins them; with `max_concurrency` 1 the second child waits for a slot (its log only `run.started` with its parent, the parent running with no request), the parent's log in its exact order, the spawn's and the join's run IDs and outputs; the runtime killed while the parent waits in its join, a new process on the same SQLite store (a new script controller over the pipe, `--recover` over HTTP) resuming the tree once the lease lapses, the parent's journal replayed. `MCPCall` against the runtime's MCP wiring with the fixture server of `adapters/mcp` (skipped without `python3`): a form elicitation answered as an input, a sampling request served by a host model on the role of the settings, both through the companion tool `mcp.fx`. |
| `deadline_test.go` | A served controller's context ends at the decide request's `deadline_ms` (and the controller gets `deadline_exceeded` then), and has no deadline without it; `deadline` is offered by default and declared by scripts. |
| `contexts_test.go`, `wirefake_test.go` | Every call with a cancelled, expired or in-flight-cancelled context sends nothing or abandons cleanly (late replies discarded, abandoned subscriptions unsubscribed), goroutines back to their baseline; `Close` during in-flight calls and racing calls, with a handler that ignores its context. |
| `process_test.go` | The runtime killed (SIGKILL, SIGTERM) in the middle of calls: every pending call, served handler and subscription ends promptly with the exit status; a runtime that dies after `hello`; 32 runs from many goroutines on one runtime, closed while calls wait. |
| `subscriptions_test.go` | Subscriptions ended by the runtime, by concurrent `Close` calls (one `unsubscribe`), by an invalid notification and by the connection; ephemeral floods; a consumer that falls behind by more than the durable bounds (resubscribed, nothing lost); unknown events and members kept byte for byte; every registry code and application codes mapped to `*Error`. |
| `handlers_test.go` | Served tools, models, policies and controllers that panic, call `runtime.Goexit`, block, ignore their deadline, are cancelled, or return bad codes, values, evidence or data; duplicate request IDs. |
| `script_edge_test.go` | Rust and Go scripts on Unicode names, keys and values, numbers at the edges of 64 bits and doubles, deep nesting, long strings, custom events, rejected arguments, hand-written journals and the journal bound to the byte; scripts that reorder effects, change arguments, ask for fewer or more actions (`not_deterministic` at the same step in both), events that answer another action (`unexpected_event`), every call a script cannot describe (`bad_arguments` in both); Go-only misuse (panics, foreign goroutines, blocking, a script that ends its goroutine, values and schemas that are not JSON). |
| `vdiff_fixtures_test.go`, `vdiff_test.go`, `vdiff_internal_test.go`, `vdiff_unix_test.go` | Every case of `protocol/fixtures/vdiff` (each file's digest checked against `MANIFEST.json`): `Check` agrees with `ApplyTo`, the tree after it or the refusal with its `data` and the directory unchanged, applying twice is `stale_revision` with every path; malformed literals, lengths, base85 lines, unpaired surrogate escapes, `1.0` for the version, repeated members and bytes that are not UTF-8; format characters in paths; a symlinked root, link loops; a sparse file over 1 GiB (`too_large`); a named pipe (`not_regular`); a write that fails at each step (no temporary file left, the written paths reported as stale); every NTFS and HFS+ alias of `.git` refused as a path and as a link's target (names that only look alike apply), a link target with a NUL byte refused as `bad_path`; a directory replaced by a link outside the root just before a mkdir, a temporary, a rename or a deletion refused there as `bad_path`, with nothing written or deleted outside; the Windows names and links refused with the Windows rules on; `Run.VerifiedDiff` against a fake runtime (`digest_mismatch` and `bad_format` with `data.ref`). |
| `artifacts_test.go` | `ReadArtifact` refuses content that is not the artifact (U+FFFD in place of bytes, a short artifact, a wrong digest); a command's log that is not UTF-8, written by `exec.run`, read back byte for byte with the descriptor's size and digest, whole and in 7-byte chunks (`base64` and `utf8` chunks). |
| `worker_policy_test.go` | `WorkerPolicy` in a run configuration (marshalled, read back, checked against the configuration schema, through an `Agent`); `Connect` offers `worker_policies` by default and `HasCapability` reports it only when the runtime answered it, never in `Capabilities()`; a given set as it is. |
| `capabilities_test.go` | `Connect` without `Options.Capabilities` offers only what served scripts handle (no `signal`, `verify` or `budget`), and a given set as it is; a run of an agent whose loop is a script refuses a signal with `unsupported_capability` and completes; an agent refuses a given `Client`, or its own runtime asked for every capability, that negotiated more than its script handles. |
| `tools_discard_test.go` | `tools.Discard` (`workspace.discard`, revision 1.4) declares `fs.write`, so `tools.Grants` of a set with it grants `fs.write`: a script forks the workspace, discards the fork and finds it `not_found` with `data.workspace` afterwards. |
| `wait_test.go` | `Wait` on a run that stays running, with deadlines of 45 and 120 ms, sends at most three `result` requests and returns `context.DeadlineExceeded`. |
| `http_test.go` | `ConnectHTTP` against the runtime (`internal/httpruntime` starts it with `--http 127.0.0.1:0` and principals whose tokens the test generates): a served script controller, tool and model with a run ID of `..`, event streams that end, `Unsubscribe` of ended subscriptions, long polls, error codes (`token_invalid`, `not_permitted`, `not_found`, a host controller or policy refused), no token in any error or diagnostic, endpoint and token checks, cancellation reaching a leased handler through its renewal, abandoned and deadline-capped waits, a subscription that resumes across a runtime killed and restarted on the same SQLite file; against `httptest` servers: answers outside the protocol as `ErrTransport`, a 400 `unsupported_version` as a protocol error with its data (a version mismatch over HTTP), path encoding and prefixes, `Close` cancelling requests in flight. |
| `http_faults_test.go` | `ConnectHTTP` and the remote worker against raw-socket servers that misbehave: bodies cut off in the middle, chunked bodies and event streams that never end, wrong content types, oversized lines and events; redirects to another host or port, never followed and never sent the token, also with an `HTTPClient` of the caller's; 401, 410 and 5xx answers, `Retry-After` honoured and bounded (one longer than `RequestTimeout` is not waited for), a token the server echoes redacted in errors; every call cancelled or timed out with no goroutine or connection left; event streams resumed with `Last-Event-ID` that lose and repeat no durable event and refuse a skipped sequence number or another run's event; leases renewed under slow handlers, renewals at most every 100 ms whatever `expires_in_ms` says and bounded by the lease when they get no answer, late replies after expiry, a handler that never returns, Unicode results, and a result too large for a body answered with an error reply instead of left to expire; requests in origin form. |
| `headless_test.go` | The release test "run without a terminal": a copy of the test binary started in a new session (no controlling terminal), with standard input at end of file and an environment that holds only the runtime's path, runs a run whose tool call is deferred, answers the approval through the API and prints the structured result (Linux and macOS). |
| `durable_leases_test.go` | The announcement of a client that serves over HTTP lists `durable_leases`, which is not among its capabilities; a reply whose post fails at the transport level four times, and a renewal that fails three times, are tried again with a delay doubling from 50 ms, the handler of a call that is not idempotent runs once and is not cancelled; a delta that fails twice is posted again, in order before the reply; while the runtime does not take deltas, at most 64 of at most 1 MiB together wait, the newest arrive in order and the dropping is logged once; the body of a 2 s lease that arrives 1.5 s after its head still gets its renewal in time (the lease's time counts from its answer), and the handler keeps its lease and replies. |
| `worker/worker_test.go` | `worker.Serve` on pipes: hello answered (twice) with protocol, name, version, capabilities and provides, defaults and a script's capabilities; `unsupported_version` with `received` and `supported`; hellos with an unknown or a missing member (`invalid_message` with `data.path`), without a string `id` (logged, the next request served); decide before and after hello, invoke, an unknown tool; `cancel`; the end of the input with a handler that returns and one that ignores its context (`ErrHandlersRunning` after `Grace`); the end of `ctx`; a line longer than 16 MiB (`invalid_message`, also when the input ends while a handler returns); out-of-range grace periods and bad capability names refused; policies listed and provided only when the runtime's hello offers `policies` and withdrawn by a hello without it, a query before then `unsupported_capability`; a policy query's context ending at its `deadline_ms` and on `cancel`; `provide` and `artifacts` listed only when offered: without them no context builders or observers are listed and their requests and a tool's put are `unsupported_capability`, with them a context request and an observer batch are served and a put goes out as `put_artifact` with the call's id, and a later hello without them withdraws them. |
| `worker/protect_test.go` | The test binary as a worker whose tool prints with `fmt.Println`, starts a child process with `os.Stdout` (`sh`; `cmd` on Windows) and writes to the standard output without `os.Stdout`: every line of the standard output is a protocol message, the noise is on standard error (every platform). |
| `worker/http_test.go` | `worker.ServeHTTP` against an `httptest` endpoint: the token from the options, the options' file (trimmed), `$REINS_TOKEN_FILE` over `$REINS_TOKEN`, `$REINS_TOKEN`, always removed from the environment; no token, endpoint or name, a token file too long, empty, a directory or missing, out-of-range leases refused before anything is sent, errors that name the file and never the token; a token file of exactly 4096 bytes; `Ready` after the announcement, never for a refused one; the end of `ctx` with a handler that returns and one that does not; policies announced twice (without, then with `provides.policies`) when the answer lists `policies`, a policy lease answered, and both announcements again after a `409 conflict` `hello_required`; one announcement and `unsupported_capability` for a policy lease when it does not; a leased policy query's context ending at its `deadline_ms` (`deadline_exceeded`) and when a renewal answers `cancelled`; a second announcement with context builders refused with `invalid_message` at `/provides/context_builders`, followed by the plain one again, after which a leased context request is `unsupported_capability` and tools are still served. |
| `worker/policies_runtime_test.go` | Policies served by workers under the runtime (revision 1.4, H1), with the Go policy worker `worker/internal/testworkers/policies` as a process worker over pipes and as a remote worker over HTTP (`worker.ServeHTTP`, announced twice), and through the host's own remote worker (`HTTPOptions.Policies`): allow, deny (the tool never runs) and defer (a person allows), each `policy.decided` with its reason; a query that never answers denies at the run's `deadlines.decide_ms`, its handler's context ending at its deadline or at the runtime's cancel; a run cancelled while its query waits cancels the query (`context.Canceled`; over HTTP the refused renewal) and runs no tool; a pipe host that does not offer `worker_policies` gets `unsupported_capability`, a policy the worker does not serve `validation_failed` at `/config/policy/name`. |
| `worker/runtime_test.go` | `TestGoRemoteWorkerStopsOnInterrupt`: the remote worker exits 0 on `os.Interrupt`, what Ctrl-C and Ctrl-Break are on Windows (there the Python binding's `test_stop_signals.py` sends a real Ctrl-Break). The Go test workers (`worker/internal/testworkers`, built once) under the runtime: `texttool` serving a host script's `text.words` from `config.workers`; `controller` serving `go-words`, a script that uses `workspace.read`, a host tool and `texttool`; `remote` over HTTP with its endpoint, token file and name from the environment (the file over a `REINS_TOKEN` that is also set), ready, serving a run's tool call and exiting 0 on SIGTERM. |
| `mixed_test.go` | A Go host serves a run's script controller while a Python tool worker (`bindings/python/tests/workers/text_tool_worker.py`) that the runtime starts from `config.workers` serves `text.stats` in the same run, next to the built-in `workspace.read`; skipped, saying why, without `python3`. |
| `conformance/` | The language-neutral conformance suite (`conformance/scenarios`) through the public package only, each scenario over its own transport and over HTTP (`ConnectHTTP`, or recorded as not applicable there with the scenario's reason); the host's policies are served over HTTP by its remote worker (announced twice, revision 1.4), the principal `tenant` sees only its own runs, and a policy rule with `block` waits for the runtime's cancel or the query's deadline; with `REINS_CONFORMANCE_RESULTS` set it writes `go.json` for `conformance/MATRIX.md` (see [`conformance/README.md`](../../conformance/README.md)). |
| `extensions_test.go` | The revision 1.4 types against every fixture of their schema definitions (decoded and encoded back to the same JSON value); the `RunInfo` accessors; `Provide` on a wire fake (the request validated, the answer read, nothing to change refused); a served context builder and observer (arguments, values and errors validated both ways); a served tool that creates and reads artifacts, and a decide request that may not create one; a put without the host capability `artifacts` (`unsupported_capability`, nothing sent); an `Update` whose provide the runtime refuses (the added tool does not serve, the withdrawn one still does); media blocks, tool results with images and structured requests. |
| `phase4_test.go` | Revision 1.4 end to end against the runtime, over a pipe and over HTTP (the client as the remote worker `go-host`): per-controller capability sets (a signal refused for the controller that does not declare it, accepted for the one that does) and run information in decide requests; `Update` adding a controller and a tool (a run of them refused before, run after), refusing a name both added and withdrawn, withdrawing, and an `Agent` on that client providing its loop; a served context builder assembling a model call's input and an observer receiving the run's events; a served tool putting a JSON and a PNG artifact, reading them back (`ReadAll` and its bound), a model receiving the image as base64, `Structured` and `Ask`; `Trial` whose deferred `Close` discards the fork (`workspace.discard` after `workspace.fork`). |
| `lease_artifacts_internal_test.go`, `provision_internal_test.go` | The lease steps `artifact_read` and `artifact_put` built exactly as the HTTP fixtures record them; `NewArtifactPut` by kind; what a host provides after `hello` (declared capabilities and features, context builders, observers), validated against `ProvideRequest`. |
| `script_helpers_test.go` | `RunInfo` read from the request and never journaled; `Structured` against the journal fixture `echo-structured` and its digest, without a value (`no_structured_output`) and with bad arguments; `Ask` and `Trial` replaying `protocol/fixtures/journal/echo-trial-ask.jsonl` with digest cases 20 to 24 of `args-digests.json` (an explicit discard, and the discard at the deferred `Close` with run information that lists `workspace.discard`), `Ask` with no fields (case 21), a model that does not call the method, string arguments; `Trial` forks and applies, keeps the fork without run information, discards when offered, not when selected, not again after the script discarded the fork with the tool (the journal Python and TypeScript write for the same script), follows the journal on replay and does nothing while the script is suspended. |
| `retry_after_test.go` | `RetryAfter` and `IsRunOwned` on the fixture `conflict-run-owned`, wrapped errors, absent, negative, fractional and huge values, and other errors. |
| `internal/httpruntime/stop_test.go` | How the tests' HTTP runtime is stopped on each platform: SIGTERM on Unix; on Windows the end of its input (`--stdio` on a pipe never written), both plans run here against the real runtime. |
| `internal/jsonx` | RFC 8785, `serde_json` number text and the quoting of the messages; `args_hash` of every hashed fixture of `protocol/fixtures`. |

## Gaps

What the protocol and the runtime lack for this binding is recorded in
[`docs/missing-primitives.md`](../../docs/missing-primitives.md), sections "Step 5: the Go binding", "Step 6"
(which records G5 as resolved and the binding defects fixed in step 6) and "Step 7" (G6 resolved; over HTTP, H1:
no host-served policies). Step 8 closed H5 (the package `worker`), H2 for this binding (`durable_leases`), G4
(controller deadlines), G8 (the script journal of section 6.8), P3 (`VerifiedDiff`) and the worker side of H1
(policies served by workers and remote workers, `WorkerPolicy`).

Revision 1.4 is wired through: the `provide` that follows `hello`, `Update` (G2), per-controller capability sets
(G3), served context builders and observers on every transport (P8), artifacts of a call for hosts, workers and
remote workers (P1), structured output and media, `Trial` and `Ask`; the Go runner plays every scenario
(`conformance/results/go.json`). A worker on a pipe cannot change what it serves after its hello reply; the
protocol has no request for that.
