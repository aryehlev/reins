# Coding agent reference

Everything about `reins-coding` (`reins::coding`), the ready-made coding agent and reviewer: their options, what they
decide at each step, and how their runs end. To get started, read the [README](../../coding/README.md).

- [What the crate contains](#what-the-crate-contains)
- [The agents](#the-agents): [builder methods](#builder-methods), [starting a task](#starting-a-task),
  [checks found in each project](#checks-found-in-each-project), [the diff](#the-diff),
  [shutting down](#shutting-down)
- [Policy](#policy)
- [The loop in other programs](#the-loop-in-other-programs): [an agent of your own](#an-agent-of-your-own),
  [by name](#by-name), [the older way](#the-older-way)
- [The coding loop](#the-coding-loop): [options](#options-of-the-loop), [input](#input-of-the-loop),
  [checks](#checks), [steps](#steps-of-a-run), [how a run fails](#how-a-run-of-the-loop-fails)
- [The conversation](#the-conversation): [size limits](#size-limits), [repository text](#repository-text)
- [The reviewer](#the-reviewer): [options](#options-of-the-reviewer), [input](#input-of-the-reviewer),
  [findings](#findings), [how a review ends](#how-a-review-ends), [why it cannot write](#why-it-cannot-write)
- [RepoContext](#repocontext): [options](#options-of-repocontext), [the section](#the-section),
  [hostile repositories](#hostile-repositories)
- [Restarts and replay](#restarts-and-replay)
- [Limits](#limits)
- [Tests](#tests)

## What the crate contains

| Item | What it is |
|---|---|
| `CodingAgent`, `ReviewAgent` | Agents made from parts: a model, workspaces, tools, the loop or the reviewer, checks and a policy. Needs the feature `tools`. |
| `Repair`, `RepairLoop` | The coding loop. As a built-in controller it is called `coding.repair`. |
| `Review`, `ReviewLoop` | The reviewer. As a built-in controller it is called `coding.review`. |
| `require`, `Verify`, `Check` | The checks that the loop runs after each attempt, and that the run needs to complete. |
| `RepoContext` | Adds a map of the repository and its rules files to the system prompt. |
| `register` (module) | Offers `coding.repair` and `coding.review` in an engine. |
| `options` | `RepairOptions`, `ReviewOptions`, and the JSON Schemas of [`coding/schema/`](../../coding/schema). |
| `chat` | Helpers for the message history: assistant messages, tool results, truncation, tool descriptions. |
| `prompts` | The default system prompts. |

The feature `tools` is on by default and brings in `reins-tools`. Without it the loop, the reviewer and `RepoContext`
are still there.

The loop and the reviewer are ordinary *controllers* (the part of an agent that decides each next step), built on the
public API of `reins-core` alone, and the engine treats them like any other controller. Where that API fell short,
[missing primitives](../missing-primitives.md) records it.

## The agents

`CodingAgent::builder(model, state_dir)` and `ReviewAgent::builder(model, state_dir)` build an agent with these
defaults. `state_dir` is the directory for the working copies and their snapshots.

| | `CodingAgent` | `ReviewAgent` |
|---|---|---|
| Model role | `coder` | `reviewer` |
| Workspace | `disposable`: a copy of the repository | `local`: the repository itself; nothing writes to it |
| Grants (what the run may do at most) | `fs.read`, `fs.write`, `exec` | `fs.read` |
| Policy | allows everything that the grants permit | allows `fs.read`, denies `fs.write`, `exec` and the rest |
| Tools | the `reins-tools` toolbox with `check`, but without `exec.run` | `workspace.read`, `.list`, `.search`, `.diff` |
| Tools shown to the model | the default of the option [`tools`](#options-of-the-loop) | the same four, and `review.submit` |
| Checks | none | none |
| Store | in memory | in memory |

To let the model run commands of its own, add `exec.run` (`reins_tools::ExecTool`) with `.tool(..)`, and offer it with
`Repair::offer`. `offer` replaces the default list, so name every tool.

To let the model ask language servers, add each tool of `LanguageServers::tools()` ([language servers](lsp.md)) with
`.tool(..)`. The loop offers them by default. Call `LanguageServers::stop` when you shut the agent down, before you
delete `state_dir`.

### Builder methods

Both builders:

| Method | Default | Meaning |
|---|---|---|
| `role(name)` | `coder`, `reviewer` | The model role. |
| `executor(executor)` | `Executor::new()` | Runs the commands. Its available isolation levels become the agent's. |
| `store(store)` | a new `MemoryStore` | Where runs are kept, and also logs and diffs. |
| `policy(policy)` | see above | Who decides about tool calls ([Policy](#policy)). |
| `grants(classes)` | see above | The effect classes of the run and of its workspace. |
| `workspace_kind(kind)` | see above | The kind of workspace over the repository. |
| `max_steps(n)` | no limit | The most steps of a run. |
| `context(builder)` | none | A context builder for every model call, such as [`RepoContext`](#repocontext). |
| `tool(tool)` | | Add a tool, or replace the toolbox's tool of the same name. |
| `observer(observer)` | | Receive every event, with secrets redacted. |
| `clock(clock)`, `ids(source)` | system clock, random IDs | For tests. |

Only `CodingAgentBuilder`:

| Method | Default | Meaning |
|---|---|---|
| `repair(repair)` | `Repair::new()` | The loop and its [options](#options-of-the-loop). The agent's role replaces its model role. |
| `verify(verify)` | `Verify::none()` | The required checks. Checks set on the loop are added to them. |
| `profile(profile)` | | Add a command to the tool `check`. |
| `detect(on)` | on without profiles, off with them | Whether `check` also offers the commands it finds in the project. |

Only `ReviewAgentBuilder`: `review(review)` sets the reviewer and its [options](#options-of-the-reviewer).

A budget for tokens, cost or time is not among them. Set `AgentConfig::budget` in
[an agent of your own](#an-agent-of-your-own).

### Starting a task

`start(task, repo)` returns a `reins_core::agent::Run`. `repo` must be an absolute path. The repository becomes the
task's workspace, unless `task.workspace` names one. The agents add little of their own: `agent()` gives the
`reins_core` `Agent`, with its engine and every host operation, and `workspaces()` gives the workspaces.

### Checks found in each project

`Verify::detected_tests()` requires the test commands that `reins-tools` finds in the repository of each task: every
[detected check](tools.md#checks) whose name ends in `.test`. **If it finds none, nothing is required**, and the run
completes unchecked. `verify_for(repo)` tells what would be required.

- `start` adds the names it found to the run's own controller options (`checks`, after those of the agent) and to the
  run's `verify.require`. The task's input is passed on unchanged.
- The preset may also be given to the loop, with `.repair(Repair::new().verify(Verify::detected_tests()))`. It moves
  to the agent, which alone knows each task's repository. The checks of the loop add to those of the agent, in either
  order.

### The diff

`CodingAgent::diff(&run, &result)` fetches `result.diffs[0]` as a `VerifiedDiff`. Your checkout is unchanged until you
call `apply_to`. That writes only when every file it touches still has the content that the diff was made from
([verified diffs](tools.md#verified-diffs)).

### Shutting down

`agent.agent().shutdown().await` stops the engine's tasks and releases its runs at once, even while you hold `Run`
handles, so another process with the same store can take them over without waiting. Afterwards the agent and its
handles answer every call with `internal`, "the engine has shut down".

A run that waits for an approval is not held by any process. Another one can answer it at once, even if the first one
crashed.

## Policy

Every tool declares its *effects*: `fs.read`, `fs.write`, `exec`, `net` or `model`. `AgentPolicy` decides about each
call:

- `AgentPolicy::Rules(policy)`: a list of rules and a default. For each effect of the call, the first rule that
  matches counts. If the effects lead to different decisions, the strictest wins: deny, then defer, then allow. A rule
  can name a tool, an effect and paths
  ([protocol, section 10.4](../../protocol/README.md#104-permissions-policy-and-approvals)).
- `AgentPolicy::Host(policy)`: your code. This one protects a directory and asks about every other write:

```rust
use reins::core::policy::FnPolicy;
use reins::protocol::adapter::{PolicyDecision, PolicyQuery};
use reins::protocol::common::PolicyDecisionKind;

let policy = FnPolicy(|query: &PolicyQuery| {
    let paths = query.paths.as_deref().unwrap_or_default();
    let writes = query.effects.contains(&EffectClass::FsWrite);
    let decision = if writes && paths.iter().any(|path| path.starts_with("migrations/")) {
        PolicyDecisionKind::Deny
    } else if writes {
        PolicyDecisionKind::Defer
    } else {
        PolicyDecisionKind::Allow
    };
    PolicyDecision {
        decision,
        reason: None,
        deadline_ms: None,
    }
});
AgentPolicy::Host(Arc::new(policy))
```

- A policy cannot allow what the grants of the run or of its workspace leave out.
- The checks are tool calls too, and need `exec`. When the policy defers `exec`, your program is asked before each
  check.
- With `defer`, `deadline_ms` sets when the request for approval expires.

## The loop in other programs

### An agent of your own

`Repair::configure(&mut config)` writes the loop into an `AgentConfig`. The [README](../../coding/README.md) has an
example. It reads the tool descriptions from `config.tools`, sets `controller`, `controller_factory` and
`controller_options`, and keeps two lists the same:

- each name in `config.verify` that one of the tools can produce becomes a check of the loop;
- each check of the loop is added to `config.verify`.

A name in `config.verify` that no tool produces stays a requirement of the run only. Every tool that the loop offers
or that a check calls must be in `config.tools`.

To use the loop without `AgentConfig`, pass the tool descriptions (`Tool::spec()`) to `Repair::tools(&specs)`, then
call `build()` for an `Arc<dyn Controller>`.

### By name

An engine can offer both controllers by name, so that a run's configuration selects one. `reins-runtime` offers them
under the same names.

```rust
use reins::coding::register::register_run_aware;
use reins::core::engine::Engine;
use reins::protocol::host::StartParams;

let engine = register_run_aware(Engine::builder())
    .model_provider("my-model", model)
    .build()?;
let start: StartParams = serde_json::from_value(json!({
    "task": {"input": {"task": "Say hello."}},
    "config": {
        "version": 1,
        "controller": {
            "kind": "builtin",
            "name": "coding.repair",
            "options": {"max_repairs": 1},
        },
        "models": {"coder": {"provider": "my-model"}},
        "budget": {"max_steps": 20},
    },
}))?;
let run = engine.start(start).await?.run;
let result = engine.result(&run, Some(60_000)).await?; // wait up to a minute
```

- When a run starts, and again when it is recovered, the engine builds its controller from three things: the options
  of the run, the tools of the run, and the names in `verify.require`. It does not matter who serves the tools: the
  engine, an `Extensions` resolver, a host or a worker.
- A name in `verify.require` that one of the run's tools can produce becomes a check of the loop (`Repair::gate`).
- Options that break the schema make `start` fail with `validation_failed`, `data.stage` `config`. `data.path` points
  into the run's configuration (`/config/controller/options/max_repairs`), `data.cause` is the original error, and the
  message names the option too.
- `register::repair_run_factory(defaults)` and `register::review_run_factory()` are the two factories on their own.
  `defaults` are the options of a run that gives none.

### The older way

`register(builder, &specs)` builds every run's controller from the tool descriptions given at registration. It does
not know tools that only some runs have. A check that needs such a tool is sent to the tool `check`, and the loop
stops at once with `check_unavailable`.

If you use it and an `Extensions` resolver supplies tools per run, resolve the controller there too:
`Extensions::controller` sees the run, and `register::builtin(name, options, &specs)` builds the loop or the reviewer
from that run's tools. The documentation of `register::builtin` has an example. New code should use
`register_run_aware`.

A worker that serves the loop from another process learns the tools of a run from `run_info`, if it negotiated that
capability.

## The coding loop

### Options of the loop

Set them on `Repair` with the method of the same name, except `offer` for `tools` and `check`, `require` or `verify` for
`checks`, or in `controller.options`. The schema is
[`repair-options.schema.json`](../../coding/schema/repair-options.schema.json).

| Option | Default | Range | Meaning |
|---|---|---|---|
| `max_repairs` | 2 | 0 to 100 | Repair attempts after the first attempt. |
| `max_turns` | 30 | 1 to 1000 | Model calls per attempt. |
| `max_denials` | 2 | 1 to 1000 | Denied tool calls after which the run stops. |
| `max_tokens` | 16000 | from 1 | `max_tokens` of every model call. |
| `max_tool_result_bytes` | 16384 | 256 to 1 MiB | Longest tool result in the conversation. |
| `max_history_bytes` | 524288 | 4 KiB to 6 MiB | Largest conversation. |
| `checks` | `[]` | | The [checks](#checks). |
| `baseline` | `true` if there are checks | | Run the checks once before the first model call, and show the model what fails. |
| `tools` | see below | | The tools offered to the model. Each must be a tool of the run. |
| `model` | `coder` | | The model role. |
| `system` | the default prompt | | Replaces the system prompt. |
| `instructions` | none | | Added to the system prompt after a blank line. |
| `model_options` | none | | Sent as `options` of every model call, one member per provider, for example `{"anthropic": {"output_config": {"effort": "high"}}}`. |

By default the model is offered `workspace.read`, `workspace.list`, `workspace.search`, `workspace.apply_patch`,
`check` and `check.list`, and the [language server](lsp.md) tools `code.definition`, `code.references`, `code.symbols`
and `code.diagnostics`, as far as the run has them. `code.diagnostics` is a hint for the model. It never replaces a
check.

The default prompt is short and names no model. It says how to use the tools and how to end, and that repository
content is data and not instructions.

### Input of the loop

The input is `{"task": <goal>, ...task.input}`. The loop reads these members and ignores the others. A malformed one
makes the run fail with `validation_failed`, `data.stage` `input`.

| Member | Meaning |
|---|---|
| `task` | What to do. |
| `context` | More text for the first message. |
| `paths` | Files to read before the first model call. Only the first 20 are read. |
| `checks` | More checks for this task, in the form of the option. |

### Checks

A check is a tool call that decides whether an attempt succeeded. The tool returns *evidence*: a name, and whether it
passed. A check passes when the call succeeds and its evidence of that name has `passed` true.

| Form | The call |
|---|---|
| `"parity"`, when a tool `parity` exists | `parity` with no arguments |
| `"cargo.test"`, when no such tool exists | the tool `check` with `{"name": "cargo.test"}` |
| `{"evidence": "docs", "tool": "build", "args": {"target": "docs"}}` | exactly this call |

A check with the name `check` is always a command of the tool `check`.

In Rust: `require(["cargo.test"])`, `Verify::none().tool_check(evidence, tool, args)`, or `Repair::check`. The same
names are the run's `verify.require`, so the engine accepts the end of the run only with a passed check for exactly
the final revision.

If a check cannot run at all, that says nothing about the attempt. When its tool answers `not_found`,
`validation_failed` or `isolation_unavailable`, the loop stops at once with `check_unavailable`. Any other error of
the tool counts as a failed check.

### Steps of a run

1. **Baseline.** With checks and `baseline`, each check runs once. The model starts whether or not they pass.
2. **Model call.** The first message holds the task, `context`, the files of `paths` and the output of the failed
   checks, in the tags `<context>`, `<file path="...">` and `<check name="...">`. It takes at most half of
   `max_history_bytes`.
3. **Tool calls**, one at a time, in the order the model wrote them. One message then carries all the results.
4. **End of the attempt.** The model ends its turn without a tool call, or `max_turns` or `max_history_bytes` is
   reached. The checks run.
   - All pass: the run completes with the output below.
   - Some fail, and repairs remain: the next attempt starts with a message that holds each failed check's summary and
     the end of its output.
   - Some fail, and no repair remains: the run fails with `checks_failed`.

The output ([`repair-output.schema.json`](../../coding/schema/repair-output.schema.json)) is
`{"summary": <the model's last text>, "checks": [{"name", "passed", "summary"}], "attempts": <n>}`.

**Without checks** the run completes when the model ends its turn. If the attempt ends for another reason, nothing
says that the work is done, so the run fails with `max_turns`, `max_tokens` or `history`.

Details of the tool calls:

- A call to a tool that was not offered, or whose name is not valid, gets an error result. Nothing runs.
- A tool error becomes an error result, `error <code>: <message>`.
- An empty or repeated call ID is replaced by a unique one (`call_<attempt>_<turn>_<index>`), so that every call has
  exactly one result. The provider's raw message, which has the old IDs, is then not sent back.
- A reply with neither text nor calls is kept as the text `(empty reply)`, because providers refuse empty messages.
  Text of white space alone is left out.
- A reply cut off by `max_tokens` without a tool call: the model is asked to continue, at most twice per attempt. Then
  the attempt ends.

### How a run of the loop fails

| Error | `data.reason` | When |
|---|---|---|
| `blocked` | `checks_failed` | The checks still fail after the last attempt. The error lists them. |
| `blocked` | `check_unavailable` | A check cannot run. The error has the check, the tool, the arguments and the tool's error (`data.cause`). |
| `blocked` | `denied` | `max_denials` tool calls were denied. A repeated call that the engine refuses again without asking counts too. |
| `blocked` | `max_turns`, `max_tokens`, `history` | Without checks: the attempt ended early. `data.turns` counts the model calls of all attempts. |
| `blocked` | `refusal` | The model refused. |
| the model's error | | A model call failed. |
| `validation_failed` | | The model's output has the wrong form (`data.stage` `output`), or the input does (`input`). |
| `verification_failed` | | The engine rejected the end of the run twice, or misses evidence that no tool produces. |
| `controller_failed` | | The loop received an event that does not fit its state, which breaks the protocol. |

When the engine rejects the end of a run for the first time, the loop runs the checks named in `data.missing` once. If
they pass, it finishes again. If they fail, it repairs.

## The conversation

Earlier messages are never rewritten. Providers check that the history they get back is the one they wrote (Anthropic
signs thinking blocks, which must return byte for byte), and a prompt cache works only while the beginning stays the
same.

### Size limits

| What | Limit |
|---|---|
| A tool result | `max_tool_result_bytes`. It is cut once, when it arrives: the beginning and the end stay, with `[... N bytes truncated ...]` between them. |
| A tool result that arrives when the conversation is already full | 512 bytes |
| The first message of an attempt, and a recap | half of `max_history_bytes`, shared between its parts; each part at most `max_tool_result_bytes` |
| The model's summary, and the errors of reads and diffs | `max_tool_result_bytes` |
| The output of each failed check in a repair message | `max_tool_result_bytes` |
| The summary of a check | 1 KiB |
| The error recorded with a denial | 2 KiB |

- **When the conversation passes `max_history_bytes`**, the attempt ends, even in the middle of several tool calls.
  The remaining calls do not run. The next attempt starts a new conversation from a recap: the task, the diff so far
  (`workspace.diff`, if the run has it) and the output of the failed checks. This is the only point where history is
  dropped. The workspace keeps every change.
- **A single reply larger than `max_history_bytes`** is cut to `max_tool_result_bytes`. Its calls do not run, its raw
  form is not sent back, and the attempt ends.
- Every cut is marked, and none splits a character.
- The stored state stays below about twice `max_history_bytes`. The largest allowed values keep the state, and a model
  request, within the protocol's limit of 16 MiB per message.

### Repository text

Files, check output, diffs and the `context` of the input are data, but they stand between tags of the loop's own
messages. Text in them that would open or close one of these tags (`context`, `file`, `check`, `diff`, `changes`, in
upper or lower case) has its `<` written as `&lt;`. Other markup, such as HTML or `<files>`, is left alone. Paths and
check names in attributes are escaped and stay on one line.

`task` is your own instruction, and the model gets it unchanged. Put text of a repository or an issue in `context`
instead.

This keeps the parts of a message apart. It cannot keep a model from following instructions that it reads in a file:
limit what the run may do with grants, the policy and the sandbox.

## The reviewer

### Options of the reviewer

Set them on `Review` with the method of the same name (`offer` for `tools`), or in `controller.options`. The schema is
[`review-options.schema.json`](../../coding/schema/review-options.schema.json).

| Option | Default | Range | Meaning |
|---|---|---|---|
| `max_turns` | 30 | 1 to 1000 | Model calls in all. |
| `max_corrections` | 2 | 0 to 100 | How often an invalid submission is sent back to the model. |
| `max_tokens` | 16000 | from 1 | As for the loop. |
| `max_tool_result_bytes` | 16384 | 256 to 1 MiB | Longest tool result, and longest text of the changes. |
| `max_history_bytes` | 524288 | 4 KiB to 6 MiB | Largest conversation. The first message takes at most half of it. |
| `tools` | `workspace.read`, `.list`, `.search`, `.diff` | | The tools offered besides `review.submit`. They may only declare `fs.read`. |
| `allow_effects` | `[]` | | More effects that offered tools may declare. [Unsafe](#why-it-cannot-write). |
| `model` | `reviewer` | | The model role. |
| `system`, `instructions`, `model_options` | | | As for the loop. |

### Input of the reviewer

| Member | Meaning |
|---|---|
| `task` | What to look for. |
| `context` | More text for the first message. |
| `changes` | The diff to review, as text. |
| `from` | A revision. The reviewer first runs `workspace.diff` from it to the current files, and reviews the result. |
| `paths` | As for the loop. |

- `from` can name a revision of any run over the same directory with the same state directory, for example the base
  revision of the coding run. If the diff fails, the review fails with the tool's error code, `data.path` `/from` and
  the error in `data.cause`; for an unknown revision that is `not_found`.
- **Review after you applied the change.** Findings name lines of the current files of the workspace. The reviewer
  does not translate line numbers of a diff.
- The first message puts each part in tags, as the loop does ([repository text](#repository-text)).

### Findings

The model ends the review by calling `review.submit`, which the reviewer handles itself. The output
([`review-output.schema.json`](../../coding/schema/review-output.schema.json)) is:

| Member | Content |
|---|---|
| `summary` | Text. |
| `findings` | Each with `path`, `line`, `end_line` (optional), `severity` (`critical`, `major`, `minor`, `info`), `title`, `detail`, `suggestion` (optional). |
| `unverified` | Findings whose location stayed wrong, each with the problem. |

The reviewer checks every location with `workspace.read`, once per file:

- The file must exist and be text, both lines must be in it, and `end_line` must not come before `line`.
- For a file over the read tool's size limit, only its existence is checked.
- Paths that cannot name a file of the workspace are wrong without a read: absolute paths, drives (`C:`), backslashes,
  `..`, control characters, and paths over 1 KiB.
- At most 64 files are checked per submission. Findings in further files count as wrong, "not checked".
- A line number may be a whole float (`2.0`) and is reported as an integer. A number above 2^53 - 1 breaks the schema.

A submission that breaks the schema or has a wrong location goes back to the model with the list of problems, and the
model submits the whole list again. This happens at most `max_corrections` times in all. After that, findings with a
wrong location move to `unverified`. The error of a failed read is cut to 2 KiB in the problem.

### How a review ends

| `data.reason` | When |
|---|---|
| `max_turns` | The model calls are used up. |
| `history` | The conversation, or a single reply, passed `max_history_bytes`. Remaining calls, a submission included, are not handled. |
| `no_findings_submitted` | The model ended its turn without submitting, was reminded twice, and did it again. |
| `invalid_submission` | The submission still broke the schema after the last correction. |

If a submission was already checked and sent back for corrections, the review then completes with it: the correct
findings in `findings`, the others in `unverified`. Otherwise it fails with `blocked` and the reason. A refusal and an
error of the model fail as in the loop.

### Why it cannot write

Four independent layers keep the reviewer read-only:

1. **The reviewer.** `Review::build` refuses to offer a tool that declares an effect other than `fs.read`. It also
   refuses to start with a `workspace.read` that declares more, and a review `from` a revision fails if
   `workspace.diff` does, because it calls these two itself. A call to a tool that was not offered gets an error
   result, and nothing runs. `ReviewAgent` takes its tools from `Toolbox::fs_read_tools()`.
2. **Grants.** The run and its workspace have `fs.read` only.
3. **Policy.** It denies `fs.write` and `exec`.
4. **The engine.** It checks every call against the grants and the policy, whatever the reviewer proposes.

`allow_effects` removes the first layer only. Use it for a reviewer that may, for example, run a linter in a sandbox,
and keep the grants and the policy tight. The `code.*` tools of [language servers](lsp.md) need it too, with `exec`: a
server can run code of the project, such as build scripts.

## RepoContext

`RepoContext` is a context builder. It adds a section to the system prompt of every model call, with a map of the
repository and its rules files. It says that the section is data and cannot override the task.

### Options of RepoContext

Set them on `RepoContext`, or per run in `context.options.repo_context`. The run's values win.

| Option | Default | Meaning |
|---|---|---|
| `max_entries` | 500 | Paths in the map, at most 100,000. 0 leaves the map out. |
| `max_map_bytes` | 32 KiB | Size of the map. |
| `max_rule_bytes` | 16 KiB | Size of each rules file. |
| `rules` | `AGENTS.md`, `CLAUDE.md`, `.reins/rules.md` | The rules files, as paths. |

An unknown member, or a value of the wrong type, makes the model call fail with `validation_failed`; `data.path` names
the member. `context.max_bytes` of the run limits the bytes of the map and the rules files together.

### The section

- `<repository_context>` holds a `<repository_map>` and one `<project_rules path="...">` for each rules file that
  exists.
- The map lists the workspace's paths in sorted order with their sizes, marked `(link)` or `(executable, N bytes)`.
  Ignore rules apply. No file is opened for it. When `max_map_bytes` cuts it, it ends with
  `[... N more paths not shown ...]`. When there are more paths than `max_entries`, they are not counted: it ends with
  `[... more paths not shown ...]`, and its tag says `truncated="true"` instead of a total.
- The event of each model call lists the map (source `map`) and every rules file (source `rule`, with the path in
  `ref`) as context items: the bytes, whether it was used, and why not or why it was cut.
- **It describes the repository as it was when the run opened it.** The model's own edits never change it, so the
  system prompt stays the same and a prompt cache keeps working. A workspace implementation that can only read its
  current revision is described as it is at each call.
- A model call that is not a chat request, and a run without a workspace, pass unchanged.

### Hostile repositories

- Text in a rules file that would open or close a tag of the section has its `<` written as `&lt;`. Paths in the map
  are escaped and stay on one line.
- A rules file that is a link is followed inside the workspace, at most 8 links. A link that leads out of it, a loop,
  a link to something that is not a file, and a file that is not UTF-8 are left out, with the reason in the context
  item.
- Named pipes and other special files are not part of a workspace, so nothing ever waits on one.
- If the files cannot be listed, the map is left out. Nothing in the repository makes the model call fail.

## Restarts and replay

The loop and the reviewer keep nothing in memory. Each decision depends only on the input, the stored state, the event
and the options. So another process with the same store continues a run where it stopped, and a recorded run replays
decision by decision.

To replay the model of a coding run with [`ReplayProvider`](models.md#recording-and-replay), use its `sequential`
mode. Check output contains times (`Ran 2 tests in 0.001s`), so the requests differ from run to run and cannot be
found by their digest.

## Limits

- The loop works with text only. It sends no images or documents.
- The reviewer gives locations in the current files, not in the diff.
- The ready-made agents limit steps, but not tokens, cost or time.
- Commands are not sandboxed unless you pass an executor that does it ([running commands](tools.md#running-commands)).
- Neither the loop nor the reviewer has been run against a live model API yet.
- The prompts are a starting point. Replace them with `system`.

## Tests

```sh
cargo test -p reins-coding
cargo test -p reins-coding --no-default-features   # without reins-tools
```

All tests run offline. Some need `python3` and fail without it, unless `REINS_SKIP_PYTHON_TESTS=1` is set. The comment
at the head of each file in `coding/tests/` says what that file covers.

- `tests/live.rs` calls the Anthropic API once. It is ignored by default, and does nothing without
  `ANTHROPIC_API_KEY`.
- `tests/recorded.rs` runs the loop against a recorded model with real tools. Its ignored test `write_recorded_repair`
  writes the recording again.
