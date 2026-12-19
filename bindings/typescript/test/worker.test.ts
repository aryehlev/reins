// The worker SDK: the protocol loop of section 13 over in-memory streams, the worker process on
// its own (exit at the end of its input, standard output protected), and a worker the runtime
// starts for a run, serving the run's controller, a tool and the model.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { describe, test } from "node:test";

import {
  Agent,
  type ChatOutput,
  type DecideCall,
  type Decision,
  type JsonValue,
  ReinsError,
  type ReinsEvent,
  SCRIPT_CAPABILITIES,
  type Worker,
  disposable,
  isEvent,
  isEphemeral,
  script,
  staticPolicy,
  tool,
  workerLoop,
  workerTools,
} from "../src/index.ts";
import { ALL_CAPABILITIES } from "../src/types.ts";
import { type ServeOptions, serve } from "../src/worker.ts";
import { def, validator } from "../src/internal/schema.ts";
import { parseMessage, toPlain } from "../src/json.ts";
import { deferred, eventually, needRuntime, noRuntime, sleep, step, tempDir } from "./helpers.ts";
import { packageDir } from "./paths.ts";

const fixture = join(packageDir, "test", "worker-fixture.ts");

type Message = Record<string, JsonValue>;

/** Checks a line a worker wrote against the adapter and controller schemas. */
function validateWorkerLine(line: string): string | undefined {
  const message = parseMessage(line).message;
  let definition: string;
  if (Object.hasOwn(message, "result")) definition = def("adapter.schema.json", "WorkerHelloReply");
  else if (Object.hasOwn(message, "error")) definition = def("common.schema.json", "ErrorReply");
  else if (Object.hasOwn(message, "action")) definition = def("controller.schema.json", "DecideReply");
  else if (Object.hasOwn(message, "value")) definition = def("adapter.schema.json", "InvokeReply");
  else if (Object.hasOwn(message, "delta")) definition = def("adapter.schema.json", "InvokeDelta");
  else return `a line of no known class: ${line}`;
  return validator().validate(definition, message)?.message;
}

/** A worker served over in-memory streams. */
class Harness {
  readonly input = new PassThrough();
  readonly output = new PassThrough();
  readonly lines: string[] = [];
  readonly logs: string[] = [];
  readonly bad: string[] = [];
  readonly done: Promise<boolean>;
  private waiters: (() => void)[] = [];
  private buffer = "";

  constructor(options: ServeOptions) {
    this.output.setEncoding("utf8");
    this.output.on("data", (text: string) => {
      this.buffer += text;
      for (;;) {
        const end = this.buffer.indexOf("\n");
        if (end < 0) break;
        const line = this.buffer.slice(0, end);
        this.buffer = this.buffer.slice(end + 1);
        const problem = validateWorkerLine(line);
        if (problem !== undefined) this.bad.push(`${problem}: ${line}`);
        this.lines.push(line);
      }
      const waiters = this.waiters;
      this.waiters = [];
      for (const wake of waiters) wake();
    });
    this.done = serve({ ...options, input: this.input, output: this.output, log: (message) => this.logs.push(message) });
  }

  send(message: unknown): void {
    this.input.write((typeof message === "string" ? message : JSON.stringify(message)) + "\n");
  }

  /** The messages written with this id, in order. */
  messages(id: string): Message[] {
    return this.lines.map((line) => toPlain(parseMessage(line).message) as Message).filter((message) => message["id"] === id);
  }

  /** Waits for the reply (not a delta) to id. */
  async reply(id: string, ms = 10_000): Promise<Message> {
    const deadline = Date.now() + ms;
    for (;;) {
      const found = this.messages(id).find((message) => !Object.hasOwn(message, "delta"));
      if (found !== undefined) return found;
      if (Date.now() > deadline) throw new Error(`no reply to ${id}; lines:\n${this.lines.join("\n")}`);
      await new Promise<void>((resolve) => {
        this.waiters.push(resolve);
        setTimeout(resolve, 50);
      });
    }
  }

  /** Ends the input and returns what serve resolved with, after checking every line the worker wrote. */
  async end(): Promise<boolean> {
    this.input.end();
    const stopped = await this.done;
    assert.deepEqual(this.bad, [], "the worker wrote lines that do not validate");
    return stopped;
  }
}

const hello = (id = "hello", protocol = { min: 1, max: 1 }) => ({
  v: 1,
  op: "hello",
  id,
  protocol,
  runtime: { name: "test", version: "0" },
  capabilities: ALL_CAPABILITIES,
});

const invoke = (id: string, capability: string, args: unknown = {}, extra: Record<string, unknown> = {}) => ({
  v: 1,
  op: "invoke",
  id,
  capability,
  run: "run_1",
  args,
  deadline_ms: 30_000,
  effect: `run_1/${id}`,
  ...extra,
});

const counter = tool(
  { name: "count", description: "Counts.", input_schema: { type: "object" }, effects: ["fs.read"], idempotent: true },
  (call, progress) => {
    const n = (call.args as { n: number }).n;
    for (let index = 1; index <= n; index++) progress({ counted: index });
    return { value: { counted: n }, evidence: [{ name: "count", passed: true }] };
  },
);

describe("the worker loop", () => {
  test("hello lists what the worker serves, with the capabilities its controllers handle", async () => {
    const echo = (call: { args: JsonValue }): ChatOutput => ({
      text: JSON.stringify(call.args),
      tool_calls: [],
      stop: "end",
      usage: { input_tokens: 0, output_tokens: 0 },
    });
    const worker = new Harness({
      name: "w",
      version: "9.9.9",
      controllers: { scripted: script(async (ctx) => ctx.success()) },
      tools: [counter],
      models: { echo },
    });
    worker.send(hello());
    const reply = await worker.reply("hello");
    assert.deepEqual(reply, {
      v: 1,
      id: "hello",
      result: {
        protocol: 1,
        worker: { name: "w", version: "9.9.9" },
        capabilities: ALL_CAPABILITIES.filter((name) => SCRIPT_CAPABILITIES.includes(name)),
        provides: {
          controllers: [{ name: "scripted" }],
          tools: [{ name: "count", description: "Counts.", input_schema: { type: "object" }, effects: ["fs.read"], idempotent: true }],
          models: [{ name: "echo" }],
        },
      },
    });
    // Without controllers it answers every capability; a repeated hello is answered again.
    const tools = new Harness({ tools: [counter], capabilities: ["model", "tool", "finish", "fail", "x_future"] });
    tools.send(hello("h1"));
    tools.send(hello("h2", { min: 1, max: 4 }));
    const [first, second] = [await tools.reply("h1"), await tools.reply("h2")];
    assert.deepEqual((first["result"] as Message)["capabilities"], ["model", "tool", "finish", "fail", "x_future"]);
    assert.equal((second["result"] as Message)["protocol"], 1);
    assert.equal(((first["result"] as Message)["worker"] as Message)["name"], "reins-ts-worker");
    // A range without version 1 is refused.
    tools.send(hello("h3", { min: 2, max: 3 }));
    const refused = await tools.reply("h3");
    assert.equal((refused["error"] as Message)["code"], "unsupported_version");
    assert.deepEqual(((refused["error"] as Message)["data"] as Message)["received"], { min: 2, max: 3 });
    assert.equal(await worker.end(), true);
    assert.equal(await tools.end(), true);
  });

  test("tools stream progress, then reply with value and evidence; models stream deltas", async () => {
    const seen: unknown[] = [];
    const worker = new Harness({
      tools: [counter],
      models: {
        echo: (call, delta) => {
          seen.push([call.role, call.model, call.options, call.provider, call.effect]);
          delta({ text: "a" });
          delta({ text: "b" });
          return { text: "ab", tool_calls: [], stop: "end" };
        },
      },
    });
    worker.send(invoke("c1", "tool:count", { n: 2 }, { handles: { workspace: { id: "ws_1", kind: "local", root: "/tmp", revision: "r1", grants: ["fs.read"] } } }));
    const reply = await worker.reply("c1");
    assert.deepEqual(reply, { v: 1, id: "c1", value: { counted: 2 }, evidence: [{ name: "count", passed: true }] });
    assert.deepEqual(
      worker.messages("c1").map((message) => message["delta"] ?? "reply"),
      [{ counted: 1 }, { counted: 2 }, "reply"],
    );
    worker.send(invoke("m1", "model:echo", { messages: [] }, { options: { role: "coder", model: "m", options: { temperature: 0 } } }));
    assert.deepEqual((await worker.reply("m1"))["value"], { text: "ab", tool_calls: [], stop: "end" });
    assert.deepEqual(seen, [["coder", "m", { temperature: 0 }, "echo", "run_1/m1"]]);
    assert.equal(worker.messages("m1").length, 3);
    await worker.end();
  });

  test("a script controller decides in a worker, with or without op", async () => {
    const worker = new Harness({
      controllers: {
        scripted: script(async (ctx) => {
          const counted = await ctx.tool("count", { n: 1 });
          return ctx.success({ counted: counted.value });
        }),
        other: () => ({ action: { type: "finish" } }),
      },
    });
    const request = {
      v: 1,
      op: "decide",
      id: "run_1/0",
      run: "run_1",
      controller: "scripted",
      input: { task: "x" },
      state: {},
      event: { type: "start" },
    };
    worker.send(request);
    const first = await worker.reply("run_1/0");
    assert.deepEqual(first["action"], { type: "tool", name: "count", args: { n: 1 } });
    const { op: _op, ...withoutOp } = request;
    worker.send({ ...withoutOp, id: "run_1/0b" });
    assert.deepEqual((await worker.reply("run_1/0b"))["action"], first["action"]);
    worker.send({
      ...request,
      id: "run_1/1",
      state: first["state"],
      event: { type: "tool", name: "count", value: { counted: 1 } },
    });
    const second = await worker.reply("run_1/1");
    assert.deepEqual(second["action"], { type: "finish", output: { counted: { counted: 1 } } });
    // With several controllers a request must name one.
    worker.send({ ...withoutOp, id: "run_1/2", controller: undefined });
    const unnamed = await worker.reply("run_1/2");
    assert.equal((unnamed["error"] as Message)["code"], "not_found");
    assert.match(String((unnamed["error"] as Message)["message"]), /this worker serves no controller ""/);
    await worker.end();
  });

  test("requests it cannot answer get the error of section 13; lines without an id are described", async () => {
    const worker = new Harness({ tools: [counter] });
    worker.send({ v: 1, op: "frobnicate", id: "a" });
    worker.send({ v: 2, op: "invoke", id: "b" });
    worker.send({ v: 1, id: "c", value: 1 });
    worker.send(invoke("d", "tool:missing"));
    worker.send(invoke("e", "policy:gate"));
    worker.send({ ...invoke("f", "tool:count"), deadline_ms: undefined });
    worker.send(`{"v":1,"op":"invoke","id":"g","capability":"tool:count","run":"r","args":{"n":"\\ud800"},"deadline_ms":1000}`);
    worker.send("{not json");
    worker.send({ v: 1, op: "invoke" });
    worker.send(`{"v":1,"op":"invoke","id":"\\udc00"}`);
    worker.send({ v: 1, op: "cancel", id: "nothing in flight" });
    worker.send({ v: 7, op: "cancel", id: "bad version" });
    worker.send(invoke("h", "tool:count", { n: 0 }));
    const code = async (id: string) => ((await worker.reply(id))["error"] as Message)["code"];
    assert.equal(await code("a"), "unsupported_op");
    assert.equal(await code("b"), "unsupported_version");
    assert.equal(await code("c"), "invalid_message");
    assert.equal(await code("d"), "unsupported_capability");
    assert.equal(await code("e"), "unsupported_capability");
    const missing = await worker.reply("f");
    assert.equal((missing["error"] as Message)["code"], "invalid_message");
    const surrogate = await worker.reply("g");
    assert.deepEqual(((surrogate["error"] as Message)["data"] as Message)["path"], "/args/n");
    assert.deepEqual((await worker.reply("h"))["value"], { counted: 0 });
    assert.equal(worker.messages("nothing in flight").length, 0);
    assert.equal(worker.messages("bad version").length, 0);
    assert.equal(await worker.end(), true);
    const logs = worker.logs.join("\n");
    assert.match(logs, /malformed line/);
    assert.match(logs, /without a readable string id/);
    assert.match(logs, /cancel notification with v 7/);
  });

  test("errors of handlers become error replies with their codes", async () => {
    const worker = new Harness({
      tools: [
        tool({ name: "app", description: "The app tool.", effects: [] }, () => {
          throw new ReinsError("x_app_failed", "nope", { data: { n: 1 }, retryable: true });
        }),
        tool({ name: "plain", description: "The plain tool.", effects: [] }, () => {
          throw new TypeError("broken");
        }),
        tool({ name: "nan", description: "The nan tool.", effects: [] }, () => ({ value: Number.NaN })),
      ],
      models: { bad: () => Promise.reject(new ReinsError("not_a_code", "odd")) },
    });
    worker.send(invoke("a", "tool:app"));
    worker.send(invoke("b", "tool:plain"));
    worker.send(invoke("c", "tool:nan"));
    worker.send(invoke("d", "model:bad"));
    assert.deepEqual((await worker.reply("a"))["error"], { code: "x_app_failed", message: "nope", retryable: true, data: { n: 1 } });
    assert.deepEqual((await worker.reply("b"))["error"], { code: "tool_failed", message: "broken" });
    const nan = (await worker.reply("c"))["error"] as Message;
    assert.equal(nan["code"], "tool_failed");
    assert.match(String(nan["message"]), /cannot be encoded/);
    const bad = (await worker.reply("d"))["error"] as Message;
    assert.equal(bad["code"], "model_failed");
    assert.match(String(bad["message"]), /not_a_code/);
    await worker.end();
  });

  test("cancel aborts the handler and nothing is sent; a deadline ends it with deadline_exceeded", async () => {
    const aborted = deferred<unknown>();
    const started = deferred();
    const waiting = tool({ name: "wait", description: "The wait tool.", effects: [] }, (call, progress) => {
      started.resolve();
      return new Promise((_, reject) => {
        call.signal.addEventListener("abort", () => {
          aborted.resolve(call.signal.reason);
          progress({ late: true });
          reject(call.signal.reason);
        });
      });
    });
    const worker = new Harness({ tools: [waiting] });
    worker.send(invoke("w1", "tool:wait"));
    await started.promise;
    worker.send({ v: 1, op: "cancel", id: "w1" });
    const reason = await aborted.promise;
    assert.equal((reason as DOMException).name, "AbortError");
    await sleep(100);
    assert.deepEqual(worker.messages("w1"), []);
    worker.send(invoke("w2", "tool:wait", {}, { deadline_ms: 50 }));
    const timedOut = await worker.reply("w2");
    assert.equal((timedOut["error"] as Message)["code"], "deadline_exceeded");
    await worker.end();
  });

  test("a served controller's signal aborts at the deadline of its decide request", async () => {
    // The worker SDK serves deadline_ms (capability deadline, section 6.1) as the host does, and
    // offers the capability.
    const aborted = deferred<unknown>();
    const seen: (number | undefined)[] = [];
    const stall = (call: DecideCall) =>
      new Promise<Decision>((_, reject) => {
        seen.push(call.deadlineMs);
        call.signal.addEventListener("abort", () => {
          aborted.resolve(call.signal.reason);
          reject(call.signal.reason);
        });
      });
    const worker = new Harness({ controllers: { stall } });
    worker.send(hello());
    const answered = await worker.reply("hello");
    assert.ok(((answered["result"] as Message)["capabilities"] as string[]).includes("deadline"));
    const began = Date.now();
    worker.send({ v: 1, op: "decide", id: "run_1/0", run: "run_1", input: null, state: {}, event: { type: "start" }, deadline_ms: 200 });
    const reply = await worker.reply("run_1/0");
    assert.equal((reply["error"] as Message)["code"], "deadline_exceeded", JSON.stringify(reply));
    assert.ok(Date.now() - began >= 150, `answered after ${Date.now() - began} ms`);
    assert.equal(((await aborted.promise) as DOMException).name, "TimeoutError");
    assert.deepEqual(seen, [200]);
    await worker.end();
  });

  test("the end of the input aborts what is in flight; a handler that does not return is left after graceMs", async () => {
    const aborted = deferred<unknown>();
    const started = deferred();
    const polite = tool({ name: "polite", description: "The polite tool.", effects: [] }, (call) => {
      started.resolve();
      return new Promise((_, reject) =>
        call.signal.addEventListener("abort", () => {
          aborted.resolve(call.signal.reason);
          reject(call.signal.reason);
        }),
      );
    });
    const worker = new Harness({ tools: [polite] });
    worker.send(invoke("p", "tool:polite"));
    await started.promise;
    assert.equal(await worker.end(), true);
    assert.match(String((await aborted.promise) as Error), /input of the worker ended/);
    assert.deepEqual(worker.messages("p"), []);

    let release!: () => void;
    const stubborn = tool({ name: "stubborn", description: "The stubborn tool.", effects: [] }, () => new Promise<{ value: unknown }>((resolve) => (release = () => resolve({ value: 1 }))));
    const slow = new Harness({ tools: [stubborn], graceMs: 100 });
    slow.send(invoke("s", "tool:stubborn"));
    await eventually(() => release !== undefined, 5000, "the handler to start");
    const began = Date.now();
    assert.equal(await slow.end(), false);
    assert.ok(Date.now() - began >= 90);
    assert.match(slow.logs.join("\n"), /did not return within 100 ms/);
    release();
    await sleep(50);
    assert.deepEqual(slow.messages("s"), [], "a reply after the end is not written");
  });

  test("the worker process protects standard output and exits at the end of its input", async (t) => {
    const marker = join(tempDir(t, "reins-ts-worker-"), "exit");
    const child = spawn(process.execPath, [fixture], {
      stdio: ["pipe", "pipe", "pipe"],
      env: { ...process.env, REINS_TEST_GRACE_MS: "300", REINS_TEST_MARKER: marker },
    });
    t.after(() => {
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    });
    const exited = new Promise<number | null>((resolve) => child.once("exit", (code) => resolve(code)));
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (text: string) => (stdout += text));
    child.stderr.setEncoding("utf8").on("data", (text: string) => (stderr += text));
    child.stdin.write(JSON.stringify(hello()) + "\n");
    child.stdin.write(JSON.stringify(invoke("c", "tool:count", { n: 2 })) + "\n");
    child.stdin.write(JSON.stringify(invoke("s", "tool:stubborn")) + "\n");
    await eventually(() => stdout.includes(`"id":"c","value"`), 20_000, "the reply to the count call");
    child.stdin.end();
    const began = Date.now();
    assert.equal(await exited, 0);
    assert.ok(Date.now() - began < 5000, "the worker exits soon after the end of its input");
    assert.equal(readFileSync(marker, "utf8"), "exit 0");
    const lines = stdout.trimEnd().split("\n");
    for (const line of lines) assert.equal(validateWorkerLine(line), undefined, line);
    const helloReply = toPlain(parseMessage(lines[0]!).message) as Message;
    assert.deepEqual(((helloReply["result"] as Message)["worker"] as Message), { name: "worker-fixture", version: "1.2.3" });
    assert.match(stderr, /counting to 2; this line goes to standard error/);
    assert.match(stderr, /did not return within 300 ms/);
  });
});

describe("a worker the runtime starts", { skip: noRuntime }, () => {
  test("serves the run's controller, a tool and the model, and exits when the run ends", async (t) => {
    const marker = join(tempDir(t, "reins-ts-worker-"), "exit");
    const worker: Worker = { command: [process.execPath, fixture], env: { REINS_TEST_MARKER: marker } };
    const agent = new Agent({
      runtime: {
        runtime: needRuntime(),
        runtimeLog: true,
        stderr: (text) => {
          for (const line of text.split("\n")) if (line.trim() !== "") t.diagnostic(`runtime: ${line}`);
        },
      },
      model: { provider: "echo" },
      tools: workerTools("fixture", worker, "count"),
      loop: workerLoop("scripted", "fixture", worker),
      policy: staticPolicy("allow"),
      grants: ["fs.read"],
    });
    t.after(() => agent.close());
    const workspace = disposable(tempDir(t, "reins-ts-ws-"), "fs.read");
    const run = await agent.start({ goal: "count", workspace }, { run: "ts-worker-run", ...step() });
    assert.equal(run.id, "ts-worker-run");
    const subscription = await run.subscribe(0, step());
    const events: ReinsEvent[] = [];
    for await (const event of subscription) events.push(event);
    const result = await run.result(step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { model: "echo: count for ts-worker-run", counted: { counted: 3, run: "ts-worker-run" } });
    const types = events.map((event) => event.type);
    // Deltas reach the host as ephemeral events; the runtime may merge them for a slow consumer.
    const progress = events.filter((event) => isEvent(event, "tool.progress")).map((event) => JSON.stringify(event.delta));
    assert.ok(progress.length > 0, types.join(" "));
    for (const delta of progress) assert.ok(['{"counted":1}', '{"counted":2}', '{"counted":3}'].includes(delta), delta);
    assert.ok(types.includes("model.delta"), types.join(" "));
    const custom = events.find((event) => isEvent(event, "custom"));
    assert.deepEqual(custom && { name: (custom as { name: string }).name, data: (custom as { data: unknown }).data }, {
      name: "x_fixture.counted",
      data: { counted: 3 },
    });
    assert.ok(events.filter((event) => !isEphemeral(event)).length > 0);
    // The runtime closes the worker's input when the run ends; the worker exits by itself.
    await eventually(() => {
      try {
        return readFileSync(marker, "utf8") === "exit 0";
      } catch {
        return false;
      }
    }, 10_000, "the worker to exit");
  });
});
