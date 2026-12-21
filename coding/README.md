# reins-coding

The default coding loop and a read-only reviewer for the Reins runtime, built on the public API of
`reins-protocol` and `reins-core` (and, behind the default feature `tools`, `reins-tools`) and
nothing else. The loop and the reviewer are ordinary `Controller`s: their whole state is the JSON
controller state, every decision is a pure function of `(input, state, event)` and the options the
controller was built with, and the engine treats them exactly like a controller in a worker process
(capability checks, reply-schema validation, recovery). Where the public API fell short, the crate
works around it and the gap is recorded in [`docs/missing-primitives.md`](../docs/missing-primitives.md).

| Item | What it is |
|---|---|
| `Repair`, `RepairLoop` | The coding loop: explore, edit, run checks, repair failures with the failing output, finish with evidence for the candidate revision. Built-in name `coding.repair`. |
| `Review`, `ReviewLoop` | The reviewer: inspect changes through read-only tools and submit structured findings whose locations are checked against the workspace. Built-in name `coding.review`. |
| `require`, `Verify`, `Check` | Verification presets: the checks the loop runs after each attempt, which are also the engine's `verify.require`. |
| `RepoContext` | A context builder: a map of the repository and its rules files, appended to the system prompt as data. |
| `register_run_aware`, `register`, `register::builtin` | `register_run_aware` (revision 1.4, the one to use) adds run-aware factories of `coding.repair` and `coding.review` to an `EngineBuilder`: each run's loop is built from its options, the tools the engine resolved for it and its gate. `register` adds factories over the options and the engine's static tools; `builtin` builds either controller for one run, from the tools an `Extensions` resolver gives that run. |
| `CodingAgent`, `ReviewAgent` | (feature `tools`) An `Agent` from parts: a model provider, directory workspaces, the toolbox, the loop or the reviewer, the preset and the policy. |
| `chat` | History helpers: assistant messages with `raw` passed through, tool results, truncation, tool specifications as `ChatTool`s. |
| `options` | `RepairOptions`, `ReviewOptions` and the embedded JSON Schemas of [`schema/`](schema). |
| `prompts` | The default system prompts. |

## Using it

**As an agent** (feature `tools`): the shortest path from a repository and a model to a verified diff.

```rust
use std::sync::Arc;
use reins_coding::{require, CodingAgent};
use reins_core::agent::Task;
use reins_models::AnthropicProvider;
use reins_tools::CheckProfile;

let agent = CodingAgent::builder(Arc::new(AnthropicProvider::new()), "/var/lib/myharness/workspaces")
    .profile(CheckProfile::new("python.test", &["python3", "-m", "pytest", "-q"]))
    .verify(require(["python.test"]))          // or Verify::detected_tests()
    .max_steps(200)
    .build()
    .await?;
let run = agent.start(Task::new("Make add() add."), "/src/calc").await?;
let result = run.result().await?;
let diff = agent.diff(&run, &result).await?;  // a VerifiedDiff for result.diffs[0]
diff.apply_to(Path::new("/src/calc"))?;        // only if the files are still what the diff was made from
```

**In an agent configuration you build yourself**: the plan's `coding.Repair(coding.MaxRepairs(2))`.

```rust
use reins_coding::{require, Repair};

let mut config = AgentConfig { models, tools, policy, grants, ..AgentConfig::default() };
Repair::new()
    .max_repairs(2)
    .verify(require(["parity"]))   // a tool named `parity`, or a `check` profile named `parity`
    .configure(&mut config)?;      // sets config.controller and adds "parity" to config.verify
let agent = Agent::new(config)?;
```

`configure` takes the tool specifications from `config.tools` and keeps the loop's checks and the
gate in step both ways: every name already in `config.verify` that a known tool can produce becomes
a check of the loop, and every check of the loop is added to `config.verify` (a name no known tool
produces stays a gate-only requirement). Outside an agent, pass the specifications with
`Repair::tools(&specs)` (from `Tool::spec()`) and call `build()` for an `Arc<dyn Controller>`.

**As built-in controllers** of an engine, selected per run by configuration:

```rust
let builder = reins_coding::register::register_run_aware(Engine::builder());  // coding.repair, coding.review
// config.controller = {"kind": "builtin", "name": "coding.repair", "options": {"max_repairs": 1}}
```

With `register_run_aware` (revision 1.4) the engine calls the factory after it resolved the run's
tools, whatever serves them (its own registrations, an `Extensions` resolver, a host's or a
worker's tools), with the run's options, the specifications of exactly the run's tools and the
run's `verify.require` (`ControllerSetup`): the loop knows every tool the run has, and each gate
name whose evidence one of them produces becomes a check (`Repair::gate`). Nothing else is needed
for per-run tools. `register::repair_run_factory(defaults)` and `register::review_run_factory()` are
the factories themselves (`defaults` are the options of a run that has none).

The older `register(Engine::builder(), &specs)` builds every run's controller from the
specifications given at registration:

The factories build the controller from `config.controller.options` (validated against
[`schema/repair-options.schema.json`](schema/repair-options.schema.json) and
[`schema/review-options.schema.json`](schema/review-options.schema.json)) when a run starts and
whenever it is recovered; bad options refuse `start` with `validation_failed` (`data.stage`
`config`) whose `data.path` points at the option in the run configuration
(`/config/controller/options/max_repairs`) and whose `data.cause` is the factory's own error. The message
names the option too ("option /max_repairs: ..."), so that it reads on its own.

A factory of `register` receives only the options. When a run's tools come from an `Extensions`
resolver (per-run tools) and `register_run_aware` is not used, resolve the controller there too: `Extensions::controller` receives the run, its task and its configuration,
and `register::builtin(name, options, &specs)` builds the loop or the reviewer from exactly the
specifications of the tools that resolver gives the run (the doc-test of `register::builtin`
shows one). Through `register` alone, a check whose tool exists only for some runs maps to the tool
`check`; the loop then stops at once with `check_unavailable` (see Checks) rather than spending its
repairs on it.

## The coding loop

### Options (`repair-options.schema.json`)

| Option | Default | Meaning |
|---|---|---|
| `model` | `coder` | The model role. |
| `system` | the default prompt | Replaces the system prompt. |
| `instructions` | none | Appended to the system prompt after a blank line. |
| `tools` | `workspace.read`, `workspace.list`, `workspace.search`, `workspace.apply_patch`, `check`, `check.list`, as far as known | The tools offered to the model; each needs a known specification. |
| `checks` | `[]` | Evidence the loop produces after each attempt (see below). |
| `baseline` | `true` with checks | Run the checks once before the first model call; the failing output goes into the first message. |
| `max_repairs` | 2 (0 to 100) | Repair attempts after the first. |
| `max_turns` | 30 (1 to 1000) | Model turns per attempt. |
| `max_tool_result_bytes` | 16384 (256 to 1 MiB) | Size cap of one tool result in the history. |
| `max_history_bytes` | 524288 (4 KiB to 6 MiB) | Size cap of the conversation; the first message of an attempt (and a recap) takes at most half of it. |
| `max_tokens` | 16000 | `max_tokens` of every chat request. |
| `model_options` | none | Sent as `options` of every chat request, e.g. `{"anthropic": {"output_config": {"effort": "high"}}}`. |
| `max_denials` | 2 (1 to 1000) | Denied tool calls after which the loop stops. |

### Input

`Task::controller_input()`: `{"task": goal, ...task.input}`. Besides `task` the loop reads
`context` (a string, shown in the first message), `paths` (files read with `workspace.read` before
the first model call, at most 20) and `checks` (more checks for this task, same form as the
option; `CodingAgent` passed per-task checks this way before revision 1.4, and runs started so
still work). Anything else is ignored; a malformed
member fails the run with `validation_failed` (`data.stage` `input`).

### Checks

A check is a tool call whose evidence decides whether an attempt succeeded. An evidence name `n`
becomes `{tool: n, args: {}}` when a tool named `n` (other than `check`) is known, as for the
plan's `parity` tool, and `{tool: "check", args: {"name": n}}` otherwise, a profile of the `check`
tool of `reins-tools`. The object form `{"evidence", "tool", "args"}` names the call. A check passes
when the call succeeds and its evidence named `evidence` has `passed` true. The same names are the
engine's `verify.require`, so the gate sees passing evidence bound to exactly the candidate revision;
`configure` and the agents write both from one list.

A check that cannot run at all says nothing about the attempt: when its tool answers `not_found`,
`validation_failed` or `isolation_unavailable` (for example a `check` tool with no profile of that
name), the loop stops at once with `blocked`, `data.reason` `check_unavailable`, the check, the
tool, the arguments and the tool's error as `data.cause`. Any other tool error is a failing check.

### Flow

1. **Baseline.** With checks and `baseline`, each check runs once (one `tool` action per decision).
   The model runs whether or not they pass.
2. **Model turn.** A canonical `ChatRequest` (`system`, the conversation, the offered tools, `max_tokens`,
   `options`) goes to the role. The first user message holds the task, the host's context, the files
   of `paths` and the failing baseline output, in tags (`<context>`, `<file path="...">`,
   `<check name="...">`). It takes at most half of `max_history_bytes`, each part its share (and
   never more than `max_tool_result_bytes`), so the model always has room to work. Every request
   is valid against `model.schema.json#ChatRequest` (tested).
3. **Tool calls**, one per decision, in the order the model wrote them. The assistant message records
   the output: a `text` block (left out when the text is empty or whitespace), one `tool_use` block
   per call, and `raw` copied unchanged. A reply with neither text nor calls is recorded as the text
   `(empty reply)`, since providers refuse empty assistant messages. A call to a tool that is not
   offered (or whose name is not a valid name) is answered locally with an error `tool_result` and
   dispatches nothing. A tool error becomes a `tool_result` with `is_error` and
   `error <code>: <message>`. After the last call one user message carries every result, in order,
   with the identifiers of the calls. An empty or repeated identifier is replaced by a unique one
   (`call_<attempt>_<turn>_<index>`), and `raw` is then not sent back (it would carry the old
   identifiers), so every `tool_use` gets exactly one `tool_result`.
4. **End of attempt**: the model ends its turn without tool calls, the attempt reaches `max_turns`, or
   the conversation passes `max_history_bytes`. The checks run. All pass: `finish` with
   `{"summary": last model text, "checks": [{name, passed, summary}], "attempts": n}`
   ([`schema/repair-output.schema.json`](schema/repair-output.schema.json)). Some fail and repairs
   remain: a repair attempt starts with a message holding each failing check's summary and the end
   of its output (bounded by `max_tool_result_bytes`). None remain: `fail` with `blocked`,
   "checks still fail after N attempts", `data.reason` `checks_failed` and the failing checks. Without
   checks the loop finishes as soon as the model ends its turn; an attempt that ended for any other
   reason (`max_turns`, `max_tokens`, the history cap) has nothing that says the work is done, so it
   fails with `blocked`, `data.reason` `max_turns`, `max_tokens` or `history`, and `data.turns`.
5. **Other endings.**
   * `refusal`: `fail` with `blocked`, `data.reason` `refusal`.
   * `max_tokens` without tool calls: a message asks the model to continue, at most twice per
     attempt; then the attempt ends (see 4 for the case without checks).
   * A `model` event with an error: `fail` with that error. An output that is not a canonical
     `ChatOutput`: `validation_failed` (`data.stage` `output`).
   * A `finish` rejected by the verification gate (the loop negotiates `verify`): the checks the gate
     names in `data.missing` run once, then the loop finishes again or, if they fail, repairs. A
     second rejection, or evidence no known tool produces, fails with `verification_failed`.
   * Denials: every `denied` tool error counts (an identical call the engine refuses again without
     asking counts too); at `max_denials` the loop fails with `blocked`, `data.reason` `denied`.
6. **Events the loop does not expect** in its current phase (a protocol violation) are a controller
   error, which the engine reports as `controller_failed`.

### Context management

The conversation is **append-only**: earlier messages are never rewritten. Providers check that the
history they receive is the one they produced (Anthropic's signed thinking blocks travel in `raw`
and must come back byte for byte; `tests/replace.rs` checks this through the real adapter), and
prompt caching only pays when the prefix stays the same. So instead of compacting in place:

* every tool result is truncated **once**, when it enters the history: head and tail kept, a
  `[... N bytes truncated ...]` line in between, so the start of a file and the end of a test log both
  survive;
* a tool result that arrives when the conversation is already past the cap is cut to 512 bytes (the
  attempt ends after that turn);
* when the conversation passes `max_history_bytes` the attempt ends, also in the middle of a turn
  with many calls (the remaining calls are not run, their results could not be sent); the repair
  attempt then starts a **fresh conversation** from a recap: the task, the diff of the work so far
  (`workspace.diff`, when its specification is known, truncated) and the failing check output,
  together at most half of `max_history_bytes`. This is the only point where history is dropped,
  and the workspace keeps every change;
* a model reply larger than `max_history_bytes` by itself is not kept as it is: its text is cut to
  `max_tool_result_bytes`, its calls are not run and its `raw` is not sent back, and the attempt ends
  as at the cap;
* everything else that enters the state is bounded too: the `summary` of the output and the text of
  read and diff errors (`max_tool_result_bytes`), the summary of each check result
  (`checks::MAX_SUMMARY_BYTES`, 1 KiB) and the cause recorded with a denial (`MAX_CAUSE_BYTES`,
  2 KiB). Every cut carries the `[... N bytes truncated ...]` marker and never splits a character.

The state therefore stays bounded by about the cap plus one turn; `tests/loop.rs` drives twenty
repair attempts with large tool outputs and checks it stays under twice `max_history_bytes`. The
schema maxima (1 MiB per result, 6 MiB of history) are chosen so that the chat request and twice
the history (the state at its bound) plus one result fit the protocol's 16 MiB line limit, for a
host or worker that carries them over a pipe.

**Repository text in the harness's tags.** File contents, check output, diffs and the host's
context are data, but they sit inside the tags of the loop's own messages. Text that would open or
close one of those tags (`context`, `file`, `check`, `diff`, `changes`, exactly these names in any
letter case) has its `<` written as `&lt;`; other markup, such as `<files>` or HTML in a source
file, is left alone. Paths and check names in attributes are escaped and always one line.

### Determinism

Every decision depends only on the input, the state and the event. `tests/loop.rs` records every
`DecideCall` of a run (directly and through an engine) and replays them against a fresh controller:
the decisions are identical. A new controller instance, or a new engine over the same store,
continues a run where it stopped.

## The reviewer

### Options (`review-options.schema.json`)

| Option | Default | Meaning |
|---|---|---|
| `model` | `reviewer` | The model role. |
| `system`, `instructions` | | As for the loop. |
| `tools` | `workspace.read`, `workspace.list`, `workspace.search`, `workspace.diff`, as far as known | Offered besides `review.submit`; effects must be `fs.read` only (or within `allow_effects`). |
| `allow_effects` | `[]` | Further effect classes offered tools may declare. **Unsafe**: see below. |
| `max_turns` | 30 | Model turns in all; then the review ends (see below), `data.reason` `max_turns`. |
| `max_tool_result_bytes` | 16384 (256 to 1 MiB) | Size cap of one tool result and of the change text. |
| `max_history_bytes` | 524288 (4 KiB to 6 MiB) | Past it the review ends, `data.reason` `history`; the first message takes at most half of it. |
| `max_tokens`, `model_options` | 16000, none | As for the loop. |
| `max_corrections` | 2 | Rounds in which an invalid submission is sent back to the model. |

### Input and flow

`{"task", "context"?, "changes"?, "from"?, "paths"?}`: `changes` is a diff as text; `from` is a
revision, and the first action is then `workspace.diff {"from": from}`; `paths` are read first.
When that diff fails, the review fails with the tool's error code, `data.path` `/from` and the
error as `data.cause`: a review of an error message would say nothing about the changes. Revisions
belong to the run that made them (directory workspaces keep one object store per run), so `from`
can name the base of the reviewer's own workspace but not a revision of another run; to review
what a coding run changed, pass its verified diff as `changes` (recorded in
`docs/missing-primitives.md`). The first message holds the task, the context, the changes and the
files of `paths`, in tags whose names repository text cannot open or close (as in the loop), and
takes at most half of `max_history_bytes`. The
model ends by calling the pseudo-tool `review.submit` (offered, never dispatched) with
`{"summary", "findings": [{"path", "line", "end_line"?, "severity": critical|major|minor|info, "title",
"detail", "suggestion"?}]}` (`review-output.schema.json#/$defs/Submission`, inlined as its input
schema).

A submission is validated against the schema, then every location is checked with
`workspace.read {"path", "start_line": 1, "end_line": 1}`, one read per distinct path, using
`total_lines`: the file must exist and be text, `line` and `end_line` must lie within it and
`end_line` must not precede `line`. A line number written as a whole float (`2.0`, which JSON
Schema accepts as an integer) is checked as that integer and reported as one; numbers past 2^53 - 1
break the schema. Problems go back as an error `tool_result` listing each finding, and the model
resubmits the whole list, at most `max_corrections` times (schema violations and location problems
share the count). After that, findings whose locations are still invalid move to `unverified` with
the problem, and a submission that still breaks the schema ends the review with `data.reason`
`invalid_submission`. The `finish` output is `{"summary", "findings", "unverified"}`
([`schema/review-output.schema.json`](schema/review-output.schema.json)). A model that ends its
turn without submitting is reminded twice; then the review ends with `data.reason`
`no_findings_submitted`.

**How a review ends when it cannot go on** (`max_turns`, `history`, `no_findings_submitted`,
`invalid_submission`): if a submission was already checked and sent back for corrections, the
review finishes with it (its valid findings in `findings`, the others in `unverified` with their
problems), so a review whose turns run out during a correction still reports what it verified.
Otherwise it fails with `blocked` and that `data.reason`. `refusal` and model errors fail as in
the loop. A file over the read tool's limit has no line count; its locations are accepted when the
file exists. The error of a location read is cut to 2 KiB before it enters a problem.

A path that cannot name a file of the workspace is invalid without any read: absolute paths, drives
(`C:`), backslashes, `..` components, control characters and paths over 1 KiB
(`review::path_problem`). At most `MAX_CHECKED_PATHS` (64) distinct files are read per submission;
findings in further files are invalid ("not checked"). A reply larger than `max_history_bytes` is not
kept and its calls (a submission included) are not handled: the review fails with `blocked`,
`data.reason` `history`, as it does when the conversation passes the cap, also in the middle of a turn
with many calls (with the checked submission, if there is one, as above).

### Guarantees and how they are enforced

The reviewer is read-only through four independent layers; `tests/review.rs` exercises them.

1. **Controller refusal.** `Review::build` refuses to offer a tool whose specification declares an
   effect other than `fs.read`, and a call to a tool that is not offered is answered locally with an
   error result; nothing is dispatched. The tools the reviewer dispatches on its own are held to the
   same rule: building fails when `workspace.read` (the `paths` reads and the location checks)
   declares another effect, and `from` fails when `workspace.diff` does. `ReviewAgent` takes its
   tools from `Toolbox::fs_read_tools()` (`workspace.read`, `.list`, `.search`, `.diff`: the tools
   that only read the workspace's content), not from a list of names.
2. **Grants.** `ReviewAgent` runs with workspace and run grants `fs.read` only.
3. **Policy.** `ReviewAgent`'s policy denies `fs.write` and `exec`, allows `fs.read` and denies the
   rest.
4. **Engine intersection.** The engine checks every tool action against the grants and the policy
   whatever the controller proposes. A reviewer built with `allow_effects` that offers
   `workspace.apply_patch`, under a policy that allows everything, is still denied by the grants.

`allow_effects` removes layer 1 only; use it for reviewers that may run, say, a linter in a sandbox,
and keep the grants and the policy tight.

## RepoContext

A `ContextBuilder` for canonical chat requests: it appends to `system` (after a blank line) a
`<repository_context>` section that says it is repository content to be treated as data, holding a
`<repository_map>` (the workspace's paths in sorted order with their sizes, `(link)` for a link and
`(executable, N bytes)` for an executable file, as the workspace lists them, so a directory
workspace's ignore rules apply; bounded by `max_entries`, default 500, at most 100 000, and
`max_map_bytes`, default 32 KiB) and one `<project_rules path="...">` element per rules file that
exists (`AGENTS.md`, `CLAUDE.md`, `.reins/rules.md` by default; each cut to `max_rule_bytes`, default
16 KiB). The map comes from one bounded listing with metadata (`Workspace::list_entries`): no file is
opened for it. When the repository has more paths than `max_entries`, the map ends with
`[... more paths not shown ...]` and its tag says `truncated="true"` instead of a total. Every candidate is a `ContextItem` (source `map`, or `rule` with `ref` the path) with its
bytes, whether it was selected and why not or why truncated; `context.max_bytes` caps the selected
bytes. `context.options.repo_context` (`max_entries`, `max_map_bytes`, `max_rule_bytes`: integers;
`rules`: an array of paths) overrides the builder per run; another member, or a member of the wrong
type, fails the model call with `validation_failed` (`data.path` the member). Arguments that are not
a canonical `ChatRequest`, and runs without a workspace, pass unchanged with no items.

**Hostile repositories.** Rules files are written by whoever wrote the repository, so the section
never trusts them: text that would open or close one of its tags (`repository_context`,
`repository_map`, `project_rules`, any letter case) has its `<` written as `&lt;`, so a rules file
cannot end the data section and continue as the harness; paths in the map are escaped and always one
line. A rules file that is not UTF-8 is left out (`not UTF-8 text`). Nothing in the files fails the
model call: a rules file that is a link is followed inside the workspace (at most 8 links); a link
that leads out of it, a loop, or a link to a path that is no file there becomes an unselected item
with the reason, as does a rules file the workspace refuses; a failed listing leaves the map out the
same way. Named pipes and other special files are not workspace content: neither the map nor the
rules ever open one. The map is sorted and deduplicated whatever the workspace returns, so the same
files always give the same section.

**Stability** (revision 1.4): the section describes the workspace at its base revision (its content
when the run opened it), read with `Workspace::list_entries` and `Workspace::read_at` at that
revision. The model's own edits never change it, so every model call of a run sends the same system
prompt and a provider's prompt cache keeps working. A third-party workspace that implements only the
trait's required methods reaches no revision but its current one: once its content changed, it is
described as it is at the call, as before.

## The agents (feature `tools`)

`CodingAgent::builder(model, state_dir)` and `ReviewAgent::builder(model, state_dir)` build an
`Agent` from parts and stay thin: `agent()` gives the `Agent`, and through it the engine and every
host operation.

| | `CodingAgent` | `ReviewAgent` |
|---|---|---|
| Model role | `coder` | `reviewer` |
| Workspace | disposable copy of the repository (`DirWorkspaces`) | local, over the repository (nothing writes) |
| Grants | `fs.read`, `fs.write`, `exec` | `fs.read` |
| Policy | allow what the grants permit | deny `fs.write` and `exec`, allow `fs.read`, deny the rest |
| Tools | every `reins-tools` tool, with a `check` tool (detection on without explicit profiles) | `workspace.read`, `workspace.list`, `workspace.search`, `workspace.diff` |
| Controller | `Repair` + the preset, via `configure` | `Review` |

Both take `role`, `executor` (its available isolation levels become the agent's), `store` (artifacts
go there too), `policy`, `grants`, `workspace_kind`, `max_steps`, `context` (e.g. `RepoContext`),
`tool` (adds a tool or replaces the toolbox's tool of that name), `observer`, `clock` and `ids`.
`start(task, repo)` returns a `reins_core::agent::Run`. `CodingAgent::diff(&run, &result)` fetches
`result.diffs[0]` as a `reins_tools::VerifiedDiff`; the host applies it to its checkout with
`apply_to`, which writes only when every touched file still has the content the diff was made from.

**Per-task verification.** `Verify::detected_tests()` selects the `*.test` profiles `reins-tools`
detects in each task's repository. `CodingAgent::start` adds the detected names to the run's own
controller options (`checks`, after the agent's) and to its gate, and starts the run with
`Agent::start_with(task, StartOptions::new().with_controller_options(..).with_require(..))`
(revision 1.4): the agent's controller is a run-aware factory (`Repair::configure` sets
`AgentConfig::controller_factory` and `controller_options`), so each run's loop is built from its own
options. The task's input is passed unchanged. A detecting preset given to the loop
(`.repair(Repair::new().verify(Verify::detected_tests()))`) moves to the agent, since only the
agent knows each task's repository; the loop's checks add to the agent's preset in either order.

**Shutting down.** `agent.agent().shutdown().await` (`reins_core::agent::Agent::shutdown`) stops the
engine's tasks and releases the leases of its runs at once, also while `Run` handles are held, so
another process over the same store takes them over without waiting for a lease to expire
(`tests/exit.rs` does this). Afterwards the agent and its handles start, resume and answer nothing
(`internal`, "the engine has shut down"). A run that waits for an approval holds no lease anyway, so
another process can answer it at once even when the first one just dies.

## Tests

All offline and deterministic; the engine-level tests need `python3` (they fail without it unless
`REINS_SKIP_PYTHON_TESTS=1`). The files that use the agents (`adversarial`, `adversarial_review`, `context`,
`exit`, `live`, `recorded`, `replace`, `review`) declare `required-features = ["tools"]` in `Cargo.toml`, so
`cargo test -p reins-coding --no-default-features` builds and runs the others.

| File | What it covers |
|---|---|
| `tests/loop.rs` | Every branch of the loop through direct `decide` calls: baseline, repair, blocked after the last repair, no checks, `max_turns`, `max_tokens` continuation, refusal, model errors, unknown and invalid tool names, each kind of tool error, denials, truncation, `raw` round trip, the history cap and the recap, the verification gate, input errors, state bound, replay of recorded decide calls (direct and from an engine), restart with a new controller and with a new engine, `configure` turning the agent's `verify` into checks. |
| `tests/exit.rs` | A Python repository with a failing test: search, read, a wrong patch, the real failing output in the repair message, the right patch; a verified diff, passing evidence at the candidate revision, the checkout unchanged until the host applies the diff. A host that denies every patch (the patch tool never runs, the run's workspace keeps the bug); an approval answered by a second agent after the first shut down with `Agent::shutdown` while the run's handle was held (the stopped agent refuses the answer), without moving the clock (the patch runs once); detected tests per repository (in each run's controller options, not its input), also when the preset is given to the loop; a run started the old way, with the checks in its input, still works. |
| `tests/replace.rs` | The same scenario with the scripted provider, `AnthropicProvider` and `OpenAiProvider` against a local mock server, a `ReplayProvider` of the first run, and a custom `workspace.search`: the same diff revision and evidence each time; the signed thinking block comes back unchanged. |
| `tests/review.rs` | The reviewer through `ReviewAgent` (a wrong line corrected, a proposed patch refused locally, only `fs.read` tools run, files unchanged; `allow_effects` stopped by the grants; a review `from` the base revision of another run over the same repository shows that run's change, one `from` a revision no run has fails with `not_found`) and every other branch through direct calls. |
| `tests/context.rs` | `RepoContext`: the section, items, bounds, `max_bytes`, run options, other requests, and through `CodingAgent`; the system prompt stays the same while the model edits files (base revision); the map opens no file. |
| `tests/schema.rs` | The schemas compile and match the files; bad options name the member; outputs follow their schemas; the registered factories build from options and refuse bad ones. |
| `tests/adversarial.rs` | A hostile or broken model through direct `decide` calls, every request checked against what a provider accepts (`tests/support/driver.rs`): unknown, pseudo and misspelled tool names, arguments that are not objects, duplicate and empty call identifiers, empty replies, enormous text and tool outputs (state bounded, cuts marked), Unicode, a model that never stops calling tools or only hits `max_tokens`, refusals, model errors, replay. Through an engine over directory workspaces: a host that allows everything, one that defers then denies, a policy that denies every write, expired and invalidated approvals, `stale_revision`, the step budget, failing fallbacks, Unicode and binary files, a malformed `checks` input. Also: a call without an identifier drops `raw`; a large opening and a recap under a small history cap; a check that cannot run stops the loop; repository text cannot close the messages' tags; a check whose tool comes from an `Extensions` resolver, through `register` (stops loudly), through `register::builtin` and through `register_run_aware` (runs the right check, also when only the gate names it). |
| `tests/adversarial_review.rs` | Only read-only tools are ever dispatched, whatever the model asks; an unsafe `workspace.read` or `workspace.diff`; every way to break the submission schema; missing files, lines past the end, paths outside the workspace; the cap on files read; a reviewer that never submits; enormous replies and errors (a failing `from` diff fails the review, a location read error is cut); many calls in one turn; replay; prompt injection in `AGENTS.md` under a policy that allows everything; line numbers as whole floats; a checked submission ending a review that cannot go on; a large opening under a small history cap; changes and files that try to close the first message's tags. |
| `tests/adversarial_context.rs` | `RepoContext` on 20 000 files (no file opened, bounded bytes), huge, binary and cut rules files, links out of the root and in a loop (listed as links; as rules files, unselected with the reason), a directory as a rules file, a failing listing, named pipes as rules files, directly and through a link (never waited on: not workspace content, the link unselected), a named pipe called `.gitignore` (the walk, the map and test-profile detection never wait on it; with the feature `tools`), tags and file names that try to close the section, out-of-order listings, stability across calls and edits, a workspace that cannot read its base revision, provenance items, run options of the wrong type. |
| `tests/adversarial_options.rs` | Every option of both controllers at its bounds and with values of the wrong type through the `register()` factories, duplicate checks, and an engine refusing to start with bad options (`data.path` `/config/controller/options/...`, the factory's error as `data.cause`). |
| `tests/crash.rs` | The store fails, and separately crashes, at every write of a short loop run (approval, patch, checks); a fresh engine with fresh controllers finishes it: the same result, the patch applied once, the checkout untouched, every decision replayed identically. |
| `tests/live.rs` | One smoke test against the Anthropic API with the adapter's default model; `#[ignore]` and a no-op without `ANTHROPIC_API_KEY`. |
| `tests/recorded.rs` | The loop against a recorded model, offline: a sequential `ReplayProvider` answers the run's model calls from `tests/fixtures/repair.jsonl` while the tools, the checks and the verified diff run for real, and every recorded call is used; an empty replay fails the run with `replay_miss`; the committed recording is scrubbed (model `recorded-model`, no temporary path, key-shaped string, bearer token or e-mail address). `write_recorded_repair` (ignored) rewrites the fixture. |

## Limits and open items

* The loop learns the tool specifications at construction. With `register_run_aware` (revision 1.4)
  that construction happens per run, from the tools the engine resolved and the run's
  `verify.require`; through `register` alone it is the engine's static tools, and per-run tools need
  an `Extensions` resolver with `register::builtin`. A worker serving the loop over the wire reads
  the same from `run_info` (capability `run_info`).
* The reviewer's `from` only names revisions of its own run; hosts pass another run's diff as
  `changes`.
* `ReplayProvider` replays these runs in order (`sequential`), not by request digest: the check
  output in the conversation contains timings (`Ran 2 tests in 0.001s`), so requests differ between
  runs.
* The reviewer reports locations in the workspace's current files; it does not map lines of the
  diff under review to lines of the files.
* Images and documents are not part of the canonical chat request, so the loop is text only.
* The prompts are short and model-neutral; they are a starting point, replaceable with `system`.
