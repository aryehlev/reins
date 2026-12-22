// The code of docs/reference/typescript.md that the README does not have. Every TypeScript block of
// that page is an excerpt of this file, of readme-examples.ts or of the workers they use, and
// readme.test.ts runs all of it against the real runtime. The page writes "reins" where this file
// imports the sources.

import { readFile } from "node:fs/promises";
import { join } from "node:path";

import * as reins from "../src/index.ts";
import * as coding from "../src/coding.ts";
import * as tools from "../src/tools.ts";

// --- Handlers --------------------------------------------------------------------------------------------------

export const lint = reins.tool(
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

export const lintAndFinish: reins.ControllerFunction = (call) => {
  if (call.event.type === "start") return { action: reins.callTool("lint", { path: "app.ts" }) };
  const notes = call.signals.map((signal) => signal.input); // what the host sent since the last decision
  return { action: reins.finish({ lint: call.event.value, notes }) };
};

export const cheerful: reins.ModelFunction = (call, delta) => {
  const question = reins.chatRequest(call).messages.at(-1)?.content;
  delta({ text: "All good." });
  return {
    text: `All good. You said: ${question}`,
    tool_calls: [],
    stop: "end",
    usage: { input_tokens: 0, output_tokens: 0 },
  };
};

export const gate: reins.PolicyFunction = (query) =>
  query.effects.includes("fs.write") ? reins.policyDefer("writes need approval") : reins.policyAllow();

// --- Host operations -------------------------------------------------------------------------------------------

export async function lintProject(project: string): Promise<reins.RunResult> {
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
}

// --- Agents ----------------------------------------------------------------------------------------------------

export function composedAgent(directory: string, model: reins.ModelBinding, noTodos: reins.Tool): reins.Agent {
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
  return agent;
}

// --- Script loops ----------------------------------------------------------------------------------------------

export const portPackage = reins.script(async (ctx) => {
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

export const portAll = reins.script(async (ctx) => {
  await ctx.spawn([
    { key: "lexer", controller: "port_one", input: { part: "lexer" } },
    { key: "parser", controller: "port_one", input: { part: "parser" }, grants: [] },
  ]);
  const results = await ctx.join(); // every child, in the order of the spawns
  return ctx.success({ parts: results.map((result) => result.output ?? null) });
});

// --- HTTP ------------------------------------------------------------------------------------------------------

export async function lintOverHTTP(url: string, token: string, task: reins.Task): Promise<reins.RunResult> {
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
}
