# TypeScript reference

This page lists the settings, operations, handlers, errors and bounds of the npm package `reins`; start with its
[README](../../bindings/typescript/README.md), which shows the common tasks.

- [The modules](#the-modules)
- [Starting the runtime](#starting-the-runtime): [ending the connection](#ending-the-connection)
- [Models and keys](#models-and-keys)
- [Host operations](#host-operations): [waiting and aborting](#waiting-and-aborting),
  [subscriptions](#subscriptions), [messages and events](#messages-and-events), [numbers and text](#numbers-and-text),
  [artifacts](#artifacts)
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
version 1. The code blocks use the three imports of the README's quick start.

## The modules

The package needs Node.js 22.18 or later, has no dependencies and is ESM only. It ships JavaScript and declarations,
which `npm run build` writes to `dist/` with `tsc`.

| Import | What it holds |
|---|---|
| `reins` | `Client`, `Agent`, `Run`, `ToolSet`, `script`, and every type, constructor and constant of this page. |
| `reins/tools` | Names and sets of the built-in tools; `host()`, `worker()`, `combine()`, `grants()`. |
| `reins/coding` | The built-in loops `repair()` and `review()` with their options, `requireEvidence()`, `repoContext()`. |
| `reins/worker` | `serve` and `serveHTTP`, for a process that serves handlers. |

## Starting the runtime

`Client.connect(options)` starts a `reins-runtime` process and speaks with it over its standard input and output. An
`Agent` does it on first use, with the same options in `runtime`. The program is, in this order:

1. the option `runtime`;
2. the environment variable `REINS_RUNTIME`;
3. `reins-runtime` in `PATH`.

`findRuntime(path)` does this lookup, and throws when there is no such file or it is a directory. A value without a
separator is looked up in `PATH`. On Windows the name with `.exe` is tried first. In a checkout, `cargo build -p
reins-runtime` builds `target/debug/reins-runtime`.

These options become flags of the process ([command line](runtime.md#command-line)); `runtimeArgs` returns the list.
`args` adds more after them.

| Option | Flag |
|---|---|
| `store: "memory"` or `"sqlite:PATH"` (an `Agent` has [its own setting](#agents)) | `--store` |
| `settings: PATH` | `--settings` |
| `stateDir: PATH` | `--state-dir` |
| `recover: true` | `--recover` |
| `leaseMs: N` | `--lease-ms` |
| `runtimeLog: true` | `--log` |
| `allowEndpoint: [URL]` | `--allow-endpoint URL`, once each |
| `allowEndpointKey: { NAME: URL }`, or a list of `[NAME, URL]` pairs | `--allow-endpoint-key NAME=URL`, once each |
| `allowKeyEnv: [NAME]` | `--allow-key-env NAME`, once each |
| `allowEnvFrom: [NAME]` | `--allow-env-from NAME`, once each |
| `isolationClaims: "refuse"` or `"accept"` (the runtime's default) | `--isolation-claims` |

The other options of `connect`:

| Option | Meaning |
|---|---|
| `env`, `cwd` | The environment and the working directory of the process. Default: those of your program. `env` replaces the environment. |
| `stderr` | A function that gets what the process writes on standard error. |
| `shutdownTimeoutMs` | How long `close()` waits for the process, 10,000 by default. |
| `controllers`, `tools`, `models`, `policies`, `contextBuilders`, `observers`, `deferred` | What your program [serves](#controllers-models-and-policies). |
| `capabilities` | The exact [capabilities](#capabilities) to offer. |
| `host` | The `name` and `version` your program gives in the handshake. |
| `log` | A function that gets the package's diagnostics: late replies, invalid messages, failures of handlers. |
| `trace` | A function called with `"send"` or `"recv"` and each protocol line. |
| `signal` | An `AbortSignal` that bounds the start and the handshake. |
| `maxQueuedEvents`, `maxQueuedBytes` | The bounds of a [subscription](#subscriptions). Defaults: `MAX_QUEUED_EVENTS`, `MAX_QUEUED_BYTES`. |

`client.pid` is the ID of the process. When it exits unexpectedly, the error that ends the connection says how
("exited with code 2", "was killed by SIGKILL") and quotes the last 8 KiB it wrote on standard error.

`Client.attach(input, output, options)` speaks with a runtime over any pair of Node.js streams. It takes the same
options except those of the process, and its `shutdownTimeoutMs` is 1,000 by default.

### Ending the connection

- `close()` aborts the handlers of served requests and ends the runtime's input. It waits for the runtime to exit,
  kills it after `shutdownTimeoutMs`, and then waits as long again for the handlers.
- Calls in flight fail at once with a `ClosedError`. `close()` rejects when the runtime did not exit cleanly.
- `kill()` ends the runtime at once, as a crash would. Runs stay in its [store](#stores-and-recovery). For a
  connection made with `attach` it is `close()`.
- `client.done` resolves with the `ClosedError` when the connection has ended, and `client.error` holds it.

A program does not exit while a client is open. `Client`, `Agent` and a script's `Trial` have `Symbol.asyncDispose`, so
`await using` works in runtimes and compilers that support it. Node.js 22 does not: call `close()` in a `finally`.

## Models and keys

A model role of a run is bound with a `ModelBinding`: `{ provider, model, options, fallback }`. `fallback` is a list
of such bindings, tried in order when the previous one fails with `model_failed` or `deadline_exceeded`. These
functions make the common ones:

| Binding | Provider |
|---|---|
| `reins.anthropic("MODEL", options?)` | the built-in Anthropic adapter |
| `reins.openAI("MODEL", baseURL, options?)` | the built-in adapter for OpenAI-compatible servers |
| `reins.servedModel(name, model)` | a model that your program serves; an `Agent` serves it by itself |
| `reins.replay(name)` | a recording named in the runtime's settings (`models.replay`; [recording and replay](models.md#recording-and-replay)) |

A `servedModel` can be a fallback too: an `Agent` serves it as well. Put the value that `servedModel` returned into
`fallback`; a copy of it, such as `{ ...binding }`, has lost the function.

A key is never part of a configuration, an event or a result. The runtime's adapters read it from the runtime's
environment, which is your program's environment unless `env` replaces it. The runtime decides which variable may be
sent where, and `start` fails with `denied` for anything else:

| Binding | Needs |
|---|---|
| Anthropic, without `base_url` | Nothing. `ANTHROPIC_API_KEY` is read, or `ANTHROPIC_AUTH_TOKEN`. |
| `base_url` in the options (`openAI` sets it), no key | `allowEndpoint` with that address |
| `base_url` and `api_key_env` | `allowEndpointKey` with that variable and address |
| `api_key_env` naming another variable for the provider's own address | `allowKeyEnv` with that variable |

The package passes these permissions to the runtime and does nothing else about keys. The full rules are in [model
endpoints and keys](runtime.md#model-endpoints-and-keys).

## Host operations

A `Client` starts and controls runs. This program serves a controller, a tool and a policy ([shown
below](#controllers-models-and-policies)) and follows the run that uses them. `project` is a directory:

```ts
const client = await reins.Client.connect({
  controllers: { mine: lintAndFinish },
  tools: [lint],
  policies: { gate },
});
try {
  const { run } = await client.start({
    task: { goal: "Lint it.", workspace: reins.disposable(project, "fs.read") },
    config: {
      controller: reins.hosted("mine"),
      tools: ["lint"],
      policy: reins.hostPolicy("gate"),
      grants: ["fs.read"],
    },
  });
  const page = await client.events(run, 0, { limit: 100, waitMs: 1000 });
  for await (const event of await client.subscribe(run, page.next)) {
    console.log(event.seq, event.type);
  }
  return await client.wait(run, { timeoutMs: 60_000 });
} finally {
  await client.close();
}
```

A `Task` has a `goal`, which becomes the member `task` of the controller's input next to the members of `input` (then
an object). Without a goal, `input` is the controller's input as it is. `reins.disposable(directory, ...effects)`
gives the run a private copy of a directory, `reins.local(directory, ...effects)` the directory itself; the effects
are what tools may do there. A relative directory is taken from your program's current directory. The runtime may be on
another system, so a path that is absolute on POSIX or on Windows (`/srv/app`, `C:\app`, `\\server\app`) stays as it
is. `C:app` and `\app` are refused.

Every method below returns a promise, and its options also take a `signal` ([waiting and
aborting](#waiting-and-aborting)).

| Method of `Client` | What it does |
|---|---|
| `start({ task, config, run })` | Starts a run and returns a snapshot. `run` is an ID you choose: a second start with it fails with `conflict` (`run_exists`), so a start whose reply was lost can be sent again. |
| `events(run, after, { limit, waitMs })` | An `EventsPage`: `events`, `next` (pass it as `after`), `status`, `done`. `limit` is 100 by default, at most 1,000. `waitMs` waits for a new event. |
| `subscribe(run, after)` | A [`Subscription`](#subscriptions) to the events after a sequence number. |
| `unsubscribe(id)` | Ends a subscription. |
| `resolve(run, request, response)` | Answers an approval or a question: `reins.allow()`, `reins.deny()`, `reins.value(v)`, each with `{ identity }`, the first two also with `{ reason }`. |
| `signal(run, input)` | Sends a message to the controller, which gets it with its next decision. `unsupported_capability` when the [controller does not take signals](#capabilities). |
| `cancel(run, { reason })` | Cancels the run. A run that already ended returns its snapshot. |
| `resume(run)` | Makes a stored run active in this runtime. No effect on an active or ended run. `conflict` (`run_owned`) while another process owns the run ([stores and recovery](#stores-and-recovery)). |
| `result(run, { waitMs })` | The run's status and, once it ended, its result. |
| `wait(run, { timeoutMs })` | Waits until the run is no longer `running`, and returns its result. |
| `artifact`, `readArtifact`, `verifiedDiff` | Read [artifacts](#artifacts) and [diffs](#applying-a-change). |

Answering a request a second time fails: with `already_resolved` for the same answer, with `request_not_pending` for
another one. Both mean that the request is settled.

The client also has `hello` (the runtime's answer to the handshake), `capabilities`, `hasCapability(name)` and
`serves(kind, name)`, which says whether it serves a `"controller"`, `"tool"`, `"model"`, `"policy"`,
`"context_builder"` or `"observer"` of that name.

### Waiting and aborting

`wait` returns as soon as the run is not `running`: when it ended, and also when it waits for an approval or an answer
(`awaiting_approval`, `awaiting_input`). Look at `result.status`; the open requests are in `result.pending`.

Aborting the `signal` of a call gives up the *waiting*. The promise rejects with the signal's reason, and the reply is
dropped when it comes. The run goes on: only `cancel` ends a run. `AbortSignal.timeout(ms)` makes a time limit.

`wait` asks for the result again and again, each time for up to a minute. Within 50 ms of the end of `timeoutMs` it
asks once more without waiting, then sleeps until the end and rejects with a `TimeoutError`.

### Subscriptions

A `Subscription` is an async iterator over events in order. Leaving a `for await` loop closes it. The iteration ends
when the run ends (`ended` is then true) or after `close()`. When the connection ends, the iteration throws the error
that ended it.

It also has `id`, `run`, `cursor` (the last sequence number delivered), `dropped`, `error`, `over`, and
`next({ signal })`, which resolves with one event, or `undefined` at the end.

A slow reader never blocks the connection and holds a bounded amount of memory:

| Events | What happens to a slow reader |
|---|---|
| Ephemeral (`model.delta`, `tool.progress`) | Dropped and counted in `dropped` while 1,024 or more events wait (`MAX_QUEUED_EPHEMERAL`), or when more than `maxQueuedBytes` of ephemeral events would wait. |
| Durable (all others) | Never lost or repeated. At most `maxQueuedEvents` (4,096) or `maxQueuedBytes` (32 MiB) wait, and always at least one. |

At the durable bound the client unsubscribes. When the reader has taken every waiting event, the client subscribes
again after the last durable event it holds, and the runtime sends the rest from its log. `id` changes then, and the
ephemeral events of that interval are lost. A `next()` that is aborted during this leaves the work to the next one.

### Messages and events

Messages are plain objects with the member names of the protocol (`args_hash`, `deadline_ms`), typed as interfaces.
Members that this version does not know are kept.

- `reins.isEvent(event, "tool.completed")` tests the type of an event and narrows it. Each of the event types in
  `reins.EVENT_TYPES` has an interface (`ApprovalRequested`, `ToolProgress`, ...).
- An event of a type that this version does not know is kept as it arrived; `isKnownEvent(event)` tells.
- `isEphemeral(event)` is true for `model.delta` and `tool.progress`. Only subscriptions deliver those; the controller
  does not see them.

The members of each type are in the [protocol's event catalogue](../../protocol/README.md#814-event-catalogue).

### Numbers and text

- An integer within ±(2^53 − 1) is a `number`. A larger one, which the protocol forbids, is read as a `bigint`. Other
  numbers are doubles.
- A value you pass may hold a `reins.JsonNumber`, which is written exactly as given.
- Text is never normalized.
- The parser is strict: one object per line, no member twice, at most 16 MiB. An unpaired surrogate escape fails only
  its message (`invalid_message` with `data.path`), or the connection when it is in the `id`.

### Artifacts

Large values are stored as artifacts of a run and named by a reference.

- `artifact(run, ref, { offset, limit })` returns an `ArtifactChunk`. `limit` is 65,536 bytes by default and at most
  1 MiB; 0 reads only the descriptor. `reins.chunkBytes(chunk)` gives the bytes, decoded as its `encoding` says. A
  text artifact whose bytes are not UTF-8 arrives as `base64`.
- `readArtifact(run, ref)` returns all bytes as `content`, and the descriptor as `artifact`. It checks that each chunk
  spans `offset` to `next` and that the whole has the size and digest of the descriptor; otherwise it fails with
  `internal`, `data.reason` `artifact_mismatch`.

## Applying a change

A completed run that changed a workspace has one verified diff per workspace in `result.diffs`: a text that states the
base and result revision of the directory, and for every path the digest and mode before and after
([format](../../protocol/README.md#56-verified-diffs)). `result.diffs` is empty when nothing changed.

`client.verifiedDiff(run, ref)`, or `run.verifiedDiff(ref)` on an agent's run, reads one with `readArtifact`, checks it
against the size, digest and revisions of its reference, and returns a `reins.VerifiedDiff`. A mismatch is
`validation_failed` with `data.reason` `digest_mismatch` or `bad_format`, and `data.ref`.

| Method | What it does |
|---|---|
| `VerifiedDiff.parse(text)`, or `parseVerifiedDiff(text)` | Checks a diff (bytes or text) on its own: header, paths and body. No file system. |
| `check(directory)` | Checks the directory too: what is at each path, every base, every result (computed in memory), that no path goes through a file or a link, and that no link points out of the directory. Writes nothing. |
| `applyTo(directory)` | Checks the same, then writes. |

`applyTo` writes new content to temporary files, flushed with their mode, and links as temporary links. It renames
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
| `validation_failed` | `reason` `too_large`, `file`, `limit`, `size` | A file is over `reins.MAX_VERIFIED_FILE` (1 GiB). |
| `validation_failed` | `reason` `windows_name`, `file` | Windows only, before the directory is read: Windows cannot hold the path. |
| `validation_failed` | `reason` `links_unsupported`, `file` | Windows only: the diff creates a link. |

Every `validation_failed` also has `data.stage` `input`. `reins.VerifiedDiffReason` has the reasons.

- `.git`, and every name that NTFS or HFS+ reads as `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`), is refused as
  `bad_path` on every platform, in a path and in a link's target. So is a link's target with a NUL byte.
- On Windows a file reads as mode `100644`.
- An I/O error rejects as the Node.js error it is.
- An empty diff applies to anything.

The Go and Python packages refuse the same diffs for the same reasons.

## Agents

An `Agent` puts the parts of a run together, starts the runtime on first use, and serves what the configuration needs.
`noTodos` is the tool of the [README](../../bindings/typescript/README.md#add-your-own-tool):

```ts
const toolSet = tools.combine(tools.editing(), tools.host(noTodos));
const agent = new reins.Agent({
  model,
  context: coding.repoContext({ maxEntries: 200, rules: ["AGENTS.md"] }),
  tools: toolSet,
  loop: coding.repair({ maxRepairs: 2 }),
  verify: coding.requireEvidence("no_todos"),
  policy: reins.staticPolicy("allow"),
  grants: tools.grants(toolSet),
  store: reins.sqliteStore(join(directory, "runs.db")),
  maxSteps: 24,
});
```

| Setting | Meaning |
|---|---|
| `loop` | Required: the controller, see below. |
| `model` | The binding of the loop's model role: `coder`, or `reviewer` for `coding.review`. |
| `models` | Bindings of further roles, by name. |
| `tools` | A `ToolSet` ([tools](#tools)). |
| `context` | How the model's context is assembled: `coding.repoContext(...)`, or `{ builder: name }` for one that is [served](#context-builders-and-observers). |
| `verify` | The evidence without which the run cannot complete: `coding.requireEvidence(...names)`. |
| `policy` | What a tool call needs. Without it every call is denied. |
| `grants` | The effects that tools may have at all. Without it no tool may have any. |
| `maxSteps`, `budget` | Bounds of the run. `budget` has `max_steps`, `max_tokens`, `max_elapsed_ms`, `max_cost_usd`, `max_concurrency`. |
| `deadlines` | Bounds of single requests: `decide_ms` (30,000), `model_ms` (300,000), `tool_ms` (120,000). |
| `workers` | Further workers, by name. |
| `store` | The store of the runtime that the agent starts: `reins.memoryStore()` or `reins.sqliteStore(path)`. |
| `runtime` | How to [start the runtime](#starting-the-runtime). |
| `client` | An existing connection to use instead. The agent does not close it. |

**Loops.** `coding.repair()` and `coding.review()` are built in ([their behaviour](coding.md)).
`reins.builtinLoop(name, options)` names any built-in controller, `reins.hostLoop(name, controller)` serves one from
your program (a script, for example), and `reins.workerLoop(name, workerName, worker)` uses one of a worker.

| Options | For |
|---|---|
| `modelRole`, `system`, `instructions`, `offerTools`, `maxTurns`, `maxToolResultBytes`, `maxHistoryBytes`, `maxTokens`, `modelOptions` | `repair` and `review` |
| `maxRepairs`, `baseline`, `maxDenials`, `checks` (names, or `coding.checkCall(evidence, tool, args)`) | `repair` |
| `maxCorrections`, `allowEffects` | `review` |
| `maxEntries`, `maxMapBytes`, `maxRuleBytes`, `rules` | `repoContext` |

`coding.repair` keeps its checks and the gate in step: a name in `verify` whose check tool is a tool of the run
becomes a check of the loop, and the evidence of every check of the loop joins `verify`.

By default the loop offers the model only the tools for reading, patching and checking
([the list](coding.md#options-of-the-loop)), and not your own. The option `offerTools` replaces that list: name every
tool that the model needs.

**Policies.** `reins.staticPolicy(default, ...rules)` decides by rules: `{ tool, effect, paths, decision,
deadline_ms }`. The first rule that matches an effect of the tool wins, and the strictest decision over all effects
counts. Decisions are `"allow"`, `"deny"` and `"defer"` (ask). `reins.servedPolicy(name, policy)` serves one from your
program, `reins.hostPolicy(name)` names one your connection serves already, and `reins.workerPolicy(worker, name)` one
of a worker. The [protocol](../../protocol/README.md#104-permissions-policy-and-approvals) has the exact rules.

| Method | What it does |
|---|---|
| `start(task, { run, signal })` | Starts a run and returns a `Run`. With an ID you chose, a second start fails with `conflict` (`run_exists`). |
| `run(id)` | A `Run` for a run that exists. |
| `runConfig()` | The configuration the agent sends. |
| `connect()` | The agent's connection, started if needed, and again after it ended. |
| `close()` | Closes the connection the agent opened. |

A `Run` has `id`, `client` and the operations of the client for its run: `events`, `subscribe`, `signal`, `resolve`,
`cancel`, `resume`, `result`, `wait`, `artifact`, `readArtifact`, `verifiedDiff`.

**An agent with your own client.** The store belongs to the runtime process, so `store` together with `client` is
refused, and so is a `runtime.store` that differs from `store`. What the agent needs and the connection does not serve
yet, the agent serves on it ([`client.serve`](#changing-what-a-connection-serves)). It refuses the client when that is
not possible, such as an HTTP client without a [worker name](#serving-handlers-over-http), and when a served controller
would get [capabilities](#capabilities) that it does not list.

A name stands for one thing on a connection. The agent refuses a client that serves another controller, tool, model or
policy under a name it needs, so make each once and use it for all agents of the client, or give each its own name. A
script, tool, model or policy made again from the same function counts as the same one.

Parts that do not fit together throw a `ReinsError` with the code `validation_failed`, before anything is sent: no
loop, an option the loop does not take, a tool the loop uses that the run lacks, two different host tools of one name,
a role bound twice.

## Tools

A `ToolSet` says which tools a run has and where they come from. It does not change once it is made.

| Function | Tools |
|---|---|
| `tools.readOnly()` | Read, list, search and diff the workspace; git status, diff, log and show; list the checks. |
| `tools.editing()` | `readOnly()` and write, apply a patch, run a check. |
| `tools.builtin(...names)` | The built-in tools with these names. |
| `tools.host(...tools)` | Tools that your program serves. |
| `tools.worker(name, worker, ...tools)` | Tools that a worker serves; also adds the worker to the run. |
| `tools.combine(...sets)` | All of them. The same tool may occur twice; two different host tools with one name are an error. |

`tools.READ`, `LIST`, `SEARCH`, `DIFF`, `WRITE`, `APPLY_PATCH`, `FORK`, `DISCARD`, `GIT_STATUS`, `GIT_DIFF`,
`GIT_LOG`, `GIT_SHOW`, `CHECK`, `CHECK_LIST`, `EXEC_RUN`, `CODE_DEFINITION`, `CODE_REFERENCES`, `CODE_SYMBOLS` and
`CODE_DIAGNOSTICS` are the names of the built-in tools; `tools.builtins()` lists them, `tools.isBuiltin(name)` and
`tools.effects(name)` describe one. [Tools](tools.md#tools) has their arguments and results.

Two kinds exist only when the runtime's settings ask for them, so no set above holds them: `exec.run` when the settings
allow commands ([running commands](tools.md#running-commands)), and the `code.*` tools when they name a
[language server](lsp.md). Add them with `tools.builtin(tools.CODE_DEFINITION, tools.CODE_REFERENCES, ...)`; without
the setting the runtime refuses the run.

`tools.grants(toolSet)` lists the effects of its built-in and host tools. It does not know the effects of a worker's
tools: add those yourself.

**Your own tool** is made with `reins.tool(spec, handler)`:

```ts
const lint = reins.tool(
  {
    name: "lint",
    description: "Lint one file.",
    input_schema: { type: "object", properties: { path: { type: "string" } }, required: ["path"] },
    path_args: ["/path"],
    effects: ["fs.read"],
    idempotent: true,
  },
  async (call, progress) => {
    const { path } = call.args as { path: string };
    progress({ file: path });
    const text = await readFile(join(call.workspace!.root!, path), { encoding: "utf8", signal: call.signal });
    const tabs = text.split("\t").length - 1;
    return { value: { tabs }, evidence: [{ name: "lint", passed: tabs === 0 }] };
  },
);
```

| Member of the spec | Meaning |
|---|---|
| `description`, `input_schema`, `output_schema` | What the model sees, and what the runtime checks. The default input is any object. |
| `effects` | What the tool may do: `fs.read`, `fs.write`, `exec`, `net`, `model` (`reins.Effect`). Grants and policy decide on them. Default: none. |
| `idempotent` | Whether the runtime may run an interrupted call again. Default: no. |
| `isolation` | The level the tool requires ([isolation](#isolation)). |
| `path_args` | JSON Pointers to the paths among the arguments. |

With `path_args` the runtime reads the paths of each call: `paths` rules of the policy match the call, an approval
shows the paths and is bound to them, and a path outside the workspace is refused with `validation_failed` before the
tool runs.

The handler gets a `ToolCall` (`args`, `workspace` with its `root`, `deadline`, `signal`,
[`artifacts`](#artifacts-of-a-call), `run`, `id`, `effect`) and `progress`, a function whose argument is sent as a
`tool.progress` event. It returns `{ value, evidence }`; both are optional.

## Controllers, models and policies

```ts
const lintAndFinish: reins.ControllerFunction = (call) => {
  if (call.event.type === "start") return { action: reins.callTool("lint", { path: "app.ts" }) };
  const notes = call.signals.map((signal) => signal.input); // what the host sent since the last decision
  return { action: reins.finish({ lint: call.event.value, notes }) };
};
```

A **controller** is an object with `decide(call)`, or a function. It gets a `DecideCall` (`input`, `state`, `event`,
`signals`, `budget`, `runInfo` and more) and returns a `Decision`: `action`, and optionally the next `state` (an
object) and events to `emit`. The event of the next call is the outcome of that action. A decision should depend on
nothing but the call, since the runtime may ask again after a restart.

These functions make the actions: `callModel`, `callTool`, `callToolIn`, `finish`, `finishIn`, `fail`, `failWith`,
`blocked`, `askInput`, `checkpoint`, `spawn` and `join`. A [script](#script-loops) is the easier way to write a
controller. This form is the one that receives signals.

```ts
const cheerful: reins.ModelFunction = (call, delta) => {
  const question = reins.chatRequest(call).messages.at(-1)?.content;
  delta({ text: "All good." });
  return {
    text: `All good. You said: ${question}`,
    tool_calls: [],
    stop: "end",
    usage: { input_tokens: 0, output_tokens: 0 },
  };
};
```

A **model** is an object with `call(call, delta)`, or a function. `reins.chatRequest(call)` is the chat request ([its
members](../../protocol/README.md#77-models-and-the-canonical-chat-shapes)). It returns a `ChatOutput`. `delta(item)`
sends a `model.delta` event.

To call tools, a model returns the calls instead of a text:

```ts
const patch = { id: "patch_1", name: tools.APPLY_PATCH, args: { patch: PATCH } };
return { text: "", tool_calls: [patch], stop: "tool_calls", usage };
```

The loop runs them and calls the model again. The last message of that call has the results: `content` is a list with a
block for each, and a block has `tool_use_id` (`"patch_1"` here), `content` and `is_error`.

```ts
const gate: reins.PolicyFunction = (query) =>
  query.effects.includes("fs.write") ? reins.policyDefer("writes need approval") : reins.policyAllow();
```

A **policy** is an object with `decide(query)`, or a function. It returns `policyAllow()`, `policyDeny(reason)` or
`policyDefer(reason, deadlineMs)`. An error, or no answer in time, denies.

A run names what your program serves with `reins.hosted(name)` (controller), the tool's name, a `ModelBinding` whose
`provider` is the name, and `reins.hostPolicy(name)`.

## How handlers run

All requests run concurrently. Every handler has an `AbortSignal`: `call.signal`, or `query.signal` for a policy.

**Cancellation.** The signal aborts when the runtime cancels the request, when its deadline passes, and when the
connection ends. A cancelled request gets no reply.

**Deadlines.** `call.deadline` is a `Date.now()` time. When it passes, the signal aborts with a `TimeoutError`, and a
handler that throws because of it is answered `deadline_exceeded`. A handler that ignores its signal replies when it
returns, and the runtime discards that late reply. Tool calls, model calls, policy queries and controller decisions
all have deadlines:

- For a controller the runtime must have negotiated the capability `deadline` (offered by default, unless a
  [script](#capabilities) is served too). The time it was given is in `call.deadlineMs`. Without the capability both are
  absent, and only the runtime's own deadline applies.
- For a policy query, `deadline`, `signal` and `run` are not members of the query on the wire.
- A deadline that is longer than a Node.js timer can wait (2^31 − 1 ms, about 25 days) is waited for in steps. The
  same holds for `timeoutMs` of `wait`.

`progress` and `delta` do nothing once the handler has returned.

**What a handler throws:**

| Thrown | Sent |
|---|---|
| a `ReinsError` with a registered code or one of your own (`x_...`) | that error |
| a `ReinsError` with another code | the fallback code below, with a note |
| an `AbortError` | `cancelled`, or `deadline_exceeded` when the deadline aborted the signal |
| a `TimeoutError` | `deadline_exceeded` |
| anything else | `tool_failed` (tools), `model_failed` (models), `internal` (controllers, policies), with its message; its stack goes to `log` |

A thrown value that cannot be made into text is described by its type (`describeThrown`). The runtime restricts which
codes each kind of handler may report ([protocol, section
4.4](../../protocol/README.md#44-application-defined-codes)).

**What cannot be sent.** A value, evidence or error data that is not JSON (NaN, a function, a cycle), and a decision
or result that does not fit the schema, get exactly one error reply, with the place in `data.path` when it is a
matter of the schema. The connection goes on.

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

`Client.connect({ contextBuilders: { name: builder }, observers: { name: observer } })` serves them; a worker can too.

A **context builder** is an object with `assemble(request)`, or a function. It prepares a model call. It gets a
`ContextRequest` (`role`, `args`, `maxTokens`, `maxBytes`, `options`, a read-only `workspace`, `deadline`, `signal`;
`reins.contextChat(request)` reads `args` as a chat request) and returns a `ContextValue`: the assembled `args`, the
`items` it considered, and the estimated `tokens`. A run names it in `context: { builder: name }`.

- Arguments that are not valid `ContextArgs` are answered `invalid_message`, with the path under `/args`.
- A returned value that is not a valid `ContextValue` is `internal`, with the path under `/value`.

An **observer** is an object with `observe(batch)`, or a function. It gets an `ObserverBatch`: `events` (never empty,
with secrets redacted) and `dropped`. The runtime logs its errors; they never change a run. No run names an observer:
one that a host serves sees the runs that this host serves, and one of a worker sees the runs whose `workers` name
that worker, up to `run.completed`. Its queue is flushed before the worker stops.

Both need the host capability `provide` ([capabilities](#capabilities)). The messages are in the [protocol, section
7.9](../../protocol/README.md#79-context-builders-and-observers-served-on-the-wire).

## Run information

`call.runInfo` of a controller, and `ctx.runInfo` in a script, is a `RunInfo` that describes the run: `tools` (their
specs), `models` (roles with their chat features), `grants`, `verify`, `options`. It is `undefined` when the runtime
did not send it, which needs the capability `run_info`. These functions read it, and accept `undefined`:

- `runInfoTool(info, name)`, `runInfoHasTool(info, name)` and `runInfoToolNames(info)` look up tools.
- `runInfoFeatures(info, role)` lists the chat features of a role (`undefined` for an unknown role);
  `runInfoSupports(info, role, feature)` tests one.
- `runInfoVerifyRequire(info)` lists the required evidence.

It is computed when the run becomes active and never stored. A controller must not let it change actions that it
already asked for.

## Structured output and media

`ChatRequest.structured`, `{ name, schema, description }`, asks a model for one JSON value that satisfies a schema.
The value is `ChatOutput.structured`. An absent value differs from `null`; `null`, `false` and `0` are values.

Messages can hold images and documents:

- An `ImageBlock` or a `DocumentBlock` holds a `MediaSource`, made by `base64Source`, `artifactSource` or
  `textSource`. `mediaBytes(source)` gives the content, except that of an artifact.
- `imageFromBytes(mediaType, data)` makes an image block. `IMAGE_MEDIA_TYPES` and `DOCUMENT_MEDIA_TYPES` list the
  types.
- `userBlocks(...blocks)` makes a user message of blocks, `toolResultParts(id, parts)` a tool result of text and
  images.

A model that you serve declares what it can do in its member `features`, a list of `reins.ChatFeature` values. The
runtime refuses a request that needs a feature the role does not have: `validation_failed`, `data.reason`
`unsupported_feature`.

## Artifacts of a call

`call.artifacts` stores and reads artifacts of the run during a call, with the capability `artifacts`:

| Method | What it does |
|---|---|
| `put(put)`, `putValue(kind, content, mediaType?)` | Stores one and returns its descriptor. |
| `read(ref, { run, offset, limit })` | Reads a chunk: 65,536 bytes by default (`DEFAULT_ARTIFACT_READ`), at most 1 MiB (`MAX_ARTIFACT_READ`). `run` names a child run, or one below it. |
| `readAll(ref, { run })` | Reads a whole one and checks it, as `readArtifact` does. |

- A tool can store and read. A controller can only read: a put is `conflict`, `data.reason` `not_in_flight`.
- Without the capability both fail with `unsupported_capability`, and nothing is sent.
- The runtime's settings `artifacts.*` bound what a call may store and read ([settings](runtime.md#settings)).

`put` takes an `ArtifactPut`, which `reins.artifactPut(kind, content, mediaType?)` builds and `putValue` builds by
itself: `json` from a JSON text or any value, `text` and `log` from UTF-8, `binary` from bytes. `diff` and other kinds
are `invalid_message` with `data.path`. `artifactData(put)` gives the bytes.

`WorkerArtifactParams`, `leaseArtifactRead` and `leaseArtifactPut` are the messages behind this, for a transport of
your own.

## Capabilities

Capabilities are the optional parts of the protocol that a controller may use. Each side lists its own when it
connects, and only common ones are in effect. `connect` offers every capability of version 1, except those that a
served controller does not handle; `capabilities` sets the list exactly. Every connection has the base ones: `model`,
`tool`, `finish`, `fail` (`reins.BASE_CAPABILITIES`).

A controller may declare its own list in a member `capabilities`. The base ones apply whether it lists them or not. A
script declares `reins.SCRIPT_CAPABILITIES`: the base ones, `emit`, `input`, `checkpoint`, `workspaces`, `children` and
`run_info`, but not `signal`, `verify`, `budget` or `deadline`.

- With a runtime that supports `provide`, each controller that declares a list is governed by it: the base
  capabilities and those it declared that the runtime also has, even where the connection's own set is smaller.
  `client.controllerCapabilities(name)` tells. So one connection can serve a script, whose runs refuse signals with
  `unsupported_capability`, and a controller that takes them.
- Controllers that declare nothing, and all runs on a runtime without `provide`, use the connection's set,
  `client.capabilities`. That set leaves out what any served controller does not handle, so a script is safe there
  too.
- The built-in loops do not take signals either: `coding.repair` has the base capabilities and `verify`,
  `coding.review` the base ones.

*Host capabilities* (`reins.HOST_CAPABILITIES`: `remote_workers`, `worker_policies`, `provide`, `artifacts`) belong to
the connection and never govern a run, so they are not in `client.capabilities`. `connect` offers the last three; with
the option `capabilities` it offers them only if you list them. `hasCapability` is true for one that was offered and
answered, and over HTTP for all of them.

## Changing what a connection serves

What a host serves belongs to its connection. It can change while the connection is open when the runtime supports
`provide`; `client.canServe` tells (over HTTP, when the client serves as a remote worker).

- `await client.serve({ controllers, tools, models, policies, contextBuilders, observers })` adds handlers and tells
  the runtime. One of the same kind and name is replaced. If telling the runtime fails, the handlers stay but are not
  announced.
- `Client.connect({ deferred: { tools: ["note"] } })` serves an item without announcing it.
  `client.provide(client.provisionFor({ tools: ["note"] }))` announces it later. `provisionFor` throws `not_found`
  (`data.kind`, `data.name`) for a name that is not served.
- `await client.provide(provision, withdrawal)` adds, replaces or withdraws items, and returns the names that are
  provided afterwards. It is checked before it is sent: `invalid_message` with the path, or with `data.path` `/params`
  when it would change nothing. `provideParams` builds the message.

`client.provision()` is what the handlers need beyond the first message of the handshake: the controllers that declare
capabilities (an empty list too), the models that declare features, and all context builders and observers, sorted.
The handshake sends it by itself when there is something to send.

Over HTTP there is no such request; the remote worker announces itself again, with the same methods. A client that
serves nothing over HTTP gets `unsupported_op`. A runtime that refuses what only `provide` allows gets an announcement
without it, which is logged:

- the refusal is `invalid_message` with a `data.path` under `/provides/controllers/N/capabilities`,
  `/provides/models/N/features`, `/provides/context_builders` or `/provides/observers`;
- any other refusal rejects.

## Script loops

`reins.script(fn)` makes a controller from an async function. The README has a [complete
one](../../bindings/typescript/README.md#write-your-own-loop); this one ports a package, trying each patch on a copy
of the workspace:

```ts
const portPackage = reins.script(async (ctx) => {
  const { package: name } = ctx.task as { package: string };
  const baseline = await ctx.tool("capture_go", { package: name });
  let feedback: unknown = null;
  for (let attempt = 1; attempt <= 3; attempt++) {
    const patch = await ctx.ask("editor", "propose_patch", { package: name, baseline, feedback });
    const trial = await ctx.workspace.trial(patch as { patch: string });
    try {
      const report = (await trial.tool("parity", { baseline })).value as { passed: boolean; mismatch?: string };
      await ctx.emit("parity.checked", report);
      if (report.passed) return trial.success({ attempts: attempt });
      feedback = report.mismatch;
    } finally {
      await trial[Symbol.asyncDispose]();
    }
  }
  return ctx.blocked("parity_failed", { feedback });
});
```

`capture_go` and `parity` are tools of the host. The run also needs the tools `workspace.fork`,
`workspace.apply_patch` and `workspace.discard`, and a model for the role `editor`. `ctx.task` is the input of the
task; the goal of a `Task` is its member `task`.

### What the context offers

| Member | What it does |
|---|---|
| `await ctx.tool(name, args)` | Calls a tool on the run's workspace. |
| `await ctx.toolIn(workspace, name, args)` | Calls it on another workspace of the run, given as an ID or a trial. |
| `await ctx.model(role, args)`, `ctx.ask(...)`, `ctx.structured(...)` | [Ask a model](#asking-a-model). |
| `await ctx.workspace.trial(patch)` | A [trial](#trials) on a copy. |
| `await ctx.input(prompt, schema?)` | Asks the host and waits for its answer, which must satisfy the JSON Schema, if one is given. |
| `ctx.emit(name, data)` | Publishes an event with the next decision. It may be awaited or not. |
| `await ctx.checkpoint(label?)` | Records a point of recovery. |
| `await ctx.spawn(...)`, `await ctx.join(...)` | [Child runs](#child-runs). |
| `await ctx.mcpCall(server, tool, args)` | A tool of an [MCP server that asks for input](#mcp-tools-that-ask-for-input). |
| `ctx.task`, `ctx.rawTask`, `ctx.run` | The whole input, the same with its numbers kept exactly, and the run's ID. |
| `ctx.runInfo`, `ctx.tools`, `ctx.verifyRequire`, `ctx.features(role)` | [Run information](#run-information). Not recorded: it may differ when the script runs again. |

A script returns one of these:

| Ending | Meaning |
|---|---|
| `ctx.success(output)` | The run completes, if `verify` is satisfied. |
| `trial.success(output)`, `ctx.successIn(workspace, output)`, `ctx.success(output, { workspace })` | The same, with the change made in that workspace. |
| `ctx.success({ diff: trial.diff })` | The same as `trial.success`: a trial or its `diff` in the output names the workspace. |
| `ctx.blocked(reason, data?)` | The run fails with `blocked`. `data` that is not an object becomes `data.detail`. |
| `ctx.fail(error)` | The run fails with that error. |

The outcome of a tool has `value` and `evidence`. It can be passed on as it is, and is then written as its value. A
tool or model call that fails rejects with a `ReinsError`; the script may catch it.

### Asking a model

- `await ctx.model(role, args)` sends a request as it is, a `ChatRequest`, and returns the model's output.
- `await ctx.ask(role, name, fields)` sends one user message with the fields as JSON and offers one tool called
  `name`. The answer is the arguments of the model's call of that tool; a text is read as JSON. A model that does not
  call it fails with `validation_failed`.
- `await ctx.structured(role, name, fields, schema)` asks for a value that satisfies the schema, and returns it. It
  needs the chat feature `structured`; without it the runtime answers `validation_failed`, and `ctx.ask` is the
  alternative. An answer without a value, or with `null`, fails with `model_failed`, `data.reason`
  `no_structured_output`.

### Trials

`ctx.workspace.trial(patch)` makes a copy of the run's workspace with `workspace.fork` and applies the patch to it
with `workspace.apply_patch`: the text of a diff, or an object with a member `patch`. Without a patch it only copies.
Every trial starts from the run's workspace.

- **Selecting it.** Finishing in the trial makes its change the result of the run. `trial.diff` is only
  `{"workspace": <id>}` in the output; the diff itself reaches the host in the result's `diffs`.
- **Leaving it.** `trial[Symbol.asyncDispose]()` removes a copy that was not selected with `workspace.discard`, if the
  run has that tool and the script has run information; if not, it is kept until the run's workspaces are released. A
  failed discard is ignored.
- **Discarding it yourself.** `await trial.discard()`; it is not discarded again at the end.

While a script catches up with its record, the end of a trial does what the record says, whatever the run information
says now. A suspended script discards nothing.

### Child runs

```ts
const portAll = reins.script(async (ctx) => {
  await ctx.spawn([
    { key: "lexer", controller: "port_one", input: { part: "lexer" } },
    { key: "parser", controller: "port_one", input: { part: "parser" }, grants: [] },
  ]);
  const results = await ctx.join(); // every child, in the order of the spawns
  return ctx.success({ parts: results.map((result) => result.output ?? null) });
});
```

- `spawn` creates the children and does not wait. A child has a `key`, an `input` (`undefined` is written as `null`),
  and optionally a `controller` (else the parent's), a `budget` and `grants`. It returns the `key` and `run`
  (`<effect>/<key>`) of each, in order.
- Without `grants` a child has the grants of its parent, with `grants: []` none.
- `join(runs)` waits for the runs named; `join()` for every child not joined yet. It returns their results (`status`,
  `output`, `diffs`, `evidence`, `error`) in the order of the spawns.
- A child that failed is a result. A refusal rejects with `validation_failed` and a `data.reason` such as
  `duplicate_key`, `not_a_child` or `fan_out`.
- The results of a join count in full towards the size of the journal.

The limits of child runs are [settings of the runtime](runtime.md#child-runs).

### MCP tools that ask for input

`await ctx.mcpCall(server, tool, args)` calls the tool `mcp.<server>.<tool>`. While the server asks for something, the
script answers it and calls the server's companion tool `mcp.<server>` with the answers:

- a question to the user becomes `ctx.input`;
- a request for a model call goes to the role that the settings name.

It returns the tool's outcome. It rejects with the tool's error, also when the server's requests cannot be read, or
with the error of an `input` or a model call. After `{ maxRounds }` rounds (`DEFAULT_MCP_ROUNDS`, 8; from 1 to
`MAX_MCP_ROUNDS`, 64) a server that still asks is `blocked`. The requests of one round are answered in the order of
their keys (UTF-16 code units). Every step is an ordinary recorded action. See [input
requests](mcp.md#input-requests).

### The one rule

At every decision the script runs again from its first line, and each `await` that is already recorded returns the
recorded outcome at once. The first one that is not recorded becomes the next action, and the script stops there. So,
with the same input and the same outcomes, a script must ask for the same actions in the same order:

- no clock, random numbers, environment, files or network, except through tools;
- no `await` of anything but its context. A timer or a request fails the decision (`awaited_outside`).

An action takes its step when it is first awaited, not when it is created. One that is never awaited does nothing.

A script that stops at an action never continues in that call, so its `finally` blocks do not run then.

### The journal

The record is the controller's state: `{"journal": [...], "pending": {...}}`, in the format of [section 6.8 of the
protocol](../../protocol/README.md#68-script-controllers-and-the-journal). Each entry is the event that answered an
action, without its null members, with a digest of the action's arguments (`reins.actionDigest(action)`). A run
started by a script in Rust, Go, Python or TypeScript can be continued by the same script in another of these
languages.

Its size in bytes, as canonical JSON (`reins.journalSize(state)`), is bounded: 1 MiB by default.
`reins.script(fn, { journalLimit })` sets it; values outside `MIN_JOURNAL_LIMIT` (1 KiB) and `MAX_JOURNAL_LIMIT`
(8 MiB) are moved to the nearest of the two.

### Errors of a script

A `ReinsError` that the script does not catch ends the run with `blocked`; the error is in `data.cause`. Any other
exception, or a script that returns no outcome, fails the decision with `internal`.

What is wrong with the script itself also fails the decision with `internal`, with a `data.reason`
(`reins.ScriptErrorReason`; `reins.scriptErrorReason(error)` reads it):

| `data.reason` | When |
|---|---|
| `not_deterministic` | An action differs from its entry in the journal, or the script ended before the end of the journal. `data.step` is the index of the entry. |
| `unexpected_event` | The event is not the outcome of the pending action, or is a second start. |
| `bad_journal` | The state is not a journal: a stray member, an entry that is not one, an unreadable error or evidence. |
| `bad_arguments` | The script asked for something that cannot be described; see below. The script cannot catch it. |
| `awaited_outside` | The script awaited something other than its context. |
| `journal_limit` | The new state would exceed the bound (`data.limit`, `data.size`). A finish that `verify` rejected counts too. |

`bad_arguments` covers: a bad name; arguments, fields or an ending that cannot be encoded; an output that names several
trials; a schema that is not an object or a boolean; a spawn without children or with something that is not a child
specification; a join whose runs are given but empty, repeat a run or are not run IDs; a `maxRounds` that is not an
integer.

## Stores and recovery

`store` and `stateDir` are settings of the runtime process, not of a run:

- The default store is memory: runs end with the process. `reins.sqliteStore(path)` keeps them in a file; its
  directory must exist.
- `stateDir` holds the copies of workspaces. Without it they are in a temporary directory that the runtime removes
  when it stops, so a run on a copy cannot go on in another process.

To continue a run in a new process, connect with the same store and state directory, serve the same handlers, and call
`resume(run)`. `resolve` and `signal` resume a stored run by themselves. With `recover: true` the runtime resumes all
runs of its store that have not ended when it starts. `events`, `result`, `artifact` and `cancel` work without resuming.

A call that was interrupted runs again if it was a model call or a call of an `idempotent` tool. For another tool the
runtime finds out whether the call had its effect; if it cannot, as with every interrupted call of a tool served by a
host or a worker, the controller gets the error `unknown_outcome`. A remote worker may still deliver its reply
([leases](#leases)).

One process owns an active run, for the time of a lease (`leaseMs`, 60,000 by default) that it renews. This loop waits
for a run that another process owns, with `setTimeout` of `node:timers/promises`:

```ts
for (;;) {
  try {
    await run.resume();
    return;
  } catch (error) {
    const wait = reins.retryAfterMs(error); // undefined unless another process owns the run
    if (wait === undefined) throw error;
    await setTimeout(wait);
  }
}
```

`reins.isRunOwned(error)` tells this error from others: a `conflict` with `data.reason` `run_owned`. `retryAfterMs`
reads its `data.retry_after_ms`, at most `MAX_RETRY_AFTER_MS` (one hour). It is `undefined` for any other error, and
when the member is absent, negative, a fraction or not a number. The runtime may take a run over sooner, so it is the
longest sensible wait. More: [storage and recovery](runtime.md#storage-and-recovery).

## Workers

A worker is a process that serves handlers for the runs that name it. It takes the same handlers as `Client.connect`.
`json` is the tool of the [README](../../bindings/typescript/README.md#run-code-in-a-worker):

```ts
await serve({ name: "checks", tools: [json] });
```

| Option of `serve` | Meaning |
|---|---|
| `controllers`, `tools`, `models`, `policies`, `contextBuilders`, `observers` | What it serves. |
| `name`, `version` | How it names itself in the handshake. |
| `capabilities` | The exact capabilities to answer; else chosen as `connect` does. |
| `log` | A function that gets diagnostics. Default: standard error. |
| `graceMs`, `exit` | [How it stops](#how-a-worker-stops). |
| `protectStdout` | [Standard output](#standard-output). |
| `input`, `output` | Other streams than standard input and output. |

A run names the worker in `workers` of its configuration or of the agent, as `{ command, env }`. `command` is a list,
such as `[process.execPath, "/app/worker.js"]`; no shell is involved.

| To use its | Write |
|---|---|
| tool | its name in `tools`, or `tools.worker(name, worker, ...tools)` |
| controller | `reins.fromWorker(controller, worker)`, or `reins.workerLoop(...)` |
| model | a `ModelBinding` whose `provider` is its name |
| policy | `reins.workerPolicy(worker, name)`, where `worker` is its key in `workers` |

**Environment.** The runtime passes only `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR` (on Windows also
`SystemRoot`, `PATHEXT`, `TEMP`, `TMP` and `USERPROFILE`) and the worker's `env`, so that its own keys do not reach
every worker. A value of `env` is a text, such as one for `NODE_OPTIONS`, or `reins.envFrom(NAME)` to copy a variable
of the runtime, which `allowEnvFrom` must allow. Use the latter for keys: a text is stored with the run. A worker that
imports an installed `reins` needs no variable.

**Handshake.** `serve` answers with the protocol version, its name and version, its capabilities and what it serves.
Requests are then handled [as in a host](#how-handlers-run). A line that is not a request is described on standard
error, and the worker goes on.

Three things depend on the runtime's side of each handshake, and are left out when it does not offer them:

| Offered | What the worker then serves |
|---|---|
| `policies` | Its policies. Without it a policy query gets `unsupported_capability`. |
| `provide` | Its context builders and observers, and the declared capabilities of its controllers and features of its models. Without it the connection's capabilities govern its controllers. |
| `artifacts` | `call.artifacts` of its tools and controllers. |

An error of a worker's policy, or no answer in time, denies the call.

For a program that does not answer the handshake, a worker has `handshake: false` and `provides`
([workers](runtime.md#workers)).

### Standard output

Standard output carries the protocol. While `serve` runs, what the process writes to `process.stdout`, as `console.log`
does, goes to standard error instead; `protectStdout: false` turns this off. Write nothing to standard output before
`serve`.

A child process is different: Node.js cannot move the descriptor, so a child that inherits standard output writes into
the protocol, on every platform. Start children with `stdio: childStdio` of `reins/worker` (`["ignore", 2, 2]`: their
output goes to standard error), or with `["ignore", "pipe", "inherit"]`. Never use `"inherit"` for standard output.

### How a worker stops

When its input ends, the worker aborts what is in flight, waits up to `graceMs` (5,000 by default) for its handlers
and exits with status 0. With `exit: false`, or other streams as `input`, `serve` resolves instead, with whether every
handler returned in time.

### Remote workers

A remote worker serves the same handlers to a runtime with an [HTTP endpoint](runtime.md#remote-workers), which does
not start the process. `lint` is the tool [above](#tools):

```ts
await serveHTTP({ name: "checks", tools: [lint] });
```

A run names it with `workers: { checks: reins.remoteWorker() }`. Where to connect comes from the options, or from the
environment:

| Setting | Option | Default |
|---|---|---|
| Endpoint | `url` | `$REINS_URL` |
| Token | `token`, `tokenFile` | the file `$REINS_TOKEN_FILE`, or `$REINS_TOKEN` |
| Name | `worker` | `$REINS_WORKER` |

- The principal of the token must be allowed to serve the name (`http.principals.<p>.workers`).
- `serveHTTP` removes `REINS_TOKEN` from `process.env` as soon as it has read its settings, used or not, so the
  processes that handlers start do not inherit it. A file is still better: the variable stays visible in the process's
  initial environment (`/proc/<pid>/environ`).
- `ready` is called with the runtime's answer when the worker is announced. An announcement that fails rejects.
- `leases` bounds the requests handled at a time (16). `requestTimeoutMs` and `tls` are as for [HTTP](#http).
- An endpoint that fails is tried again, and the announcement is repeated when the runtime asks for it. A call
  survives a restart of the runtime as described under [leases](#leases).
- It serves until its `signal` aborts. Without one it serves until SIGTERM or SIGINT, on Windows also SIGBREAK
  (Ctrl-Break), then stops as above. `stopSignals` and `installStopHandlers` do this for your own code.

### Isolation

A tool declares the level it needs with `isolation: reins.Isolation.Process` or `Sandbox`. The runtime contains a
worker as a whole, at the highest level that any of its tools declares.

**A worker with one `sandbox` tool has no network for any of its tools.** Put tools that need the network in another
worker. In the sandbox:

- The file system is read-only, except for the run's workspaces and a private temporary directory.
- The home and temporary directories are empty. The script, its `node_modules` and `node` itself, which version
  managers install in the home directory, must be elsewhere, or in the root of the run's `local` workspace.
- The code before `serve` also runs once outside the sandbox: the runtime learns the level from the worker's answer,
  then starts it again in the sandbox and requires the same answer. That code must not depend on where it runs.

The sandbox exists on Linux only. Elsewhere such a worker starts without it, and a call of a `sandbox` tool fails with
`isolation_unavailable` and never runs.

The runtime did not start a remote worker or your program, so it cannot contain their tools: their levels are claims.
With `isolationClaims: "refuse"` the runtime disables a tool of theirs that declares `process` or `sandbox`. A call
fails with `isolation_unavailable` (`data.reason` `not_contained`) before the policy is asked, and the tool never
runs. More: [isolation and limits](runtime.md#isolation-and-limits).

## HTTP

`Client.connectHTTP(url, token, options)` is a client of a runtime that serves an [HTTP
endpoint](runtime.md#http-endpoint). It does not start or stop that runtime: `close()` ends its own requests and
handlers, and the runs go on. `kill()` does the same as `close()`.

| Argument or option | Meaning |
|---|---|
| `url` | `https://`, or plain `http://` for a loopback address only. No user name, query or fragment. A path is put before every request path. |
| `token` | The bearer token: 32 to 1,024 letters, digits and `-._~+/`, with `=` at the end only. Keep it out of code, configurations and logs. |
| `worker` | The name under which this program serves handlers. Needed to serve anything. |
| `controllers`, `tools`, `models`, `policies`, `contextBuilders`, `observers`, `deferred`, `capabilities` | What it serves, as for `connect`. |
| `leases` | How many requests it handles at a time (16). |
| `requestTimeoutMs` | How long an answer may take beyond the wait that the request asks for (120,000). |
| `streamIdleMs` | How long an event stream may be silent before it is opened again (45,000). |
| `reconnectTimeoutMs` | How long an event stream is tried again before the subscription fails with a `TransportError` (60,000). |
| `shutdownTimeoutMs` | How long `close()` waits for the handlers (10,000). |
| `tls` | `ca`, `cert`, `key`, `rejectUnauthorized`, `servername`, as for `node:https`. |
| `host`, `log`, `signal`, `maxQueuedEvents`, `maxQueuedBytes` | As for `connect`; `signal` bounds the announcement. |

The token is sent in the `Authorization` header and never appears in an error or a diagnostic; if a server repeats it,
errors show `[token]`. The client opens one connection per request and does not use a proxy.

Every [host operation](#host-operations) works as over a pipe, with the same types and errors:

- `events` with `waitMs` is a long poll. Aborting a call closes its request.
- A subscription is an event stream. After a dropped connection or a restart of the runtime it continues after the
  last event (`Last-Event-ID`), for up to `reconnectTimeoutMs`, so durable events arrive once and in order. The bounds
  for a slow reader are the same.
- `unsubscribe` closes the stream. It also succeeds for one that ended or was unsubscribed before (the last 4,096 are
  remembered); one that the client never had is `not_found`.
- A request that the runtime refused because it has too many (`internal`, `data.reason` `too_many_requests`) is sent
  again after its `Retry-After`, or after 1 s, at most five times, and not when that is longer than `requestTimeoutMs`.
- `wait` shortens its waits so that the answer can arrive within `timeoutMs`.

An answer that is not one of the protocol rejects with a `reins.TransportError`, a `ReinsError` with the code
`internal`: an unexpected status, a body that is not JSON, a status that does not belong to its error code, a closed
connection, or no answer within the wait plus `requestTimeoutMs`. Whether the operation happened is then unknown. The
client stays usable.

The client uses `node:http` and `node:https`, not `fetch`: the URL parser of `fetch` turns an encoded `..` in a path
back into `..`, so a run with that ID could not be reached.

### Serving handlers over HTTP

With `worker` the program is a [remote worker](runtime.md#remote-workers) for its own runs:

```ts
const client = await reins.Client.connectHTTP(url, token, {
  worker: "app",
  controllers: { mine: lintAndFinish },
  tools: [lint],
});
try {
  const { run } = await client.start({
    task,
    config: {
      controller: reins.hosted("mine"),
      tools: ["lint"],
      policy: reins.staticPolicy("allow"),
      grants: ["fs.read"],
    },
  });
  return await client.wait(run, { timeoutMs: 60_000 });
} finally {
  await client.close();
}
```

- `connectHTTP` announces the handlers before it resolves, and again when the runtime restarts. `client.hello` has the
  runtime's answer. Without `worker` nothing is announced, and `client.hello` throws.
- `start` rewrites a controller (`reins.hosted`) or a policy (`reins.hostPolicy`) that the client serves to the remote
  worker's, and adds the worker to `workers` as `reins.remoteWorker()`. Tools and models are named as over a pipe.
- The runtime refuses a `reins.hostPolicy` that the client does not serve. An `Agent` serves its `reins.servedPolicy`
  on the client by itself.
- What needs the runtime's agreement first (policies, the declared capabilities of controllers, features of models,
  context builders, observers) goes in a second announcement. Until then a policy query gets `unsupported_capability`.

### Leases

A remote worker, and a host over HTTP, fetches requests and holds each for a limited time, the lease. This works by
itself; what you may notice:

- A lease is renewed at half its time, and at most every 0.1 s. Its time counts from the start of the answer that
  granted it, so a large request does not delay the first renewal.
- When a renewal is refused (the run was cancelled, the deadline passed), or has no answer when the lease ends (at
  least one second), the handler's signal aborts.
- When the connection drops or the runtime restarts, the handler goes on (worker capability `durable_leases`). The
  renewal, delta or reply is sent again after 50 ms, then after pauses that double up to 1 s, until it is answered or
  the lease has ended.
- A runtime that restarts on the same store restores the lease of a call of a tool that is not idempotent, so the work
  is not lost: its reply settles the call.
- While a delta is being sent again, later ones wait in order, at most 64 and at most 1 MiB. Beyond that the oldest
  are dropped, which is logged once per outage. The reply is never dropped.

The messages are in the [protocol, section 11.6](../../protocol/README.md#116-remote-workers).

## Errors

An error of the protocol is a `reins.ReinsError(code, message, { retryable, data, cause })`. `reins.Code` has a
constant for every registered code (`Code.NotFound` is `"not_found"`), and `CODES` lists the 28 codes. The meaning of
each and the members of `data` are in the [protocol, section 4](../../protocol/README.md#42-registry).

- `isCode(error, code)` tests one, and `codeOf(error)` is the code, or `undefined` for something else.
- `isApplicationCode(code)` is true for a code of your own (`x_...`).
- `error.isRetryable` says whether sending the same request again may succeed.
- `error.errorCause` is `data.cause` as an error, when there is one.

| Class | When |
|---|---|
| `ReinsError` | The runtime, or a check before sending, refused something. |
| `TransportError`, a `ReinsError` | HTTP only: no answer of the protocol; the outcome is unknown. |
| `ClosedError` | The connection has ended. Every pending and later call rejects with it. |
| `AbortError`, `TimeoutError`, or your own reason | The `signal` of the call aborted, or `timeoutMs` of `wait` passed. The run goes on. |
| `TypeError` | An argument that the package refuses before it sends anything. |

What can end a connection or fail one call:

- A malformed line from the runtime ends the connection. A process that exits ends it with a message that says how it
  exited and what it wrote last.
- A reply without the member `v` fails its call with `invalid_message` (`data.path` `/v`). A reply with another
  version fails it with `unsupported_version` (`data.received`, `data.supported`).

A run that fails rejects nothing: its result has the status `failed` and an `error`. For `conflict` with `run_owned`
see [stores and recovery](#stores-and-recovery).

## Tests

```sh
cd bindings/typescript && npm ci && npx tsc --noEmit && npm test
```

This runs everything offline, without keys, a terminal or input. Each file under `test/` says at its top what it
covers.

**The runtime.** The tests use `REINS_RUNTIME` when it is set; the file must exist. Otherwise they run `cargo build
--quiet -p reins-runtime --bin reins-runtime` and use `target/debug/reins-runtime`. Without cargo they use that file
if it is there. When there is none of these, the tests that need the runtime are skipped and say so. A build that
fails, fails them, unless the file is there from an earlier build.

**Other languages.** Some tests run programs in other languages, and are skipped, saying why, without them:

| Tests | Need |
|---|---|
| journals shared with Rust and Go | cargo and go; they build offline, from `core` and `bindings/go` |
| journals and workers shared with Python, and the MCP server of the tests | `python3`, 3.10 or later, with `pytest` |
| the quick start of the README | cargo: the example's check is `cargo test` |

Two things fail instead: the journals when `python3` has no `pytest`, and the scenarios of the compatibility suite that
name workers in Go or Python, without go or `python3`.

**Schemas.** Every line the package sends in the tests is checked against the protocol's schemas. The package has a
copy of them in `src/internal/schemas.ts`; a test fails when it differs from `protocol/schema`.

**Compatibility suite.** `conformance.test.ts` plays the scenarios of [`conformance/`](../../conformance/README.md).
With `REINS_CONFORMANCE_RESULTS` set to a directory it writes `typescript.json` there, for the
[matrix](../../conformance/MATRIX.md).

## What is not available

- The store cannot be chosen per run: it belongs to the runtime process.
- A verifier of your own cannot be served as such. Use a tool that returns evidence.
- The output of a run cannot hold a diff. Read it from the result's `diffs`.
- A worker does not inherit the runtime's environment. Name each variable in `env`.

[`docs/missing-primitives.md`](../missing-primitives.md) records what the protocol and the runtime lack.
