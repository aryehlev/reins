# Python reference

This page lists the settings, operations, handlers, errors and bounds of the Python package `reins`; start with its
[README](../../bindings/python/README.md), which shows the common tasks.

- [The modules](#the-modules)
- [Starting the runtime](#starting-the-runtime)
- [Models and keys](#models-and-keys)
- [Host operations](#host-operations): [waiting and cancelling](#waiting-and-cancelling),
  [subscriptions](#subscriptions), [messages and events](#messages-and-events), [artifacts](#artifacts),
  [without asyncio](#without-asyncio)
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
  [the journal](#the-journal), [errors of a script](#errors-of-a-script)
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

## The modules

The package needs Python 3.10 or later and only the standard library. In a checkout, `PYTHONPATH=bindings/python/src`
makes it importable without installing it, and `python3 -m pip install bindings/python` installs it (setuptools
backend).

| Module | What it holds |
|---|---|
| `reins` | `Agent`, `Run`, `Loop`, `ToolSet`, `Script`, `Client`, and every type, constructor and constant of this page. |
| `reins.aio` | The asyncio connection: `connect`, `attach`, `connect_http`, `Client`, `Subscription`, `find_runtime`, `runtime_args`, `served_capabilities`. |
| `reins.tools` | Names and sets of the built-in tools; `host()`, `worker()`, `combine()`, `grants()`. |
| `reins.coding` | The built-in loops `repair()` and `review()` with their options, `require()`, `repo_context()`. |
| `reins.worker` | `serve` and `serve_http`, for a process that serves handlers. |
| `reins.events` | One class per event type. |
| `reins.chat` | The chat request and answer that models receive and return. |
| `reins.script` | The parts of script loops. |
| `reins.vdiff` | Verified diffs. |
| `reins.extensions` | Run information, `provide`, context builders, observers, artifacts of a call. |

## Starting the runtime

`reins.aio.connect(runtime)` and `reins.Client(runtime)` start a `reins-runtime` process and speak with it over its
standard input and output. An `Agent` does it on first use, with `runtime=` and `runtime_options=` (a dictionary of
the other arguments of `connect`). The program is, in this order:

1. the argument `runtime`;
2. the path in the environment variable `REINS_RUNTIME`;
3. `reins-runtime` on `PATH`.

`reins.aio.find_runtime` does this lookup. It raises `FileNotFoundError` when there is no such file and
`IsADirectoryError` for a directory. On Windows the name may leave out `.exe`. In a checkout,
`cargo build -p reins-runtime` builds `target/debug/reins-runtime`.

These arguments become flags of the process ([command line](runtime.md#command-line)); `reins.aio.runtime_args`
returns the list. `args=` adds more after them.

| Argument | Flag |
|---|---|
| `store=reins.sqlite_store(path)` or `reins.memory_store()` (the texts `sqlite:PATH` and `memory`) | `--store` |
| `settings=PATH` | `--settings` |
| `state_dir=PATH` | `--state-dir` |
| `recover=True` | `--recover` |
| `lease_ms=N` | `--lease-ms` |
| `log=True` | `--log` |
| `allow_endpoints=[URL]` | `--allow-endpoint URL`, once each |
| `allow_endpoint_keys={NAME: URL}`; a list of URLs as the value, or `(NAME, URL)` pairs, also work | `--allow-endpoint-key NAME=URL`, once each pair |
| `allow_key_env=[NAME]` | `--allow-key-env NAME`, once each |
| `allow_env_from=[NAME]` | `--allow-env-from NAME`, once each |
| `isolation_claims="refuse"` or `"accept"` (the runtime's default) | `--isolation-claims` |

The other arguments of `connect`:

| Argument | Meaning |
|---|---|
| `env`, `cwd` | The environment and the working directory of the process. Default: those of your program. `env` replaces the environment. |
| `stderr` | Where its standard error goes: a function that takes text, or a file. |
| `shutdown_timeout` | Seconds that `close()` waits for the process, 10 by default. |
| `controllers`, `tools`, `models`, `policies`, `context_builders`, `observers`, `deferred` | What your program [serves](#controllers-models-and-policies). |
| `capabilities` | The exact [capabilities](#capabilities) to offer. |
| `host` | A `reins.PeerInfo`: the name and version your program gives in the handshake. |
| `logger` | A function that takes the package's diagnostics as text. |
| `trace` | A function called with `"send"` or `"recv"` and each protocol line. |

The runtime writes nothing on standard error unless `log=True`. When it exits unexpectedly, the error that ends the
connection says how ("exited with status 2", "was killed by signal 9") and quotes the last 8 KiB it wrote, once.

`reins.aio.attach(reader, writer)` speaks with a runtime over any pair of asyncio streams, with the same arguments
except those of the process, and a `shutdown_timeout` of 1 second.

## Models and keys

A model role of a run is bound with a `reins.ModelBinding(provider, model, options, fallback)`. `fallback` is a list
of `reins.ModelTarget`, tried in order. These functions make the common bindings:

| Binding | Provider |
|---|---|
| `reins.anthropic("MODEL")` | the built-in Anthropic adapter |
| `reins.openai("MODEL", base_url)` | the built-in adapter for OpenAI-compatible servers, without a key |
| `reins.served_model(name, model)` | a model that your program serves; an `Agent` serves it by itself |
| `reins.replay(name)` | a recording named in the runtime's settings (`models.replay`; [recording and replay](models.md#recording-and-replay)) |

A `reins.served_model(name, model)` can be a fallback too: an `Agent` serves it as well.

A key is never part of a configuration, an event or a result. The runtime's adapters read it from the runtime's
environment, which is your program's environment unless `env=` replaces it. The runtime decides which variable may be
sent where, and `start` fails with `denied` for anything else:

| Binding | Needs |
|---|---|
| Anthropic, without `base_url` | Nothing. `ANTHROPIC_API_KEY` is read, or `ANTHROPIC_AUTH_TOKEN`. |
| OpenAI-compatible, without a key | `allow_endpoints` with its `base_url` |
| Any provider with a `base_url` and `api_key_env` in the options | `allow_endpoint_keys` with that variable and address |
| `api_key_env` naming another variable for the provider's own address | `allow_key_env` with that variable |

An OpenAI-compatible binding always needs a `base_url`. An Anthropic binding with a `base_url` must name its variable.
The package passes these permissions to the runtime and does nothing else about keys. The full rules are in
[model endpoints and keys](runtime.md#model-endpoints-and-keys).

## Host operations

A `reins.aio.Client` starts and controls runs. This program serves a controller, a tool and a policy
([shown below](#controllers-models-and-policies)) and follows the run that uses them:

```python
async with await aio.connect(
    controllers={"mine": lint_and_finish}, tools=[lint], policies={"gate": gate}
) as client:
    snapshot = await client.start(
        reins.Task("Lint it.", workspace=reins.disposable(project, reins.Effect.FS_READ)),
        reins.RunConfig(
            controller=reins.hosted("mine"),
            tools=["lint"],
            policy=reins.host_policy("gate"),
            grants=[reins.Effect.FS_READ],
        ),
    )
    page = await client.events(snapshot.run, 0, limit=100, wait=1.0)
    async with await client.subscribe(snapshot.run, page.next) as subscription:
        async for event in subscription:
            print(event.seq, event.type)
    result = await client.wait(snapshot.run, timeout=60)
```

A `Task` has a `goal`, which becomes the member `task` of the controller's input next to the members of `input` (then
an object). Without a goal, `input` is the controller's input as it is. `reins.disposable(directory, *effects)` gives
the run a private copy of a directory, `reins.local(directory, *effects)` the directory itself; the effects are what
tools may do there. A relative directory is taken from your program's current directory. The runtime may be on another
system, so a path that is absolute on POSIX or on Windows (`/srv/app`, `C:\app`, `\\server\app`) stays as it is.
`C:app` and `\app` are refused.

| Method of `reins.aio.Client` | What it does |
|---|---|
| `start(task, config, *, run=None)` | Starts a run and returns a snapshot. `run` is an ID you choose: a second start with it fails with `conflict` (`run_exists`), so a start whose reply was lost can be sent again. |
| `events(run, after=0, *, limit=None, wait=None)` | An `EventsPage`: `events`, `next` (pass it as `after`), `status`, `done`. `wait` is how many seconds to wait for a new event. |
| `subscribe(run, after=0)` | A [`Subscription`](#subscriptions) to the events after a sequence number. |
| `unsubscribe(id)` | Ends a subscription. |
| `resolve(run, request, response)` | Answers an approval or a question: `reins.allow()`, `reins.deny()`, `reins.value(v)`, each with `identity=`, the first two with `reason=`. |
| `signal(run, input)` | Sends a message to the controller, which gets it with its next decision. `unsupported_capability` when the [controller does not take signals](#capabilities); sent twice, it arrives twice. |
| `cancel(run, *, reason=None)` | Cancels the run. A run that already ended returns its snapshot. |
| `resume(run)` | Makes a stored run active in this runtime. No effect on an active or ended run. `conflict` (`run_owned`) while another process owns the run ([stores and recovery](#stores-and-recovery)). |
| `result(run, *, wait=None)` | The run's status and, once it ended, its result. |
| `wait(run, timeout=None)` | Waits until the run is no longer `running`, and returns its result. |
| `artifact`, `read_artifact`, `verified_diff` | Read [artifacts](#artifacts) and [diffs](#applying-a-change). |
| `close()`, `kill()` | End the connection and the runtime, orderly or at once. `async with` closes. |

Answering a request a second time fails: with `already_resolved` for the same answer, with `request_not_pending` for
another one. Both mean that the request is settled.

The client also has `hello` (the runtime's answer to the handshake), `capabilities`, `has_capability(name)`,
`host_capabilities`, `closed`, `wait_closed()` and `error` (what ended the connection).

A connection has one task that reads and one that writes; everything else only queues lines. Every method may be
called from any task of the connection's event loop.

### Waiting and cancelling

`wait` returns as soon as the run is not `running`: when it ended, and also when it waits for an approval or an answer
(`awaiting_approval`, `awaiting_input`). Look at `result.status`; the open requests are in `result.pending`.

Cancelling the task of a call, or a timeout around it (`asyncio.wait_for`, `asyncio.timeout`), gives up the *waiting*.
Nothing more is sent, and the reply is dropped when it comes. The run goes on: only `cancel` ends a run. A subscribe
that was given up is unsubscribed when its reply arrives.

`wait(run, timeout)` asks with long polls that end before its deadline. Within 50 ms of the deadline it asks once more
without waiting, then sleeps until the deadline and raises `TimeoutError`.

### Subscriptions

A `Subscription` is an async iterator over events in order. The iteration ends when the run ends (`ended` is then
true) or `close()` is called. When the connection ends, it raises the error that ended it; a subscribe that fails
raises its error. It also has `id`, `cursor` (the sequence number of the last durable event you read), `dropped` and
`error`, and works in `async with`.

A slow reader never blocks the connection and holds a bounded amount of memory:

| Events | What happens to a slow reader |
|---|---|
| Ephemeral (`model.delta`, `tool.progress`) | Dropped and counted in `dropped` while 1024 or more events wait (`aio.MAX_QUEUED_EPHEMERAL`), or when more than 32 MiB of ephemeral events would wait. |
| Durable (all others) | Never lost or repeated. At most 4096 events (`aio.MAX_QUEUED_EVENTS`) and 32 MiB (`aio.MAX_QUEUED_BYTES`) wait, but always at least one event. |

At the durable bound the client unsubscribes. When the reader has taken every waiting event, the client subscribes
again after the last durable event it delivered, and the runtime sends the rest from its log. `id` changes then, and
the ephemeral events of that interval are lost without being counted.

### Messages and events

Messages are dataclasses. Members that this version does not know are kept in `extra` and written back; a chat
`Message` is the exception: it keeps the provider's own member `raw` and drops other unknown members.

Each of the 33 event types is a class of `reins.events` (`RunCompleted`, `ToolFailed`, `ApprovalRequested`, ...) with
`type`, `run`, `seq`, a timestamp and `is_ephemeral`. A type that this version does not know is an `UnknownEvent`.
Every event keeps the object it was read from in `raw`, and `to_json()` returns it unchanged. The members of each type
are in the [protocol's event catalogue](../../protocol/README.md#814-event-catalogue).

### Artifacts

Large values are stored as artifacts of a run and named by a reference.

- `artifact(run, ref, *, offset=None, limit=None)` returns an `ArtifactChunk`. Its `data()` gives the bytes, decoded
  as its `encoding` says. A text artifact whose bytes are not UTF-8 arrives as `base64`.
- `read_artifact(run, ref)` returns all bytes and the descriptor. It checks that each chunk spans `offset` to `next`
  and that the whole has the size and digest of the descriptor; otherwise it raises `internal` with `data.reason`
  `artifact_mismatch`.

### Without asyncio

`reins.Client(...)` takes the arguments of `aio.connect`, and `reins.Client.connect_http(...)` those of
`aio.connect_http`. It runs the asyncio client on an event loop in a background thread. Every method blocks.

- It has the operations `start`, `events`, `subscribe`, `unsubscribe`, `signal`, `resolve`, `cancel`, `resume`,
  `result`, `artifact`, `read_artifact`, `verified_diff` and `wait`, and `hello`, `capabilities`, `has_capability`,
  `error`, `close` and `kill`.
- Each operation takes `timeout=` in seconds; only `close` and `kill` do not. A timeout gives up the waiting, as
  above.
- A subscription is an ordinary iterator with `next(timeout)`.
- `client.aio` is the asyncio client, for what the wrapper does not have, such as `provide` and `serve`.
- It refuses with `RuntimeError` to be created or called where an event loop runs, its own included (a coroutine
  handler that it serves): the call would stop that loop, or never return. Handlers that are plain functions may use
  it.
- A call after `close()` raises `RuntimeError`.

`Agent` is asyncio only. `agent.run_config()` gives a configuration for `client.start`; pass what the agent would
serve (`controllers`, `tools`, `models`, `policies`) to `reins.Client` yourself.

## Applying a change

A completed run that changed a workspace has one verified diff per workspace in `result.diffs`: a text that states the
base and result revision of the directory, and for every path the digest and mode before and after
([format](../../protocol/README.md#56-verified-diffs)). `result.diffs` is empty when nothing changed.

`verified_diff(run, ref)`, or `run.verified_diff(ref)` on an agent's run, reads one with `read_artifact`, checks it
against the size, digest and revisions of its reference, and returns a `reins.VerifiedDiff`. A mismatch is
`validation_failed` with `data.reason` `digest_mismatch` or `bad_format`, and `data.ref`.

| Method | What it does |
|---|---|
| `VerifiedDiff.parse(text)` | Checks a diff (bytes or text) on its own, without a file system. |
| `check(directory)` | Checks the directory too: what is at each path, every base, every result (computed in memory), that no path goes through a file or a link, and that no link points out of the directory. Writes nothing. |
| `apply_to(directory)` | Checks the same, then writes. |

`apply_to` writes new content to temporary files, flushed with their mode, and links as temporary links. It renames
each over its path, deletes last, with the directories that this leaves empty, and syncs the directories. A failure part
of the way leaves no temporary file, and applying again reports the paths already written as stale. Just before each
write the directories above the path are checked again: if another process replaced one by a link or a file, the
application stops there with `bad_path`.

The first check that fails decides the error:

| Code | `data` | When |
|---|---|---|
| `stale_revision` | `paths` in the diff's order, `expected` (the base revision) | A path is not at the diff's base. |
| `validation_failed` | `reason` `bad_format` | The text is not a verified diff. |
| `validation_failed` | `reason` `bad_path`, `file` | A path or a link's target is not allowed. |
| `validation_failed` | `reason` `not_regular`, `file` | Something else than a file or a link is at a path. |
| `validation_failed` | `reason` `digest_mismatch`, `file` | A path would not get its stated result. |
| `validation_failed` | `reason` `too_large`, `file`, `limit`, `size` | A file is over `reins.vdiff.MAX_VERIFIED_FILE` (1 GiB). |
| `validation_failed` | `reason` `windows_name`, `file` | Windows only, before the directory is read: Windows cannot hold the path. |
| `validation_failed` | `reason` `links_unsupported`, `file` | Windows only: the diff creates a link. |

Every `validation_failed` also has `data.stage` `input`.

- `.git`, and every name that NTFS or HFS+ reads as `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`), is refused as
  `bad_path` on every platform, in a path and in a link's target. So is a link's target with a NUL byte.
- On Windows a file reads as mode `100644`.
- An I/O error is raised as the `OSError` it is.
- An empty diff applies to anything.

The Go and TypeScript packages refuse the same diffs for the same reasons.

## Agents

An `Agent` puts the parts of a run together, starts the runtime on first use, and serves what the configuration needs.
Here `todos` is the [tool of the README](../../bindings/python/README.md#add-your-own-tool) and `model` a
[binding](#models-and-keys):

```python
tool_set = tools.combine(tools.editing(), tools.host(todos))
agent = reins.Agent(
    model=model,
    context=coding.repo_context(max_entries=200, rules=["AGENTS.md"]),
    tools=tool_set,
    loop=coding.repair(max_repairs=2),  # or coding.repair(coding.max_repairs(2))
    verify=coding.require("todos"),
    policy=reins.static_policy(reins.ALLOW),
    grants=tools.grants(tool_set),
    store=reins.sqlite_store(f"{directory}/runs.db"),
    max_steps=24,
)
```

| Argument | Meaning |
|---|---|
| `loop` | Required: the controller, see below. |
| `model` | The binding of the loop's model role: `coder`, or `reviewer` for `coding.review`. |
| `models` | Bindings of further roles, by name. |
| `tools` | A `ToolSet` ([tools](#tools)). |
| `context` | How the model's context is assembled: `coding.repo_context(...)`. |
| `verify` | The evidence without which the run cannot complete: `coding.require(*names)`. |
| `policy` | What a tool call needs. Without it every call is denied. |
| `grants` | The effects that tools may have at all. |
| `max_steps`, `budget`, `deadlines` | Bounds of the run (`reins.Budget`, `reins.Deadlines`). |
| `workers` | Further workers, by name. |
| `store` | The store of the runtime that the agent starts. |
| `runtime`, `runtime_options` | How to [start the runtime](#starting-the-runtime). |
| `client` | An existing connection to use instead. The agent does not close it. |

**Loops.** `coding.repair()` and `coding.review()` are built in ([their behaviour](coding.md)).
`reins.builtin_loop(name, options)` names any built-in controller, `reins.host_loop(name, controller)` serves one from
your program (a `reins.Script`, for example), and `reins.worker_loop(name, worker_name, worker)` uses one of a worker.

Options are keywords, or values made by the functions of the same name in `reins.coding`:

| Options | For |
|---|---|
| `model_role`, `system`, `instructions`, `offer_tools`, `max_turns`, `max_tool_result_bytes`, `max_history_bytes`, `max_tokens`, `model_options` | `repair` and `review` |
| `max_repairs`, `baseline`, `max_denials`, `checks`, `check_call` | `repair` |
| `max_corrections`, `allow_effects` | `review` |
| `max_entries`, `max_map_bytes`, `max_rule_bytes`, `rules` | `repo_context` |

`coding.repair` keeps its checks and the gate in step: a name in `verify` whose check tool is a tool of the run
becomes a check of the loop, and the evidence of every check of the loop joins `verify`.

By default the loop offers the model only the tools for reading, patching and checking
([the list](coding.md#options-of-the-loop)), and not your own. The option `offer_tools` replaces that list: name every
tool that the model needs.

**Policies.** `reins.static_policy(default, *rules)` decides by rules: for each effect of the tool the first
`reins.PolicyRule(decision, tool=, effect=, paths=, deadline_ms=)` that matches decides, or `default`; the strictest
of these decisions counts. Decisions are `reins.ALLOW`, `reins.DENY` and `reins.DEFER` (ask).
`reins.served_policy(name, policy)` serves one from your program, `reins.host_policy(name)` names one your connection
serves already, and `reins.worker_policy(worker, name)` one of a worker. The
[protocol](../../protocol/README.md#104-permissions-policy-and-approvals) has the exact rules.

**Methods.**

| Method | What it does |
|---|---|
| `start(task, *, run=None)`, `start_with(task, run_id)` | Starts a run and returns a `Run`. With an ID you chose, a second start fails with `conflict` (`run_exists`). |
| `run(run_id)` | A `Run` for a run that exists. |
| `run_config()` | The `reins.RunConfig` the agent sends. |
| `connect()` | The agent's connection, started if needed. |
| `close()` | Closes the connection the agent opened. `async with` does it. |

A `Run` has `id`, `client` and the operations of the client for its run: `events`, `subscribe`, `signal`, `resolve`,
`cancel`, `resume`, `result`, `wait`, `artifact`, `read_artifact`, `verified_diff`.

**An agent with your own client.** The store belongs to the runtime process, so `store=` together with `client=` is
refused. What the agent needs and the connection does not serve yet, the agent serves on it
([`client.serve`](#changing-what-a-connection-serves)). It refuses the client when that is not possible, such as an HTTP
client without a [worker name](#serving-handlers-over-http), and when a served controller would get
[capabilities](#capabilities) that it does not handle.

A name stands for one thing on a connection. The agent refuses a client that serves another controller, tool, model or
policy under a name it needs, so make each once and use it for all agents of the client, or give each its own name. A
script, tool, model or policy made again from the same function counts as the same one.

Parts that do not fit together raise `reins.Error` with the code `validation_failed`, before a run starts.

## Tools

A `ToolSet` says which tools a run has and where they come from:

| Function | Tools |
|---|---|
| `tools.read_only()` | Read, list, search and diff the workspace; git status, diff, log and show; list the checks. |
| `tools.editing()` | `read_only()` and write, apply a patch, run a check. |
| `tools.builtin(*names)` | The built-in tools with these names. |
| `tools.host(*served)` | Tools that your program serves. |
| `tools.worker(name, config, *tools)` | Tools that a worker serves; also adds the worker to the run. |
| `tools.combine(*sets)` | All of them. The same tool may occur twice; two different tools with one name are an error. |

`tools.READ`, `LIST`, `SEARCH`, `DIFF`, `WRITE`, `APPLY_PATCH`, `FORK`, `DISCARD`, `GIT_STATUS`, `GIT_DIFF`,
`GIT_LOG`, `GIT_SHOW`, `CHECK`, `CHECK_LIST`, `EXEC_RUN`, `CODE_DEFINITION`, `CODE_REFERENCES`, `CODE_SYMBOLS` and
`CODE_DIAGNOSTICS` are the names of the built-in tools; `tools.builtins()` lists them, `tools.is_builtin(name)` and
`tools.effects(name)` describe one. [Tools](tools.md#tools) has their arguments and results.

Two kinds exist only when the runtime's settings ask for them, so no set above holds them: `exec.run` when the settings
allow commands ([running commands](tools.md#running-commands)), and the `code.*` tools when they name a
[language server](lsp.md). Add them with `tools.builtin(tools.CODE_DEFINITION, tools.CODE_REFERENCES, ...)`; without
the setting the runtime refuses the run.

`tools.grants(tool_set)` lists the effects of its built-in and host tools. It does not know the effects of a worker's
tools: add those yourself.

**Your own tool** is a function with the decorator `@reins.tool(name, ...)`, or `reins.Tool(spec, handler)`:

```python
@reins.tool(
    "lint",
    description="Lint one file.",
    input_schema={"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
    path_args=["/path"],
    effects=[reins.Effect.FS_READ],
    idempotent=True,
)
async def lint(call: reins.ToolCall, progress) -> reins.ToolResult:
    progress({"file": call.args["path"]})
    return reins.ToolResult({"warnings": 0}, [reins.Evidence("lint", passed=True)])
```

| Argument | Meaning |
|---|---|
| `description`, `input_schema`, `output_schema` | What the model sees, and what the runtime checks. The default input is any object. |
| `effects` | What the tool may do: `reins.Effect.FS_READ`, `FS_WRITE`, `EXEC`, `NET` and so on. Grants and policy decide on them. |
| `idempotent` | Whether the runtime may run an interrupted call again. Default: no. |
| `isolation` | The level the tool requires ([isolation](#isolation)). |
| `path_args` | JSON Pointers to the paths among the arguments. |

With `path_args` the runtime reads the paths of each call: `paths` rules of the policy match the call, an approval
shows the paths and is bound to them, and a path outside the workspace is refused with `validation_failed` before the
tool runs.

The handler gets a `ToolCall` (`args`, `workspace` with its `root`, `deadline`, `remaining()`, `cancelled`,
[`artifacts`](#artifacts-of-a-call)) and `progress`, a function whose argument is sent as a `tool.progress` event. It
returns a `ToolResult(value, evidence)`, or only the value.

## Controllers, models and policies

```python
def lint_and_finish(call: reins.DecideCall) -> reins.Decision:
    if call.event.type == "start":
        return reins.Decision(reins.call_tool("lint", {"path": "app.py"}))
    notes = [signal.input for signal in call.signals]  # what the host sent since the last decision
    return reins.Decision(reins.finish({"lint": call.event.value, "notes": notes}))
```

A **controller** is an object with `decide(call)`, or a function. It gets a `DecideCall` (`input`, `state`, `event`,
`signals`, `run_info` and more) and returns a `Decision` with one action: `call_model`, `call_tool`, `finish`, `fail`,
`fail_with`, `blocked`, `ask_input`, `checkpoint`, `spawn` or `join`. The event of the next call is that action's
outcome. A [script](#script-loops) is the easier way to write one. This form is the one that receives signals.

```python
async def model(call: reins.ModelCall, delta) -> reins.ChatOutput:
    delta({"text": "All good."})
    return reins.ChatOutput(text="All good.", stop=reins.chat.STOP_END)
```

A **model** is an object with `call(call, delta)`, or a function. `call.chat()` is the chat request
([its members](../../protocol/README.md#77-models-and-the-canonical-chat-shapes)). It returns a `ChatOutput`, or the
output as a JSON object. `delta(item)` sends a `model.delta` event.

To call tools, a model returns the calls instead of a text:

```python
patch = reins.ProposedCall(id="patch_1", name=tools.APPLY_PATCH, args={"patch": PATCH})
return reins.ChatOutput(tool_calls=[patch], stop=reins.chat.STOP_TOOL_CALLS)
```

The loop runs them and calls the model again. The last message of that call has the results:
`call.chat().messages[-1].content` is a list with a block for each, and a block has `tool_use_id` (`"patch_1"` here),
`content` and `is_error`.

```python
def gate(query: reins.PolicyQuery) -> reins.PolicyDecision:
    if query.tool == tools.APPLY_PATCH:
        return reins.policy_defer("patches need review")
    return reins.policy_allow()
```

A **policy** is an object with `decide(query)`, or a function. It returns `policy_allow()`, `policy_deny(reason)`,
`policy_defer(reason, deadline=seconds)`, or only the decision as text. An error, or no answer in time, denies.

A run names what your program serves with `reins.hosted(name)` (controller), the tool's name, a `ModelBinding` whose
provider is the name, and `reins.host_policy(name)`.

## How handlers run

A handler that is a coroutine function runs as a task on the connection's event loop. A plain function runs in a
thread. All requests run concurrently.

**Cancellation.** The runtime cancels a request when its deadline passed, its run was cancelled or its reply is no
longer wanted. A coroutine handler's task is then cancelled; a plain function sees `call.cancelled`, a
`threading.Event`, set. Nothing more is sent for that request. A handler that ignores this is not waited for, and what
it returns is dropped.

**Deadlines.** A request with a deadline is answered `deadline_exceeded` when it passes, and its handler is cancelled.
`call.deadline` is a time of `time.monotonic()`, `call.remaining()` the seconds left. Tool calls, model calls, policy
queries and controller decisions all have them. For a controller the runtime must have negotiated the capability
`deadline` (offered by default, unless a [script](#capabilities) is served too), and the time it was given is in
`call.deadline_ms`; without it only the runtime's own deadline applies. For a policy query, `run`, `deadline`,
`remaining()` and `cancelled` are not members of the query and stay out of `to_json()`.

**What a handler raises:**

| Raised | Sent |
|---|---|
| `reins.Error` with a registered code or one of your own (`x_...`) | that error |
| `reins.Error` with another code | the fallback code below, with a note |
| `asyncio.CancelledError` | `cancelled` |
| any other exception, also the `SystemExit` of `sys.exit()` | `tool_failed` (tools), `model_failed` (models), `internal` (controllers, policies); logged with its traceback |

An exception whose text cannot be made is described by its type. The runtime restricts which codes each kind of
handler may report ([protocol, section 4.4](../../protocol/README.md#44-application-defined-codes)).

**What cannot be sent.** A value, evidence or error data that is not JSON (NaN, an arbitrary object), and a decision
or result that does not fit the schema, get exactly one error reply with the place in `data.path`. The connection goes
on.

**Requests a correct runtime does not send** are answered too:

| Request | Answer |
|---|---|
| another protocol version | `unsupported_version` |
| an unknown operation | `unsupported_op` |
| one that does not match the schema (an unpaired surrogate escape included) | `invalid_message` with `data.path` |
| a decision of a controller nobody serves | `not_found` |
| any other call of something nobody serves | `unsupported_capability` |
| a second one with an `id` that is in flight | ignored and logged |
| a line that is not a JSON object, or has no usable `id` | ends the connection |
| a reply for an unknown `id` | ignored and logged |
| a cancel for an unknown `id` | ignored |

## Context builders and observers

`connect(..., context_builders={name: builder}, observers={name: observer})` serves them; a worker can too.

A **context builder** is an object with `assemble(request)`, or a function. It prepares a model call. It gets a
`reins.ContextRequest` (`role`, `args`, `chat()`, `max_tokens`, `max_bytes`, `options`, a read-only `workspace`,
`deadline`, `remaining()`, `cancelled`) and returns a `reins.ContextValue`, or its JSON object: the assembled
arguments, the `ContextItem`s it considered, and the estimated tokens. A run names it with
`context=reins.ContextSettings(builder=name, max_tokens=, max_bytes=, options=)`.

- Arguments that are not valid `ContextArgs` are answered `invalid_message`, with the path under `/args`.
- A returned value that is not a valid `ContextValue` is `internal`, with the path under `/value`.

An **observer** is an object with `observe(batch)`, or a function. It gets a `reins.ObserverBatch`: `events` (never
empty, with secrets redacted) and `dropped`, the number of events it missed. What it returns is ignored. The runtime
logs its errors; they never change a run. A worker's observer sees the runs whose `workers` name that worker, up to
`run.completed`: its queue is flushed before the worker stops.

Both need the host capability `provide` ([capabilities](#capabilities)). The messages are in the
[protocol, section 7.9](../../protocol/README.md#79-context-builders-and-observers-served-on-the-wire).

## Run information

`DecideCall.run_info`, and `ctx.run_info` in a script, is a `reins.RunInfo` that describes the run: `tools` (as
`ToolSpec`s), `models` (roles with their chat features), `grants`, `verify`, `options`. It is `None` when the runtime
did not send it, which needs the capability `run_info`.

- `tool(name)`, `has_tool(name)` and `tool_names()` look up tools.
- `features(role)` lists the chat features of a role (`None` for an unknown role); `supports(role, feature)` tests
  one.
- `verify_require()` lists the required evidence.

It is computed when the run becomes active and never stored. A controller must not let it change actions that it
already asked for.

## Structured output and media

`ChatRequest.structured`, a `reins.StructuredRequest(name, schema, description)`, asks a model for one JSON value that
satisfies a schema. The value is `ChatOutput.structured`. An absent value (`reins.MISSING`) differs from an explicit
null (`None`); `False` and `0` are values. A request cannot have both `structured` and `tools`.

Messages can hold images and documents:

- `reins.ImageBlock` and `reins.DocumentBlock` hold a `reins.MediaSource`, made by `base64_source`, `artifact_source`
  or `text_source`; `source.bytes()` gives the content.
- `image_from_bytes(media_type, data)` makes an image block.
- `user_blocks(*blocks)` makes a user message of blocks, `tool_result_parts(id, *parts)` a tool result of text and
  images.

A model that you serve declares what it can do in an attribute `features`, a list of `reins.ChatFeature` values. The
runtime refuses a request that needs a feature the role does not have: `validation_failed`, `data.reason`
`unsupported_feature`.

## Artifacts of a call

`call.artifacts` stores and reads artifacts of the run during a call, with the capability `artifacts`:

| Method | For |
|---|---|
| `put(put)`, `put_value(kind, content, media_type=None)`, `read(ref, *, run=, offset=, limit=)`, `read_all(ref)` | coroutine handlers |
| `put_sync`, `put_value_sync`, `read_sync`, `read_all_sync`, with the same arguments | plain functions |

- A read returns 65,536 bytes by default and 1 MiB at most.
- A tool can store and read. A controller can only read: a put is `conflict`, `data.reason` `not_in_flight`.
- Without the capability both fail with `unsupported_capability`, and nothing is sent.
- The runtime's settings `artifacts.*` bound what a call may store ([settings](runtime.md#settings)).

`put` takes a `reins.ArtifactPut`, which `reins.artifact_put(kind, content, media_type=None)` builds and `put_value`
builds by itself: `json` from a JSON text or any value, `text` and `log` from UTF-8, `binary` from bytes. `diff` and
other kinds are `invalid_message`.

`reins.WorkerArtifactParams` and `reins.extensions.lease_artifact_read` and `lease_artifact_put` are the messages
behind this, for a transport of your own.

## Capabilities

Capabilities are the optional parts of the protocol that a controller may use. Each side lists its own when it
connects, and only common ones are in effect. `connect` offers every capability of version 1, except those that a
served controller does not handle; `capabilities=` sets the list exactly. Every connection has the base ones: `model`,
`tool`, `finish`, `fail`.

A controller may declare its own list in an attribute `capabilities`. The base ones apply whether it lists them or not.
A `Script` declares `reins.SCRIPT_CAPABILITIES`: the base ones, `emit`, `input`, `checkpoint`, `workspaces`, `children`
and `run_info`, but not `signal`, `verify`, `budget` or `deadline`.

- With a runtime that supports `provide`, each controller that declares a list is governed by it: the base
  capabilities and those it declared that the runtime also has, even where the connection's own set is smaller.
  `client.controller_capabilities(name)` tells. So one connection can serve a script, whose runs refuse signals with
  `unsupported_capability`, and a controller that takes them.
- Controllers that declare nothing, and all runs on a runtime without `provide`, use the connection's set,
  `client.capabilities`. That set leaves out what any served controller does not handle
  (`reins.aio.served_capabilities`), so a script is safe there too.
- The built-in loops do not take signals either: `coding.repair` has the base capabilities and `verify`,
  `coding.review` the base ones.

*Host capabilities* (`reins.HOST_CAPABILITIES`: `remote_workers`, `worker_policies`, `provide`, `artifacts`) belong to
the connection and never govern a run, so they are not in `client.capabilities`. `connect` offers the last three; with
`capabilities=` it offers them only if you list them. `has_capability` is true for one that was offered and answered,
and over HTTP for all of them; `client.host_capabilities` lists them.

## Changing what a connection serves

What a host serves belongs to its connection. It can change while the connection is open when the runtime supports
`provide`; `client.can_serve` tells (over HTTP, when the client serves as a remote worker).

- `await client.serve(controllers=..., tools=..., ...)` adds handlers and tells the runtime. One of the same kind and
  name is replaced. If telling the runtime fails, the handlers stay but are not announced.
- `connect(..., deferred={"tools": ["note"]})` serves an item without announcing it.
  `client.provide(client.provision_for({"tools": ["note"]}))` announces it later. `provision_for` raises `not_found`
  (`data.kind`, `data.name`) for a name that is not served.
- `await client.provide(reins.Provision(...), reins.Withdrawal(...))` adds, replaces or withdraws items, and returns
  the `reins.ProvidedNames` that are provided afterwards. It is checked before it is sent: `invalid_message` with the
  path, or with `data.path` `/params` when it would change nothing.

`client.provision()` is what the handlers need beyond the first message of the handshake: the controllers that declare
capabilities (an empty list too), the models that declare features, and all context builders and observers, sorted.
The handshake sends it by itself when there is something to send. `reins.ProvidedController` and `reins.ProvidedModel`
are its items.

Over HTTP there is no such request; the remote worker announces itself again, with the same methods. A runtime that
refuses what only `provide` allows gets an announcement without it, which is logged:

- the refusal is `invalid_message` with a `data.path` under `/provides/controllers/N/capabilities`,
  `/provides/models/N/features`, `/provides/context_builders` or `/provides/observers`;
- any other refusal is raised.

## Script loops

`reins.Script(function)` makes a controller from a coroutine function. The README has a
[complete one](../../bindings/python/README.md#write-your-own-loop); this one ports a package, trying each patch on a
copy of the workspace:

```python
async def port_package(ctx: reins.ScriptContext, package: str) -> reins.Outcome:
    baseline = await ctx.tool("capture_go", package=package)
    feedback = None
    for attempt in range(3):
        patch = await ctx.model("editor").propose_patch(package=package, baseline=baseline, feedback=feedback)
        async with ctx.workspace.trial(patch) as trial:
            report = await trial.tool("parity", baseline=baseline)
            await ctx.emit("parity.checked", report.summary)
            if report.passed:
                return ctx.success(diff=trial.diff, evidence=report)
            feedback = report.smallest_mismatch
    return ctx.blocked(reason="parity_failed", evidence=feedback)
```

`capture_go` and `parity` are tools of the host. The run also needs the tools `workspace.fork` and
`workspace.apply_patch`, and a model for the role `editor`. The parameters after `ctx` are filled from the members of
the task's input; the goal of a `Task` is the member `task`.

### What the context offers

| Member | What it does |
|---|---|
| `await ctx.tool(name, args, **kwargs)` | Calls a tool on the run's workspace. |
| `await ctx.tool_in(workspace, name, ...)` | Calls it on another workspace of the run, given as an ID or a trial. |
| `await ctx.model(role, args)`, `await ctx.structured(...)` | [Ask a model](#asking-a-model). |
| `async with ctx.workspace.trial(patch)` | A [trial](#trials) on a copy. |
| `await ctx.input(prompt, schema=None)` | Asks the host and waits for its answer, which must satisfy the JSON Schema, if one is given. |
| `ctx.emit(name, data)` | Publishes an event with the next decision. It may be awaited or not. |
| `await ctx.checkpoint(label)` | Records a point of recovery. |
| `await ctx.spawn(...)`, `await ctx.join(...)` | [Child runs](#child-runs). |
| `await ctx.mcp_call(server, tool, ...)` | A tool of an [MCP server that asks for input](#mcp-tools-that-ask-for-input). |
| `ctx.task`, `ctx.run` | The whole input, and the run's ID. |
| `ctx.run_info`, `ctx.tools`, `ctx.verify_require`, `ctx.features(role)` | [Run information](#run-information). Not recorded: it may differ when the script runs again. |

A script returns one of these:

| Ending | Meaning |
|---|---|
| `ctx.success(output, **fields)` | The run completes, if `verify` is satisfied. |
| `ctx.success_in(workspace, ...)`, `trial.success(...)`, `ctx.success(diff=trial.diff)` | The same, with the change made in that workspace. |
| `ctx.blocked(message, **fields)` | The run fails with `blocked`. |
| `ctx.fail(error)` | The run fails with that error. |

The outcome of a tool reads like an object: `report.passed` is the member `passed` of its value, `report.value` all of
it, and `report.evidence` its evidence. A tool or model call that fails raises `reins.Error` at its `await`; the
script may catch it.

### Asking a model

- `await ctx.model(role, args)` sends a request as it is, a `reins.ChatRequest` or its JSON, and returns the model's
  output as it was sent. `await ctx.model(role)` sends empty arguments.
- `await ctx.model(role).some_name(**fields)` sends one user message with the fields as canonical JSON and offers one
  tool named `some_name`. The answer is the arguments of the model's call of that tool. A model that does not call it
  raises `validation_failed`.
- `await ctx.structured(role, name, fields, schema)` sends one user message with the fields as canonical JSON, asks
  for a value that satisfies the schema, and returns it. It needs the chat feature `structured`; without it the
  runtime answers `validation_failed` (`unsupported_feature`), which the script may catch. An answer without a value,
  or with `null`, raises `model_failed` with `data.reason` `no_structured_output`.

### Trials

`ctx.workspace.trial(patch)` makes a copy of the run's workspace with `workspace.fork` and applies the patch to it
with `workspace.apply_patch`. The run needs both tools. The patch is the text of a unified diff or an object with a
member `patch`; without one, the trial starts as a plain copy.

- **Selecting it.** Finishing in the trial makes its change the result of the run. `trial.diff` is only
  `{"workspace": <id>}` in the output; the diff itself reaches the host in the result's `diffs`.
- **Leaving it.** When the block ends otherwise, the copy is removed with `workspace.discard`, if the run has that
  tool and the script has run information; if not, it is kept. A failed discard is ignored.
- **Discarding it yourself.** `await trial.discard()`; it is not discarded again at the end of the block.

While a script catches up with its record, the end of the block does what the record says, whatever the run
information says now. A suspended script discards nothing.

### Child runs

```python
async def port_all(ctx: reins.ScriptContext) -> reins.Outcome:
    await ctx.spawn([
        reins.ChildSpec("lexer", {"part": "lexer"}, controller="port_one"),
        reins.ChildSpec("parser", {"part": "parser"}, controller="port_one", grants=[]),
    ])
    results = await ctx.join()  # every child, in the order of the spawns
    return ctx.success(parts=[result.output for result in results])
```

- `spawn` creates the children and does not wait. A child is a
  `reins.ChildSpec(key, input, controller=, budget=, grants=)` or a mapping of the same members. It returns
  `reins.SpawnedChild`s with `key` and `run` (`<effect>/<key>`), in order.
- `grants=None` gives a child the grants of its parent, `grants=[]` none.
- `join(runs)` waits for the runs named; `join()` for every child not joined yet. It returns `reins.ChildResult`s
  (`status`, `output`, `diffs`, `evidence`, `error`) in the order of the spawns.
- A child that failed is a result. A refusal raises `reins.Error` with `validation_failed` and a `data.reason` such as
  `duplicate_key`, `not_a_child` or `fan_out`.
- The results of a join count in full towards the size of the journal.

The limits of child runs are [settings of the runtime](runtime.md#child-runs).

### MCP tools that ask for input

`await ctx.mcp_call(server, tool, args)`, or with keyword arguments, calls the tool `mcp.<server>.<tool>`. While the
server asks for something (the call fails with `tool_failed`, `data.reason` `input_required`), the script answers it
and calls the server's companion tool `mcp.<server>` with the answers:

- a question to the user becomes `ctx.input`;
- a request for a model call goes to the role that the settings name.

It returns the tool's outcome. It raises the tool's error, also when the server's requests cannot be read, or the
error of an `input` or a model call. After `max_rounds=` rounds (`reins.DEFAULT_MCP_ROUNDS`, 8; from 1 to
`reins.MAX_MCP_ROUNDS`, 64) a server that still asks raises `blocked`. The requests of one round are answered in the
order of their keys (UTF-16 code units). Every step is an ordinary recorded action. See
[input requests](mcp.md#input-requests).

### The one rule

At every decision the script runs again from its first line, and each `await` that is already recorded returns the
recorded outcome at once. The first one that is not recorded becomes the next action, and the script stops there. So,
with the same input and the same outcomes, a script must ask for the same actions in the same order:

- no clock, random numbers, environment, files or network, except through tools;
- no `await` of anything but its context. A sleep, a task or a future fails the decision (`awaited_outside`).

A script is stopped by closing its coroutine, so its `finally` blocks run at every stop. Actions that they ask for
then are not recorded, and what they raise is dropped, whatever it is. Only `KeyboardInterrupt` and `SystemExit` go
through.

### The journal

The record is the controller's state: `{"journal": [...], "pending": {...}}`, in the format of
[section 6.8 of the protocol](../../protocol/README.md#68-script-controllers-and-the-journal). Each entry is the event
that answered an action, without its null members, with a digest of the action's arguments
(`reins.action_digest(action)`; that section says what each action digests). A run started by a script in Rust, Go,
TypeScript or Python can be continued by the same script in another of these languages.

Its size in bytes, as canonical JSON (`reins.journal_size(state)`), is bounded: 1 MiB by default.
`Script(function, journal_limit=N)` sets it; values outside `reins.MIN_JOURNAL_LIMIT` (1 KiB) and
`reins.MAX_JOURNAL_LIMIT` (8 MiB) are moved to the nearest of the two.

### Errors of a script

A `reins.Error` that the script does not catch ends the run with `blocked`; the error is in `data.cause`. Any other
exception, or a script that returns no outcome, fails the decision with `internal`.

What is wrong with the script itself also fails the decision with `internal`, with a `data.reason`
(`reins.ScriptErrorReason`; `reins.ScriptErrorReason.of(error)` reads it):

| `data.reason` | When |
|---|---|
| `not_deterministic` | An action differs from its entry in the journal, or the script ended before the end of the journal. `data.step` is the index of the entry. |
| `unexpected_event` | The event is not the outcome of the pending action, or is a second start. |
| `bad_journal` | The state is not a journal: a stray member, an entry that is not one, an unreadable error or evidence. |
| `bad_arguments` | The script asked for something that cannot be described; see below. The script cannot catch it. |
| `awaited_outside` | The script awaited something other than its context. |
| `journal_limit` | The new state would exceed the bound (`data.limit`, `data.size`). A finish that `verify` rejected counts too. |

`bad_arguments` covers: a bad name; arguments, fields or an ending that cannot be encoded; a schema that is not an
object or a boolean; a spawn without children or with something that is not a child specification; a join whose runs
are given but empty, repeat a run or are not run IDs; a `max_rounds` that is not an integer.

## Stores and recovery

`store=` and `state_dir=` are settings of the runtime process, not of a run:

- The default store is memory: runs end with the process. `reins.sqlite_store(path)` keeps them in a file.
- `state_dir` holds the copies of workspaces. Without it they are in a temporary directory that the runtime removes
  when it stops, so a run on a copy cannot go on in another process.

To continue a run in a new process, connect with the same store and state directory, serve the same handlers, and call
`resume(run)`. `resolve` and `signal` resume a stored run by themselves. With `recover=True` the runtime resumes all
runs of its store that have not ended when it starts. `events`, `result`, `artifact` and `cancel` work without
resuming.

A call that was interrupted runs again if it was a model call or a call of an `idempotent` tool. For another tool the
runtime finds out whether the call had its effect. It cannot for a tool of your program or of a worker; the controller
then gets the error `unknown_outcome`. A remote worker may still deliver its reply ([leases](#leases)).

One process owns an active run, for the time of a lease (`lease_ms`, 60 seconds by default) that it renews. This
function waits for a run that another process owns:

```python
async def resume_when_free(run: reins.Run) -> None:
    while True:
        try:
            await run.resume()
            return
        except reins.Error as error:
            wait = reins.retry_after(error)  # seconds; None unless another process owns the run
            if wait is None:
                raise
            await asyncio.sleep(wait)
```

`reins.is_run_owned(error)` tells this error from others: a `conflict` with `data.reason` `run_owned`. `retry_after`
reads its `data.retry_after_ms`, in seconds and at most `reins.MAX_RETRY_AFTER` (one hour). It is `None` for any other
error, and when the member is absent, negative, a fraction or not a number. The runtime may take a run over sooner, so
it is the longest sensible wait. More: [storage and recovery](runtime.md#storage-and-recovery).

## Workers

A worker is a process that serves handlers for the runs that name it. It takes the same handlers as `connect`. The
README has a [complete one](../../bindings/python/README.md#run-code-in-a-worker), which ends like this:

```python
if __name__ == "__main__":
    worker.serve(tools=[syntax], name="checks")
```

`serve` takes `controllers`, `tools`, `models`, `policies`, `context_builders`, `observers`, `name`, `version`,
`capabilities`, `grace` and `protect_stdout`, all as keywords, and serves until its input ends. `serve_async(...)`
does the same on a running event loop, on any file descriptors (`read_fd`, `write_fd`), and returns whether every
handler stopped.

A run names the worker in `RunConfig.workers`, or `Agent(workers=...)`, with `reins.Worker(command=[...], env={...})`:

| To use its | Write |
|---|---|
| tool | its name in `tools`, or `tools.worker(name, config, *tools)` |
| controller | `reins.from_worker(controller, worker)`, or `reins.worker_loop(...)` |
| model | `reins.ModelBinding(provider=name)` |
| policy | `reins.worker_policy(worker, name)`, where `worker` is its key in `workers` |

**Environment.** The runtime passes only `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR` (on Windows also `SystemRoot`,
`PATHEXT`, `TEMP`, `TMP` and `USERPROFILE`) and the worker's `env`. A value of `env` is a text, or
`reins.env_from(NAME)` to copy a variable of the runtime, which `allow_env_from` must allow. A worker that imports
`reins` from a checkout needs `PYTHONPATH` in `env`.

**Handshake.** `serve` answers with the protocol version, its name and version, its capabilities (chosen as `connect`
does) and what it serves. A runtime without protocol version 1 gets `unsupported_version`. Requests are then handled
[as in a host](#how-handlers-run). A line that is not a request is described on standard error, and the worker goes
on.

Three things depend on the runtime's side of the handshake, and are left out when it does not offer them:

| Offered | What the worker then serves |
|---|---|
| `policies` | Its policies. Without it a policy query gets `unsupported_capability`. |
| `provide` | Its context builders and observers, and the declared capabilities of its controllers and features of its models. Without it the connection's capabilities govern its controllers. |
| `artifacts` | `call.artifacts` of its tools and controllers. |

An error of a worker's policy, or no answer in time, denies the call.
[`served_worker.py`](../../bindings/python/tests/workers/served_worker.py) in the tests serves one of nearly each
kind.

Each handshake decides anew. For a program that answers none, use
`reins.Worker(handshake=False, provides=reins.WorkerProvides(...))`, which lists what it serves
([workers](runtime.md#workers)).

### Standard output

Standard output carries the protocol. `serve` moves it to a private descriptor and points descriptor 1 at standard
error, so `print` and the output of child processes cannot damage it. `protect_stdout=False` turns this off.

On Windows a child started with `stdout=None` inherits the Win32 output handle, not descriptor 1. For a console
program (`python.exe`) the C runtime keeps both in step. `serve` checks this, and warns on standard error when it is
not so (`pythonw.exe`, an embedded interpreter) or cannot be checked. Give such children `stdout=subprocess.DEVNULL`
or `stdout=sys.stderr`; `serve` does not change the handle itself.

### How a worker stops

When its input ends, the worker cancels what is in flight, waits up to `grace` seconds (5 by default) for its handlers
and returns. Python cannot stop a thread, and a coroutine may swallow its cancellation. If a handler is still running
then, `serve` flushes standard error and ends the process with `os._exit(0)`.

### Remote workers

`worker.serve_http(url, token_file=..., worker="py", tools=[...])` serves the same handlers to a runtime with an
[HTTP endpoint](runtime.md#remote-workers), which does not start the process. A run names it with
`workers={"py": reins.remote_worker()}`.

| Setting | Argument | Default |
|---|---|---|
| Endpoint | `url` | `$REINS_URL` |
| Token | `token`, `token_file` | the file `$REINS_TOKEN_FILE`, or `$REINS_TOKEN` |
| Name | `worker` | `$REINS_WORKER` |

- The principal of the token must be allowed to serve the name (`http.principals.<p>.workers`).
- `serve_http` removes `REINS_TOKEN` from `os.environ` as soon as it has read its settings, used or not, so the
  processes that handlers start do not inherit it. A file is still better: the variable stays visible in the process's
  initial environment (`/proc/<pid>/environ`).
- `ready=` is called with the runtime's answer when the worker is announced. An announcement that fails raises.
- `leases=` bounds the requests handled at a time (16).
- A call survives a restart of the runtime as described under [leases](#leases).
- It serves until SIGTERM or SIGINT, on Windows Ctrl-C or Ctrl-Break, then takes no more requests and stops as above.
  `serve_http_async(..., stop=event)` is the same on a running loop.

### Isolation

A tool declares the level it needs with `isolation=reins.Isolation.PROCESS` or `SANDBOX`. The runtime contains a
worker as a whole, at the highest level that any of its tools declares.

**A worker with one `sandbox` tool has no network for any of its tools.** Put tools that need the network in another
worker. In the sandbox:

- The file system is read-only, except for the run's workspaces and a private temporary directory.
- The home and temporary directories are empty. The script, its interpreter and its packages (a virtual environment,
  for example) must be elsewhere, or in the root of the run's `local` workspace.
- The code before `serve` also runs once outside the sandbox: the runtime learns the level from the worker's answer,
  then starts it again in the sandbox and requires the same answer. That code must not depend on where it runs.

The sandbox exists on Linux only. Elsewhere such a worker starts without it, and a call of a `sandbox` tool fails with
`isolation_unavailable` and never runs.

The runtime did not start a remote worker or your program, so it cannot contain their tools: their levels are claims.
With `isolation_claims="refuse"` the runtime disables a tool of theirs that declares `process` or `sandbox`. A call
fails with `isolation_unavailable` (`data.reason` `not_contained`) before the policy is asked, and the tool never
runs. More: [isolation and limits](runtime.md#isolation-and-limits).

## HTTP

`aio.connect_http(url, token, ...)`, or `reins.Client.connect_http(...)`, is a client of a runtime that serves an
[HTTP endpoint](runtime.md#http-endpoint). It does not start or stop that runtime: `close()` ends its own requests and
handlers, and the runs go on.

| Argument | Meaning |
|---|---|
| `url` | `https://`, or plain `http://` for a loopback address only. No user name, query or fragment. A path is put before every request path. |
| `token` | The bearer token, 32 to 1024 characters. Keep it out of code, configurations and logs. |
| `worker` | The name under which this program serves handlers. Needed to serve anything. |
| `controllers`, `tools`, `models`, `policies`, ... | What it serves, as for `connect`. |
| `leases` | How many requests it handles at a time (16). |
| `request_timeout` | Seconds a request may take beyond the wait it asks for (120). |
| `stream_idle` | Seconds an event stream may be silent before the client reconnects it (45). |
| `reconnect_timeout` | Seconds a stream keeps trying to reconnect (60). |
| `shutdown_timeout` | Seconds that `close()` waits for the handlers (10). |
| `ssl_context` | Replaces the default TLS settings. |
| `capabilities`, `host`, `logger` | As for [`connect`](#starting-the-runtime). |

The token is sent in the `Authorization` header and never appears in an error, a diagnostic or a `repr`; if a server
repeats it, errors show `[token]`. The client opens one connection per request and does not use a proxy.

Every [host operation](#host-operations) works as over a pipe, with the same types and errors:

- `events` with `wait` is a long poll. Cancelling the task of a call closes its request.
- A subscription is an event stream. After a dropped connection or a restart of the runtime it continues after the
  last event (`Last-Event-ID`), so durable events arrive once and in order. The bounds for a slow reader are the same.
- `unsubscribe` closes the stream. It also succeeds for one that ended or was unsubscribed before (the last 4096 are
  remembered); one that the client never had is `not_found`.
- A request that the runtime refused with `too_many_requests` is sent again after its `Retry-After`, at most five
  times, and not when that is longer than the request timeout.
- `reins.Client` shortens a `wait` so that the answer can arrive within the call's `timeout`.

An answer that is not one of the protocol (an unexpected status, one that does not match its error code, a body that
is not JSON, a closed connection, a timeout) raises `reins.TransportError`, a `reins.Error` with the code `internal`.
Whether the operation happened is then unknown. The client stays usable.

### Serving handlers over HTTP

With `worker=` the program is a [remote worker](runtime.md#remote-workers) for its own runs:

```python
async with await aio.connect_http(
    url, token, worker="app", controllers={"mine": lint_and_finish}, tools=[lint]
) as client:
    config = reins.RunConfig(
        controller=reins.hosted("mine"),
        tools=["lint"],
        policy=reins.static_policy(reins.ALLOW),
        grants=[reins.Effect.FS_READ],
    )
    snapshot = await client.start(task, config)
```

- `connect_http` announces the handlers before it returns, and again when the runtime restarts. `client.hello` has the
  runtime's answer, `client.capabilities` the common capabilities. Without `worker=` nothing is announced, and `hello`
  is `None`.
- `start` rewrites a controller (`reins.hosted`) or a policy (`reins.host_policy`) that the client serves to the remote
  worker's, and adds the worker to `workers` as `reins.remote_worker()`. Tools and models are named as over a pipe.
- The runtime refuses a `reins.host_policy` that the client does not serve. An `Agent` serves its `reins.served_policy`
  on the client by itself.
- What needs the runtime's agreement first (policies, the declared capabilities of controllers, features of models,
  context builders, observers) goes in a second announcement. Until then a policy query gets `unsupported_capability`.

### Leases

A remote worker, and a host over HTTP, fetches requests and holds each for a limited time, the lease. This works by
itself; what you may notice:

- A lease is renewed at half its time, and at most every 0.1 s. Its time counts from the start of the answer that
  granted it, so a large request does not delay the first renewal.
- When a renewal is refused (the run was cancelled, the deadline passed), or has no answer when the lease ends (at
  least one second), the handler is cancelled.
- When the connection drops or the runtime restarts, the handler goes on (the worker capability `durable_leases`). The
  renewal, delta or reply is sent again after 50 ms, then after pauses that double up to 1 s, until it is answered or
  the lease has ended. A reply that arrives twice does no harm.
- A runtime that restarts on the same store restores the lease of a call of a tool that is not idempotent, so the work
  is not lost: its reply settles the call.
- While a delta is being sent again, later ones wait in order, at most 64 and at most 1 MiB. Beyond that the oldest
  are dropped, which is logged once per outage. The reply is never dropped.

The messages are in the [protocol, section 11.6](../../protocol/README.md#116-remote-workers).

## Errors

An error of the protocol is a `reins.Error(code, message, *, retryable=None, data=None)`, an exception. `reins.Code`
has a constant for every registered code, `reins.CODES` lists them, and `reins.code_of(exception)` is the code of an
exception or `""`. The meaning of each code and the members of `data` are in the
[protocol, section 4](../../protocol/README.md#42-registry).

| Class | When |
|---|---|
| `reins.Error` | The runtime, or a check before sending, refused something. |
| `reins.ConnectionClosed` | The connection has ended. Every pending and later call raises it, with the cause. |
| `reins.TransportError` | HTTP only: no answer of the protocol; the outcome is unknown. |
| `TimeoutError` | A `timeout` of yours passed. The run goes on. |
| `RuntimeError` | `reins.Client` was used in an event loop or after `close()`. |

All but the last two are `reins.Error`s. What can end a connection or fail one call:

- A malformed line from the runtime ends the connection with `invalid_message`. A process that exits ends it with a
  message that says how it exited and what it wrote last.
- A reply without the member `v` fails its call with `invalid_message` (`data.path` `/v`). A reply with another
  version fails it with `unsupported_version` (`data.received`, `data.supported`).

A run that fails raises nothing: its result has the status `failed` and an `error`. For `conflict` with `run_owned`
see [stores and recovery](#stores-and-recovery).

`close()` is bounded by `shutdown_timeout`. It cancels the handlers, waits for them and for the runtime, and returns
even when a plain function ignores `call.cancelled`; its thread is left running. `async with` and `with` close the
client, and an error of closing never hides an exception that is already on its way.

## Tests

```sh
cd bindings/python && python3 -m pytest -q
```

This runs everything offline, without keys, a terminal or input. It needs `pytest`. Each file under `tests/` says at
its top what it covers.

**The runtime.** The tests use `REINS_RUNTIME` when it is set; the file must exist. Otherwise they run
`cargo build --quiet -p reins-runtime --bin reins-runtime` once and use `target/debug/reins-runtime`. Without cargo
they use that file if it is there. When there is none of these, the tests that need the runtime are skipped and say
so. A build that fails, fails them.

**Other languages.** Some tests run programs in other languages, and are skipped, saying why, without them:

| Tests | Need |
|---|---|
| journals shared with Rust and Go | cargo and go; they build offline, in `target/reins-py-journal-check` and `target/reins-py-journal-go` |
| journals and workers shared with TypeScript | Node.js 22.18 or later |
| the contents of the packages | `build`, and setuptools 77 or later |

The scenarios of the compatibility suite that name workers in Go or TypeScript are not skipped: they fail without go or
Node.js.

**Schemas.** Every line the package sends in the tests is checked against the protocol's schemas. The package has a
copy of them in `src/reins/schema`; a test fails when it differs from `protocol/schema`, and
`python3 tests/sync_schemas.py` copies them again.

**Compatibility suite.** `test_conformance.py` plays the scenarios of [`conformance/`](../../conformance/README.md).
With `REINS_CONFORMANCE_RESULTS` set to a directory it writes `python.json` there, for the
[matrix](../../conformance/MATRIX.md).

## What is not available

- The store cannot be chosen per run: it belongs to the runtime process.
- A verifier of your own cannot be served as such. Use a tool that returns evidence.
- The output of a run cannot hold a diff. Read it from the result's `diffs`.
- A worker does not inherit the runtime's environment. Name each variable in `env`.

[`docs/missing-primitives.md`](../missing-primitives.md) records what the protocol and the runtime lack.
