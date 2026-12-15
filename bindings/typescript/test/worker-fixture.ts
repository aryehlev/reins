// A worker for the tests: the runtime starts it (config.workers), and worker.test.ts also starts
// it directly. It serves a script controller, tools and a model provider over standard input and
// output with the worker SDK.
//
// Environment: REINS_TEST_GRACE_MS sets graceMs; REINS_TEST_MARKER names a file the process
// writes "exit <code>" to when it exits normally (a killed process writes nothing).

import { writeFileSync } from "node:fs";

import { type ChatOutput, type ModelCall, ReinsError, chatRequest, script, tool } from "../src/index.ts";
import { serve } from "../src/worker.ts";

const marker = process.env["REINS_TEST_MARKER"];
if (marker !== undefined && marker !== "") {
  process.on("exit", (code) => writeFileSync(marker, `exit ${code}`));
}

const count = tool(
  {
    name: "count",
    description: "Counts to n, reporting each step.",
    input_schema: { type: "object", properties: { n: { type: "integer" } }, required: ["n"] },
    effects: ["fs.read"],
    idempotent: true,
  },
  async (call, progress) => {
    const n = (call.args as { n: number }).n;
    // Without serve's protection this line would reach the runtime as a malformed protocol line.
    console.log(`worker-fixture: counting to ${n}; this line goes to standard error`);
    for (let index = 1; index <= n; index++) progress({ counted: index });
    return { value: { counted: n, run: call.run }, evidence: [{ name: "count", passed: true, summary: `counted to ${n}` }] };
  },
);

const failing = tool({ name: "failing", description: "Always fails.", effects: [] }, () => {
  throw new ReinsError("x_fixture_failed", "the fixture tool fails on purpose", { data: { why: "test" } });
});

const stubborn = tool({ name: "stubborn", description: "Ignores cancellation.", effects: [] }, () => {
  // Keeps the event loop busy and never settles: only the worker's exit ends it.
  setInterval(() => undefined, 1000);
  return new Promise(() => undefined);
});

const echo = (call: ModelCall, delta: (item: unknown) => void): ChatOutput => {
  const request = chatRequest(call);
  const first = request.messages[0]?.content;
  const text = typeof first === "string" ? first : JSON.stringify(first);
  delta({ text: "echo: " });
  return { text: `echo: ${text}`, tool_calls: [], stop: "end", usage: { input_tokens: 1, output_tokens: 1 } };
};

const scripted = script(async (ctx) => {
  const reply = await ctx.model("coder", { messages: [{ role: "user", content: `count for ${ctx.run}` }] });
  const counted = await ctx.tool("count", { n: 3 });
  await ctx.emit("x_fixture.counted", { counted: (counted.value as { counted: number }).counted });
  return ctx.success({ model: (reply as { text: string }).text, counted: counted.value });
});

const grace = Number(process.env["REINS_TEST_GRACE_MS"] ?? "5000");

await serve({
  name: "worker-fixture",
  version: "1.2.3",
  controllers: { scripted },
  tools: [count, failing, stubborn],
  models: { echo },
  graceMs: Number.isFinite(grace) ? grace : 5000,
});
