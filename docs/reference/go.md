# Go reference

This page lists the settings, operations, handlers, errors and bounds of the Go package `reins`; start with its
[README](../../bindings/go/README.md), which shows the common tasks.

- [The packages](#the-packages)
- [Starting the runtime](#starting-the-runtime)
- [Models and keys](#models-and-keys)
- [Host operations](#host-operations): [waiting and cancelling](#waiting-and-cancelling),
  [subscriptions](#subscriptions), [events](#events), [artifacts](#artifacts)
- [Applying a change](#applying-a-change)
- [Agents](#agents)
- [Tools](#tools)
- [Controllers, models and policies](#controllers-models-and-policies)
- [How handlers run](#how-handlers-run)
- [Context builders and observers](#context-builders-and-observers)
- [Run information](#run-information)
- [Structured output and media](#structured-output-and-media)
- [Artifacts of a call](#artifacts-of-a-call)
- [Capabilities](#capabilities)
- [Changing what a connection serves](#changing-what-a-connection-serves)
- [Script loops](#script-loops): [what the context offers](#what-the-context-offers),
  [asking a model](#asking-a-model), [trials](#trials), [child runs](#child-runs),
  [MCP tools that ask for input](#mcp-tools-that-ask-for-input), [the one rule](#the-one-rule),
  [scripts that block](#scripts-that-block), [the journal](#the-journal),
  [errors of a script](#errors-of-a-script)
- [Stores and recovery](#stores-and-recovery)
- [Workers](#workers): [standard output](#standard-output), [how a worker stops](#how-a-worker-stops),
  [remote workers](#remote-workers), [isolation](#isolation)
- [HTTP](#http): [serving handlers over HTTP](#serving-handlers-over-http), [leases](#leases)
- [Errors](#errors)
- [Tests](#tests)
- [What is not available](#what-is-not-available)

Words used on this page: the *host* is your program; a *controller* is what the README calls a loop; a *run* is one
task that a controller works on. The messages behind every operation are in the [protocol](../../protocol/README.md),
version 1.

## The packages

The module `github.com/aryehlev/reins/bindings/go` needs Go 1.24 or later and only the standard library.

| Package | What it holds |
|---|---|
| `reins` (the root) | The connection (`Connect`, `Attach`, `ConnectHTTP`), `Agent`, `Run`, `Script`, and every type, constructor and constant of this page. |
| `reins/tools` | Names and sets of the built-in tools; `Host`, `Worker`, `Combine`, `Grants`. |
| `reins/coding` | The built-in loops `Repair` and `Review` with their options, `Require`, `RepoContext`. |
| `reins/worker` | `Serve` and `ServeHTTP`, for a process that serves handlers. |

A client, an agent and a run may be used from several goroutines at once.

## Starting the runtime

`reins.Connect(ctx, options)` starts a `reins-runtime` process and speaks with it over its standard input and output. An
`Agent` does it on first use, with the options in `Config.Runtime`. The program is, in this order:

1. `Options.Runtime`;
2. the path in the environment variable `REINS_RUNTIME`;
3. `reins-runtime` on `PATH`.

`reins.FindRuntime(path)` does this lookup. A path with a separator must be an existing file; a bare name is looked up
on `PATH`. In a checkout, `cargo build -p reins-runtime` builds `target/debug/reins-runtime` (`reins-runtime.exe` on
Windows).

`ctx` bounds the start and the handshake only. The connection lives until `Close`.

| Member of `reins.Options` | Meaning |
|---|---|
| `Runtime`, `Args` | The program and its flags ([command line](runtime.md#command-line)), for example `--state-dir`. |
| `Env`, `Dir` | The environment (as `os.Environ`) and the working directory of the process. Default: those of your program. `Env` replaces the environment. |
| `Stderr` | Where its standard error goes, an `io.Writer`. |
| `ShutdownTimeout` | How long `Close` waits, 10 seconds by default ([errors](#errors)). |
| `Controllers`, `Tools`, `Models`, `Policies`, `ContextBuilders`, `Observers` | What your program [serves](#controllers-models-and-policies). |
| `Capabilities` | The exact [capabilities](#capabilities) to offer. |
| `Host` | The name and version your program gives in the handshake. Default: `reins-go` and `reins.Version`. |
| `Logf` | A function that takes the package's diagnostics. |
| `Trace` | A function called with `"send"` or `"recv"` and each protocol line. It must not block. |

The flags used most:

| Flag | For |
|---|---|
| `--store sqlite:PATH`, `--state-dir DIR`, `--recover`, `--lease-ms N` | [Stores and recovery](#stores-and-recovery) |
| `--settings FILE` | Everything else ([settings](runtime.md#settings)) |
| `--allow-endpoint URL`, `--allow-endpoint-key NAME=URL`, `--allow-key-env NAME` | [Models and keys](#models-and-keys) |
| `--allow-env-from NAME` | A [worker](#workers) that copies a variable of the runtime |
| `--isolation-claims refuse` | [Isolation](#isolation) |
| `--log` | Diagnostics on standard error |

The runtime writes nothing on standard error without `--log`. When it exits unexpectedly, the error that ends the
connection says how and quotes the last 8 KiB it wrote, once.

`reins.Attach(ctx, reader, writer, options)` speaks with a runtime over any reader and writer. It ignores the options of
the process, and its `ShutdownTimeout` is 1 second by default. When the peer does not end its output in that time,
`Close` closes the reader and the writer, if they are `io.Closer`s. A failed handshake closes them at once.

## Models and keys

A model role of a run is bound with a `reins.ModelBinding`: `Provider`, `Model`, `Options` and `Fallback`, a list of
targets tried in order when the model fails or does not answer in time.

```go
model := reins.Anthropic("MODEL")
model.Fallback = []reins.ModelTarget{{Provider: "anthropic", Model: "OTHER"}}
```

These functions make the common bindings:

| Binding | Provider |
|---|---|
| `reins.Anthropic("MODEL")` | the built-in Anthropic adapter |
| `reins.OpenAI("MODEL", baseURL)` | the built-in adapter for OpenAI-compatible servers, without a key |
| `reins.ServedModel(name, model)` | a model that your program serves; an `Agent` serves it by itself |
| `reins.Replay(name)` | a recording named in the runtime's settings (`models.replay`; [recording and replay](models.md#recording-and-replay)) |

A fallback can be a model that your program serves too: `reins.ServedModel(name, model).Target()` makes the entry of
`Fallback`, and an `Agent` serves it as well. A fallback has no fallbacks of its own: the target of a binding that has
some is refused with `invalid_message`.

To use one `reins.ModelFunc` for several roles, or for a role and a fallback, call `ServedModel` once and use its value
for each. Go cannot tell whether two functions are the same, so an `Agent` refuses two bindings of one name with
`validation_failed`, unless both hold the same pointer.

A key is never part of a configuration, an event or a result. The runtime's adapters read it from the runtime's
environment, which is your program's environment unless `Options.Env` replaces it. The runtime decides which variable
may be sent where, and `Start` fails with `denied` for anything else:

| Binding | Needs |
|---|---|
| Anthropic, without `base_url` | Nothing. `ANTHROPIC_API_KEY` is read, or `ANTHROPIC_AUTH_TOKEN`. |
| OpenAI-compatible, without a key | `--allow-endpoint` with its `base_url` |
| Any provider with a `base_url` and `api_key_env` in the options | `--allow-endpoint-key` with that variable and address |
| `api_key_env` naming another variable for the provider's own address | `--allow-key-env` with that variable |

An OpenAI-compatible binding always needs a `base_url`. An Anthropic binding with a `base_url` must name its variable.
The full rules are in [model endpoints and keys](runtime.md#model-endpoints-and-keys).

## Host operations

A `*reins.Client` starts and controls runs. This program serves a controller, a tool and a policy
([shown below](#controllers-models-and-policies)), and allows the call that the policy leaves to a person:

```go
func measureApp(ctx context.Context, project string) (reins.RunResult, error) {
	client, err := reins.Connect(ctx, reins.Options{
		Controllers: map[string]reins.Controller{"measure": measure},
		Tools:       []reins.Tool{fileSize},
		Policies:    map[string]reins.Policy{"gate": askFirst},
	})
	if err != nil {
		return reins.RunResult{}, err
	}
	defer client.Close()
	started, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Goal: "Measure it.", Workspace: reins.Disposable(project, reins.EffectFSRead)},
		Config: reins.RunConfig{
			Controller: reins.Hosted("measure"),
			Tools:      []string{"file_size"},
			Policy:     reins.HostPolicy("gate"),
			Grants:     []string{reins.EffectFSRead},
		},
	})
	if err != nil {
		return reins.RunResult{}, err
	}
	result, err := client.Wait(ctx, started.Run)
	if err != nil || result.Status != reins.StatusAwaitingApproval {
		return result, err
	}
	fmt.Println("approve", result.Pending[0].Tool, result.Pending[0].Paths)
	if _, err := client.Resolve(ctx, started.Run, result.Pending[0].ID, reins.Allow()); err != nil {
		return result, err
	}
	return client.Wait(ctx, started.Run)
}
```

A `Task` has a `Goal`, which becomes the member `task` of the controller's input, next to the members of `Input` (then
nil or an object). Without a goal, `Input` is the controller's input as it is.

`reins.Disposable(directory, effects...)` gives the run a private copy of a directory,
`reins.Local(directory, effects...)` the directory itself. The effects are what tools may do there. A relative directory
is taken from your program's current directory. The runtime may be on another system, so a path that is absolute on
POSIX or on Windows (`/srv/app`, `C:\app`, `\\server\app`) stays as it is. `C:app` and `\app` are refused.

| Method of `*reins.Client` | What it does |
|---|---|
| `Start(ctx, StartParams{Task, Config, Run})` | Starts a run and returns a snapshot. `Run` is an ID you choose, or empty: a second start with it fails with `conflict` (`run_exists`), so a start whose reply was lost can be sent again. |
| `Events(ctx, run, after, options...)` | The events after a sequence number, and the cursor to pass next. |
| `EventsPage(ctx, run, after, options...)` | The same with `Status` and `Done`. |
| `Subscribe(ctx, run, after)` | A [`*Subscription`](#subscriptions) to the events after a sequence number. |
| `Unsubscribe(ctx, id)` | Ends a subscription by its ID. |
| `Resolve(ctx, run, request, response)` | Answers an approval or a question: `reins.Allow()`, `reins.Deny()`, `reins.Value(v)`, each with `WithIdentity`, the first two with `WithReason`. |
| `Signal(ctx, run, input)` | Sends a message to the controller, which gets it with its next decision. `unsupported_capability` when the [controller does not take signals](#capabilities). |
| `Cancel(ctx, run, options...)` | Cancels the run. A run that already ended returns its snapshot. |
| `Resume(ctx, run)` | Makes a stored run active in this runtime. No effect on an active or ended run. `conflict` (`run_owned`) while another process owns the run ([stores and recovery](#stores-and-recovery)). |
| `Result(ctx, run, options...)` | The run's status and, once it ended, its result. |
| `Wait(ctx, run)` | Waits until the run is no longer `running`, and returns its result. |
| `Artifact`, `ReadArtifact` | Read [artifacts](#artifacts). |
| `Close()`, `Kill()` | End the connection and the runtime, orderly or at once ([errors](#errors)). |

The options are `reins.Wait(d)` for `Events` and `Result` (how long to wait for something new), `reins.Limit(n)` for
`Events` (1 to 1000, 100 by default) and `Artifact`, `reins.Offset(n)` for `Artifact`, and `reins.Reason(text)` for
`Cancel`.

Answering a request a second time fails: with `already_resolved` for the same answer, with `request_not_pending` for
another one. Both mean that the request is settled.

A `reins.RunResult` has `Status`, `Output` (`DecodeOutput` reads it), `Diffs`, `Evidence`, `Usage`, `Error` and
`Pending`. The client also has `Hello()` (the runtime's answer to the handshake), `Capabilities()`,
`HasCapability(name)`, `Done()` (closed when the connection ends) and `Err()` (why).

### Waiting and cancelling

`Wait` returns as soon as the run is not `running`: when it ended, and also when it waits for an approval or an answer
(`awaiting_approval`, `awaiting_input`). Look at `result.Status`; the open requests are in `result.Pending`.

Every method returns when its context ends, with `ctx.Err()`. That gives up the *waiting*: the reply is dropped when it
comes, and the run goes on. Only `Cancel` ends a run. A subscribe that was given up is unsubscribed when its reply
arrives.

A `reins.Wait(d)` is shortened to end 50 ms before the deadline of `ctx`, so that the answer arrives in time. The method
`Wait` asks with such waits of at most a minute. Within 50 ms of the deadline it asks once more without waiting, then
returns `context.DeadlineExceeded` at the deadline.

### Subscriptions

`Events()` is a channel of events in order. It closes when the run ends (`Ended()` is then true), when `Close()` is
called, when an event is not valid, or when the connection ends; `Err()` then says why, and is nil in the first two
cases. A subscription also has `ID()`, `Run()`, `Done()`, `Dropped()` and `Cursor()`: the sequence number of the last
durable event you received, to subscribe again from there.

A slow reader never blocks the connection and holds a bounded amount of memory:

| Events | What happens to a slow reader |
|---|---|
| Ephemeral (`model.delta`, `tool.progress`) | Dropped and counted in `Dropped()` while 1024 or more events wait (`reins.MaxQueuedEphemeral`), or when more than 32 MiB of ephemeral events would wait. |
| Durable (all others) | Never lost or repeated. At most 4096 events (`reins.MaxQueuedEvents`) and 32 MiB (`reins.MaxQueuedBytes`) wait, but always at least one event. |

At the durable bound the client unsubscribes. When the reader has taken every waiting event, the client subscribes
again after the last one, and the runtime sends the rest from its log. `ID()` changes then, and the ephemeral events of
that interval are lost without being counted.

### Events

A `reins.Event` has `Type`, `Run`, `Seq`, `TS` and `Ephemeral`, and keeps the JSON object it was read from; marshalling
it writes that object unchanged.

`event.Decode()` returns a pointer to a struct for each of the 33 event types
(`*reins.RunCompleted`, `*reins.ToolFailed`, `*reins.ApprovalRequested`, ...). A type that this version does not know is
a `*reins.UnknownEvent` with every member in `Members`. The members of each type are in the
[protocol's event catalogue](../../protocol/README.md#814-event-catalogue).

### Artifacts

Large values are stored as artifacts of a run and named by a reference.

- `Artifact(ctx, run, ref, options...)` returns an `ArtifactChunk` of at most 1 MiB, 64 KiB by default. Its `Bytes()`
  decodes the content as its `encoding` says. A text artifact whose bytes are not UTF-8 arrives as `base64`.
- `ReadArtifact(ctx, run, ref)` returns all bytes and the descriptor. It checks that each chunk spans `offset` to `next`
  and that the whole has the size and digest of the descriptor; otherwise it fails with `internal`, `data.reason`
  `artifact_mismatch`.

## Applying a change

A completed run that changed a workspace has one verified diff per workspace in `result.Diffs`: a text that states the
base and result revision of the directory, and for every path the digest and mode before and after
([format](../../protocol/README.md#56-verified-diffs)). `result.Diffs` is empty when nothing changed.

`run.VerifiedDiff(ctx, ref)` reads one with `ReadArtifact`, checks it against the size, digest and revisions of its
reference, and returns a `*reins.VerifiedDiff`. A mismatch is `validation_failed` with `data.reason` `digest_mismatch`
or `bad_format`, and `data.ref`. A diff that you stored yourself is read with `ParseVerifiedDiff`:

```go
func inspect(content []byte, directory string) error {
	diff, err := reins.ParseVerifiedDiff(content)
	if err != nil {
		return err
	}
	for _, file := range diff.Files {
		fmt.Println(file.Path, file.BaseMode, "to", file.ResultMode)
	}
	return diff.Check(directory) // writes nothing
}
```

| Function | What it does |
|---|---|
| `reins.ParseVerifiedDiff(text)` | Checks a diff on its own, without a file system. |
| `diff.Check(directory)` | Checks the directory too: what is at each path, every base, every result (computed in memory), that no path goes through a file or a link, and that no link points out of the directory. Writes nothing. |
| `diff.ApplyTo(directory)` | Checks the same, then writes. |

`ApplyTo` writes new content to temporary files, flushed with their mode, and links as temporary links. It renames each
over its path, deletes last, with the directories that this leaves empty, and syncs the directories. A failure part of
the way leaves no temporary file, and applying again reports the paths already written as stale.

Just before each write the directories above the path are checked again: if another process replaced one by a link or a
file, the application stops there with `bad_path`. This narrows the time in which such a change goes unnoticed; it does
not remove it. Do not let anything else write to the directory meanwhile.

The first check that fails decides the error:

| Code | `data` | When |
|---|---|---|
| `stale_revision` | `paths` in the diff's order, `expected` (the base revision) | A path is not at the diff's base. |
| `validation_failed` | `reason` `bad_format` | The text is not a verified diff. |
| `validation_failed` | `reason` `bad_path`, `file` | A path or a link's target is not allowed. |
| `validation_failed` | `reason` `not_regular`, `file` | Something else than a file or a link is at a path. |
| `validation_failed` | `reason` `digest_mismatch`, `file` | A path would not get its stated result. |
| `validation_failed` | `reason` `too_large`, `file`, `limit`, `size` | A file is over `reins.MaxVerifiedFile` (1 GiB). |
| `validation_failed` | `reason` `windows_name`, `file` | Windows only, before the directory is read: Windows cannot hold the path. |
| `validation_failed` | `reason` `links_unsupported`, `file` | Windows only: the diff creates a link. |

Every `validation_failed` also has `data.stage` `input`.

- `.git`, and every name that NTFS or HFS+ reads as `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`), is refused as
  `bad_path` on every platform, in a path and in a link's target. So is a link's target with a NUL byte.
- On Windows a file reads as mode `100644`.
- An I/O error is returned as it is.
- An empty diff applies to anything.

The Python and TypeScript packages refuse the same diffs for the same reasons.

## Agents

An `Agent` puts the parts of a run together, starts the runtime on first use, and serves what the configuration needs.
Here `todos` is the [tool of the README](../../bindings/go/README.md#add-your-own-tool) and `model` a
[binding](#models-and-keys):

```go
toolSet := tools.Combine(tools.Editing(), tools.Host(todos))
agent := reins.New(reins.Config{
	Model:    model,
	Context:  coding.RepoContext(coding.MaxEntries(200), coding.Rules("AGENTS.md")),
	Tools:    toolSet,
	Loop:     coding.Repair(coding.MaxRepairs(2)),
	Verify:   coding.Require("todos"),
	Policy:   reins.StaticPolicy(reins.DecisionAllow),
	Grants:   tools.Grants(toolSet),
	Store:    reins.SQLiteStore(filepath.Join(directory, "runs.db")),
	MaxSteps: 24,
	Budget:   &reins.Budget{MaxTokens: 500_000, MaxElapsedMS: 600_000},
})
```

| Member of `reins.Config` | Meaning |
|---|---|
| `Loop` | Required: the controller, see below. |
| `Model` | The binding of the loop's model role: `coder`, or `reviewer` for `coding.Review`. |
| `Models` | Bindings of further roles, by name. A role bound twice is refused. |
| `Tools` | A `ToolSet` ([tools](#tools)). |
| `Context` | How the model's context is assembled: `coding.RepoContext(...)`. |
| `Verify` | The evidence without which the run cannot complete: `coding.Require(names...)`. |
| `Policy` | What a tool call needs. Without it every call is denied. |
| `Grants` | The effects that tools may have at all. |
| `MaxSteps`, `Budget`, `Deadlines` | Bounds of the run (`reins.Budget`, `reins.Deadlines`). Without deadlines a decision may take 30 s, a model call 300 s, a tool call 120 s. |
| `Workers` | Further workers, by name. |
| `Store` | The store of the runtime that the agent starts: `reins.SQLiteStore(path)` or `reins.MemoryStore()`. |
| `Runtime` | How to [start the runtime](#starting-the-runtime), and more to serve. |
| `Client` | An existing connection to use instead. The agent does not close it. |

**Loops.** `coding.Repair()` and `coding.Review()` are built in ([their behaviour](coding.md)).
`reins.BuiltinLoop(name, options)` names any built-in controller, such as `one-pass` or `repair`.
`reins.HostLoop(name, controller)` serves one from your program (a `reins.Script`, for example), and
`reins.WorkerLoop(name, workerName, worker)` uses one of a worker.

The options are functions of `reins/coding`:

| Options | For |
|---|---|
| `ModelRole`, `System`, `Instructions`, `OfferTools`, `MaxTurns`, `MaxToolResultBytes`, `MaxHistoryBytes`, `MaxTokens`, `ModelOptions` | `Repair` and `Review` |
| `MaxRepairs`, `Baseline`, `MaxDenials`, `Checks`, `CheckCall` | `Repair` |
| `MaxCorrections`, `AllowEffects` | `Review` |
| `MaxEntries`, `MaxMapBytes`, `MaxRuleBytes`, `Rules` | `RepoContext` |

`coding.Repair` keeps its checks and the gate in step: a name in `Verify` whose check tool is a tool of the run becomes
a check of the loop, and the evidence of every check of the loop joins `Verify`.

By default the loop offers the model only the tools for reading, patching and checking
([the list](coding.md#options-of-the-loop)), and not your own. The option `OfferTools` replaces that list: name every
tool that the model needs.

**Policies.** `reins.StaticPolicy(default, rules...)` decides by rules. For each effect of the tool the first
`reins.PolicyRule{Tool, Effect, Paths, Decision, DeadlineMS}` that matches decides, or the default; the strictest of
these decisions counts. The decisions are `reins.DecisionAllow`, `reins.DecisionDeny` and `reins.DecisionDefer` (ask).
An empty default denies.

`reins.ServedPolicy(name, policy)` serves one from your program, `reins.HostPolicy(name)` names one your connection
serves already, and `reins.WorkerPolicy(worker, name)` one of a worker. The
[protocol](../../protocol/README.md#104-permissions-policy-and-approvals) has the exact rules.

**Methods.**

| Method | What it does |
|---|---|
| `Start(ctx, task)`, `StartWith(ctx, task, StartOptions{Run: id})` | Starts a run and returns a `*Run`. With an ID you chose, a second start fails with `conflict` (`run_exists`). |
| `Run(ctx, id)` | A `*Run` for a run that exists. |
| `RunConfig()` | The `reins.RunConfig` the agent sends. |
| `Connect(ctx)` | The agent's connection, started if needed. A runtime of its own that has ended is started again. |
| `Close()` | Closes the connection the agent opened. |

A `*Run` has `ID` and the operations of the client for its run: `Events`, `Subscribe`, `Signal`, `Resolve`, `Cancel`,
`Resume`, `Result`, `Wait`, `Artifact`, `ReadArtifact`, and `VerifiedDiff`.

**An agent with your own client.** The store belongs to the runtime process, so `Store` together with `Client` is
refused. What the agent needs and the connection does not serve yet, the agent adds with
[`client.Update`](#changing-what-a-connection-serves). It refuses the client when that is not possible, such as an HTTP
client without a [worker name](#serving-handlers-over-http), and when a served controller would get
[capabilities](#capabilities) that it does not handle.

A name stands for one thing on a connection. The agent refuses a client that serves another controller, tool, model or
policy under a name it needs, so make each once and use it for all agents of the client, or give each its own name. Go
cannot compare functions: two closures of one function literal count as the same one.

Parts that do not fit together fail with a `*reins.Error` of the code `validation_failed`, before a run starts.

## Tools

A `ToolSet` says which tools a run has and where they come from:

| Function of `reins/tools` | Tools |
|---|---|
| `tools.ReadOnly()` | Read, list, search and diff the workspace; git status, diff, log and show; list the checks. |
| `tools.Editing()` | `ReadOnly()` and write, apply a patch, run a check. |
| `tools.Builtin(names...)` | The built-in tools with these names. |
| `tools.Host(served...)` | Tools that your program serves. |
| `tools.Worker(name, worker, names...)` | Tools that a worker serves; also adds the worker to the run. |
| `tools.Combine(sets...)` | All of them. The same tool may occur twice; two different tools with one name are an error. |

`tools.Read`, `List`, `Search`, `Diff`, `Write`, `ApplyPatch`, `Fork`, `Discard`, `GitStatus`, `GitDiff`, `GitLog`,
`GitShow`, `Check`, `CheckList`, `ExecRun`, `CodeDefinition`, `CodeReferences`, `CodeSymbols` and `CodeDiagnostics` are
the names of the built-in tools; `tools.Builtins()` lists them, `tools.IsBuiltin(name)` and `tools.Effects(name)`
describe one. [Tools](tools.md#tools) has their arguments and results.

Two kinds exist only when the runtime's settings ask for them, so no set above holds them: `exec.run` when the settings
allow commands ([running commands](tools.md#running-commands)), and the `code.*` tools when they name a
[language server](lsp.md). Add them with `tools.Builtin(tools.CodeDefinition, tools.CodeReferences, ...)`; without the
setting the runtime refuses the run.

`tools.Grants(toolSet)` lists the effects of its built-in and host tools. It does not know the effects of a worker's
tools: add those yourself. A `ToolSet` also has `Names()`, `Has(name)`, `Served()`, `Workers()`, `With(other)` and
`Err()`, which says what is wrong with it.

**Your own tool** is a `reins.Tool`: an object with `Spec()` and `Invoke(ctx, call, progress)`, or a function given to
`reins.NewTool`:

```go
var fileSize = reins.NewTool(reins.ToolSpec{
	Name:        "file_size",
	Description: "The size of a file in bytes.",
	InputSchema: map[string]any{
		"type":       "object",
		"properties": map[string]any{"path": map[string]any{"type": "string"}},
		"required":   []string{"path"},
	},
	PathArgs:   []string{"/path"},
	Effects:    []string{reins.EffectFSRead},
	Idempotent: true,
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	var args struct{ Path string }
	if err := call.Decode(&args); err != nil {
		return reins.ToolResult{}, err
	}
	progress(map[string]any{"file": args.Path})
	info, err := os.Stat(filepath.Join(call.Workspace.Root, filepath.FromSlash(args.Path)))
	if err != nil {
		return reins.ToolResult{}, err
	}
	return reins.ToolResult{Value: map[string]any{"bytes": info.Size()}}, nil
})
```

| Member of `reins.ToolSpec` | Meaning |
|---|---|
| `Name`, `Description` | What the model sees. |
| `InputSchema`, `OutputSchema` | JSON Schemas that the runtime checks: a map, a `json.RawMessage`, or any value that encodes to an object. The default input is any object. |
| `Effects` | What the tool may do: `reins.EffectFSRead`, `EffectFSWrite`, `EffectExec`, `EffectNet`. Grants and policy decide on them. |
| `Idempotent` | Whether the runtime may run an interrupted call again. Default: no. |
| `Isolation` | The level the tool requires ([isolation](#isolation)). |
| `PathArgs` | JSON Pointers to the paths among the arguments, each a string or a list of strings. |

With `PathArgs` the runtime reads the paths of each call: `Paths` rules of the policy match the call, an approval shows
the paths and is bound to them, and a path outside the workspace is refused with `validation_failed` before the tool
runs.

The handler gets a `ToolCall`: `Args` (`Decode` reads them), `Workspace` with its `Root` (nil without a workspace),
`Run`, `Tool`, `Deadline`, and an `Effect` that is the same in every attempt of the call. What it passes to `progress`
is sent as a `tool.progress` event. It returns a `ToolResult{Value, Evidence}`.

## Controllers, models and policies

```go
var measure = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		return reins.Decision{Action: reins.CallTool("file_size", map[string]any{"path": "app.go"})}, nil
	}
	if call.Event.Failed() {
		return reins.Decision{Action: reins.FailWith(call.Event.Error)}, nil
	}
	// call.Signals is what the host sent since the last decision.
	return reins.Decision{Action: reins.Finish(map[string]any{"size": call.Event.Value, "messages": call.Signals})}, nil
})
```

A **controller** is a `reins.Controller`, or a function as `reins.ControllerFunc`. It gets a `DecideCall` (`Input`,
`State`, `Event`, `Signals`, `Budget`, `RunInfo` and more) and returns a `Decision`: one action, the next `State`, which
comes back with the next call, and events of its own to publish (`Emit`).

- The actions are made by `CallModel`, `CallTool`, `CallToolIn`, `Finish`, `FinishIn`, `Fail`, `FailWith`, `Blocked`,
  `AskInput`, `Checkpoint`, `Spawn` and `Join`. `action.WithDeadline(d)` bounds one.
- The event of the next call is the outcome of that action.
- A [script](#script-loops) is the easier way to write a controller. This form is the one that receives signals.

A **model** is a `reins.Model`, or a function as `reins.ModelFunc`; the README
[has one](../../bindings/go/README.md#choose-a-model). `call.Chat()` is the chat request
([its members](../../protocol/README.md#77-models-and-the-canonical-chat-shapes)), and the answer a `reins.ChatOutput`.
What it passes to `delta` is sent as a `model.delta` event.

To call tools, a model returns the calls instead of a text:

```go
args, err := json.Marshal(map[string]string{"patch": patch})
return reins.ChatOutput{
	ToolCalls: []reins.ProposedCall{{ID: "patch_1", Name: tools.ApplyPatch, Args: args}},
	Stop:      reins.StopToolCalls,
}, err
```

The loop runs them and calls the model again. The last message of that call has the results: a block for each in
`Blocks`, with `ToolUseID` (`"patch_1"` here), `Content` (JSON: a string, or a list of blocks) and `IsError`.

`call.Model` and `call.Options` come from the run's binding, `call.Role` from the controller.

```go
var askFirst = reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
	if query.Tool == "file_size" {
		return reins.PolicyDefer("A person checks every path.", 10*time.Minute), nil
	}
	return reins.PolicyAllow(""), nil
})
```

A **policy** is a `reins.Policy`, or a function as `reins.PolicyFunc`. It returns `PolicyAllow(reason)`,
`PolicyDeny(reason)` or `PolicyDefer(reason, deadline)`, where 0 means no deadline. An error, or no answer in time,
denies.

A run names what your program serves with `reins.Hosted(name)` (controller), the tool's name, a `ModelBinding` whose
provider is the name, and `reins.HostPolicy(name)`.

## How handlers run

Every request runs in a goroutine of its own, so handlers must be safe for concurrent use.

**Cancellation.** The runtime cancels a request when its deadline passed, its run was cancelled or its reply is no
longer wanted. The handler's context is then cancelled, as it is when the connection ends. Nothing more is sent for that
request. A handler that ignores its context keeps its goroutine, and what it returns is dropped.

**Deadlines.** The handler's context ends at the request's deadline, which is also in `call.Deadline`. Tool calls, model
calls, policy queries and controller decisions all have one. For a controller the runtime must have negotiated the
capability `deadline`, which is offered by default; `call.DeadlineMS` is then the time it had, in milliseconds. Without
it only the runtime's own deadline applies.

**What a handler returns:**

| Returned | Sent |
|---|---|
| a `*reins.Error` with a registered code or one of your own (`x_...`) | that error |
| a `*reins.Error` with another code | the fallback code below, with a note |
| `context.Canceled`, `context.DeadlineExceeded`, or an error that wraps one | `cancelled`, `deadline_exceeded` |
| any other error | `tool_failed` (tools), `model_failed` (models), `internal` (the others) |
| nothing, because it panicked or called `runtime.Goexit` | `internal`; `Logf` gets the stack of a panic |

An error whose `Error` method panics is described by its type. The runtime restricts which codes each kind of handler
may report ([protocol, section 4.4](../../protocol/README.md#44-application-defined-codes)): it wraps another code of a
tool in `tool_failed`, fails the run with `controller_failed` for any error of a controller, and denies when a policy
fails.

**What cannot be sent.** A value, evidence or error data that is not JSON (NaN, a channel), and a decision or result
that does not fit the schema, get exactly one error reply. The connection goes on.

**Requests a correct runtime does not send** are answered too:

| Request | Answer |
|---|---|
| another protocol version | `unsupported_version` |
| an unknown operation | `unsupported_op` |
| one that does not match the schema | `invalid_message` with `data.path` |
| a decision of a controller nobody serves | `not_found` |
| any other call of something nobody serves | `unsupported_capability` |
| a second one with an `id` that is in flight | ignored and logged |
| a line that is not a JSON object, or has no usable `id` | ends the connection |
| a reply for an unknown `id` | ignored and logged |
| a cancel for an unknown `id` | ignored |

## Context builders and observers

A **context builder** prepares a model call. It is a `reins.ContextBuilder`, or a function as
`reins.ContextBuilderFunc`. It gets a `ContextRequest` (`Role`, `Args`, `Chat()`, `MaxTokens`, `MaxBytes`, `Options`, a
read-only `Workspace`, `Deadline`) and returns a `ContextValue`: the arguments the model gets, the items it considered,
and the estimated tokens.

An **observer** is a `reins.Observer`, or a function as `reins.ObserverFunc`. It gets an `ObserverBatch`: `Events`
(never empty, with secrets redacted) and `Dropped`, the number of events it missed.

Here `houseRule` is a text that the builder adds to the system prompt of every model call:

```go
var addHouseRule = reins.ContextBuilderFunc(func(
	ctx context.Context, request reins.ContextRequest,
) (reins.ContextValue, error) {
	chat, err := request.Chat()
	if err != nil {
		return reins.ContextValue{}, err
	}
	chat.System += "\n\n" + houseRule
	item := reins.ContextItem{Source: "house_rule", Bytes: int64(len(houseRule)), Selected: true}
	return reins.ContextValue{Args: chat, Items: []reins.ContextItem{item}}, nil
})
```

```go
var logTypes = reins.ObserverFunc(func(ctx context.Context, batch reins.ObserverBatch) error {
	for _, event := range batch.Events {
		fmt.Println(event.Run, event.Seq, event.Type)
	}
	return nil
})
```

```go
agent := reins.New(reins.Config{
	Runtime: reins.Options{
		ContextBuilders: map[string]reins.ContextBuilder{"house_rule": addHouseRule},
		Observers:       map[string]reins.Observer{"types": logTypes},
	},
	Context: &reins.ContextSettings{Builder: "house_rule"},
	Model:   model,
	Loop:    coding.Repair(),
})
```

- A run names its builder in `RunConfig.Context` or `Config.Context`: `Builder`, `MaxTokens`, `MaxBytes` and `Options`.
- Nothing names an observer. One of your program sees every run of its connection; one of a worker sees the runs whose
  `Workers` name that worker.
- An error of an observer changes no run. A returned value that is not a valid `ContextValue` is `internal`.

Both need the host capability `provide` ([capabilities](#capabilities)); a request that comes before the runtime has it
is `unsupported_capability`. The messages are in the
[protocol, section 7.9](../../protocol/README.md#79-context-builders-and-observers-served-on-the-wire).

## Run information

`DecideCall.RunInfo`, and `ctx.RunInfo()` in a script, is a `*reins.RunInfo` that describes the run: `Tools` (as
`ToolSpec`s), `Models` (roles with the chat features that every binding of the role has), `Grants`, `Verify`, `Options`.
It is nil when the runtime did not send it, which needs the capability `run_info`. Its methods are safe on nil:

- `Tool(name)`, `HasTool(name)` and `ToolNames()` look up tools.
- `Features(role)` lists the chat features of a role (nil for an unknown role); `Supports(role, feature)` tests one.
- `VerifyRequire()` lists the required evidence; `DecodeOptions(v)` reads the controller's options.

It is computed when the run becomes active and never stored. A controller must not let it change actions that it
already asked for.

## Structured output and media

`ChatRequest.Structured`, a `*reins.StructuredRequest{Name, Description, Schema}`, asks a model for one JSON value that
satisfies a schema. The value is `ChatOutput.Structured`. A request cannot have both `Structured` and `Tools`.

Messages can hold text, or blocks of text, images and documents:

```go
message := reins.UserBlocks(
	reins.TextBlock("What is wrong on this screen?"),
	reins.ImageFromBytes("image/png", png),
)
```

- `reins.ImageBlock(source)` and `reins.DocumentBlock(source, title)` take a `MediaSource`, made by `Base64Source`,
  `ArtifactSource`, `ArtifactSourceIn` (of another run) or, for documents, `TextSource`; `source.Bytes()` gives the
  content.
- An image is PNG, JPEG, GIF or WebP; a document is PDF or plain text.
- `reins.ToolResultParts(id, isError, parts...)` makes a tool result of text and images, and `block.ResultParts()` reads
  one.
- A `Message` has its content in `Text`, or in `Blocks` when it was sent as a list. The built-in loops send blocks, also
  for plain text.

A model that you serve declares what it can do with a method `Features() []reins.ChatFeature` (`FeatureStructured`,
`FeatureImage`, `FeatureDocument`). The runtime refuses a request that needs a feature the role does not have:
`validation_failed`, `data.reason` `unsupported_feature`.

## Artifacts of a call

`reins.ArtifactsFrom(ctx)` stores and reads artifacts of the run during a call, with the capability `artifacts`:

```go
var report = reins.NewTool(reins.ToolSpec{
	Name:        "report",
	Description: "Write a long report.",
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	text := strings.Repeat("One line of the report.\n", 10_000)
	stored, err := reins.ArtifactsFrom(ctx).Put(ctx, reins.ArtifactText, "text/plain", []byte(text))
	if err != nil {
		return reins.ToolResult{}, err
	}
	return reins.ToolResult{Value: map[string]any{"report": stored}}, nil
})
```

| Method | What it does |
|---|---|
| `Put(ctx, kind, mediaType, content)` | Stores an artifact and returns its reference. The kinds are `ArtifactJSON` (one JSON text), `ArtifactText` and `ArtifactLog` (UTF-8) and `ArtifactBinary`; any other is `invalid_message`. |
| `PutArtifact(ctx, put)` | The same with an `ArtifactPut`, as `reins.NewArtifactPut` makes it. |
| `Read(ctx, run, ref, options...)` | Reads a part: 65,536 bytes by default and 1 MiB at most (`reins.Offset`, `reins.Limit`). |
| `ReadAll(ctx, run, ref, limit)` | Reads all of it, if it has at most `limit` bytes; otherwise `validation_failed`, `data.reason` `too_large`, with `limit` and `size`. |

- `ArtifactsFrom` is nil when the context is not that of a request.
- Only a tool can store. In any other handler a put is `conflict`, `data.reason` `not_in_flight`.
- Without the capability a put fails with `unsupported_capability` (`data.capability`), and nothing is sent. The same
  goes for a read in a worker; your program can always read its runs and their descendants.
- A worker reads what its request names and what the same call stored.
- The runtime's settings `artifacts.*` bound what a call may store ([settings](runtime.md#settings)).

## Capabilities

Capabilities are the optional parts of the protocol that a controller may use. Each side lists its own when it connects,
and only common ones are in effect. `Connect` offers every capability of version 1, except those that a served
controller does not handle; `Options.Capabilities` sets the list exactly. Every connection has the base ones: `model`,
`tool`, `finish`, `fail`. There is a constant for each name, such as `reins.CapRunInfo`.

A controller may declare its own list with a method `Capabilities() []string`. The base ones apply whether it lists them
or not. A script declares `reins.ScriptCapabilities`: the base ones, `emit`, `input`, `checkpoint`, `workspaces`,
`children`, `run_info` and `deadline`, but not `signal`, `verify` or `budget`.

- With a runtime that supports `provide`, each controller that declares a list is governed by it: the base capabilities
  and those it declared that the runtime also has, even where the connection's own set is smaller.
  `client.ControllerCapabilities(name)` tells. So one connection can serve a script, whose runs refuse signals with
  `unsupported_capability`, and a controller that takes them.
- Controllers that declare nothing, and all runs on a runtime without `provide`, use the connection's set,
  `client.Capabilities()`. That set leaves out what any served controller does not handle, so a script is safe there
  too.
- A larger set in `Options.Capabilities`, on a runtime without `provide`, is not safe for a script: it ignores signals
  and budgets, and a finish that the gate rejects fails its run. An `Agent` refuses such a connection.
- The built-in loops do not take signals either: `coding.repair` has the base capabilities and `verify`, `coding.review`
  the base ones.

*Host capabilities* (`reins.CapRemoteWorkers`, `CapWorkerPolicies`, `CapProvide`, `CapArtifacts`) belong to the
connection and never govern a run, so they are not in `client.Capabilities()`. `Connect` offers the last three; with
`Options.Capabilities` it offers them only if you list them. `HasCapability` is true for one that was offered and
answered, and over HTTP for all of them.

| Host capability | What it allows |
|---|---|
| `worker_policies` | A run may name a policy of a worker. |
| `provide` | [Changing what is served](#changing-what-a-connection-serves); context builders, observers, and what controllers and models declare. |
| `artifacts` | A tool of your program may [store artifacts](#artifacts-of-a-call). |
| `remote_workers` | A run may name remote workers, on a pipe. |

## Changing what a connection serves

What a host serves belongs to its connection. `client.Update` changes it while the connection is open, when the runtime
supports `provide` or, over HTTP, when the client serves as a [remote worker](#serving-handlers-over-http). A worker on
a pipe cannot.

```go
func replaceTool(ctx context.Context, client *reins.Client) error {
	_, err := client.Update(ctx,
		reins.Handlers{Tools: []reins.Tool{fileSize}},
		reins.Withdrawal{Tools: []string{"report"}})
	return err
}
```

- It returns the `ProvidedNames`: what the connection provides afterwards.
- A handler of the same kind and name is replaced. A withdrawn name that is not served is ignored.
- When the runtime refuses the change, nothing changes.
- A name both added and withdrawn, or withdrawn twice, is `invalid_message` before anything is sent, with `data.path`
  `/params/withdraw/<kind>/<index>`.

`client.Provide(ctx, Provision, Withdrawal)` is the request alone, on a pipe: it tells the runtime, but adds no handler.
One that would change nothing is `invalid_message`.

`Connect` sends one such request by itself when there is something that the first message of the handshake cannot carry:
the capabilities that controllers declare, the features of models, context builders and observers. If that fails,
`Connect` fails.

## Script loops

`reins.Script(function)` makes a controller from a function. The README has a
[complete one](../../bindings/go/README.md#write-your-own-loop); this one tries a patch on a copy of the workspace:

```go
func patchInACopy(ctx *reins.ScriptContext) (reins.Outcome, error) {
	var answer struct{ Patch string }
	question := map[string]any{"task": ctx.Task()}
	if err := ctx.AskInto("coder", "propose_patch", question, &answer); err != nil {
		return reins.Outcome{}, err
	}
	trial, err := ctx.Trial(answer.Patch) // a copy of the workspace, with the patch
	defer trial.Close()                   // discards the copy, unless trial.Success selected it
	if err != nil {
		return ctx.Blocked("the patch does not apply", map[string]any{"error": err.Error()})
	}
	checked, err := trial.Tool("todos", nil)
	if err != nil {
		return reins.Outcome{}, err
	}
	ctx.Emit("checked", checked.Value)
	if !checked.Evidence[0].Passed {
		return ctx.Blocked("todos left", checked.Value)
	}
	return trial.Success("done")
}
```

```go
toolSet := tools.Combine(tools.Editing(), tools.Builtin(tools.Fork, tools.Discard), tools.Host(todos))
agent := reins.New(reins.Config{
	Model:  model,
	Tools:  toolSet,
	Loop:   reins.HostLoop("patch", reins.Script(patchInACopy)),
	Policy: reins.StaticPolicy(reins.DecisionAllow),
	Grants: tools.Grants(toolSet),
})
```

`todos` is the tool of the README. The model needs the role `coder`, which `Config.Model` fills.

### What the context offers

| Method of `*reins.ScriptContext` | What it does |
|---|---|
| `Tool(name, args)` | Calls a tool on the run's workspace. |
| `ToolIn(workspace, name, args)` | Calls it on another workspace of the run, given as an ID. |
| `Model(role, args)`, `Structured(...)`, `Ask(...)` | [Ask a model](#asking-a-model). |
| `Trial(patch)` | A [trial](#trials) on a copy. |
| `Input(prompt)`, `InputWith(prompt, schema)` | Asks the host and waits for its answer, which must satisfy the JSON Schema, if one is given. |
| `Emit(name, data...)` | Publishes an event with the next decision. |
| `Checkpoint(label...)` | Records a point of recovery. |
| `Spawn(...)`, `Join(...)` | [Child runs](#child-runs). |
| `MCPCall(server, tool, args)` | A tool of an [MCP server that asks for input](#mcp-tools-that-ask-for-input). |
| `Task()`, `DecodeTask(v)`, `Run()` | The whole input, and the run's ID. |
| `RunInfo()`, `Tools()`, `VerifyRequire()`, `Features(role)` | [Run information](#run-information). Not recorded: it may differ when the script runs again. |

A script returns one of these:

| Ending | Meaning |
|---|---|
| `ctx.Success(output)` | The run completes, if `Verify` is satisfied. |
| `ctx.SuccessIn(workspace, output)`, `trial.Success(output)` | The same, with the change made in that workspace. |
| `ctx.Blocked(reason, data)` | The run fails with `blocked`. An object becomes the error's `data`, another value `data.detail`. |
| `ctx.Fail(err)` | The run fails with that error. |

The outcome of a tool is a `ToolOutcome`: `Value` (`Decode` reads it) and `Evidence`. A tool or model call that fails
returns its `*reins.Error`; the script may handle it.

### Asking a model

- `Model(role, args)` sends a request as it is, for example a `reins.ChatRequest`, and returns the model's output as it
  was sent.
- `Structured(role, name, fields, schema)` sends one user message with the fields as canonical JSON, asks for a value
  that satisfies the schema, and returns it. It needs the chat feature `structured`; without it the runtime answers
  `validation_failed` (`unsupported_feature`), which the script may handle. An answer without a value, or with
  `null`, is `model_failed` with `data.reason` `no_structured_output`.
- `Ask(role, method, fields)` is for a model without that feature. It sends the same message and offers one tool named
  `method`. The answer is the arguments of the model's first call of that tool. A model that does not call it gives
  `validation_failed`.

`StructuredInto` and `AskInto` decode the answer into a value. `reins.StructuredRequestArgs` and `reins.AskRequestArgs`
build the same requests without sending them.

### Trials

`ctx.Trial(patch)` makes a copy of the run's workspace with the tool `workspace.fork` and applies the patch to it with
`workspace.apply_patch`. The run needs both tools. An empty patch makes a plain copy. When the patch does not apply, the
error comes together with the trial, which still has to be closed; closing a nil trial does nothing.

- **Selecting it.** `trial.Success(output)` makes its change the result of the run.
- **Leaving it.** `defer trial.Close()` removes the copy with `workspace.discard` unless it was selected or discarded,
  if the run has that tool and the script has run information; if not, it is kept until the run's workspaces are
  released.
- **Discarding it yourself.** `trial.Discard()`, or a call of the tool `workspace.discard`; `Close` does not discard it
  again.

While a script catches up with its record, `Close` does what the record says, whatever the run information says now. A
suspended script discards nothing.

### Child runs

```go
func fanOut(ctx *reins.ScriptContext) (reins.Outcome, error) {
	_, err := ctx.Spawn(
		reins.ChildSpec{Key: "lexer", Controller: "port_one", Input: map[string]any{"part": "lexer"}},
		reins.ChildSpec{Key: "parser", Controller: "port_one", Input: map[string]any{"part": "parser"}},
	)
	if err != nil {
		return reins.Outcome{}, err
	}
	children, err := ctx.Join() // every child, in the order of the spawns
	if err != nil {
		return reins.Outcome{}, err
	}
	parts := map[string]any{}
	for _, child := range children {
		parts[child.Key] = child.Output
	}
	return ctx.Success(parts)
}
```

```go
func portOne(ctx *reins.ScriptContext) (reins.Outcome, error) {
	var task struct{ Part string }
	if err := ctx.DecodeTask(&task); err != nil {
		return reins.Outcome{}, err
	}
	return ctx.Success("ported " + task.Part)
}
```

The children's controller must be served too. A `Loop` has room for it:

```go
loop := reins.HostLoop("fan_out", reins.Script(fanOut))
loop.Serve["port_one"] = reins.Script(portOne)
```

- `Spawn` creates the children and does not wait. A `ChildSpec` has `Key`, `Input`, `Controller` (empty means the
  parent's), `Budget` and `Grants`. It returns `SpawnedChild`s with `Key` and `Run` (`<effect>/<key>`), in order.
- `Grants: nil` gives a child the grants of its parent, `[]string{}` none.
- A `ChildSpec` that was decoded from JSON holds its `Input` as a `json.RawMessage`.
- `Join(runs...)` waits for the runs named; `Join()` for every child not joined yet. It returns `ChildResult`s
  (`Status`, `Output`, `Diffs`, `Evidence`, `Error`) in the order of the spawns.
- A child that failed is a result. A refusal is an error, `validation_failed` with a `data.reason` such as
  `duplicate_key`, `not_a_child` or `fan_out`.
- The results of a join count in full towards the size of the journal.

The limits of child runs are [settings of the runtime](runtime.md#child-runs).

### MCP tools that ask for input

`ctx.MCPCall(server, tool, args)` calls the tool `mcp.<server>.<tool>`. While the server asks for something (the call
fails with `tool_failed`, `data.reason` `input_required`), the script answers it and calls the server's companion tool
`mcp.<server>` with the answers:

- a question to the user becomes `Input`;
- a request for a model call goes to the role that the settings name.

It returns the tool's outcome, or the tool's error, also when the server's requests cannot be read, or the error of an
input or a model call. After 8 rounds (`reins.DefaultMCPRounds`) a server that still asks gives `blocked`;
`MCPCallWithRounds` takes another number, from 1 to 64 (`reins.MaxMCPRounds`).

The requests of one round are answered in the order of their keys (UTF-16 code units). Every step is an ordinary
recorded action. See [input requests](mcp.md#input-requests).

### The one rule

At every decision the script runs again from its first line, and each call on `ctx` that is already recorded returns the
recorded outcome at once. The first one that is not recorded becomes the next action, and the script stops there. So,
with the same input and the same outcomes, a script must ask for the same actions in the same order:

- no clock, random numbers, environment, files or network, except through tools;
- no waiting for anything but `ctx`: no channel, lock, sleep or socket;
- calls on `ctx` only from the script's own goroutine.

A script is stopped with `runtime.Goexit`, so its deferred calls run at every stop. Iterate over a map in a sorted
order: Go's own order differs from run to run.

### Scripts that block

A script that waits for something else than `ctx` is found out. When its goroutine and every live goroutine it started
stay blocked for the limit, the decision fails with `awaited_outside`, and the run with it. A script that computes, or
waits for a goroutine of its own that computes, is not blocked.

`reins.Script(f).WithBlockedLimit(d)` sets the limit: 1 second by default (`reins.DefaultBlockedLimit`), from 10 ms to
10 minutes, 0 to turn this off.

- A goroutine whose creator has ended is no longer known as the script's. A script that waits for one while it computes
  can be taken for blocked.
- The check reads the list of all goroutines, from 10 ms after the start of a decision. When that list is longer than
  16 MiB, or in a format of a later Go version, a blocked script is only ended by the deadline of the decision.
- Go cannot stop a goroutine: the blocked one stays, at most one for each failed run.

### The journal

The record is the controller's state: `{"journal": [...], "pending": {...}}`, in the format of
[section 6.8 of the protocol](../../protocol/README.md#68-script-controllers-and-the-journal). Each entry is the event
that answered an action, without its null members, with a digest of the action's arguments. A run started by a script in
Rust, Go, TypeScript or Python can be continued by the same script in another of these languages.

Its size in bytes, as canonical JSON, is bounded: 1 MiB by default (`reins.DefaultJournalLimit`).
`reins.Script(f).WithJournalLimit(n)` sets it; values outside 1 KiB (`reins.MinJournalLimit`) and 8 MiB
(`reins.MaxJournalLimit`) are moved to the nearest of the two.

### Errors of a script

An error that the script returns ends the run with `blocked`; the error is in `data.cause`. A script that panics, or
returns the zero `Outcome` without an error, fails the decision with `internal`.

What is wrong with the script itself also fails the decision with `internal`, and so the run with `controller_failed`.
`reins.ScriptErrorReason(err)` reads the `data.reason`; there is a constant for each, such as
`reins.ScriptNotDeterministic`.

| `data.reason` | When |
|---|---|
| `not_deterministic` | An action differs from its entry in the journal, or the script ended before the end of the journal. `data.step` is the index of the entry. |
| `unexpected_event` | The event is not the outcome of the pending action. |
| `bad_journal` | The state is not a journal: a stray member, an entry that is not one, an unreadable error or evidence. |
| `bad_arguments` | The script asked for something that cannot be described; see below. The script does not see it: its code after the call does not run. |
| `awaited_outside` | The script [blocked](#scripts-that-block), or ended its goroutine itself. |
| `journal_limit` | The new state would exceed the bound (`data.limit`, `data.size`). |

`bad_arguments` covers: a bad name or workspace ID; arguments that are neither an object nor nil, or cannot be encoded;
a schema that is not an object or a boolean; a spawn without children or with something that is not a child
specification; a join whose runs are given but empty, repeat a run or are not run IDs.

## Stores and recovery

The store and the state directory are settings of the runtime process, not of a run:

- The default store is memory: runs end with the process. `Store: reins.SQLiteStore(path)` keeps them in a file; for
  `Connect`, pass `--store sqlite:PATH`.
- `--state-dir DIR` holds the copies of workspaces. Without it they are in a temporary directory that the runtime
  removes when it stops, so a run on a copy cannot go on in another process.

To continue a run in a new process, connect with the same store and state directory, serve the same handlers, and call
`Resume`. `Resolve` and `Signal` resume a stored run by themselves. With `--recover` the runtime resumes all runs of its
store that have not ended when it starts. `Events`, `Result`, `Artifact` and `Cancel` work without resuming.

A call that was interrupted runs again if it was a model call or a call of an `Idempotent` tool. For another tool the
runtime finds out whether the call had its effect. It cannot for a tool of your program or of a worker; the controller
then gets the error `unknown_outcome`. A remote worker may still deliver its reply ([leases](#leases)).

One process owns an active run, for the time of a lease (`--lease-ms`, 60 seconds by default) that it renews. This
function waits for a run that another process owns:

```go
func resumeWhenFree(ctx context.Context, run *reins.Run) error {
	for {
		_, err := run.Resume(ctx)
		wait, owned := reins.RetryAfter(err) // another process owns the run, for at most wait
		if !owned {
			return err
		}
		time.Sleep(wait)
	}
}
```

`reins.IsRunOwned(err)` tells this error from others: a `conflict` with `data.reason` `run_owned`. `RetryAfter` reads
its `data.retry_after_ms`, at most one hour (`reins.MaxRetryAfter`). It reports false for any other error, and when the
member is absent, negative or a fraction; the runtime may not know it. Then try again after a pause of your own.

The runtime may take a run over sooner, so it is the longest sensible wait. More:
[storage and recovery](runtime.md#storage-and-recovery).

## Workers

A worker is a process that serves handlers for the runs that name it. It takes the same handlers as `Connect`. The
README has a [complete one](../../bindings/go/README.md#run-code-in-a-worker), which ends like this:

```go
func main() {
	err := worker.Serve(context.Background(), worker.Options{Name: "checks", Tools: []reins.Tool{syntax}})
	if err != nil {
		log.Fatal(err)
	}
}
```

`worker.Serve(ctx, options)` serves until its input or `ctx` ends. Besides the handlers, `worker.Options` has:

| Member | Meaning |
|---|---|
| `Name`, `Version` | What the worker answers in the handshake. Default: `reins-go-worker` and `reins.Version`. |
| `Capabilities` | The exact [capabilities](#capabilities) to answer with. |
| `Grace` | How long handlers get at the end: 5 s by default, at most 10 minutes. |
| `Input`, `Output`, `ProtectStdout` | Other streams than standard input and [output](#standard-output). |
| `Logf` | A function for diagnostics. Default: standard error. |

A run names the worker in `RunConfig.Workers`, or `Config.Workers`, with
`reins.Worker{Command: []string{...}, Env: map[string]reins.EnvValue{...}}`:

| To use its | Write |
|---|---|
| tool | its name in `Tools`, or `tools.Worker(name, worker, names...)` |
| controller | `reins.FromWorker(controller, worker)`, or `reins.WorkerLoop(...)` |
| model | `reins.ModelBinding{Provider: name}` |
| policy | `reins.WorkerPolicy(worker, name)`, where `worker` is its key in `Workers` |

**Environment.** The runtime passes only `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR` (on Windows also `SystemRoot`,
`PATHEXT`, `TEMP`, `TMP` and `USERPROFILE`) and the worker's `Env`, so that no key of the runtime gets into a worker by
accident. A value of `Env` is `reins.EnvLiteral(text)`, for example a `GOFLAGS`, or `reins.EnvFrom(name)` to copy a
variable of the runtime, which `--allow-env-from` must allow.

**Handshake.** The worker answers with the protocol version, its name and version, its capabilities (chosen as `Connect`
does) and what it serves. A runtime without protocol version 1 gets `unsupported_version`, one that sends a malformed
greeting `invalid_message`. One without an `id` cannot be answered and is logged. Requests are then handled
[as in a host](#how-handlers-run).

Three things depend on the runtime's side of the handshake, and are left out when it does not offer them:

| Offered | What the worker then serves |
|---|---|
| `policies` | Its policies. Without it a policy query gets `unsupported_capability`. |
| `provide` | Its context builders and observers, and the declared capabilities of its controllers and features of its models. Without it the connection's capabilities govern its controllers. |
| `artifacts` | [`ArtifactsFrom`](#artifacts-of-a-call) in its tools and controllers. |

An error of a worker's policy, or no answer in time, denies the call.

Each handshake decides anew. For a program that answers none, set `Handshake` to false and list what it serves in
`Provides` ([workers](runtime.md#workers)).

### Standard output

Standard output carries the protocol. `Serve` moves it to a private descriptor and points descriptor 1 and `os.Stdout`
at standard error, so `fmt.Println`, C code and the output of child processes cannot damage it. `ProtectStdout` turns
this off, or on when you gave an `Output`. On Windows it does not cover C code that is linked into the worker.

### How a worker stops

When its input or `ctx` ends, `Serve` cancels the contexts of its handlers and waits up to `Grace` for them. It returns
nil, `worker.ErrHandlersRunning` when one is still running, or what broke the connection. Go cannot stop a goroutine:
return from `main` to end the process.

### Remote workers

`worker.ServeHTTP` serves the same handlers to a runtime with an [HTTP endpoint](runtime.md#remote-workers), which does
not start the process:

```go
func serveRemotely(ctx context.Context, url, tokenFile string, ready func()) error {
	return worker.ServeHTTP(ctx, worker.HTTPOptions{
		Options:   worker.Options{Tools: []reins.Tool{fileSize}},
		URL:       url,
		TokenFile: tokenFile,
		Worker:    "files",
		Ready:     ready,
	})
}
```

A run names it so:

```go
workers := map[string]reins.Worker{"files": reins.RemoteWorker()}
```

| Setting | Member of `worker.HTTPOptions` | Default |
|---|---|---|
| Endpoint | `URL` | `$REINS_URL` |
| Token | `Token`, `TokenFile` | the file `$REINS_TOKEN_FILE`, or `$REINS_TOKEN` |
| Name | `Worker` | `$REINS_WORKER` |

- The principal of the token must be allowed to serve the name (`http.principals.<p>.workers`).
- A token file may have at most 4096 bytes, and blanks around the token are ignored. No error contains the token.
- `ServeHTTP` removes `REINS_TOKEN` from the environment first, used or not, so the processes that handlers start do not
  inherit it. A file is still better: the variable stays visible in the process's initial environment
  (`/proc/<pid>/environ`).
- `Ready` is called when the worker is announced. An announcement that fails is returned as an error.
- `Leases` bounds the requests handled at a time: 16 by default, at most 1024. `RequestTimeout` (2 minutes) and
  `HTTPClient` are as [for a client](#http).
- A call survives a restart of the runtime as described under [leases](#leases).
- It serves until `ctx` ends or the process gets SIGINT or SIGTERM, then takes no more requests and stops as above. On
  Windows, Ctrl-C and Ctrl-Break count, and so do closing the console, logging off and shutting down.

### Isolation

A tool declares the level it needs with `Isolation: reins.IsolationProcess` or `reins.IsolationSandbox`. The runtime
contains a worker as a whole, at the highest level that any of its tools declares.

**A worker with one `sandbox` tool has no network for any of its tools.** Put tools that need the network in another
worker. In the sandbox:

- The file system is read-only, except for the run's workspaces and a private temporary directory.
- The home and temporary directories are empty. The worker's program, and every program it runs, must be elsewhere, or
  in the root of the run's `local` workspace. `go run` does not work, because it builds in the temporary directory.
- The code before `worker.Serve` also runs once outside the sandbox: the runtime learns the level from the worker's
  answer, then starts it again in the sandbox and requires the same answer. That code must not depend on where it runs.

The sandbox exists on Linux only. Elsewhere such a worker starts without it, and a call of a `sandbox` tool fails with
`isolation_unavailable` and never runs.

The runtime did not start a remote worker or your program, so it cannot contain their tools: their levels are claims.
With `--isolation-claims refuse` the runtime disables a tool of theirs that declares `process` or `sandbox`. A call
fails with `isolation_unavailable` (`data.reason` `not_contained`) before the policy is asked, and the tool never runs.
More: [isolation and limits](runtime.md#isolation-and-limits).

## HTTP

`reins.ConnectHTTP(ctx, url, token, options)` is a client of a runtime that serves an
[HTTP endpoint](runtime.md#http-endpoint). It does not start or stop that runtime: `Close` ends its own requests and
handlers, and the runs go on.

- `url` is `https://`, or plain `http://` for a loopback address only. No user name, query or fragment. A path is put
  before every request path.
- `token` is the bearer token, 32 to 1024 characters. Keep it out of code, configurations and logs.

| Member of `reins.HTTPOptions` | Meaning |
|---|---|
| `Worker` | The name under which this program serves handlers. Needed to serve anything. |
| `Controllers`, `Tools`, `Models`, `Policies`, ... | What it serves, as for `Connect`. |
| `Leases` | How many requests it handles at a time (16). |
| `RequestTimeout` | How long a request may take beyond the wait it asks for (2 minutes). |
| `StreamIdleTimeout` | How long an event stream may be silent before the client reconnects it (45 seconds). |
| `ReconnectTimeout` | How long a stream keeps trying to reconnect (1 minute). Then it ends with `ErrTransport`. |
| `ShutdownTimeout` | How long `Close` waits for the handlers (10 seconds). |
| `HTTPClient` | An `http.Client` to use instead of its own, which honours the proxy variables of the environment. |
| `Host`, `Capabilities`, `Logf` | As for `Connect`. |

The token is sent in the `Authorization` header and never appears in an error or in `Logf`; if a server repeats it,
errors show `[token]`. Redirects are never followed, also with an `HTTPClient` of yours: the client uses a copy that
refuses them.

Every [host operation](#host-operations) works as over a pipe, with the same types and errors:

- `Events` with `Wait` is a long poll. Cancelling the context of a call closes its request.
- A subscription is an event stream. After a dropped connection or a restart of the runtime it continues after the last
  event (`Last-Event-ID`), so durable events arrive once and in order. The bounds for a slow reader are the same.
- `Unsubscribe` closes the stream. It also succeeds for one that ended or was unsubscribed before (the last 4096 are
  remembered); one that the client never had is `not_found`.
- A request that the runtime refused with `too_many_requests` is sent again after its `Retry-After`, at most five times,
  and not when that is longer than `RequestTimeout`.

An answer that is not one of the protocol (an unexpected status, one that does not match its error code, a body that is
not JSON or is longer than 16 MiB, a redirect, a closed connection, a timeout) is an error that wraps
`reins.ErrTransport`. Whether the operation happened is then unknown. The client stays usable.

### Serving handlers over HTTP

With `Worker` the program is a [remote worker](runtime.md#remote-workers) for its own runs:

```go
func measureOverHTTP(ctx context.Context, url, tokenFile string, task reins.Task) (reins.RunResult, error) {
	token, err := os.ReadFile(tokenFile)
	if err != nil {
		return reins.RunResult{}, err
	}
	client, err := reins.ConnectHTTP(ctx, url, strings.TrimSpace(string(token)), reins.HTTPOptions{
		Worker:      "app",
		Controllers: map[string]reins.Controller{"measure": measure},
		Tools:       []reins.Tool{fileSize},
	})
	if err != nil {
		return reins.RunResult{}, err
	}
	defer client.Close()
	started, err := client.Start(ctx, reins.StartParams{Task: task, Config: reins.RunConfig{
		Controller: reins.Hosted("measure"),
		Tools:      []string{"file_size"},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
		Grants:     []string{reins.EffectFSRead},
	}})
	if err != nil {
		return reins.RunResult{}, err
	}
	return client.Wait(ctx, started.Run)
}
```

- `ConnectHTTP` announces the handlers before it returns, and again when the runtime restarts. `Hello()` has the
  runtime's answer, `Capabilities()` the common capabilities. Without `Worker` nothing is announced, and nothing is sent
  before the first operation.
- `Start` rewrites a controller (`reins.Hosted`) or a policy (`reins.HostPolicy`) that the client serves to the remote
  worker's, and adds the worker to `Workers` as `reins.RemoteWorker()`. Tools and models are named as over a pipe.
- The runtime refuses a `reins.HostPolicy` that the client does not serve. An `Agent` serves its `reins.ServedPolicy` on
  the client by itself.
- What needs the runtime's agreement first (policies, the declared capabilities of controllers, features of models,
  context builders, observers) goes in a second announcement. Until then a policy query gets `unsupported_capability`.
  When the runtime refuses that one with `invalid_message`, the first stays in effect, which is logged.

### Leases

A remote worker, and a host over HTTP, fetches requests and holds each for a limited time, the lease. This works by
itself; what you may notice:

- A lease is renewed at half its time, and at most every 100 ms. Its time counts from the start of the answer that
  granted it, so a large request does not delay the first renewal.
- When a renewal is refused (the run was cancelled, the deadline passed), or has no answer when the lease ends (at least
  one second), the handler's context is cancelled.
- When the connection drops or the runtime restarts, the handler goes on. The renewal, delta or reply is sent again
  after 50 ms, then after pauses that double up to 1 s, until it is answered or the lease has ended.
- A runtime that restarts on the same store restores the lease of a call of a tool that is not idempotent, so the work
  is not lost: its reply settles the call. The client announces this as `reins.CapDurableLeases`, which is not in
  `Capabilities()`.
- While a delta is being sent again, later ones wait in order, at most 64 and at most 1 MiB. Beyond that the oldest are
  dropped, which is logged once per outage. The reply is never dropped.

The messages are in the [protocol, section 11.6](../../protocol/README.md#116-remote-workers).

## Errors

An error of the protocol is a `*reins.Error{Code, Message, Retryable, Data}`. There is a constant for every registered
code, such as `reins.CodeConflict`, and `reins.Codes` lists them. Branch on the code and on `data.reason`; messages are
for people. The meaning of each code and the members of `data` are in the
[protocol, section 4](../../protocol/README.md#42-registry).

```go
func explain(err error) string {
	var failure *reins.Error
	switch {
	case errors.As(err, &failure):
		return fmt.Sprint(failure.Code, " ", failure.DataString("reason"), ": ", failure.Message)
	case errors.Is(err, reins.ErrTransport):
		return "no answer of the protocol; whether the operation happened is unknown"
	case errors.Is(err, reins.ErrClosed):
		return "the connection has ended"
	default:
		return err.Error()
	}
}
```

| Error | When |
|---|---|
| `*reins.Error` | The runtime, or a check before sending, refused something. |
| wraps `reins.ErrClosed` | The connection has ended. Every pending and later call returns it, with the cause. |
| wraps `reins.ErrTransport` | HTTP only: no answer of the protocol; the outcome is unknown. |
| `context.Canceled`, `context.DeadlineExceeded` | Your context ended. The run goes on. |

- `reins.IsCode(err, code)` and `reins.CodeOf(err)` read the code of a wrapped error; `errors.Is` compares codes.
- `failure.DataString(key)` reads a text of `Data`, `failure.Cause()` the error in `data.cause`.
- `reins.NewError(code, message)`, `reins.Errorf(code, format, ...)` and `WithData(key, value)` make one, for a handler
  to return.

What can end a connection or fail one call:

- A malformed line from the runtime ends the connection with `invalid_message`. A process that exits ends it with a
  message that says how it exited and what it wrote last.
- A reply without the member `v` fails its call with `invalid_message` (`data.path` `/v`). A reply with another version
  fails it with `unsupported_version` (`data.received`, `data.supported`), and so do `Connect` and `Attach` when the
  runtime chooses a version that was not offered.

A run that fails is no error of a call: its result has the status `failed` and an `Error`. For `conflict` with
`run_owned` see [stores and recovery](#stores-and-recovery).

**Closing.** `Close` cancels the contexts of the handlers, ends the runtime's input and waits for it to exit. After
`Options.ShutdownTimeout` it kills it. Then it waits for the handlers, at most that long again, and returns even when
one ignores its context. It returns an error when the runtime did not exit cleanly, and every later call returns the
same. `Kill` ends the process at once, as a crash would.

## Tests

```sh
cd bindings/go && go test ./...
```

This runs everything offline, without keys, a terminal or input; `go test -race ./...` works too. Each test file says at
its top what it covers.

**The runtime.** The tests use `REINS_RUNTIME` when it is set; the file must exist. Otherwise they run
`cargo build -p reins-runtime --bin reins-runtime` once and use `target/debug/reins-runtime`. Without cargo they use
that file if it is there. When there is none of these, the tests that need the runtime are skipped and say so. When the
build fails, they use an older file with a warning, or fail if there is none.

**Other languages.** Some tests run programs in other languages:

| Tests | Need | Without it |
|---|---|---|
| journals shared with Rust (built offline from `testdata/scriptjournal`), the quick start | cargo | skipped |
| a Python worker next to a Go host, an MCP server that asks for input | `python3` | skipped |
| a log that is not UTF-8, some scenarios of the compatibility suite | `python3`; Node.js 22.18 or later | fail |

**Schemas.** Every line the package sends in the tests is checked against the protocol's schemas. The package has a copy
of them in `internal/schema/v1`; a test fails when it differs from `protocol/schema`, and
`go generate ./internal/schema` copies them again.

**Compatibility suite.** The tests of the directory `conformance` play the scenarios of
[`conformance/`](../../conformance/README.md). With `REINS_CONFORMANCE_RESULTS` set to a directory they write `go.json`
there, for the [matrix](../../conformance/MATRIX.md).

## What is not available

- The store cannot be chosen per run: it belongs to the runtime process.
- A worker on a pipe cannot change what it serves after its handshake.
- A verifier of your own cannot be served as such. Use a tool that returns evidence.
- A worker does not inherit the runtime's environment. Name each variable in `Env`.

[`docs/missing-primitives.md`](../missing-primitives.md) records what the protocol and the runtime lack.
