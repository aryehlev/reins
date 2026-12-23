# reins-core reference

This page covers every operation, extension point, setting and limit of the crate `reins-core`, and what happens to a
run when something fails. Start with its [README](../../core/README.md) for what the crate is and a first example.

- [What the crate contains](#what-the-crate-contains)
- [The agent](#the-agent)
- [The engine](#the-engine): [building one](#building-one), [a run configuration](#a-run-configuration)
- [Host operations](#host-operations): [starting](#starting-a-run), [reading](#reading-a-run), [answering and
  steering](#answering-and-steering-a-run), [recovering](#recovering-runs), [shutting down](#shutting-down),
  [errors](#errors)
- [Controllers](#controllers)
- [The script controller](#the-script-controller): [how a script continues](#how-a-script-continues), [the size of the
  journal](#the-size-of-the-journal), [what a script cannot do](#what-a-script-cannot-do),
  [errors](#errors-of-a-script)
- [Models](#models): [fallbacks](#fallbacks), [structured answers](#structured-answers), [images and
  documents](#images-and-documents)
- [Context builders](#context-builders)
- [Tools](#tools): [the order of checks](#the-order-of-checks), [patches](#patches), [errors of
  tools](#errors-of-tools), [reconciliation](#reconciliation), [isolation](#isolation)
- [Policies and approvals](#policies-and-approvals)
- [Observers](#observers)
- [Extensions chosen per run](#extensions-chosen-per-run)
- [Durability](#durability): [what is stored](#what-is-stored), [recovery](#recovery), [leases](#leases), [an
  unavailable store](#an-unavailable-store), [cancelled calls](#cancelled-calls), [clocks](#clocks), [panics](#panics)
- [Stores](#stores)
- [Workspaces](#workspaces): [revisions](#revisions), [opening from another run](#opening-from-another-run),
  [listings](#listings), [forks and discards](#forks-and-discards)
- [Retention and marks](#retention-and-marks)
- [Artifacts of a call](#artifacts-of-a-call)
- [Run information](#run-information)
- [Child runs](#child-runs): [identifiers](#identifiers), [checks](#checks-before-a-spawn), [budgets](#budgets), [what
  a child gets](#what-a-child-gets), [joins](#joins), [who drives a child](#who-drives-a-child), [when a parent
  ends](#when-a-parent-ends), [what every engine needs](#what-every-engine-needs)
- [Settings and limits](#settings-and-limits): [nesting](#nesting), [results](#results)
- [Known limits](#known-limits)
- [Tests](#tests)

## What the crate contains

The crate is the runtime side of the [protocol](../../protocol/README.md) for runs inside your own process. It does no
input or output of its own. Stores, workspaces and adapters are traits, and what it ships for them is in memory or
scripted. That is enough to run, stop, continue and test a loop without a network. The traits are `Send + Sync` and
used as `Arc<dyn …>`; the async ones use `async-trait`.

| Module | What it is |
|---|---|
| `agent` | `Agent`, `AgentConfig`, `Task`, `Run`: the short way to use the engine. |
| `engine` | `Engine`, `EngineBuilder`, `Subscription` and the settings types. |
| `controller`, `script`, `reference` | The loop: the trait, scripts, and the two reference loops. |
| `model`, `tool`, `policy`, `context`, `observer`, `workspace`, `store` | The other extension traits and their in-memory versions. |
| `extensions` | `Extensions`: choosing extensions per run. |
| `artifacts`, `call`, `ids`, `time`, `hash`, `diff`, `error` | Small parts that extensions use. |
| `record`, `reducer` | The stored form of a run and the function that changes it. |
| `wire`, `testing` | Checking messages against the schemas; test suites for stores and workspaces. |

The facade crate offers it as `reins::core` (feature `core`, on by default). Parameters, results and events are the
types of `reins-protocol`.

## The agent

`Agent::new(AgentConfig)` builds an `Engine` and a run configuration. The agent adds no behaviour: everything goes
through the engine, which `agent.engine()` returns.

| Member of `AgentConfig` | Meaning | Default |
|---|---|---|
| `controller` | The loop. | `Repair` |
| `controller_factory` | Builds the loop for each run, in place of `controller`. See [controllers](#controllers). | none |
| `controller_options` | The options of the loop (`config.controller.options`). | none |
| `models` | One provider for each model role. A role is the name by which the loop asks for a model. | none |
| `providers`, `bindings` | Shared providers, and roles bound to them with a model name, options and `fallback`. | none |
| `context`, `context_settings` | The context builder; its `max_tokens`, `max_bytes` and `options`. | none |
| `tools` | The tools the loop may call. | none |
| `verify` | Names of evidence that must hold before a run can complete. | none |
| `policy` | `AgentPolicy::Rules` (rules) or `AgentPolicy::Host` (your `Policy`). | deny everything |
| `grants` | The kinds of effect that tools may have at all. | none |
| `max_steps`, `budget` | Limits of a run. `max_steps` wins over `budget.max_steps`. | no limit |
| `deadlines` | Deadlines of decisions, model calls and tool calls. | see [settings](#settings-and-limits) |
| `store`, `workspaces`, `observers`, `clock`, `ids`, `isolation` | As on the [engine](#building-one). | as there |

`AgentConfig` leaves out the rarer settings, such as `lease_ms`, `children` and `result_limits`. Build the engine
yourself to set those.

| Method | What it does |
|---|---|
| `start(Task)` | Starts a run and returns a `Run`. |
| `start_with(Task, StartOptions)` | The same with your own run ID (`with_run`), controller options or more required evidence. |
| `start_config(Task, RunConfig, run)` | The same with a run configuration of your own. |
| `run(id)` | A `Run` for a run that exists, for example from before a restart. |
| `run_config()` | The configuration the agent starts runs with. |
| `shutdown()` | [Shuts the engine down](#shutting-down), also while `Run` handles are held. |

- `Task { goal, input, workspace }`: `input` is an object or null. The controller gets it with the member `task` set
  to `goal`.
- `StartOptions::with_controller_options` replaces the agent's options. `with_require` adds evidence names after the
  agent's, without duplicates. A name that is not valid is `validation_failed` at `/verify/require`.
- `start_config` refuses a configuration whose controller is not the agent's own,
  `{"kind": "builtin", "name": "agent"}`, with `validation_failed` at `/config/controller`.

A `Run` has `id`, `events`, `subscribe`, `pending`, `resolve`, `signal`, `cancel` and `result`. `result()` waits as
long as the run is `running`. The others are the [host operations](#host-operations) for that run.

## The engine

### Building one

`Engine::builder()` takes the parts, and `build()` checks them.

| Method | What it sets | Default |
|---|---|---|
| `controller(name, controller)` | One controller for all runs. It never sees the options. | |
| `controller_factory(name, factory)` | Builds a controller for each run from its options. | |
| `run_controller_factory(name, factory)` | The same from the options, the run, and its tools and models. | |
| `tool(tool)` | A tool, under the name in its declaration. | |
| `model_provider(name, provider)` | A model provider. | |
| `policy(name, policy)` | A policy in code, for `{"kind": "host", "name": …}`. | |
| `context_builder(name, builder)` | A context builder. The one named `default` is used when none is named. | `WorkspaceFiles` |
| `observer(observer)` | An observer of every run. May be called more than once. | none |
| `extensions(resolver)` | [Chooses extensions per run](#extensions-chosen-per-run). | `StaticOnly` |
| `store(store)` | Where runs are kept. | a new `MemoryStore` |
| `workspaces(provider)` | What opens the files of a run. | a new `MemoryWorkspaces` |
| `clock(clock)`, `ids(source)` | Time and identifiers. | `SystemClock`, `RandomIds` |
| `isolation(levels)` | The [isolation levels](#isolation) this machine can give to tools. | `none` |
| `inherited_marks(hook)` | The [marks](#retention-and-marks) a child run copies from its parent. | none |
| `tap(tap)` | Sees the wire form of every message, for tests (`wire::SchemaCheck`). | none |
| `lease_ms`, `watch_ms`, `children` and the limits | See [settings and limits](#settings-and-limits). | |

`build()` fails with `validation_failed` (stage `config`) when:

- two tools have one name, or a schema of a tool does not compile;
- a name is registered with `run_controller_factory` and a second time in any way.

Of two plain registrations of one controller name, the later one counts.

### A run configuration

An engine takes the run configuration as data, in the form of [protocol, section
9](../../protocol/README.md#9-run-configuration). A run can thus be continued by a process that was started
differently. This one uses the reference loop `Repair`, registered as `repair`:

```json
{
  "version": 1,
  "controller": {"kind": "builtin", "name": "repair"},
  "models": {"coder": {"provider": "scripted"}},
  "tools": ["check_patch"],
  "policy": {"rules": [{"tool": "check_patch", "decision": "allow"}], "default": "deny"},
  "verify": {"require": ["tests"]},
  "grants": ["fs.read"],
  "budget": {"max_steps": 24}
}
```

A tool that `tools` does not list does not exist for the run. Without `policy` everything is denied, and without
`grants` no tool with an effect runs. The task needs a workspace with the grant `fs.read` as well.
`core/tests/week1.rs` is a complete program that uses the engine alone.

## Host operations

`Engine` has one async method for each [operation of the
protocol](../../protocol/README.md#8-contract-1-host-and-runtime), and a few of its own.

| Method | What it does |
|---|---|
| `start(params)`, `start_marked(params, marks)` | Creates a run and returns. `start_marked` stores [marks](#retention-and-marks) with it. |
| `events(run, after, limit, wait_ms)` | A page of stored events after a sequence number. |
| `subscribe(run, after)` | All stored events after a sequence number, then the run live. |
| `result(run, wait_ms)` | The final or partial result. |
| `artifact(run, ref, offset, limit)` | A part of a stored artifact, such as a diff. |
| `pending(run)` | The requests that wait for an answer. |
| `resolve(run, request, response)` | Answers an approval or an input request. |
| `signal(run, input)` | Gives a running loop new information. |
| `cancel(run, reason)` | Ends a run. |
| `resume(run)`, `recover_all()`, `recover_each()` | Continue stored runs here. |
| `shutdown()` | Stops this engine and gives its runs up. |

### Starting a run

- `start` checks the configuration, opens the workspace, stores the run and returns. When its future is dropped,
  nothing stays open and there is no run. If the creation had begun, the run exists and goes on.
- Without an ID in `params.run` the engine draws one. It draws again when a run of that name exists, up to eight
  times.
- An ID that another `start` is working on: the call waits for it. It then answers `conflict` with `data.reason`
  `run_exists`, or starts the run when the first one failed.
- Between processes that needs a provider with `WorkspaceProvider::claim`. The ID is claimed right before the
  workspace is opened, after the run's extensions. Then the store is asked again, so a late `start` never touches the
  files of a run.
- A claim that stays held elsewhere for longer than the provider waits is a retryable `internal`.
- A start that fails after it opened the workspace releases it (`release_run`), unless the run may have been stored.
- A workspace that cannot be opened for a passing reason is a retryable error, not `validation_failed`.

### Reading a run

- `events` returns up to `limit` events: 100 by default, 1 to 1,000, else `invalid_message` at `/params/limit`.
  `wait_ms` waits up to that long for a first event. A run that has ended is answered at once.
- A page holds fewer events when more would not fit in `result_bytes`, but at least one. Read on from `next` until
  `done`.
- `subscribe` returns a `Subscription`. Its `next()` gives `Notification::Event`s, then `Notification::End`, then
  `None`.
- A subscription also gets the short-lived events `model.delta` and `tool.progress`. A slow reader gets several of one
  call as one, with their number in `coalesced`: pieces of text are joined, and of others the last one stays. They are
  dropped once a later stored event was read.
- `result` waits until the run is no longer `running`. It holds the output, references to diffs, the evidence for the
  final files, usage and pending requests.
- `artifact` reads 65,536 bytes unless `limit` says otherwise, at most 1,048,576. Text comes as text, cut between
  characters; anything else as base64. An offset past the end is `invalid_message` at `/params/offset`.
- A value over 64 KiB is not inside an event. The event names an artifact that holds it.

`wait_ms` is real time, at most 60,000. Waiting readers ask the store only for a run's `head`, at first every 20 ms
and later every 250 ms. A run that nobody watches leaves nothing behind in the engine.

### Answering and steering a run

- `resolve` answers as [protocol, section 8.7](../../protocol/README.md#87-resolve) says. The same answer again is
  `already_resolved`. An answer to a request that has expired, was invalidated or got another answer is
  `request_not_pending`, with `data.state`.
- An approval is checked against what it was given for: when a file it covers has changed, nothing runs.
- `signal` needs a controller that declares the capability `signal`; script controllers do not.
- `resolve` and `signal` continue a stored run in this engine when nobody drives it.
- `cancel` works on a stored run without continuing it.

### Recovering runs

- `resume(run)` makes one stored run active here and continues it.
- `recover_all()` does so for every run that has not ended and that no live engine owns, eight at a time. It returns
  the runs that are active now.
- `recover_each()` does the same and tells for every run: `Ok(true)` when it is active, `Ok(false)` when it ended
  meanwhile or is a [child that waits its turn](#who-drives-a-child), or the error.
- A run that cannot be recovered now stays in the store as it is and holds up no other. Try again later.
- When the future of one of these calls is dropped, the runs that were still being opened are left as they were,
  without a lease.

[Recovery](#recovery) says what happens to the call a run was in.

### Shutting down

`shutdown()` ends the engine as a clean exit of the process would. Its runs can be taken over at once, instead of when
their leases run out. It works on an engine that is shared behind an `Arc`.

- It does not wait for workers or workspaces that are still opening. A `start` that waits for them fails, and there is
  no run.
- It waits up to two seconds for tool calls in flight, because another engine will ask those tools what they did. When
  a call goes on after that, the lease of its run is left to run out.
- It waits as long for a `cancel` that has begun, also when that opens the workspace of a stored run. One that takes
  longer fails.
- A lease that the store does not take back within a second is left to run out.
- Afterwards the engine starts and changes nothing: `internal`, "the engine has shut down". Reads still work. A second
  call does nothing more.

An engine that is dropped without `shutdown` stops at once, and its leases run out.

### Errors

A failure is a `reins_core::Error`. It holds an error object of the protocol: a code, a message for people, and
`data`. Decide by `code()` and `data_member(name)`, never by the message. With `object().retryable` set, trying again
may help. The codes are in [protocol, section 4.2](../../protocol/README.md#42-registry).

`conflict` with `data.reason` `run_owned` means that another engine drives the run or changed it first. `signal` and
`resolve` try three more times before they report it.

## Controllers

A controller is the loop. `Controller::decide(DecideCall)` returns a `Decision`: the new state, one action, and custom
events if the run has the capability `emit`. An error ends the run with `controller_failed`, and the error is its
`data.cause`.

| Part of `DecideCall` | Meaning |
|---|---|
| `input` | The task. The same in every call. |
| `state` | What the last decision kept, `{}` at first. |
| `event` | `start`, or the outcome of the last action. |
| `id`, `run`, `revision` | `<run>/<revision>`, the run, and the number of decisions so far. |
| `signals`, `budget` | New signals and what is left of the limits, with those capabilities. |
| `run_info` | The run's tools, models and options, with the capability `run_info`. See [below](#run-information). |
| `artifacts` | Read access to the run's artifacts during the call. |

- **No effects.** A controller only decides. What it needs later goes into `state`.
- **No shortcut.** A decision is checked like the reply of a worker in another language: against the run's
  capabilities and the schema. The actions are in [protocol, section 6.4](../../protocol/README.md#64-actions).
- **Capabilities.** `capabilities()` lists what the controller uses. The base set is `model`, `tool`, `finish` and
  `fail`. The optional ones are in [protocol, section
  3.3](../../protocol/README.md#33-protocol-capabilities-of-version-1).
- **Verification.** A `finish` that lacks required evidence comes back as an event when the controller has the
  capability `verify`. Otherwise the run fails with `verification_failed`.
- **Time.** The engine calls `decide_within(call, deadline_ms, cancel)`, which by default calls `decide`. With the
  capability `deadline`, `deadline_ms` is how long the engine waits. `DecideCall::to_request_within` puts it into the
  wire request.

To build a controller for each run:

- A `ControllerFactory` gets the options. A `RunControllerFactory` gets a `ControllerSetup`: the options, the run, the
  resolved `tools` in the order of `config.tools`, the features of each model role, and `verify_require()`.
- The engine calls it when the run starts, again whenever the run becomes active in an engine, and when a `spawn`
  names its controller for a child. A `RunControllerFactory` is called after the tools, models, policy, context
  builder and observers were resolved.
- When a factory refuses, `start` fails with `validation_failed` (stage `config`) and the factory's error as
  `data.cause`. Its JSON pointer becomes relative to the parameters of `start`: `/max_repairs` is
  `/config/controller/options/max_repairs` in `data.path`.

Ready-made controllers:

| Name | What it does |
|---|---|
| `script::controller` | Runs straight-line code. See the next section. |
| `FnController` | Calls a closure. |
| `ScriptedController` | Gives prepared decisions, for tests. |
| `reference::OnePass` | Asks the role `coder` once with `{"task"}` and finishes with the answer. |
| `reference::Repair` | Asks `coder` for a `patch`, calls `check_patch` with it, and asks again with the `failure`. |

`Repair` tries again until `passed` is true or `max_attempts` of the task is reached; without `max_attempts` it tries
once. Both reference loops send `{"task": …}` and not a chat request, so the providers of `reins-models` refuse them.

## The script controller

`script::controller` turns an async function into a controller. The function calls methods of its `ScriptContext`, and
each of them is an action of the engine.

| Method | Action or answer |
|---|---|
| `model(role, args)` | Calls a model. |
| `structured(role, name, fields, schema)` | Calls a model and returns one JSON value that matches the schema. |
| `tool(name, args)`, `tool_in(workspace, name, args)` | Calls a tool, on the default or on a named workspace. |
| `input(prompt)`, `input_with_schema(…)` | Asks the host for a value. |
| `checkpoint(label)` | Stores a named point of progress. |
| `spawn(children)`, `join(runs)` | Create [child runs](#child-runs) and wait for them; `None` joins all. |
| `mcp_call(…)`, `mcp_call_with_rounds(…)` | Calls a tool of an MCP server and answers its questions. |
| `emit(name, data)` | Publishes a custom event with the next action. |
| `task()`, `run()`, `run_info()`, `tools()`, `verify_require()`, `features(role)` | Read what is known about the run. |
| `success(output)`, `success_in(workspace, output)` | End the run as completed. |
| `blocked(reason, data)`, `fail(error)` | End the run as failed. |

- An action that fails returns an error, which the script may handle. An error that leaves the script, as with `?`,
  fails the run with `blocked` and the error as `data.cause`.
- `blocked`: `data` that is an object becomes the error's `data`. Any other value becomes `data.detail`.
- `structured` sends `fields` as the user message of a chat request. An answer without a value, or with `null`, is
  `model_failed` with `data.reason` `no_structured_output`. Wrap a value that may be null in an object.
- `mcp_call` answers up to 8 rounds of questions: a form with an `input` action, a sampling request with a `model`
  action. `mcp_call_with_rounds` sets 1 to 64. See the [MCP reference](mcp.md#input-requests).

### How a script continues

The state of a script is a journal: one entry for each finished action, with a digest of what was asked and the
outcome. For every decision the engine runs the function again from the start. Calls that have an entry return the
recorded outcome. The first call without one becomes the next action, and the function is stopped there.

So a script must follow one rule. With the same task and the same outcomes it asks for the same actions, in the same
order, with the same arguments.

- It must not read the clock, random numbers, files, the network or the environment. Tools do that.
- It must await nothing but calls of its context.
- A script that breaks the rule fails the run with `controller_failed`. It never goes on from a wrong place.
- Running it again costs time in memory that grows with the square of the number of steps. No effect happens twice.
- `run_info` and the task are not in the journal. A script sees those of the current call.

The journal has the same form in every language. It is described in [protocol, section
6.8](../../protocol/README.md#68-script-controllers-and-the-journal).

### The size of the journal

The journal is at most 1 MiB, measured as canonical JSON. `with_journal_limit(bytes)` sets 1 KiB to 8 MiB. Answers of
models, values of tools and results of joins count in full. To stay below it, join fewer children at a time, or
implement `Controller` and keep only what you need.

### What a script cannot do

Scripts have the capabilities `emit`, `input`, `checkpoint`, `workspaces`, `children` and `run_info`. They do not
have:

- `signal`: `Engine::signal` is refused for such a run;
- `verify`: a `finish` without its evidence fails the run, instead of coming back;
- `deadline`: a script decides at once.

### Errors of a script

The `data.cause` of the `controller_failed` has the code `internal` and one of these values in `data.reason`:

| Reason | Meaning |
|---|---|
| `not_deterministic` | The script asked for something else than entry `data.step` of the journal. |
| `awaited_outside` | It awaited something that is not its context. |
| `bad_arguments` | Arguments are not an object or null, a name or schema is not valid, or a `spawn` or `join` is malformed. |
| `journal_limit` | The journal would be larger than `data.limit`; `data.size` is what it would be. |
| `unexpected_event` | The event does not answer the action the script waits for. |
| `bad_journal` | The stored state is not that of a script. |

For tests: `decide_now` runs one decision without an engine, and `decide_with_run_info` does so with another
`run_info`. `action_digest` and `journal_size` compute what the journal records and how large it is.

## Models

`ModelProvider::call(ModelCall, DeltaSink, CancelToken)` returns a `ModelOutput { value, usage }`. The controller gets
only the complete output. What the provider sends to the `DeltaSink` becomes `model.delta` events for the host.

`ScriptedProvider` answers from a script: `respond` and `respond_value` add an answer for a role, `always` gives the
same one every time. `with_features` sets what its `chat_features()` returns. Real providers are in
[`reins-models`](../../adapters/models/README.md).

`chat_features()` lists what a provider accepts in a [chat
request](../../protocol/README.md#77-models-and-the-canonical-chat-shapes): `structured`, `image`, `document`. The
default is nothing. A request that needs another feature is refused before the call: `validation_failed`,
`data.reason` `unsupported_feature`, `data.feature`.

The engine checks a chat request in this order: features, `structured` together with tools, the schema of
`structured`, images and documents. A request that fails a check commits `model.failed` without `model.started`.

### Fallbacks

The binding of a role may name `fallback` targets. After `model_failed` or `deadline_exceeded` the engine tries the
next one, as a new call under the same effect ID. A failure before the call, such as a missing feature or a context
builder that fails, never tries a fallback.

### Structured answers

A chat request may carry `structured: {name, schema}`, which asks for one JSON value.

| When | What happens |
|---|---|
| The request also has `tools` | `validation_failed`, stage `input`, path `/structured`. No call. |
| The schema does not compile | `validation_failed`, stage `input`, path `/structured/schema`. No call. Nothing remote is fetched. |
| The answer has no `structured` | `model_failed`, `data.reason` `no_structured_output`. The next fallback is tried. |
| The value does not match the schema | `validation_failed`, stage `output`, path below `/structured`. No fallback. |

The engine keeps the last 64 compiled schemas.

### Images and documents

Before the call the engine turns the source of each image and document into base64 with its media type. The run record
keeps the reference, never the bytes.

- An `artifact` source is read from the run, or from a run below it when `run` names one. A `base64` source must
  decode.
- An image is `image/png`, `image/jpeg`, `image/gif` or `image/webp`. A document is `application/pdf` or `text/plain`,
  and only a document takes a `text` source. The media type of an artifact is checked once it is read.

Everything else is refused as `validation_failed`, stage `input`, at this path:

| Problem | Path |
|---|---|
| The block is in an `assistant` message | the block |
| The source cannot be read (the read error is `data.cause`), or its block does not accept it | `…/source` |
| The base64 does not decode | `…/source/data` |
| Over [`media.item_bytes` or `media.call_bytes`](#settings-and-limits) (`data.reason` `too_large`) | the block |

## Context builders

A `ContextBuilder` adds to what a model is sent. It is asked before every attempt of a model call, but only for runs
whose configuration has `context`. Without a `builder` in it, the one registered as `default` is used. A name the
engine does not know is refused at `start`.

- `ContextRequest` has the run, the effect, the role, the arguments, every open workspace, `max_tokens`, `max_bytes`,
  `options` and `deadline_ms`.
- `deadline_ms` is what remains of the model call's deadline: the role's `model_ms`, or less when `max_elapsed_ms`
  leaves less. The engine stops waiting then. A builder in another process is sent it as its own deadline.
- `AssembledContext` has the new arguments and the items it considered, for the event `context.assembled`.

The engine checks what comes back. More than `context.items` items, or arguments that were a chat request and are not
one any more, fail the call with `model_failed`. Its `data.cause` is `validation_failed`, stage `output`, at `/items`
with `data.reason` `too_many`, or at `/args`.

`WorkspaceFiles` adds the files of the default workspace, in the order of their paths, until `max_bytes`. In a chat
request they are appended to `system` (`context::files_section`); any other arguments get them as `context`. Files
that are not UTF-8 are skipped, with a reason.

## Tools

| Method of `Tool` | Meaning | Default |
|---|---|---|
| `spec()` | The declaration: name, description, schemas, effects, and whether the tool is `idempotent`. | required |
| `invoke(ToolCall, ProgressSink, CancelToken)` | Does the work. Returns `ToolOutput { value, evidence }`. | required |
| `paths(args)` | The files a call touches, for policy rules and approvals. | from `path_args` of the declaration |
| `check(args)` | Refuses arguments with which no call can succeed, such as a patch that is not a diff. | accepts all |
| `patch(args)` | The diff a call would apply. | none |
| `patch_ref(args)`, `patch_paths(text)` | The diff of a child run that a call applies, and its paths. | none; `diff::paths` |
| `reconcile(ToolCall)` | Whether an interrupted call took effect. See [reconciliation](#reconciliation). | `Unknown` |
| `reconcile_within(ToolCall, CancelToken)` | The same with a token that says when the engine stops waiting, and why. | `reconcile` |
| `contained()` | The [isolation levels](#isolation) this tool runs at. | those of the machine |
| `restricts_errors()` | The tool already restricts its [errors](#errors-of-tools) itself. | `false` |

The kinds of effect are `fs.read`, `fs.write`, `exec`, `net` and `model`. A tool is idempotent when doing the same
call twice is as good as once. Declaring it so lets the engine simply repeat an interrupted call.

`FnTool` makes a tool from a declaration and a closure, `ScriptedTool` one with prepared answers.
`ToolCall::for_test(tool, args)` builds a call for tests of a tool: call `call_1`, effect `run_1/1`, run `run_1`, a
deadline of 60 s and nothing else. `ToolCall` and `DecideCall` are `#[non_exhaustive]`, so build them with `for_test`
and `new`.

| Part of `ToolCall` | Meaning |
|---|---|
| `call`, `effect`, `run`, `tool`, `args`, `deadline_ms` | What is asked. `effect` is the same when a call is repeated. |
| `workspace`, `handle` | The files, and the revision and grants the call was given. |
| `patch`, `base_hashes` | For a [patch](#patches): the text, and the digests of the files it was approved for. |
| `forks`, `discards` | Make and discard [workspaces](#forks-and-discards). |
| `artifacts` | Store and read [artifacts](#artifacts-of-a-call) during the call. |

**Evidence** is a named result with `passed`, such as "tests". The engine, not the tool, binds it to the call, the
workspace and the exact revision that the call was given.

### The order of checks

A tool action passes these in turn, and the first that fails decides:

1. The arguments match `input_schema` (else `validation_failed`, stage `input`).
2. The [isolation level](#isolation) the tool needs is there.
3. The same call was not denied before in this run (`denied`, `data.source` `previous`).
4. The run's `grants` hold every effect of the tool (else `denied`, `data.source` `grants`). `fs.read`, `fs.write` and
   `exec` must be in the grants of the workspace too, so a run without a workspace never has them.
5. The tool's own `check` accepts the arguments, and the paths are inside the workspace (else `validation_failed`, stage
   `input`).
6. A diff named by `patch_ref` exists and touches nothing that changed here since.
7. The [policy](#policies-and-approvals) allows the call, or defers it and the host allows it.
8. For an approved call: the files are still those of the approval.

The value is checked against `output_schema` after the call (stage `output`). Whether a value is valid is always
decided exactly. For a schema whose error report could take exponential time (`reins_protocol::schema::check_cost`), a
value that fails is refused with one issue about the whole value. A model can therefore not stall the engine with a
wrong argument.

### Patches

When `patch(args)` returns a diff, an approval of the call stores it as `patch_ref` and is bound to the digest of
every file in `paths`. A patch tool applies the diff on `ToolCall.base_hashes`, not on whatever the files hold by
then.

`patch_ref(args)` names a diff of a [joined child run](#joins) instead of a text. The engine looks it up before the
policy is asked, then treats the call like any other patch and gives the text in `ToolCall.patch`. It refuses, without
asking the policy:

| Reason | Meaning |
|---|---|
| `not_joined`, at `/diff_ref/run` | The run is not a child of this run that it has joined. |
| `unknown_diff`, at `/diff_ref/ref` | The child's result lists no such diff. |
| `not_a_diff`, at `/diff_ref/ref` | The artifact is missing, is not text, has another digest, or is not a diff. |
| `too_large`, at `/diff_ref/ref` | The diff has more than 16 MiB (`data.limit`, `data.size`). |
| code `stale_revision` | It changes files that also changed here since its base (`data.paths`, `expected`, `actual`). |

### Errors of tools

The controller sees these codes as the tool gave them: `tool_failed`, `validation_failed`, `stale_revision`,
`not_found`, `cancelled`, `isolation_unavailable`, `internal` and `x_…`. Any other is wrapped in `tool_failed`. A tool
that passes on the errors of another party can restrict them itself with `ErrorObject::from_tool` and return `true`
from `restricts_errors()`. It may then report what only a runtime knows, such as `unknown_outcome`.

### Reconciliation

`reconcile` is asked about a call of a tool that is not idempotent, when the engine does not know how it ended:

| Answer | After a restart | During the call, when `invoke` reported `unknown_outcome` |
|---|---|---|
| `Applied(output)` | The result is recorded. Nothing runs. | The result is recorded. |
| `NotApplied` | The call runs. | The call fails with a retryable `tool_failed`. It does not run again. |
| `Unknown` | The controller gets `unknown_outcome`. | The controller gets `unknown_outcome`, with the tool's error as `data.cause`. |

- During the call, the answer must come within what is left of the call's deadline.
- `ToolCall.artifacts` is `None` for `reconcile`. A tool that wants to look for an artifact the call stored needs its
  own way to the store.
- The engine asks once the future of the call has ended or was dropped, as far as it can tell. After a lease ran out,
  the old process may still be at work.
- So answer `NotApplied` only when the effect cannot happen any more, and `Unknown` while it still can. That holds for
  work on a blocking thread, in another process or at a server too.

### Isolation

A tool may require an isolation level in its declaration. `none` always passes. Any other level must be among those of
the engine (`EngineBuilder::isolation`). When `contained()` returns `Some`, it must be among those too. The engine
asks before every call.

Otherwise the call fails with `isolation_unavailable` and `data.reason`:

| Reason | Meaning |
|---|---|
| `machine` | The machine does not provide the level. |
| `not_contained` | The machine does, but the process of this tool does not run at it. |
| `workspace` | The kind of workspace that `start` asks for cannot be opened here. |

`tool::isolation_check` is this rule. `errors::isolation_unavailable` and `errors::workspace_unavailable` build the
errors. The crate itself isolates nothing.

## Policies and approvals

Rules are part of the run configuration, and `policy::evaluate` applies them. For each effect of the tool the first
matching rule decides, or `default` if none matches. Of the decisions for all effects the strictest counts: `deny`,
then `defer`, then `allow`.

A rule may select by `tool` (with `*`), `effect` and `paths` (globs, all paths of the call must match). A rule with
`paths` does not match a call whose paths the tool cannot tell. So it never matches the
[language server](lsp.md) tools `code.definition` and `code.references`: their answers show lines of other files. Name
these in `tool` instead. It matches `code.symbols` and `code.diagnostics` when they have a `path`.

`deadline_ms` on a `defer` rule limits how long the approval waits; of several, the smallest counts.

A policy in code implements `Policy::decide(PolicyQuery)`, or is an `FnPolicy`. It is used for every tool call of a
run whose policy is `{"kind": "host", "name": …}`. The engine calls `decide_within(query, deadline_ms, cancel)`, with
the time it waits and a token that is cancelled with the run. No answer, or a panic, is a `deny`.

A policy of kind `worker` is asked in the same way. It comes from `Extensions::worker_policy`:

- A worker that is not in `config.workers` is refused at `start` at `/config/policy/worker`. A policy that the worker
  does not serve is refused at `/config/policy/name`. A host policy of the same name is never used instead.
- When the worker is gone later, every action is denied: "the policy N of the worker W is not available".

A deferred call becomes an approval request, and the run waits. An approval is bound to the exact arguments, the
effects, the paths and the files' revision, and for a patch to the digest of each file. The rules are in [protocol,
section 10.4](../../protocol/README.md#104-permissions-policy-and-approvals). An approved idempotent call that is
repeated after a crash is not checked again, because its first try may have changed the files.

## Observers

`Observer::observe(&Event)` is called for every event, after the parts that hold content were taken out: `args`,
`value`, `output`, `data`, `delta`, `input` and `prompt`. Text that looks like a credential is masked. The masking is
a safety net and not a guarantee.

The engine waits for each call, so do slow work elsewhere. A stored event is shown after it was stored. `FnObserver`
calls a closure.

Observers of an engine see all its runs, and `model.delta` and `tool.progress` as well. Observers that
`Extensions::observers` returns see the stored events of one run only.

## Extensions chosen per run

An `Extensions` resolver supplies the parts of one run, for example those of a connected host or of a worker process.
Set it with `EngineBuilder::extensions`. The runtime process has one; this crate has only `StaticOnly`, which supplies
nothing.

| Method | What it supplies |
|---|---|
| `open(run)` | Called first. Starts what the run needs, such as `config.workers`. The default refuses runs with workers. |
| `controller(run)` | A controller of any kind. `None`: the engine's own of that name, for kind `builtin` only. |
| `tool`, `model_provider`, `policy`, `context_builder` | One part by name. `None`: the engine's own of that name. |
| `worker_policy(run, worker, name)` | A policy of kind `worker`. The engine has none of its own. |
| `observers(run)` | Observers of this run, each with its name. |
| `close(run)` | The run is no longer active here. |

- **When.** At `start`, before the run is created, and again when an engine recovers the run, perhaps in another
  process. `RunInfo` says for which run, whether it is `recovering`, and its `parent`.
- **Order.** `open`, then the controller, the other parts and `observers`; a `RunControllerFactory` comes last. What
  the resolver supplies is used for this run only and goes before anything registered with the builder.
- **Refusals at `start`.** What cannot be resolved is `validation_failed`, stage `config`. An error of `observers`
  becomes its `data.cause`.
- **At a recovery.** A controller that cannot be resolved fails the recovery with `internal`. A missing tool gives
  `not_found`, a missing model provider `model_failed`, a missing context builder `validation_failed`, and a missing
  policy denies. An error of `observers` leaves the run without them.
- **Whose task.** The resolver is called on the task of the operation that needs the run, so a task-local value can
  tell where it came from. A run that the engine recovers by itself is opened on a task of the engine.
- **A dropped `open`** has opened nothing. It stops what it started, and no `close` follows.
- **`close`** is called at most once for each `open`. An engine that is dropped without `shutdown` calls it only while
  a Tokio runtime is there.

Without a resolver, `start` refuses controllers of kind `host` and `worker`, and `config.workers`, with
`validation_failed`.

## Durability

### What is stored

A run lives in the [store](#stores). The engine keeps only a cache. The run record is one JSON document: task,
configuration, capabilities, status, the controller's state, the current phase, usage, workspaces, denials, evidence,
waiting signals, requests and the result.

Each change is one atomic commit. It replaces the record if nobody else changed it (compare and swap on its version),
appends events without gaps, writes effect records and stores artifacts. An effect has at most one result. The engine
commits:

1. an accepted decision together with the intent to do its action;
2. the mark that a tool call has started, before the tool is called;
3. the result of an action together with the next event;
4. every change by a host operation.

The full rules are in [protocol, section 10.3](../../protocol/README.md#103-durability-and-recovery).

### Recovery

`resume`, `recover_all`, `recover_each`, `resolve` and `signal` recover a stored run: they take its lease, load the
record, open its workspaces again, add the event `run.resumed` and continue where the run was.

| The run was in | What happens |
|---|---|
| a decision without an answer | The controller is asked again with the same request. |
| a model call without a result | The model is called again. |
| a tool call that had not started | The tool is called. |
| an idempotent tool call that had started | The tool is called again, under the same effect ID. |
| any other tool call that had started | The tool is [asked whether it took effect](#reconciliation). |
| waiting for an approval, an input or children | The run goes on waiting. |

- The workers and workspaces of the run are opened while its lease is renewed.
- An engine that lost the lease meanwhile, or whose run was changed (cancelled, say), gives the run back. It neither
  drives it nor fails it.

### Leases

An engine holds a lease on every run it drives, 60 seconds by default, and renews it every third of that. Other
engines get `conflict` until it runs out. A run that waits for the host or has ended holds none. `Engine::owner()` is
the name under which an engine holds its leases.

- An engine that drives a run looks at its `head` in the store every `watch_ms` (250 ms). When another engine has
  changed the run or taken it over, it drops the run and stops the call in flight.
- When another engine's commit came first, the operation reports `conflict` with `data.reason` `run_owned`.
- A fork of a workspace replaces what it finds under its name, and the next owner of a run uses the same names. So a
  tool call confirms the lease before each fork. A workspace that processes share, as those of `DirWorkspaces`, asks
  once more right before it replaces anything (`Workspace::fork_confirmed`), because copying the files can take longer
  than the lease lasts. A call that has ended makes no fork any more.

### An unavailable store

A store that fails for a moment does not end a run. The engine tries the commit again after 5, 10 and 20 ms. Each time
it first looks whether a commit it never heard back from was applied.

If that does not help, it drops the run and recovers it in the background, after 50 ms at first and later every 5 s,
as long as the engine lives. A call may still be ending then. The engine waits up to two seconds for it before it asks
a tool that is not idempotent. A call that has not ended by then has an unknown outcome.

### Cancelled calls

A model or tool call is told to stop through its `CancelToken` when its run is cancelled or its deadline passes. It
then has one second of real time, after which its task is aborted. Whatever it returns is discarded.

`CancelToken::reason()` says why: `StopReason::Cancelled` or `StopReason::DeadlineExceeded`. It is set before the call
is dropped, the first reason counts, and a child token sees its parent's.

### Clocks

Deadlines, expiry of requests, `max_elapsed_ms` and leases use the engine's `Clock`, so tests can move them with
`ManualClock`. `SeqIds` gives tests run IDs in sequence. `wait_ms`, `watch_ms` and the second a cancelled call gets
are real time.

`max_elapsed_ms` counts the time a run is `running` in an engine. Waiting for the host does not count, and neither
does the time while no engine drives it. What passed since the last commit is lost in a crash.

### Panics

A panic in an extension stays with the run it happened in. No lock and no lease is left held.

| Where | What happens |
|---|---|
| Controller | The run fails with `controller_failed`; `data.cause` is `internal`. |
| Tool | The call fails with `tool_failed`. It is neither repeated nor reconciled. |
| `Tool::reconcile` | The outcome is unknown. |
| Model provider | The call fails with `model_failed`. The next fallback is tried. |
| Context builder | The call fails with `model_failed`. The provider is not asked, and no fallback is tried. |
| Policy | The action is denied. |
| Observer or tap | Ignored. |
| Workspace, store, or the engine's own step | The run fails with `internal`. If that cannot be stored, the run is dropped and recovered. |
| Resolver, factory or provider, while a run is opened | The operation fails with `internal`; a child run fails. What was open is given back. |

## Stores

`Store` has these required methods: `create`, `load`, `commit`, `events`, `effect`, `artifact`, `put_artifact`,
`acquire`, `release` and `runs`. These have defaults:

| Method | Used for | Default |
|---|---|---|
| `head(run)` | Watching a run: version, last `seq`, status and lease. | from `load` |
| `active_runs()` | `recover_all`. | the head of every run |
| `final_runs(before, after, limit)` | [Retention](#retention-and-marks). | from `runs`, `head` and `load` |
| `delete_run(run)` | Retention. | refuses |
| `reclaim(pages)` | Giving free space back. | nothing to give back |

| `StoreError` | What the host gets |
|---|---|
| `RunExists` | `conflict`, `data.reason` `run_exists` |
| `Owned`, `VersionMismatch` | `conflict`, `data.reason` `run_owned` |
| `NotFound` | `not_found` |
| `Unavailable` | a retryable `internal` |
| `Rejected` | `internal` |

- `MemoryStore` is cheap to clone. Two engines with clones of one store behave like two processes.
- `testing::store_suite` checks any store for everything that `MemoryStore` guarantees.
- `testing::FaultyStore` fails, or loses the answer, at the n-th write.
- A store may refuse (`Rejected`) an artifact whose description contradicts its content.

The durable store is [`reins-sqlite`](sqlite.md#durability).

## Workspaces

A workspace is the set of files a run works on. A `WorkspaceProvider` opens it from `task.workspace`, and tools use it
through the `Workspace` trait.

| Method of `Workspace` | Meaning |
|---|---|
| `id`, `kind`, `root`, `grants` | What it is: `local`, `disposable` or `x_…`, its directory if it has one, and its rights. |
| `base_revision`, `revision` | The revision it started from, and the current one. |
| `read`, `read_limited`, `list`, `hash` | Read the current files. |
| `read_at`, `list_entries` | Read and list the files of a revision. |
| `write` | Replaces or deletes one file. |
| `apply_diff`, `revert` | Apply or undo a diff, after checking the digest of every file it touches. |
| `diff(from)` | The diff from an earlier revision to now. |
| `fork`, `fork_confirmed` | A new workspace from the current revision. |
| `as_any` | For tools written for one implementation. |

`apply_diff` fails with `stale_revision` when a file is not what was expected, and with `validation_failed` when the
diff does not apply. It changes nothing then.

| Method of `WorkspaceProvider` | Meaning | Default |
|---|---|---|
| `open(OpenWorkspace)` | Opens a workspace, or opens it again after a restart. | required |
| `discard(run, id)` | Removes a workspace for good. | refuses |
| `release_run(run)` | Lets go of the workspaces of a run that has ended. | keeps everything |
| `claim(run)` | Reserves a run's ID among processes, while it is created. | reserves nothing |

`MemoryWorkspaces` keeps files in memory (kind `x_memory`), with one table of revisions for all its runs.
`MemoryWorkspaces::spec(files, grants)` makes the specification for a task. `testing::workspace_suite` checks a
provider's revisions, sources and listings. Directories are in [`reins-tools`](tools.md#workspaces).

### Revisions

A revision names content: equal files have the same revision in every run and in every provider that uses
`workspace::tree_revision`, as those of this crate and of `reins-tools` do. Tests can name one with
`testing::revision_of_files`.

It is `rev_` and the SHA-256 of `reins-tree-1\0` followed by, for every entry in byte order of its path: the length of
the path (64 bits, big-endian), the path, the kind (`f`, `x` or `l`: `TreeKind`), and the SHA-256 of the content as
lowercase hex.

### Opening from another run

`OpenWorkspace.source` is a `RevisionSource { run, workspace, revision }`. The new workspace belongs to the run that
opens it. It starts from that revision of the other run, which is only read.

- Opening it again keeps what its run did since.
- A revision the provider does not have for that run is `not_found`, with `data.revision` and `data.run`.
- The revision stays readable when the source run is released, as long as the new workspace uses it.
- The run record keeps the source, so a recovery opens the workspace the same way. Child runs get their files so.

### Listings

`list_entries(at, prefix, limit)` returns a `Listing`: entries with path, kind and size, and `truncated`. `limit` is 1
to 100,000 (`MAX_LIST_ENTRIES`), else `validation_failed` with `data.limit` and `data.size`.
`read_at(revision, path, limit)` reads a file as it was. The defaults know only the current revision.
`MemoryWorkspace` has every revision it produced.

### Forks and discards

A tool makes a workspace with `ToolCall.forks` (`Forks::fork(from)`) and discards one with `ToolCall.discards`
(`Discards::discard(id)`). Both are recorded when the call completes.

- The default workspace cannot be discarded (`validation_failed`, stage `input`, reason `default_workspace`), and
  neither can one the run does not have (`not_found`). A call can discard only what the run had when the call started.
- Discarding again succeeds. `Discards::register(id)` is for a workspace that was removed by other means.
- The provider first leaves a mark that the workspace is discarded, then removes the content. From then on it opens as
  a `DiscardedWorkspace`, whose files are `not_found` with `data.workspace`.
- A recovery does not open a discarded workspace. An action that names one fails with `not_found` (`data.workspace`),
  before any policy is asked.

## Retention and marks

Nothing deletes old runs by itself. A program that wants to does this:

1. `Store::final_runs(ended_before_ms, after, limit)` lists runs that ended before a time, in the order of their IDs.
   Go on with `next` until it is `None`. `MemoryStore` and SQLite read only the runs of a page. A store without an
   index of end times may give short or empty pages.
2. `store::eligible(store, run)` says whether a run may go. A child may not while its parent exists. A parent may once
   every run below it has ended.
3. `WorkspaceProvider::release_run(run)` lets go of the files. The result stays. `Ok(true)` means something was let
   go.
4. `Store::delete_run(run)` deletes the run with its events, effects and artifacts. A run that has not ended is
   `Rejected`; one that does not exist is `Ok`. Delete a tree from below, in the order of
   `store::descendants(store, run)`.
5. `Store::reclaim(pages)` gives space back to the system, where a store can.

A deleted run is `not_found` for every operation. The time a run ended is `ended_ms` of its record
(`store::record_ended_ms`). It is set in the commit that ends the run and never changes. The runtime does all this
with its [retention settings](runtime.md#retention).

**Marks** are small artifacts of your own that are stored in the commit that creates a run, such as who started it.
The run never exists without them. Give them to `Engine::start_marked(params, marks)`.

- Each reference starts with `x-` and is used once. There are at most 64 marks (`MAX_RUN_MARKS`) of at most 65,536
  bytes (`MAX_MARK_BYTES`).
- Otherwise the call fails with `internal` and creates nothing. For the two limits, `data.bound` is `run_marks` or
  `mark_bytes`, with `data.limit` and `data.size`.
- `EngineBuilder::inherited_marks(hook)` names the marks that a child run copies from its parent. The hook gets the
  child's configuration. A mark over the limits, or a panic of the hook, fails the parent with `internal`.

## Artifacts of a call

An `Artifacts` handle lets a tool store files, such as a screenshot, and read those of its run.

- `put(kind, media_type, bytes)` returns once the artifact is stored. Kinds are `json`, `text`, `log` and `binary`.
  `json` must parse, `text` and `log` must be UTF-8. There is no `diff`: diffs come only from workspaces.
- `put_wire` takes the form other languages send, in which `binary` content is base64.
- `read` and `read_all` read an artifact of the run or of a run below it.
- A reference comes from the content: the same content twice gives the same reference and is stored once.

| Problem | Error |
|---|---|
| The call has ended, or the handle is read-only | `conflict`, `data.reason` `not_in_flight`, `data.invoke` |
| The artifact is missing, out of scope, or a mark (`x-…`) | `not_found` |
| Too large, or too many | `validation_failed`, `data.reason` `too_large` or `too_many`, with `data.limit`, `bound` and `size` |

A tool call gets a handle that can write. It is closed when the call ends or its task is dropped, and then it no
longer holds the store. A decision and the images of a model call get one that can only read. A put that the store
refuses does not count towards the limits.

`Artifacts::referenced(collect_refs(&request, max))` makes a narrower handle for a peer in another process. It reads
only what the peer's request names and what the same call stored.

An artifact of a call whose completion was never stored, because of a crash, stays in the store until the run is
deleted. The host can read it, and `reconcile` of a tool that has the store can look for it.

## Run information

A controller with the capability `run_info` gets `DecideCall.run_info` with every decision:

- the tools of the run as the engine resolved them, in the order of `config.tools`;
- for each model role, the features that all its targets support;
- `verify`, `grants` and the controller's options.

It is made once each time the run becomes active, and it is not stored. After a recovery it describes what the new
process has.

Its size is limited by `controllers.run_info_bytes`. `start` refuses a larger one before it opens the workspace:
`validation_failed`, stage `config`, path `/config/tools`, `data.reason` `too_large`. A recovered run fails at its
next decision with `controller_failed` and that error as `data.cause`. Without the capability nothing is measured.

## Child runs

A controller with the capability `children` can create runs with the action `spawn` and wait for them with `join`. In
a script these are `ctx.spawn` and `ctx.join`. The engine creates and drives the children, never the controller. The
capability is offered unless `ChildSettings::enabled` is false. The protocol side is [section
10.11](../../protocol/README.md#1011-child-runs).

Each item of a `spawn` is a `ChildSpec`:

| Member | Meaning | When absent |
|---|---|---|
| `key` | A name for the child, used once in the spawn. | required |
| `input` | Its task. | required |
| `controller` | A registered controller. | the parent's |
| `budget` | Its limits, at most what the parent has left. | a share of what the parent has left |
| `grants` | The kinds of effect it may have. | the parent's |

### Identifiers

The run ID of a child is `<effect of the spawn>/<key>`, from `ids::child_run_id(effect, key)`. When that is longer
than 179 characters, it is the first 100 characters of the effect, `/~` and 16 hex digits of the SHA-256 of the long
form. So all IDs below a child stay within 200 characters.

### Checks before a spawn

They are made in this order, before any child exists. The first failure is a `validation_failed`, stage `input`, which
the controller gets as the outcome of the action. A refused spawn costs a step and changes nothing else.

| `data.reason` | Meaning |
|---|---|
| `fan_out` | More children than `per_spawn` or `per_run`, or a parent at `depth`. With `data.bound`, `limit` and `size`. |
| `duplicate_key` | Two children have one key. |
| `grant_not_held` | A child asks for a grant that the parent does not have. |
| `unknown_controller` | No such controller here. |
| `budget` | The parent cannot give it. `data.bound` is the limit, `data.limit` what the parent has left. |
| `run_exists` | Another run has the child's ID. |

A run that appears under a child's ID after these checks is never touched. The child then counts as failed with
`conflict` (`data.reason` `run_exists`), and there is no `child.started` for it.

### Budgets

- A child gets what its item asks for, at most what the parent has left.
- Without a value it gets a share: what is left, divided by the number of children without one plus one for the
  parent. Of its steps the parent first keeps two.
- What the children were given counts as used by the parent until each has ended. Then what they really used takes its
  place, in `usage` and in `child_usage`.
- `budget_exceeded` of a parent tells the part held for children as `data.reserved`.
- `max_elapsed_ms` is at most what the parent has left. It is not divided. `max_concurrency` is at most the parent's.

### What a child gets

- The parent's configuration, with its own budget, and with the controller and grants of its item if it names them.
- The parent's capabilities, as far as the child's controller has them too.
- If the parent has a default workspace: a workspace of its own, at the revision the parent had at the `spawn`, with
  the grants that both have. It has the kind of the parent's, or `disposable` when that is `local`. Nothing a child
  does changes the parent's files.
- `run.started` of the child names its `parent` and the `workspace_revision`.

### Joins

`join` waits for the children it names, or for all that were not joined yet. It returns one `ChildResult` for each:
`key`, `run`, `status`, `output`, `diffs`, `evidence` and `error`. The error of a cancelled child is
`the run was cancelled: <reason>`.

A joined child's evidence counts for the parent only when the parent's files have the identical revision. Its diffs
can be applied by reference: see [patches](#patches).

| Problem | What happens |
|---|---|
| The run is not a child of this run | `not_a_child` |
| The child was joined before | `already_joined` |
| The results are larger than `join_bytes` | `too_large` at `/runs`. Nothing is joined. Join fewer at a time. |
| The evidence is over a limit of the parent for [results](#results) | The same, with the limit in `data.bound`. No evidence is dropped. |
| A child's output is larger than `output_bytes` | That child fails with `controller_failed`; its cause is `validation_failed`, `too_large`. |

All settings of child runs are in [settings and limits](#settings-and-limits).

### Who drives a child

- **Slots.** A spawn admits its children in order, while fewer than `concurrency` are admitted; a smaller
  `max_concurrency` of the parent counts instead. A child that ends frees its slot for the next one, in the same
  commit. One that waits for an approval or an input keeps it.
- **The parent's engine** looks after the children every `watch_ms`, and at once when a child ends in the same engine.
  It records those that ended (`child.finished`), admits the next, and starts admitted ones that no other engine
  drives. It records nothing while the parent waits for its own controller.
- **At most `engine_active`** children are active in one engine. The others wait for a later look or for another
  engine.
- **Any engine may drive an admitted child**, by `resume`, `recover_all` or an operation on the child. The lease keeps
  it to one at a time. An approval of a child is answered with `resolve` on the child, like that of any run.
- **A child that waits for a slot** has only `run.started` in its log, and is driven by nobody: `resume` and
  `recover_all` leave it. A `signal` to it is stored for its first decision.

When a child cannot be opened:

- An error that is not retryable, such as a missing tool, fails the child. Otherwise perhaps no engine would ever
  drive it.
- After a retryable error it is tried again. The pause grows from 50 ms to 5 s, and the child takes no place
  meanwhile.
- Children that did not fail go first, unless they came more than a minute after the pause ended. Then the one whose
  pause ended first goes, whatever its parent.
- Each child is opened on its own, so a slow one holds up neither the others nor the parent.
- A child whose `head` cannot be read is looked at again later. One that is missing from the store counts as failed,
  with `internal`.

### When a parent ends

When a parent completes, fails or is cancelled, every child that has not ended is cancelled, with the reason
`the parent run <id> ended`, and so are the children below. Their approvals and input requests become invalid, so a
later `resolve` is `request_not_pending`.

- A child whose parent ended while its engine was down notices it at the next look and cancels itself.
- `resume` of a parent that has ended finishes what its engine left undone.
- A recovered child is first looked up in its parent's record. Admitted or ended, it goes on; still waiting, it is
  left alone; without a living parent, it is cancelled.
- A run that another engine ended in the store gives up its lease, whoever held it.

### What every engine needs

Every engine that may drive a child needs the child's controller and tools. A child is opened with `RunInfo.parent`
set and `RunInfo.recovering` true.

The children of an engine that died are taken over when their leases run out. `resume` and `recover_all` do so at once
when the store can tell that the owner is gone, as [SQLite can](sqlite.md#owner-locks).

## Settings and limits

A value outside its bounds is moved to the nearest bound. The first column is the name in the settings of the runtime
and in `data.bound` of an error. Such an error also has `data.limit`, and `data.size` where it applies.

| Setting | Set with | Default | Bounds |
|---|---|---|---|
| `results.evidence_item_bytes` | `result_limits`: `with_evidence_item_bytes` | 262,144 | 1,024 to 1,048,576 |
| `results.revision_evidence_bytes` | `with_revision_evidence_bytes` | 4,194,304 | 65,536 to 8,388,608 |
| `results.diff_files_bytes` | `with_diff_files_bytes` | 262,144 | 0 to 1,048,576 |
| `results.result_bytes` | `with_result_bytes` | 16,711,680 | 1,048,576 to 16,711,680 |
| `children.per_spawn` | `children`: `with_per_spawn` | 8 | 1 to 64 |
| `children.per_run` | `with_per_run` | 32 | 1 to 256 |
| `children.depth` | `with_depth` | 2 | 1 to 8 |
| `children.concurrency` | `with_concurrency` | 4 | 1 to 64 |
| `children.engine_active` | `with_engine_active` | 64 | 1 to 1,024 |
| `children.output_bytes` | `with_output_bytes` | 1,048,576 | 1,024 to 8,388,608 |
| `children.join_bytes` | `with_join_bytes` | 8,388,608 | 65,536 to 12,582,912 |
| `controllers.run_info_bytes` | `run_info_limit` | 2,097,152 | 65,536 to 8,388,608 |
| `context.items` | `context_items` | 4,096 | 1 to 65,536 |
| `artifacts.put_bytes` | `artifact_limits`: `with_put_bytes` | 4,194,304 | 4,096 to 8,388,608 |
| `artifacts.call_puts` | `with_call_puts` | 64 | 1 to 1,024 |
| `artifacts.call_bytes` | `with_call_bytes` | 33,554,432 | 1,048,576 to 268,435,456 |
| `artifacts.call_reads` | `with_call_reads` | 1,024 | 1 to 65,536 |
| `artifacts.run_bytes` | `with_run_bytes` | 268,435,456 | 1,048,576 to 4,294,967,296 |
| `media.item_bytes` | `media_limits`: `with_item_bytes` | 5,242,880 | 1,024 to 8,388,608 |
| `media.call_bytes` | `with_call_bytes` | 8,388,608 | 1,024 to 10,485,760 |

- `artifacts.run_bytes` counts from when the run became active in an engine.
- A decision may carry both the run information and the results of a join. So `controllers.run_info_bytes` and
  `children.join_bytes` are at most 14,680,064 together, and `build` lowers `join_bytes` to fit.
- `Engine::result_limits`, `child_settings`, `run_info_limit`, `context_items`, `artifact_limits` and `media_limits`
  return what applies.

Times:

| Setting | Set with | Default |
|---|---|---|
| The lease of a run | `lease_ms`, at least 3 | 60,000 ms |
| How often an engine looks for changes by others | `watch_ms`, at least 1 | 250 ms |
| Deadline of a decision, a model call, a tool call | `config.deadlines`: `decide_ms`, `model_ms`, `tool_ms` | 30,000, 300,000 and 120,000 ms |

A call that misses its deadline fails with `deadline_exceeded`. A decision that misses it fails the run with
`controller_failed`. When `max_elapsed_ms` leaves less time than the deadline, the run ends then with
`budget_exceeded`.

### Nesting

A value may be nested 100 levels deep (`reins_protocol::depth::MAX_VALUE_DEPTH`), the `state` of a controller 112.
Every message made from them then stays within the 128 levels of the protocol. A deeper value is refused where it
enters:

| Where | Error |
|---|---|
| `start`, `signal`, `resolve` | `invalid_message`, with `data.path` into the parameters |
| A decision: `state`, `args`, `output`, the `schema` of an `input`, the `input` of a child, the `data` of a `fail` or of an `emit` | `controller_failed`, with that `invalid_message` as `data.cause` |
| The value of a tool or a model, or the `data` of evidence | `validation_failed`, stage `output` |
| The `data` of an error of a tool, a model or a context builder | `tool_failed`, or `model_failed` for the other two, with the error without its `data` as `data.cause` |
| A piece of a stream | Dropped. The call goes on. |

Each has `data.reason` `too_deep`, `data.limit` and `data.path`.

### Results

These limits keep a result, the event `run.completed` and every page of `events` within one message.

| Over the limit | What happens |
|---|---|
| `evidence_item_bytes` | The tool call fails: `validation_failed`, `data.reason` `evidence_limit`. |
| `revision_evidence_bytes` | The same, when the evidence for one revision would be larger. |
| `diff_files_bytes` | `files` is left out of the diff reference. The diff itself names the files. |
| `result_bytes`, by a `finish` | The run fails with `controller_failed`, `data.reason` `result_too_large`. |
| `result_bytes`, by a `fail` or an error of the controller | The same. `data.cause` is that error without `data` and with at most 4,096 bytes of its message. |
| `result_bytes`, by a page of `events` | The page holds fewer events, but at least one. |

A result is measured as its final event, or as the stored result with its usage if that is larger, plus 4,096 bytes
for the message around it.

## Known limits

- **The outcome of an effect can be unknown.** No engine can tell in every case whether a call took effect before a
  crash. A tool that is neither idempotent nor able to [reconcile](#reconciliation) gives the controller
  `unknown_outcome`.
- **A tool that panics** and is not idempotent is reported as `tool_failed`, although it may have had an effect.
- **A tool that answers `NotApplied` too early**, while its call still goes on somewhere, is executed twice.
- **An idempotent tool** is called again without waiting for an old call that is still ending.
- **A tool that ignores its `CancelToken`** can complete an effect in the second after a cancellation. The result is
  discarded, but the effect stays.
- **After a restart** the engine does not know how long the interrupted call had already run.
- **A process that is stopped while a fork puts its files in place** keeps the lock of the workspace. An engine that
  takes the run over waits as long as the provider does, about 5 s with `DirWorkspaces`. The call then fails with a
  retryable error.
- **A child of a dead engine** waits for its lease to run out when only the parent's engine looks after it. `resume`
  and `recover_all` are faster where the store knows that the owner died.
- **Children are joined in the order they were created**, not in the order they end.
- **The run record is rewritten as a whole** by every commit, so a large state costs with every step. [Its cost in
  SQLite](sqlite.md#why-the-run-record-is-one-value) was measured and is small.
- **No durable store, real files or live models** are in this crate. They are in `reins-sqlite`, `reins-tools` and
  `reins-models`.

## Tests

`cargo test -p reins-core` runs everything offline. Each file in `core/tests` says at its top what it shows. Good
places to start:

| File | What it shows |
|---|---|
| `week1.rs`, `agent.rs`, `approvals.rs` | Complete programs with the engine, the agent and approvals. |
| `crash_matrix.rs`, `recovery.rs` | A failure and a crash at every write of a run, each finished by a new engine with the same result. |
| `conformance.rs`, `script_fixtures.rs` | The recorded messages and journals that all languages share. |
| `races.rs`, `activation.rs`, `resilience.rs` | Two engines on one run, slow starts, failing stores. |
