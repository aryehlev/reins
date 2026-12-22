// The code of the package's README. Every TypeScript block of that page is an excerpt of this file, of
// workers/readme-worker.ts or of examples/quickstart.ts, and readme.test.ts runs all of it against
// the real runtime with models that need no key and no network. The page writes "reins" where this
// file imports the sources.

import { readFile, readdir } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout } from "node:timers/promises";

import * as reins from "../src/index.ts";
import * as coding from "../src/coding.ts";
import * as tools from "../src/tools.ts";

// --- Choose a model --------------------------------------------------------------------------------------------

export function anthropicAgent(): reins.Agent {
  const agent = new reins.Agent({ model: reins.anthropic("MODEL"), loop: coding.repair() });
  return agent;
}

export function gatewayAgent(url: string): reins.Agent {
  const agent = new reins.Agent({
    model: reins.openAI("MODEL", url, { api_key_env: "LLM_KEY" }),
    runtime: { allowEndpointKey: { LLM_KEY: url } }, // this key may go to this address
    loop: coding.repair(),
  });
  return agent;
}

export function ownModel(generate: (messages: reins.Message[]) => Promise<string>): reins.ModelBinding {
  const model = reins.servedModel("mine", async (call) => {
    const request = reins.chatRequest(call); // the system prompt, the messages and the tools on offer
    const text = await generate(request.messages);
    // To call tools, list them in tool_calls and set stop to "tool_calls".
    return { text, tool_calls: [], stop: "end", usage: { input_tokens: 0, output_tokens: 0 } };
  });
  return model;
}

// --- Follow and steer a run ------------------------------------------------------------------------------------

export async function follow(run: reins.Run, after = 0): Promise<reins.RunResult> {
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

export async function correct(run: reins.Run): Promise<void> {
  await run.signal({ note: "Keep the public API." });
}

export async function stop(run: reins.Run): Promise<void> {
  await run.cancel({ reason: "The user pressed stop." });
}

// --- Add your own tool -----------------------------------------------------------------------------------------

export const noTodos = reins.tool(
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

export function todoAgent(model: reins.ModelBinding): reins.Agent {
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
  return agent;
}

// --- Write your own loop ---------------------------------------------------------------------------------------

export const removeTodos = reins.script(async (ctx) => {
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

export function scriptAgent(model: reins.ModelBinding): reins.Agent {
  const toolSet = tools.combine(tools.builtin(tools.READ, tools.WRITE), tools.host(noTodos));
  const agent = new reins.Agent({
    model,
    tools: toolSet,
    loop: reins.hostLoop("remove_todos", removeTodos),
    verify: coding.requireEvidence("no_todos"),
    policy: reins.staticPolicy("allow"),
    grants: tools.grants(toolSet),
    maxSteps: 24,
  });
  return agent;
}

// --- Keep runs across restarts ---------------------------------------------------------------------------------

export function durableAgent(directory: string, model: reins.ModelBinding): reins.Agent {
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
  return agent;
}

export async function pickUp(agent: reins.Agent, id: string, after: number): Promise<reins.RunResult> {
  const run = await agent.run(id);
  await run.resume();
  return follow(run, after);
}

// --- Run code in a worker --------------------------------------------------------------------------------------

export function withWorker(script: string): reins.ToolSet {
  const checks = { command: [process.execPath, script] };
  const toolSet = tools.combine(tools.editing(), tools.worker("checks", checks, "json"));
  return toolSet;
}

// --- Connect over HTTP -----------------------------------------------------------------------------------------

export async function overHTTP(url: string, tokenFile: string, model: reins.ModelBinding, task: reins.Task): Promise<reins.RunResult> {
  const token = (await readFile(tokenFile, "utf8")).trim();
  const client = await reins.Client.connectHTTP(url, token, { worker: "app" });
  try {
    const agent = new reins.Agent({ client, model, loop: coding.repair() });
    const run = await agent.start(task);
    return await run.wait({ timeoutMs: 600_000 });
  } finally {
    await client.close();
  }
}

// --- Handle errors ---------------------------------------------------------------------------------------------

export async function apply(diff: reins.VerifiedDiff, project: string): Promise<boolean> {
  try {
    await diff.applyTo(project);
    return true;
  } catch (error) {
    if (!(error instanceof reins.ReinsError) || error.code !== reins.Code.StaleRevision) throw error;
    console.log("changed since the run started:", error.data?.["paths"]);
    return false;
  }
}

export async function resumeWhenFree(run: reins.Run): Promise<void> {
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
}
