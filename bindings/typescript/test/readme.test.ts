// The README and docs/reference/typescript.md (package.test.ts runs the quick start): every
// TypeScript block of the two pages is code of readme-examples.ts, reference-examples.ts, their
// workers or the quick start, the README's JSON settings start a runtime, and the examples do
// against the real runtime what the pages say, with models that need no key: an OpenAI-compatible
// server of this test, a model served by the test, approvals, a question, a message and a cancel, a
// tool of the host, scripts with trials and child runs, a run another process picks up, a worker
// process, a runtime behind HTTP, a remote worker, and errors.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { basename, dirname, join } from "node:path";
import { before, describe, test, type TestContext } from "node:test";

import * as reins from "../src/index.ts";
import * as coding from "../src/coding.ts";
import * as tools from "../src/tools.ts";
import { needRuntime, noRuntime, step, tempDir } from "./helpers.ts";
import { HttpRuntime } from "./http-runtime.ts";
import { packageDir, repoRoot } from "./paths.ts";
import * as examples from "./readme-examples.ts";
import * as reference from "./reference-examples.ts";

const readme = join(packageDir, "README.md");
const referencePage = join(repoRoot, "docs", "reference", "typescript.md");

/** The fenced blocks of a page in a language. */
function blocks(page: string, language: string): string[] {
  return [...readFileSync(page, "utf8").matchAll(/^```(\w+)\r?\n(.*?)^```/gms)].filter((match) => match[1] === language).map((match) => match[2]!);
}

/** The lines without their indentation and `export`, and the package's imports by its name. */
function normal(text: string): string {
  const lines = text.split(/\r?\n/).map((line) => line.trim().replace(/^export /, ""));
  const named = lines.map((line) => line.replace(/"[./]+src\/index\.ts"/, '"reins"').replace(/"[./]+src\/(\w+)\.ts"/, '"reins/$1"'));
  return `\n${named.join("\n").trim()}\n`;
}

const usage = { input_tokens: 1, output_tokens: 1 };
const says = (text: string): reins.ChatOutput => ({ text, tool_calls: [], stop: "end", usage });
const calls = (name: string, args: unknown): reins.ChatOutput => ({
  text: "",
  tool_calls: [{ id: "call_1", name, args: args as reins.JsonObject }],
  stop: "tool_calls",
  usage,
});

/** A model that gives these answers, one per call. */
function scripted(...answers: reins.ChatOutput[]): reins.ModelBinding {
  return reins.servedModel("scripted", () => answers.shift() ?? says("no answer is left"));
}

function project(t: TestContext, files: Record<string, string>): string {
  const root = tempDir(t, "reins-ts-readme-");
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  }
  return root;
}

const TODO = 'export const version = "1"; // TODO: say 2\n';
const DONE = 'export const version = "2";\n';
const PATCH = `--- a/src/version.ts\n+++ b/src/version.ts\n@@ -1 +1 @@\n-${TODO}+${DONE}`;
const editing = tools.grants(tools.editing());

const SOURCES = [
  "examples/quickstart.ts",
  "test/readme-examples.ts",
  "test/reference-examples.ts",
  "test/workers/readme-worker.ts",
  "test/workers/reference-worker.ts",
];

describe("the README and the reference page", () => {
  for (const page of [readme, referencePage]) {
    test(`${basename(page)} shows tested code only`, () => {
      const sources = SOURCES.map((path) => normal(readFileSync(join(packageDir, path), "utf8")));
      const shown = blocks(page, "ts");
      assert.ok(shown.length >= 10, `${shown.length} blocks`);
      for (const block of shown) {
        assert.ok(sources.some((source) => source.includes(normal(block))), `not an excerpt of a tested file:\n${block}`);
      }
    });
  }

  for (const page of [readme, referencePage]) {
    test(`${basename(page)} names what the package exports`, () => {
      const modules: Record<string, object> = { reins, tools, coding };
      const prose = readFileSync(page, "utf8").replace(/^```[^]*?^```/gm, "");
      const names = [...prose.matchAll(/`[^`]+`/g)].flatMap(([code]) => [...code.matchAll(/(?<![\w./])(reins|tools|coding)\.(\w+)/g)]);
      assert.ok(names.length > 0);
      for (const [text, module, name] of names) assert.ok(name! in modules[module!]!, `the package has no ${text}`);
    });
  }

  test("binds a model of Anthropic's API", () => {
    assert.deepEqual(examples.anthropicAgent().runConfig().models, { coder: { provider: "anthropic", model: "MODEL" } });
  });
});

describe("the README's examples with the runtime", { skip: noRuntime }, () => {
  before(() => {
    process.env["REINS_RUNTIME"] = needRuntime(); // where the examples look for it
  });

  test("an OpenAI-compatible server gets the key that was allowed for it", async (t) => {
    const seen: { url: string | undefined; key: string | undefined; model: unknown }[] = [];
    const server = createServer(async (request, response) => {
      let body = "";
      for await (const chunk of request) body += chunk;
      seen.push({ url: request.url, key: request.headers.authorization, model: (JSON.parse(body) as { model: unknown }).model });
      const chunk = (delta: unknown, finish: string | null, more: object = {}) =>
        `data: ${JSON.stringify({ id: "c", object: "chat.completion.chunk", model: "MODEL", choices: [{ index: 0, delta, finish_reason: finish }], ...more })}\n\n`;
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(`${chunk({ role: "assistant", content: "Nothing to do." }, null)}${chunk({}, "stop", { usage: { prompt_tokens: 5, completion_tokens: 3 } })}data: [DONE]\n\n`);
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    t.after(() => server.close());
    process.env["LLM_KEY"] = "test-key-not-real";
    t.after(() => delete process.env["LLM_KEY"]);
    const agent = examples.gatewayAgent(`http://127.0.0.1:${(server.address() as AddressInfo).port}/v1`);
    t.after(() => agent.close());
    const run = await agent.start({ goal: "Look." }, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(seen, [{ url: "/v1/chat/completions", key: "Bearer test-key-not-real", model: "MODEL" }]);
  });

  test("a model of the program answers the loop", async (t) => {
    const asked: number[] = [];
    const model = examples.ownModel(async (messages) => {
      asked.push(messages.length);
      return "Nothing to do.";
    });
    const agent = new reins.Agent({ model, loop: coding.repair() });
    t.after(() => agent.close());
    const run = await agent.start({ goal: "Look." }, step());
    assert.equal((await run.wait({ timeoutMs: 60_000 })).status, "completed");
    assert.deepEqual(asked, [1]);
  });

  test("a program follows a run, answers it, and goes on from a point of the log", async (t) => {
    const lines = t.mock.method(console, "log", () => undefined);
    const loop = reins.script(async (ctx) => {
      await ctx.tool(tools.WRITE, { path: "src/a.txt", content: "a", base_hash: null });
      let refused: unknown;
      try {
        await ctx.tool(tools.WRITE, { path: "secret.txt", content: "b", base_hash: null });
      } catch (error) {
        refused = (error as reins.ReinsError).code;
      }
      return ctx.success({ refused, answer: await ctx.input("Ship it?") });
    });
    const agent = new reins.Agent({
      tools: tools.builtin(tools.WRITE),
      loop: reins.hostLoop("asks", loop),
      policy: reins.staticPolicy("allow", { effect: "fs.write", decision: "defer" }),
      grants: ["fs.write"],
    });
    t.after(() => agent.close());
    const run = await agent.start({ workspace: reins.disposable(project(t, { "a.txt": "" }), "fs.write") }, step());
    const result = await examples.follow(run);
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { refused: "denied", answer: "yes" });
    const printed = lines.mock.calls.map((call) => call.arguments as unknown[]);
    assert.deepEqual(
      printed.map((line) => line.slice(1)),
      [
        ["may the agent call", "workspace.write", "on", ["src/a.txt"]],
        ["done:", "workspace.write"],
        ["may the agent call", "workspace.write", "on", ["secret.txt"]],
        ["question:", "Ship it?"],
      ],
    );
    // From the number of the question on, there is nothing left to answer; from the start, the first answer is
    // refused: the run has it already.
    assert.deepEqual(await examples.follow(run, printed[3]![0] as number), result);
    assert.equal(lines.mock.callCount(), 4);
    await assert.rejects(examples.follow(run), (error) => reins.isCode(error, "already_resolved"));
  });

  test("a message reaches a controller that takes messages, and cancel stops the run", async (t) => {
    const heard: unknown[] = [];
    const listener: reins.Controller = {
      capabilities: [...reins.BASE_CAPABILITIES, "input", "signal"],
      decide(call) {
        heard.push(...call.signals.map((signal) => signal.input));
        return { action: { type: "input", prompt: "What next?" } };
      },
    };
    const agent = new reins.Agent({ loop: reins.hostLoop("listener", listener) });
    t.after(() => agent.close());
    const run = await agent.start({}, step());
    let questions = 0;
    for await (const event of await run.subscribe(0)) {
      if (!reins.isEvent(event, "input.requested")) continue;
      if (++questions === 2) break;
      await examples.correct(run);
      await run.resolve(event.id, reins.value(1));
    }
    assert.deepEqual(heard, [{ note: "Keep the public API." }]);
    await examples.stop(run);
    const result = await run.result(step());
    assert.equal(result.status, "cancelled");

    // The built-in loops take none.
    const model = reins.servedModel("slow", (call) => new Promise((_, reject) => call.signal.addEventListener("abort", () => reject(call.signal.reason as Error))));
    const coder = new reins.Agent({ model, loop: coding.repair() });
    t.after(() => coder.close());
    const deaf = await coder.start({ goal: "Look." }, step());
    await assert.rejects(examples.correct(deaf), (error) => reins.isCode(error, "unsupported_capability"));
    await examples.stop(deaf);
    assert.equal((await deaf.wait(step())).status, "cancelled");
  });

  test("a tool of the program is a check of the built-in loop", async (t) => {
    const source = project(t, { "src/version.ts": TODO });
    const agent = examples.todoAgent(scripted(calls(tools.APPLY_PATCH, { patch: PATCH }), says("Done.")));
    t.after(() => agent.close());
    const run = await agent.start({ goal: "Finish what is left to do.", workspace: reins.disposable(source, ...editing) }, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    const passed: boolean[] = [];
    for (const event of (await run.events(0, { limit: 1000 })).events) if (reins.isEvent(event, "evidence.recorded")) passed.push(event.evidence.passed);
    assert.deepEqual(passed, [false, true]);
    // An apply after the project changed is refused, and writes nothing.
    const lines = t.mock.method(console, "log", () => undefined);
    const diff = await run.verifiedDiff(result.diffs[0]!);
    assert.equal(await examples.apply(diff, source), true);
    assert.equal(readFileSync(join(source, "src/version.ts"), "utf8"), DONE);
    assert.equal(await examples.apply(diff, source), false);
    assert.deepEqual(lines.mock.calls.map((call) => call.arguments), [["changed since the run started:", ["src/version.ts"]]]);
  });

  test("a loop of the program", async (t) => {
    const source = project(t, { "src/version.ts": TODO, "other.ts": "// TODO\n" });
    const agent = examples.scriptAgent(scripted(calls("rewrite", { content: "// done\n" }), calls("rewrite", { content: DONE })));
    t.after(() => agent.close());
    const run = await agent.start({ goal: "Finish.", workspace: reins.disposable(source, "fs.read", "fs.write") }, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { attempts: 1 });
    assert.deepEqual(result.diffs[0]!.files?.map((file) => file.path).sort(), ["other.ts", "src/version.ts"]);
  });

  test("another process picks up a run where it waits", async (t) => {
    t.mock.method(console, "log", () => undefined);
    const source = project(t, { "src/version.ts": TODO });
    const directory = tempDir(t, "reins-ts-durable-");
    const first = examples.durableAgent(directory, scripted(calls(tools.APPLY_PATCH, { patch: PATCH })));
    t.after(() => first.close());
    const run = await first.start({ goal: "Finish.", workspace: reins.disposable(source, ...editing) }, { run: "todo-1", ...step() });
    const waiting = await run.wait({ timeoutMs: 60_000 });
    assert.equal(waiting.status, "awaiting_approval", JSON.stringify(waiting));
    const asked = (await run.events(0, { limit: 1000 })).events.find((event) => reins.isEvent(event, "approval.requested"));
    await first.close();
    const second = examples.durableAgent(directory, scripted(says("Done.")));
    t.after(() => second.close());
    const result = await examples.pickUp(second, "todo-1", asked!.seq - 1);
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.diffs[0]!.files?.map((file) => file.path), ["src/version.ts"]);
  });

  test("the runtime starts a worker for its tool", async (t) => {
    const source = project(t, { "data.json": "{\n" });
    const set = examples.withWorker(join(packageDir, "test", "workers", "readme-worker.ts"));
    const agent = new reins.Agent({
      model: scripted(calls(tools.APPLY_PATCH, { patch: "--- a/data.json\n+++ b/data.json\n@@ -1 +1 @@\n-{\n+{}\n" }), says("Done.")),
      tools: set,
      loop: coding.repair(),
      verify: coding.requireEvidence("json"),
      policy: reins.staticPolicy("allow"),
      grants: tools.grants(set),
    });
    t.after(() => agent.close());
    const run = await agent.start({ goal: "Repair the data.", workspace: reins.disposable(source, ...editing) }, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.evidence.map((evidence) => [evidence.name, evidence.passed]), [["json", true]]);
  });

  test("a client of a runtime that runs with the README's settings", async (t) => {
    const shown = blocks(readme, "json").map((text) => JSON.parse(text) as { http: { principals: Record<string, { tokens: { file: string }[] }> } });
    assert.equal(shown.length, 1);
    const settings = shown[0]!;
    const server = new HttpRuntime({ runtime: needRuntime(), dir: join(tempDir(t, "reins-ts-readme-http-"), "http"), principals: [{ name: "app" }], settings: { ...settings } });
    settings.http.principals["app"]!.tokens[0]!.file = server.tokenFile("app");
    t.after(() => server.close());
    await server.start();
    const result = await examples.overHTTP(server.endpoint, server.tokenFile("app"), scripted(says("Nothing to do.")), { goal: "Look." });
    assert.equal(result.status, "completed", JSON.stringify(result));
  });

  test("a resume waits as long as the owner of the run may hold it", async () => {
    const answers = [
      new reins.ReinsError("conflict", "owned", { data: { reason: "run_owned", retry_after_ms: 5 } }),
      undefined,
      new reins.ReinsError("not_found", "no such run"),
    ];
    const run = {
      async resume() {
        const error = answers.shift();
        if (error !== undefined) throw error;
      },
    } as unknown as reins.Run;
    await examples.resumeWhenFree(run);
    assert.equal(answers.length, 1);
    await assert.rejects(examples.resumeWhenFree(run), (error) => reins.isCode(error, "not_found"));
  });
});

describe("the reference page's examples with the runtime", { skip: noRuntime }, () => {
  before(() => {
    process.env["REINS_RUNTIME"] = needRuntime();
  });

  test("a client serves a controller, a tool and a policy", async (t) => {
    const lines = t.mock.method(console, "log", () => undefined);
    const result = await reference.lintProject(project(t, { "app.ts": "\tconst tab = 1;\n" }));
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { lint: { tabs: 1 }, notes: [] });
    assert.equal(lines.mock.calls.at(-1)?.arguments[1], "run.completed");
    assert.equal(reference.gate({ effects: ["fs.write"] } as reins.PolicyQuery) instanceof Promise, false);
    assert.deepEqual(reference.gate({ effects: ["fs.write"] } as reins.PolicyQuery), { decision: "defer", reason: "writes need approval" });
  });

  test("a model as a function, with a delta", async (t) => {
    const loop = reins.script(async (ctx) => ctx.success(await ctx.model("coder", { messages: [reins.userText("Hello.")] })));
    const agent = new reins.Agent({ model: reins.servedModel("cheerful", reference.cheerful), loop: reins.hostLoop("asks", loop) });
    t.after(() => agent.close());
    const run = await agent.start({}, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal((result.output as { text: string }).text, "All good. You said: Hello.");
  });

  test("the composed agent", async (t) => {
    const source = project(t, { "src/version.ts": TODO, "AGENTS.md": "Keep it short.\n" });
    const asked: string[] = [];
    const answers = [calls(tools.APPLY_PATCH, { patch: PATCH }), says("Done.")];
    const model = reins.servedModel("scripted", (call) => {
      asked.push(reins.chatRequest(call).system ?? "");
      return answers.shift();
    });
    const agent = reference.composedAgent(tempDir(t, "reins-ts-composed-"), model, examples.noTodos);
    t.after(() => agent.close());
    const run = await agent.start({ goal: "Finish.", workspace: reins.disposable(source, ...editing) }, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.match(asked[0]!, /Keep it short\./); // the rules file is in the context
  });

  test("a script tries patches in copies and finishes in the one that passes", async (t) => {
    const captureGo = reins.tool({ name: "capture_go", description: "The answers of the Go package.", idempotent: true }, () => ({ value: { answer: "2" } }));
    const parity = reins.tool({ name: "parity", description: "Compare with Go.", effects: ["fs.read"], idempotent: true }, (call) => {
      const { baseline } = call.args as { baseline: { answer: string } };
      const ported = readFileSync(join(call.workspace!.root!, "answer.txt"), "utf8").trim();
      const passed = ported === baseline.answer;
      return { value: passed ? { passed } : { passed, mismatch: `${ported} is not ${baseline.answer}` } };
    });
    const patch = (answer: string) => `--- a/answer.txt\n+++ b/answer.txt\n@@ -1 +1 @@\n-0\n+${answer}\n`;
    const answers = [calls("propose_patch", { patch: patch("1") }), calls("propose_patch", { patch: patch("2") })];
    const feedback: unknown[] = [];
    const editor = reins.servedModel("editor", (call) => {
      feedback.push((JSON.parse(reins.chatRequest(call).messages[0]!.content as string) as { feedback: unknown }).feedback);
      return answers.shift();
    });
    const set = tools.combine(tools.builtin(tools.FORK, tools.APPLY_PATCH, tools.DISCARD), tools.host(captureGo, parity));
    const agent = new reins.Agent({
      models: { editor },
      tools: set,
      loop: reins.hostLoop("port", reference.portPackage),
      policy: reins.staticPolicy("allow"),
      grants: tools.grants(set),
    });
    t.after(() => agent.close());
    const workspace = reins.disposable(project(t, { "answer.txt": "0\n" }), "fs.read", "fs.write");
    const run = await agent.start({ input: { package: "ini" }, workspace }, step());
    const result = await run.wait({ timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { attempts: 2 });
    assert.deepEqual(feedback, [null, "1 is not 2"]);
    assert.match(new TextDecoder().decode((await run.readArtifact(result.diffs[0]!.ref)).content), /^\+2$/m);
    // The copy that failed was discarded, the selected one was not.
    const discards = (await run.events(0, { limit: 1000 })).events.filter((event) => reins.isEvent(event, "tool.completed") && event.tool === tools.DISCARD);
    assert.equal(discards.length, 1);
  });

  test("a script starts child runs and joins them", async (t) => {
    const portOne = reins.script(async (ctx) => ctx.success((ctx.task as { part: string }).part.toUpperCase()));
    const client = await reins.Client.connect({ controllers: { all: reference.portAll, port_one: portOne } });
    t.after(() => client.close());
    const { run } = await client.start({ config: { controller: reins.hosted("all") } }, step());
    const result = await client.wait(run, { timeoutMs: 60_000 });
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { parts: ["LEXER", "PARSER"] });
  });

  test("a client serves over HTTP, and a remote worker serves its tool", async (t) => {
    const dir = tempDir(t, "reins-ts-reference-http-");
    const server = new HttpRuntime({
      runtime: needRuntime(),
      dir,
      principals: [
        { name: "app", host: true, workers: ["app"] },
        { name: "checks", workers: ["checks"] },
      ],
    });
    t.after(() => server.close());
    await server.start();
    const token = server.tokens.get("app")!;
    const workspace = reins.disposable(project(t, { "app.ts": "const none = 0;\n" }), "fs.read");
    const result = await reference.lintOverHTTP(server.endpoint, token, { workspace });
    assert.deepEqual(result.output, { lint: { tabs: 0 }, notes: [] }, JSON.stringify(result));

    const child = spawn(process.execPath, [join(packageDir, "test", "workers", "reference-worker.ts")], {
      env: { ...process.env, REINS_URL: server.endpoint, REINS_TOKEN_FILE: server.tokenFile("checks"), REINS_WORKER: "checks" },
      stdio: ["ignore", "ignore", "inherit"],
    });
    const exited = new Promise((resolve) => child.once("exit", (code, signal) => resolve(code ?? signal)));
    t.after(() => child.kill("SIGKILL"));
    const client = await reins.Client.connectHTTP(server.endpoint, token, { worker: "app", controllers: { mine: reference.lintAndFinish } });
    t.after(() => client.close());
    const config: reins.RunConfig = {
      controller: reins.hosted("mine"),
      tools: ["lint"],
      workers: { checks: reins.remoteWorker() },
      policy: reins.staticPolicy("allow"),
      grants: ["fs.read"],
    };
    const { run } = await startOnceAnnounced(client, { task: { workspace }, config });
    const remote = await client.wait(run, { timeoutMs: 60_000 });
    assert.deepEqual(remote.output, { lint: { tabs: 0 }, notes: [] }, JSON.stringify(remote));
    child.kill("SIGTERM");
    // Windows has no SIGTERM: Node ends the process there.
    assert.equal(await exited, process.platform === "win32" ? "SIGTERM" : 0);
  });
});

/** Starts the run, again while the runtime does not know the worker's tool yet: the worker is still starting. */
async function startOnceAnnounced(client: reins.Client, params: reins.StartParams): Promise<reins.RunSnapshot> {
  const deadline = Date.now() + 60_000;
  for (;;) {
    try {
      return await client.start(params);
    } catch (error) {
      if (!(error instanceof reins.ReinsError) || Date.now() > deadline) throw error;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
}
