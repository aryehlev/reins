// Child runs and MCP input of script controllers against the real runtime (sections 6.8.8, 6.8.9
// and 10.11). A parent script spawns two script children that each ask the host for an input,
// joins them and finishes with their answers, over a pipe and over HTTP; a second test kills the
// runtime while the parent waits in its join and continues on a new runtime process on the same
// SQLite store, where the parent's journal is replayed by a new script controller. The last test
// runs ctx.mcpCall against the runtime's MCP wiring with the offline fixture server of reins-mcp.
// The TypeScript twin of bindings/go/children_test.go.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test, type TestContext } from "node:test";

import {
  Client,
  ReinsError,
  type ChatOutput,
  type ChatRequest,
  type ChildSpec,
  type Controller,
  type ReinsEvent,
  chatRequest,
  hosted,
  isEvent,
  script,
  staticPolicy,
  value,
} from "../src/index.ts";
import { connect, needRuntime, noRuntime, sleep, step, tempDir } from "./helpers.ts";
import { HttpRuntime } from "./http-runtime.ts";
import { repoRoot } from "./paths.ts";

const skip = noRuntime;

const PROMPTS: Record<string, string> = { a: "first?", b: "second?" };

/** Asks the host the prompt that is its task and finishes with {prompt, answer}. */
const asker = () =>
  script(async (ctx) => {
    const prompt = ctx.task as string;
    const answer = await ctx.input(prompt);
    return ctx.success({ prompt, answer });
  });

/**
 * Spawns the children a and b (controller asker), joins every child and finishes with the run IDs
 * the spawn returned and, by key, the run, status and output each join result carries.
 */
const fanOut = () =>
  script(async (ctx) => {
    const specs: ChildSpec[] = Object.entries(PROMPTS).map(([key, prompt]) => ({ key, controller: "asker", input: prompt }));
    const spawned = await ctx.spawn(specs);
    const joined = await ctx.join();
    return ctx.success({
      spawned: Object.fromEntries(spawned.map((child) => [child.key, child.run])),
      joined: Object.fromEntries(joined.map((child) => [child.key, { run: child.run, status: child.status, output: child.output ?? null }])),
    });
  });

/** New controllers for each runtime process: the second one knows only what the journal holds. */
const childScripts = (): Record<string, Controller> => ({ fan: fanOut(), asker: asker() });

const durable = (dir: string) => ({ store: `sqlite:${join(dir, "runs.db")}`, stateDir: join(dir, "state"), leaseMs: 500 });

interface ChildHost {
  client: Client;
  /** Kills the runtime and starts a new one on the same store; returns the client to use. */
  restart(): Promise<Client>;
}

async function pipeHost(t: TestContext): Promise<ChildHost> {
  const dir = tempDir(t, "reins-ts-children-");
  let current = (await connect(t, { ...durable(dir), controllers: childScripts() })).client;
  return {
    client: current,
    async restart() {
      await current.kill();
      current = (await connect(t, { ...durable(dir), controllers: childScripts() })).client;
      return current;
    },
  };
}

async function httpHost(t: TestContext): Promise<ChildHost> {
  const dir = tempDir(t, "reins-ts-children-http-");
  const server = new HttpRuntime({
    runtime: needRuntime(),
    dir: join(dir, "http"),
    principals: [{ name: "host", host: true, workers: ["ts-host"] }],
    http: { lease_ms: 1000, heartbeat_ms: 200 },
    args: ["--store", `sqlite:${join(dir, "runs.db")}`, "--state-dir", join(dir, "state"), "--lease-ms", "500"],
  });
  t.after(() => server.close());
  await server.start();
  const client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, {
    worker: "ts-host",
    controllers: childScripts(),
    // Reconnections wait for the runtime to come back after a restart.
    reconnectTimeoutMs: 30_000,
    log: (line) => t.diagnostic(line),
    signal: AbortSignal.timeout(30_000),
  });
  t.after(() => client.close());
  return {
    client,
    async restart() {
      await server.restart("--recover");
      return client;
    },
  };
}

const HOSTS: [string, (t: TestContext) => Promise<ChildHost>][] = [
  ["pipes", pipeHost],
  ["http", httpHost],
];

/** Reads the durable events of run until one matches and returns it. */
async function awaitEvent(client: Client, run: string, match: (event: ReinsEvent) => boolean): Promise<ReinsEvent> {
  let after = 0;
  for (;;) {
    const page = await client.events(run, after, { limit: 1000, waitMs: 1000, ...step() });
    const found = page.events.find(match);
    if (found !== undefined) return found;
    assert.ok(!page.done, `${run} ended without the event`);
    after = page.next;
  }
}

/** The run ID of the child with key, from the parent's child.started event. */
async function childOf(client: Client, parent: string, key: string): Promise<string> {
  const event = await awaitEvent(client, parent, (event) => isEvent(event, "child.started") && event.key === key);
  assert.ok(isEvent(event, "child.started"));
  return event.child;
}

/** Waits until the child asks for its input and returns the request's ID. */
async function awaitInput(client: Client, child: string, prompt: string): Promise<string> {
  const waiting = await client.wait(child, step());
  assert.equal(waiting.status, "awaiting_input", JSON.stringify(waiting));
  assert.equal(waiting.pending.length, 1, JSON.stringify(waiting));
  assert.equal(waiting.pending[0]!.kind, "input");
  assert.equal(waiting.pending[0]!.prompt, prompt);
  return waiting.pending[0]!.id;
}

/** The spawn's and the join's run IDs are the children's, and each child completed with the host's answer. */
function checkFanOut(output: unknown, children: Record<string, string>, answers: Record<string, string>): void {
  const expected = {
    spawned: children,
    joined: Object.fromEntries(
      Object.entries(children).map(([key, run]) => [key, { run, status: "completed", output: { prompt: PROMPTS[key], answer: answers[key] } }]),
    ),
  };
  assert.deepEqual(output, expected);
}

/** Resumes run, retrying while the killed process's lease holds it. */
async function resumeOwned(client: Client, run: string): Promise<void> {
  const deadline = Date.now() + 30_000;
  for (;;) {
    try {
      await client.resume(run, step());
      return;
    } catch (error) {
      if (!(error instanceof ReinsError) || error.code !== "conflict" || error.data?.["reason"] !== "run_owned" || Date.now() > deadline) throw error;
      await sleep(100);
    }
  }
}

describe("child runs against the runtime", { skip }, () => {
  for (const [name, start] of HOSTS) {
    test(`a script spawns and joins children (${name})`, async (t) => {
      // With max_concurrency 1 the second child waits for a slot until the first ends, so the
      // order is exact.
      const { client } = await start(t);
      assert.ok(client.hasCapability("children"), JSON.stringify(client.capabilities));
      const snapshot = await client.start({ config: { controller: hosted("fan"), budget: { max_concurrency: 1 } } }, step());
      const parent = snapshot.run;
      const a = await childOf(client, parent, "a");
      const b = await childOf(client, parent, "b");
      assert.equal(new Set([a, b, parent]).size, 3);
      const requestA = await awaitInput(client, a, "first?");
      // b was created but waits for a slot: it has decided nothing and is still running.
      const waitingB = (await client.events(b, 0, step())).events;
      assert.deepEqual(
        waitingB.map((event) => event.type),
        ["run.started"],
      );
      const started = waitingB[0]!;
      assert.ok(isEvent(started, "run.started") && started.parent === parent && started.controller === "asker", JSON.stringify(started));
      const resultB = await client.result(b, step());
      assert.ok(resultB.status === "running" && resultB.pending.length === 0, JSON.stringify(resultB));
      const waitingParent = await client.result(parent, step());
      assert.ok(waitingParent.status === "running" && waitingParent.pending.length === 0, JSON.stringify(waitingParent));
      await client.resolve(a, requestA, value("one"), step());
      const requestB = await awaitInput(client, b, "second?");
      await client.resolve(b, requestB, value("two"), step());
      const result = await client.wait(parent, step());
      assert.equal(result.status, "completed", JSON.stringify(result));
      checkFanOut(result.output, { a, b }, { a: "one", b: "two" });
      const events = (await client.events(parent, 0, { limit: 1000, ...step() })).events;
      assert.deepEqual(
        events.map((event) => event.type),
        [
          "run.started",
          "step.decided",
          "child.started",
          "child.started",
          "step.decided",
          "child.finished",
          "child.finished",
          "step.decided",
          "run.completed",
        ],
      );
      for (const child of [a, b]) assert.equal((await client.result(child, step())).status, "completed");
    });

    test(`child runs survive a restart (${name})`, async (t) => {
      // The runtime is killed while the parent waits in its join and both children wait for
      // inputs. A new runtime process on the same store continues the tree: each child was
      // created once, and the parent's script, a new controller in the pipe case, replays its
      // journal (the spawn entry) when the join ends.
      const host = await start(t);
      let client = host.client;
      const snapshot = await client.start({ config: { controller: hosted("fan"), budget: { max_concurrency: 2 } } }, step());
      const parent = snapshot.run;
      const a = await childOf(client, parent, "a");
      const b = await childOf(client, parent, "b");
      await awaitEvent(client, parent, (event) => isEvent(event, "step.decided") && event.action.type === "join");
      const requestA = await awaitInput(client, a, "first?");
      const requestB = await awaitInput(client, b, "second?");

      client = await host.restart();
      // Until the dead process's lease lapses a resume fails with run_owned.
      for (const run of [parent, a, b]) await resumeOwned(client, run);
      await client.resolve(a, requestA, value("after"), step());
      await client.resolve(b, requestB, value("restart"), step());
      const result = await client.wait(parent, step());
      assert.equal(result.status, "completed", JSON.stringify(result));
      checkFanOut(result.output, { a, b }, { a: "after", b: "restart" });
      const types = (await client.events(parent, 0, { limit: 1000, ...step() })).events.map((event) => event.type);
      const count = (type: string) => types.filter((each) => each === type).length;
      assert.ok(count("child.started") === 2 && count("child.finished") === 2 && count("step.decided") === 3, types.join(" "));
      assert.equal(types.at(-1), "run.completed");
    });
  }
});

/** python3, which the runtime starts the MCP fixture server with, or undefined when it is missing. */
function python(): string | undefined {
  try {
    execFileSync("python3", ["--version"], { stdio: "ignore" });
    return "python3";
  } catch {
    return undefined;
  }
}

describe("MCP input against the runtime", { skip }, () => {
  test("ctx.mcpCall answers elicitation and sampling through the companion tool", { skip: python() === undefined && "python3 is not installed" }, async (t) => {
    // The fixture server's ask_name asks for a form elicitation, which the script turns into an
    // input the host answers, and its summarize asks for sampling, which the script turns into a
    // model action on the role of the settings, served by this host. Both answers reach the
    // server through the companion tool mcp.fx (section 6.8.8).
    const dir = tempDir(t, "reins-ts-mcp-");
    const settings = join(dir, "settings.json");
    const fixture = join(repoRoot, "adapters", "mcp", "tests", "fixtures", "mcp_server.py");
    writeFileSync(
      settings,
      JSON.stringify({
        mcp: {
          stop_ms: 500,
          servers: { fx: { command: [python()!, fixture, "--input"], effects: [], elicitation: true, sampling: { role: "helper" } } },
        },
      }),
    );
    const asked: ChatRequest[] = [];
    const talker = (call: Parameters<typeof chatRequest>[0]): ChatOutput => {
      asked.push(chatRequest(call));
      return { text: "Short.", tool_calls: [], stop: "end", usage: { input_tokens: 1, output_tokens: 1 } };
    };
    const caller = script(async (ctx) => {
      const name = await ctx.mcpCall("fx", "ask_name", {});
      const summary = await ctx.mcpCall("fx", "summarize", { text: "the text" });
      return ctx.success({ name: name.value, summary: summary.value });
    });
    const { client } = await connect(t, { settings, controllers: { script: caller }, models: { talker } });
    const snapshot = await client.start(
      {
        config: {
          controller: hosted("script"),
          tools: ["mcp.fx.ask_name", "mcp.fx.summarize", "mcp.fx"],
          models: { helper: { provider: "talker" } },
          grants: ["net", "model"],
          policy: staticPolicy("allow"),
        },
      },
      step(),
    );
    const waiting = await client.wait(snapshot.run, step());
    assert.equal(waiting.status, "awaiting_input", JSON.stringify(waiting));
    assert.equal(waiting.pending.length, 1);
    assert.equal(waiting.pending[0]!.prompt, "The MCP server fx asks: What is your name?");
    await client.resolve(snapshot.run, waiting.pending[0]!.id, value({ action: "accept", content: { name: "Ada" } }), step());
    const result = await client.wait(snapshot.run, step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    const output = result.output as { name: { content: { text: string }[] }; summary: { content: { text: string }[] } };
    assert.deepEqual(
      output.name.content.map((block) => block.text),
      ["hello Ada"],
    );
    assert.equal(output.summary.content.length, 1);
    assert.equal((JSON.parse(output.summary.content[0]!.text) as { content: { text: string } }).content.text, "Short.");
    assert.equal(asked.length, 1);
    assert.equal(asked[0]!.messages.length, 1);
    assert.ok(JSON.stringify(asked[0]!.messages[0]).includes("Summarize: the text"), JSON.stringify(asked));
    const events = (await client.events(snapshot.run, 0, { limit: 1000, ...step() })).events;
    const failed = events.filter(
      (event) => isEvent(event, "tool.failed") && event.tool.startsWith("mcp.fx.") && event.error?.data?.["reason"] === "input_required",
    );
    const companion = events.filter((event) => isEvent(event, "tool.completed") && event.tool === "mcp.fx");
    assert.equal(failed.length, 2, events.map((event) => event.type).join(" "));
    assert.equal(companion.length, 2, events.map((event) => event.type).join(" "));
  });
});
