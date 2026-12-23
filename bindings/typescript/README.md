# Reins for TypeScript

Build a coding agent into your TypeScript program. The agent works on a copy of a project, runs your checks, asks your
program before a risky step, and returns a diff that you can verify and apply.

The package drives the [Reins](https://github.com/aryehlev/reins) runtime, a separate program named `reins-runtime`,
which it starts for you or reaches over HTTP. It is an ES module, needs Node.js 22.18 or later and has no dependencies.

## Install

Nothing is published yet. Install the runtime (this needs a Rust toolchain) and, in your project, the package from the
repository:

```sh
cargo install --locked --git https://github.com/aryehlev/reins reins-runtime
git clone https://github.com/aryehlev/reins
(cd reins/bindings/typescript && npm ci && npm run build)
npm install ./reins/bindings/typescript
```

The package starts the `reins-runtime` it finds on your `PATH`. To use another one, set `REINS_RUNTIME` to its path or
pass `runtime: { runtime: path }` to `reins.Agent`.

## Quick start

In this example a scripted model repairs a small Rust project whose test fails, so you need no key:

```sh
git clone https://github.com/aryehlev/reins && cd reins
cargo build -p reins-runtime
cd bindings/typescript && npm ci && npm run build
node examples/quickstart.ts
```

It prints these steps, and then the repaired file:

```text
check:   cargo.test failed (exit 101; 1 failed, 0 ignored, 0 passed) in 0.2 s
approve: workspace.apply_patch [ 'src/lib.rs' ]
check:   cargo.test passed (exit 0; 0 failed, 0 ignored, 1 passed) in 0.1 s
result:  completed
```

This is the agent behind it:

```ts
import * as reins from "reins";
import * as coding from "reins/coding";
import * as tools from "reins/tools";

async function fixTests(project: string, model: reins.ModelBinding): Promise<void> {
  const effects = tools.grants(tools.editing()); // fs.read, fs.write, exec
  const agent = new reins.Agent({
    model,
    tools: tools.editing(), // read, search, patch, git, run checks
    loop: coding.repair({ maxRepairs: 2 }), // the built-in loop
    verify: coding.requireEvidence("cargo.test"), // the run cannot complete unless this passes
    // Allow everything, but ask this program before a write.
    policy: reins.staticPolicy("allow", { effect: "fs.write", decision: "defer" }),
    grants: effects,
    maxSteps: 24,
  });
  try {
    const workspace = reins.disposable(project, ...effects); // the agent works on a copy
    const run = await agent.start({ goal: "Make the tests pass.", workspace });
    for await (const event of await run.subscribe(0)) {
      if (reins.isEvent(event, "evidence.recorded")) {
        console.log("check:  ", event.evidence.summary);
      } else if (reins.isEvent(event, "approval.requested")) {
        console.log("approve:", event.tool, event.paths);
        await run.resolve(event.id, reins.allow());
      }
    }
    const result = await run.result();
    console.log("result: ", result.status);
    if (result.status === "completed") {
      for (const change of result.diffs) { // empty when nothing had to change
        const diff = await run.verifiedDiff(change);
        await diff.applyTo(project); // only now does your project change
      }
    } else {
      console.log("reason: ", result.error);
    }
  } finally {
    await agent.close();
  }
}
```

The *loop* decides each next step, the *policy* says which tool calls may run, and `grants` lists the kinds of side
effect a run may have at all.

Try it on your own project with `await fixTests("path/to/project", reins.anthropic("MODEL"))`. Only a Rust project has
the check `cargo.test`; without it the run fails with "blocked: the check cargo.test cannot run". In a project with a
`package.json`, require `npm.test` instead, which runs `npm test`. The
[list of checks](https://github.com/aryehlev/reins/blob/main/docs/reference/tools.md#checks) has the other languages.

The examples below use the same three imports.

## Choose a model

The runtime calls the model provider and reads the key from its own environment, which is your program's unless you
change it. Keys never appear in a run's configuration, events or result.

**Anthropic.** The runtime reads `ANTHROPIC_API_KEY`. Nothing else is needed:

```ts
const agent = new reins.Agent({ model: reins.anthropic("MODEL"), loop: coding.repair() });
```

**An OpenAI-compatible server.** You must allow its address, and name the environment variable whose key may be sent
there. Here `url` is the base address, such as `https://llm.example.com/v1`, and the key is in `LLM_KEY`:

```ts
const agent = new reins.Agent({
  model: reins.openAI("MODEL", url, { api_key_env: "LLM_KEY" }),
  runtime: { allowEndpointKey: { LLM_KEY: url } }, // this key may go to this address
  loop: coding.repair(),
});
```

For a server without a key, leave out `api_key_env` and allow the address with `allowEndpoint: [url]`.

**Your own.** A function of your program answers. Here `generate` is your code: it takes the messages and returns text.

```ts
const model = reins.servedModel("mine", async (call) => {
  const request = reins.chatRequest(call); // the system prompt, the messages and the tools on offer
  const text = await generate(request.messages);
  // To call tools, list them in tool_calls and set stop to "tool_calls".
  return { text, tool_calls: [], stop: "end", usage: { input_tokens: 0, output_tokens: 0 } };
});
```

Details: [models and keys](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#models-and-keys),
[a model of your own that calls tools](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#controllers-models-and-policies).

## Follow and steer a run

A run writes every step to a log of numbered events. When the policy wants an approval, or a loop asks a question, the
run waits for your answer. This function follows a run to its end:

```ts
async function follow(run: reins.Run, after = 0): Promise<reins.RunResult> {
  for await (const event of await run.subscribe(after)) {
    if (reins.isEvent(event, "approval.requested")) {
      console.log(event.seq, "may the agent call", event.tool, "on", event.paths);
      const ok = event.paths?.every((path) => path.startsWith("src/"));
      await run.resolve(event.id, ok ? reins.allow() : reins.deny({ reason: "only src/ may change" }));
    } else if (reins.isEvent(event, "input.requested")) {
      console.log(event.seq, "question:", event.prompt);
      await run.resolve(event.id, reins.value("yes"));
    } else if (reins.isEvent(event, "tool.completed")) {
      console.log(event.seq, "done:", event.tool);
    }
  }
  return run.result();
}
```

- **Reconnect:** `follow(run, seq)` goes on after event `seq`. `await agent.run(id)` finds a run by its `run.id`. From 0
  you see every request again. A request takes one answer: the same one again is refused with `already_resolved`,
  another one with `request_not_pending`.
- **Stop:** leaving the loop only stops reading. To end the run, cancel it:

```ts
await run.cancel({ reason: "The user pressed stop." });
```

- **Send a message:** it reaches a controller of your own that lists the capability `signal`. The built-in loops and
  script loops do not take messages: for them it fails with `unsupported_capability`.

```ts
await run.signal({ note: "Keep the public API." });
```

Details: [host operations](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#host-operations).

## Add your own tool

A tool is a function that the loop, or the model through it, can call. It runs in your program. It can return evidence:
a named check that passed or failed. This one uses `readFile` and `readdir` of `node:fs/promises` and `join` of
`node:path`:

```ts
const noTodos = reins.tool(
  {
    name: "no_todos",
    description: "List the TypeScript files that still contain TODO.",
    effects: ["fs.read"],
    idempotent: true,
  },
  async (call) => {
    const root = call.workspace!.root!; // the copy the run works on
    const files: string[] = [];
    for (const path of await readdir(root, { recursive: true })) {
      if (path.endsWith(".ts") && (await readFile(join(root, path), "utf8")).includes("TODO")) {
        files.push(path.replaceAll("\\", "/")); // paths of a workspace use / on every system
      }
    }
    return { value: { files }, evidence: [{ name: "no_todos", passed: files.length === 0 }] };
  },
);
```

Add it to the built-in tools. Requiring its evidence makes it a check that the agent must pass:

```ts
const toolSet = tools.combine(tools.editing(), tools.host(noTodos));
const agent = new reins.Agent({
  model,
  tools: toolSet,
  loop: coding.repair(),
  verify: coding.requireEvidence("no_todos"), // run after each attempt; the run needs it to pass
  policy: reins.staticPolicy("allow"),
  grants: tools.grants(toolSet),
  maxSteps: 24,
});
```

The loop runs the tool. For the model to call it too, name it in the loop's option `offerTools`, with every other tool
that the model needs: this list replaces the
[default one](https://github.com/aryehlev/reins/blob/main/docs/reference/coding.md#options-of-the-loop).

The model can also ask a language server where a name is defined and used:
[how to set it up](https://github.com/aryehlev/reins/blob/main/adapters/lsp/README.md#use-it-from-python-go-or-typescript).

Details: [tools](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#tools).

## Write your own loop

A loop decides what happens next. Write it as ordinary code: each `await` on `ctx` is a step that the runtime carries
out and records. This one gives each file with a TODO to the model until none is left:

```ts
const removeTodos = reins.script(async (ctx) => {
  const { task } = ctx.task as { task: string }; // the goal of the run
  for (let attempt = 0; attempt < 3; attempt++) {
    const report = (await ctx.tool("no_todos")).value as { files: string[] };
    if (report.files.length === 0) return ctx.success({ attempts: attempt });
    for (const path of report.files) {
      const file = (await ctx.tool(tools.READ, { path })).value as { content: string; digest: string };
      const answer = (await ctx.ask("coder", "rewrite", { task, content: file.content })) as { content: string };
      await ctx.tool(tools.WRITE, { path, content: answer.content, base_hash: file.digest });
    }
  }
  return ctx.blocked("todos_left");
});
```

`ctx.ask` has the agent's model (its role is `coder`) fill in the arguments of a function `rewrite`, and returns them.
Use the script as `loop: reins.hostLoop("remove_todos", removeTodos)`, with the three tools it calls among the tools.

**The one rule:** after every step the function runs again from the top, and the steps already taken return their
recorded answers. So `await` nothing but `ctx`, and let a tool read files, the network, the clock and random numbers.
`ctx` can also ask the user, try a patch on a copy, and start child runs.

Details: [script loops](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#script-loops).

## Keep runs across restarts

Runs live in memory unless you give the agent a store and a state directory. `directory` must exist, and survive the
restart:

```ts
const agent = new reins.Agent({
  store: reins.sqliteStore(join(directory, "runs.db")),
  runtime: { stateDir: join(directory, "state") }, // where the copies of projects live
  model,
  tools: tools.editing(),
  loop: coding.repair(),
  policy: reins.staticPolicy("allow", { effect: "fs.write", decision: "defer" }),
  grants: tools.grants(tools.editing()),
  maxSteps: 24,
});
```

After a restart, build the same agent and resume the run by its ID. `after` is the number of the last event that was
handled:

```ts
const run = await agent.run(id);
await run.resume();
return follow(run, after);
```

Details:
[stores and recovery](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#stores-and-recovery).

## Run code in a worker

A worker is a process of yours that the runtime starts for a run. It can serve tools, loops and models, in any language.
This one, `checks.ts`, serves a tool:

```ts
import { readFile, readdir } from "node:fs/promises";
import { join } from "node:path";

import { tool } from "reins";
import { serve } from "reins/worker";

const json = tool(
  { name: "json", description: "Parse every JSON file.", effects: ["fs.read"], idempotent: true },
  async (call) => {
    const root = call.workspace!.root!; // the copy the run works on
    const errors: string[] = [];
    for (const path of await readdir(root, { recursive: true })) {
      if (!path.endsWith(".json")) continue;
      try {
        JSON.parse(await readFile(join(root, path), "utf8"));
      } catch (error) {
        errors.push(`${path}: ${error}`);
      }
    }
    return { value: { errors }, evidence: [{ name: "json", passed: errors.length === 0 }] };
  },
);

await serve({ name: "checks", tools: [json] });
```

An agent uses it like any tool. `script` is the absolute path of `checks.ts`:

```ts
const checks = { command: [process.execPath, script] };
const toolSet = tools.combine(tools.editing(), tools.worker("checks", checks, "json"));
```

`tools.grants` does not know what a worker's tools need. `json` needs `fs.read`, as the editing tools do. A worker does
not inherit your environment variables: name what it needs in `env`.

Details: [workers](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#workers).

## Connect over HTTP

One runtime can serve several programs through an
[HTTP endpoint](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#http-endpoint). Whoever runs it
gives you its address, `url`, and a file with a token:

```ts
const token = (await readFile(tokenFile, "utf8")).trim();
const client = await reins.Client.connectHTTP(url, token, { worker: "app" });
try {
  const agent = new reins.Agent({ client, model, loop: coding.repair() });
  const run = await agent.start(task);
  return await run.wait({ timeoutMs: 600_000 });
} finally {
  await client.close();
}
```

`worker: "app"` is the name under which your program serves its own tools, loops and models. The token must be allowed
to use that name.

Details: [HTTP](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#http).

## Handle errors

A refused operation rejects with a `ReinsError`, with a `code` and `data`. A run that fails rejects nothing: its result
has the status `failed` and an `error`. A diff, for example, does not apply to a project that changed meanwhile:

```ts
try {
  await diff.applyTo(project);
  return true;
} catch (error) {
  if (!(error instanceof reins.ReinsError) || error.code !== reins.Code.StaleRevision) throw error;
  console.log("changed since the run started:", error.data?.["paths"]);
  return false;
}
```

Details: [errors](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#errors).

## Limits

- Not released: the API may change. The Anthropic and OpenAI-compatible adapters have not run against the live APIs.
- Without `policy`, every tool call is denied. A tool also needs its effects in `grants` and in the workspace.
- `reins.disposable` works on a copy. `reins.local` lets the agent change your directory itself.
- Commands and checks run as your user, without a
  [sandbox](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#isolation-and-limits), unless the
  runtime's settings turn it on (Linux only). Nothing contains a tool that runs in your program.
- After a crash, a tool declared `idempotent` may run again. Declare it only when that is safe.
- `run.wait()` also returns when the run waits for your answer. Check `result.status`.
- `connectHTTP` accepts plain `http://` only for the local machine, and it does not use a proxy.
- Call `close()` in a `finally`: your program does not exit while a runtime it started is running. Node.js 22 has no
  `await using`.
- In a worker, standard output belongs to the runtime. `console.log` is safe once `serve` runs, but a child process must
  not inherit it.

## More

- [Reference](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md): every option, default, bound
  and error of this package
- [Runtime](https://github.com/aryehlev/reins/blob/main/runtime/README.md) and its
  [settings](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#settings)
- [Built-in tools and checks](https://github.com/aryehlev/reins/blob/main/docs/reference/tools.md)
- [Built-in loops](https://github.com/aryehlev/reins/blob/main/docs/reference/coding.md)
- [Protocol](https://github.com/aryehlev/reins/blob/main/protocol/README.md)

The tests run offline. They build the runtime with `cargo`, unless `REINS_RUNTIME` names one, and some run programs in
the other languages ([what they need](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#tests)):

```sh
cd bindings/typescript && npm ci && npx tsc --noEmit && npm test
```
