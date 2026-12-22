# Reins for TypeScript

Build a coding agent in TypeScript: you choose the model, the tools and the rules, and
[Reins](https://github.com/aryehlev/reins) runs it, asks your program for approvals and checks the result. The package
drives the runtime, a separate program called `reins-runtime`: it starts one for you, or connects to one over HTTP.

It needs Node.js 22.18 or later, has no dependencies, and is an ES module.

## Install

Nothing is published to a registry yet, so install the runtime and the package from the repository, in your project:

```sh
cargo install --locked --git https://github.com/aryehlev/reins reins-runtime
git clone https://github.com/aryehlev/reins
(cd reins/bindings/typescript && npm ci && npm run build)
npm install ./reins/bindings/typescript
```

The package looks for the runtime at the path your code gives, then at the path in the environment variable
`REINS_RUNTIME`, then for `reins-runtime` in `PATH`
([details](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#starting-the-runtime)).

## Quick start

The example needs no key: a scripted model stands in for a real one. It does need Rust, because the check it runs is
`cargo test`. In a clone of the repository:

```sh
cargo build -p reins-runtime
cd bindings/typescript && npm ci && npm run build
node examples/quickstart.ts
```

It repairs a small Rust crate whose `add()` subtracts:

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
      const diff = await run.verifiedDiff(result.diffs[0]!);
      await diff.applyTo(project); // only now does your project change
    } else {
      console.log("reason: ", result.error);
    }
  } finally {
    await agent.close();
  }
}
```

The *loop* decides each next step, the *policy* says which tool calls may run, and `grants` lists the kinds of side
effect a run may have at all. The examples below use the same three imports.

## Choose a model

For Anthropic's API, set `ANTHROPIC_API_KEY`. The runtime reads the key from its environment, which is your program's.
`MODEL` stands for the name of a model.

```ts
const agent = new reins.Agent({ model: reins.anthropic("MODEL"), loop: coding.repair() });
```

For an OpenAI-compatible server, give its base URL (`url`, such as `https://llm.example/v1`) and the variable that holds
the key. The runtime sends requests only to an address you allow, and a key only to the address you allow it for.

```ts
const agent = new reins.Agent({
  model: reins.openAI("MODEL", url, { api_key_env: "LLM_KEY" }),
  runtime: { allowEndpointKey: { LLM_KEY: url } }, // this key may go to this address
  loop: coding.repair(),
});
```

For a server without a key, leave out `api_key_env` and allow the address with `allowEndpoint: [url]`.

Any other model is a function in your program. Here `generate` is your code: it takes the messages and returns text.

```ts
const model = reins.servedModel("mine", async (call) => {
  const request = reins.chatRequest(call); // the system prompt, the messages and the tools on offer
  const text = await generate(request.messages);
  // To call tools, list them in tool_calls and set stop to "tool_calls".
  return { text, tool_calls: [], stop: "end", usage: { input_tokens: 0, output_tokens: 0 } };
});
```

Details: [models and keys](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#models-and-keys).

## Follow and steer a run

A run writes a numbered log of events. Your program reads it, and answers the approvals and questions in it:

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

- **Reconnect:** pass the number of the last event you handled as `after`. From 0 you see every request again, and
  answering one twice fails with `already_resolved`.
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

A tool is a function with a description. It can return *evidence*, a named result that passed or failed, and then it
can serve as a check. This one uses `readFile` and `readdir` of `node:fs/promises` and `join` of `node:path`:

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

The loop runs the tool as a check. To let the model call it too, name it in the loop's option `offerTools`.

Details: [tools](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#tools).

## Write your own loop

A loop can be ordinary code. This one gives each file with a TODO to the model until none is left:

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

**The one rule:** the runtime records each step and runs the function again from the top to continue. So await only
`ctx`, and do files, network, clock and random numbers in tools. `ctx` can also ask the user, try a patch in a copy,
and start child runs.

Details: [script loops](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#script-loops).

## Keep runs across restarts

By default runs end with the runtime. Keep them in a `directory` that exists, and another process can go on:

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

The other process builds the same agent. It needs `run.id` and the number of the last event that was handled:

```ts
const run = await agent.run(id);
await run.resume();
return follow(run, after);
```

Details:
[stores and recovery](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#stores-and-recovery).

## Run code in a worker

A *worker* is a process of its own that serves tools, loops or models. The runtime starts it for each run that names
it, and it can be written in another language. This one is `checks.ts`:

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

A worker does not inherit your environment variables: name what it needs in `env`.

Details: [workers](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#workers).

## Connect over HTTP

One runtime can serve many programs. Each has a token, and `settings.json` says what the token allows:

```json
{
  "http": {
    "principals": { "app": { "tokens": [{ "file": "app.token" }], "host": true, "workers": ["app"] } }
  }
}
```

```sh
(umask 077 && openssl rand -hex 32 > app.token)
reins-runtime --settings settings.json --http 127.0.0.1:8411
```

`host` lets the program start runs, and `workers` lets it serve tools and models, under the name `app`. The runtime
listens on this machine only: put a TLS proxy in front of it for others.

`url` is the runtime's address, here `http://127.0.0.1:8411`:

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

Details: [HTTP](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#http).

## Handle errors

A failed call rejects with a `ReinsError`. Its `code` says what happened, and `data` has the particulars. Here `diff` is
the verified diff of a run:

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

A run that fails is not an exception: read `result.status` and `result.error`.

Details: [errors](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md#errors).

## Limits

- Version 0.1.0, not released: the API may change. The adapters for Anthropic and OpenAI-compatible servers were
  tested against local imitations, never against the live APIs.
- Commands run as your user, without a sandbox unless you turn it on, and it exists on Linux only
  ([isolation](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#isolation-and-limits)).
- Without a `policy` every tool call is denied. Without `grants`, every call of a tool that declares an effect is.
- Call `close()` in a `finally`: your program does not exit while a runtime it started is running. Node.js 22 has no
  `await using`.
- In a worker, standard output belongs to the runtime. `console.log` is safe once `serve` runs, but a child process must
  not inherit it.

## More

- [Reference](https://github.com/aryehlev/reins/blob/main/docs/reference/typescript.md): every option, default, bound
  and error of this package
- [Runtime](https://github.com/aryehlev/reins/blob/main/runtime/README.md): settings, HTTP, MCP servers
- [Built-in loops](https://github.com/aryehlev/reins/blob/main/coding/README.md) and
  [built-in tools](https://github.com/aryehlev/reins/blob/main/adapters/tools/README.md)
- [Protocol](https://github.com/aryehlev/reins/blob/main/protocol/README.md): what the package and the runtime say to
  each other

To run the tests, in `bindings/typescript`:

```sh
npm ci && npx tsc --noEmit && npm test
```

They build the runtime with `cargo`, unless `REINS_RUNTIME` names one.
