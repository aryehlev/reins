// The client against the real runtime: every host operation; the flags of the runtime process, with
// isolationClaims "refuse" disabling a host tool that declares process isolation (not_contained),
// which runs by default; aborted waits, which never cancel a run; wait near its deadline; events of
// types this version does not know; artifacts checked against their descriptor; subscriptions ended by
// either side. The last test runs a host program without a terminal: in a new session, with its
// standard input closed and an empty environment, it answers an approval and prints the result.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import {
  Client,
  ClosedError,
  Code,
  ReinsError,
  type ReinsEvent,
  type Tool,
  allow,
  askInput,
  callTool,
  findRuntime,
  finish,
  hosted,
  isCode,
  isEvent,
  isKnownEvent,
  runtimeArgs,
  staticPolicy,
  tool,
  value,
} from "../src/index.ts";
import { programFiles } from "../src/client.ts";
import { connect, deferred, eventually, needRuntime, noRuntime, programFile, sleep, step, tempDir } from "./helpers.ts";

const skip = noRuntime;

/** A host-served controller that finishes at once with its input. */
const finisher = (call: { input: unknown }) => ({ action: finish({ echo: call.input }) });

/** A tool that blocks until its call is aborted or released. */
function blocker(): Tool & { started: Promise<void>; ended: Promise<unknown>; release: () => void } {
  const started = deferred();
  const ended = deferred<unknown>();
  const released = deferred();
  const served = tool({ name: "block", description: "Blocks until it is released or cancelled." }, async (call) => {
    started.resolve();
    const aborted = new Promise<never>((_, reject) => call.signal.addEventListener("abort", () => reject(call.signal.reason), { once: true }));
    try {
      await Promise.race([released.promise, aborted]);
      ended.resolve(undefined);
      return { value: true };
    } catch (error) {
      ended.resolve(error);
      throw error;
    }
  });
  return Object.assign(served, { started: started.promise, ended: ended.promise, release: () => released.resolve() });
}

describe("host operations", { skip }, () => {
  test("hello and start with a hosted controller", async (t) => {
    const { client } = await connect(t, { controllers: { finisher } });
    assert.equal(client.hello.protocol, 1);
    assert.ok(client.hello.runtime.name !== "");
    assert.ok(client.hasCapability("checkpoint"), String(client.capabilities));

    const snapshot = await client.start({ task: { goal: "say hello", input: { n: 1 } }, config: { controller: hosted("finisher") } }, step());
    assert.equal(snapshot.status, "running");
    const result = await client.wait(snapshot.run, step());
    assert.equal(result.status, "completed");
    assert.deepEqual(result.output, { echo: { task: "say hello", n: 1 } });
    assert.deepEqual(result.diffs, []);
    const page = await client.events(snapshot.run, 0, step());
    const events = page.events;
    assert.equal(events[0]?.type, "run.started");
    const last = events.at(-1)!;
    assert.ok(isEvent(last, "run.completed"));
    assert.deepEqual(last.output, { echo: { task: "say hello", n: 1 } });
    assert.equal(last.usage.steps, 1);
    assert.equal(page.next, last.seq);
    assert.ok(page.done && page.status === "completed");

    const again = await client.cancel(snapshot.run, step());
    assert.equal(again.status, "completed");
    await assert.rejects(
      client.start({ run: snapshot.run, task: { input: 1 }, config: { controller: hosted("finisher") } }, step()),
      (error: unknown) => isCode(error, Code.Conflict) && (error as ReinsError).data?.["reason"] === "run_exists",
    );
    await assert.rejects(client.events("no-such-run", 0, step()), (error: unknown) => isCode(error, "not_found"));
    // A run with the host's ID.
    const chosen = await client.start({ run: "run_chosen_by_host", task: { input: null }, config: { controller: hosted("finisher") } }, step());
    assert.equal(chosen.run, "run_chosen_by_host");
    // A goal needs an object input.
    await assert.rejects(client.start({ task: { goal: "x", input: [1] }, config: { controller: hosted("finisher") } }), TypeError);
  });

  test("signal, cancel and abandoned waits", async (t) => {
    const block = blocker();
    const toolThenFinish = (call: { event: { type: string }; signals: unknown[] }) =>
      call.event.type === "start"
        ? { action: callTool("block", {}) }
        : { action: finish({ event: call.event.type, signals: call.signals.length }) };
    const { client } = await connect(t, { controllers: { "tool-then-finish": toolThenFinish }, tools: [block] });
    const snapshot = await client.start(
      { task: {}, config: { controller: hosted("tool-then-finish"), tools: ["block"], policy: staticPolicy("allow") } },
      step(),
    );
    await block.started;
    const receipt = await client.signal(snapshot.run, { note: "use tabs" }, step());
    assert.ok(receipt.signal !== "" && receipt.seq > 0);

    // A wait with a signal that aborts abandons the wait, not the run.
    let began = Date.now();
    await assert.rejects(client.result(snapshot.run, { waitMs: 30_000, signal: AbortSignal.timeout(150) }), (error: Error) => error.name === "TimeoutError");
    assert.ok(Date.now() - began < 10_000);
    const abandon = new AbortController();
    setTimeout(() => abandon.abort(), 100);
    await assert.rejects(client.wait(snapshot.run, { signal: abandon.signal }), (error: Error) => error.name === "AbortError");
    // A wait bounded by its timeout returns the result as it stands... after rejecting with a TimeoutError.
    began = Date.now();
    await assert.rejects(client.wait(snapshot.run, { timeoutMs: 300 }), (error: Error) => error.name === "TimeoutError");
    assert.ok(Date.now() - began < 10_000);
    assert.equal(await Promise.race([block.ended.then(() => "ended"), sleep(50).then(() => "running")]), "running");
    assert.equal((await client.result(snapshot.run, step())).status, "running");

    // Cancel aborts the tool's signal and the run.
    await client.cancel(snapshot.run, { reason: "the user stopped it", ...step() });
    const ended = await block.ended;
    assert.ok(ended instanceof Error && ended.name === "AbortError", String(ended));
    const result = await client.wait(snapshot.run, step());
    assert.equal(result.status, "cancelled");
    const { events } = await client.events(snapshot.run, 0, { limit: 1000, ...step() });
    const last = events.at(-1)!;
    assert.ok(isEvent(last, "run.cancelled") && last.reason === "the user stopped it");
    assert.equal(events.filter((event) => event.type === "signal.accepted").length, 1);
    assert.equal((await client.cancel(snapshot.run, step())).status, "cancelled");
    await assert.rejects(client.signal(snapshot.run, "late", step()), ReinsError);
  });

  test("signals and input reach the controller", async (t) => {
    const got: { id: string; input: unknown }[] = [];
    const asks = (call: { event: { type: string }; signals: { id: string; input: unknown }[] }) => {
      got.push(...call.signals);
      if (call.event.type === "start") return { action: askInput("go on?", { schema: { type: "boolean" } }) };
      return { action: finish({ signals: call.signals.length }) };
    };
    const { client } = await connect(t, { controllers: { asks } });
    const snapshot = await client.start({ task: {}, config: { controller: hosted("asks") } }, step());
    const waiting = await client.wait(snapshot.run, step());
    assert.equal(waiting.status, "awaiting_input");
    assert.equal(waiting.pending[0]?.prompt, "go on?");
    assert.equal(waiting.pending[0]?.kind, "input");
    const receipt = await client.signal(snapshot.run, { note: "use tabs" }, step());
    // An input that does not match the request's schema is refused.
    await assert.rejects(client.resolve(snapshot.run, waiting.pending[0]!.id, value("yes"), step()), ReinsError);
    const resolved = await client.resolve(snapshot.run, waiting.pending[0]!.id, value(true, { identity: "tester" }), step());
    assert.equal(resolved.request, waiting.pending[0]!.id);
    await assert.rejects(
      client.resolve(snapshot.run, waiting.pending[0]!.id, value(true, { identity: "tester" }), step()),
      (error: unknown) => isCode(error, "already_resolved") || isCode(error, "request_not_pending"),
    );
    const result = await client.wait(snapshot.run, step());
    assert.equal(result.status, "completed");
    assert.deepEqual(got, [{ id: receipt.signal, input: { note: "use tabs" } }]);
    await assert.rejects(client.resolve(snapshot.run, "req_nope", allow(), step()), ReinsError);

    // Without the signal capability the runtime refuses signals for this host's controllers.
    const { client: limited } = await connect(t, { controllers: { asks }, capabilities: ["finish", "fail", "input"] });
    assert.ok(!limited.hasCapability("signal"));
    assert.deepEqual(limited.capabilities, ["model", "tool", "finish", "fail", "input"]);
    const other = await limited.start({ task: {}, config: { controller: hosted("asks") } }, step());
    await limited.wait(other.run, step());
    await assert.rejects(limited.signal(other.run, "x", step()), (error: unknown) => isCode(error, Code.UnsupportedCapability));
  });

  test("subscriptions deliver every event, end, close and abandon", async (t) => {
    const block = blocker();
    const toolThenFinish = (call: { event: { type: string } }) =>
      call.event.type === "start" ? { action: callTool("block", {}) } : { action: finish("done") };
    const { client, tracer } = await connect(t, { controllers: { ttf: toolThenFinish }, tools: [block] });
    const config = { controller: hosted("ttf"), tools: ["block"], policy: staticPolicy("allow") };
    const snapshot = await client.start({ task: {}, config }, step());
    const subscription = await client.subscribe(snapshot.run, 0, step());
    assert.ok(subscription.id.length > 0);
    await block.started;
    block.release();
    const seen: ReinsEvent[] = [];
    for await (const event of subscription) seen.push(event);
    assert.ok(subscription.ended && subscription.error === undefined);
    assert.equal(seen[0]?.type, "run.started");
    assert.equal(seen.at(-1)?.type, "run.completed");
    assert.ok(seen.every(isKnownEvent));
    assert.equal(subscription.cursor, seen.filter((event) => event.ephemeral !== true).at(-1)!.seq);
    await subscription.close();
    await subscription.close();

    // A subscription after the end replays the durable events and ends.
    const replay = await client.subscribe(snapshot.run, 2, step());
    const replayed: number[] = [];
    for await (const event of replay) replayed.push(event.seq);
    assert.deepEqual(replayed, seen.filter((event) => event.ephemeral !== true && event.seq > 2).map((event) => event.seq));

    // Leaving a loop early closes the subscription: it unsubscribes.
    const second = blocker();
    const { client: other, tracer: otherTracer } = await connect(t, { controllers: { ttf: toolThenFinish }, tools: [second] });
    const running = await other.start({ task: {}, config }, step());
    const early = await other.subscribe(running.run, 0, step());
    for await (const event of early) {
      if (event.type === "run.started") break;
    }
    assert.equal(otherTracer.sent(`"op":"unsubscribe"`).length, 1);
    assert.ok(!early.ended && early.error === undefined);
    assert.equal(await early.next(), undefined);

    // Abandoning a subscribe before its reply unsubscribes when the reply arrives.
    const abandoning = new AbortController();
    const pending = other.subscribe(running.run, 0, abandoning);
    abandoning.abort();
    await assert.rejects(pending, (error: Error) => error.name === "AbortError");
    await eventually(() => otherTracer.sent(`"op":"unsubscribe"`).length === 2, 10_000, "the abandoned subscription's unsubscribe");

    // next with a signal stops waiting without ending the subscription.
    const live = await other.subscribe(running.run, 1_000_000, step());
    await assert.rejects(live.next({ signal: AbortSignal.timeout(50) }), (error: Error) => error.name === "TimeoutError");
    assert.ok(!live.over);
    second.release();
    await other.wait(running.run, step());
    assert.equal(await live.next(step()), undefined);
    assert.ok(live.ended);
    void tracer;
  });

  test("a wait near its deadline does not poll", async (t) => {
    const block = blocker();
    const toolThenFinish = (call: { event: { type: string } }) =>
      call.event.type === "start" ? { action: callTool("block", {}) } : { action: finish(true) };
    const { client, tracer } = await connect(t, { controllers: { ttf: toolThenFinish }, tools: [block] });
    const snapshot = await client.start({ task: {}, config: { controller: hosted("ttf"), tools: ["block"], policy: staticPolicy("allow") } }, step());
    await block.started;
    for (const within of [45, 120]) {
      const before = tracer.sent(`"op":"result"`).length;
      const started = Date.now();
      await assert.rejects(client.wait(snapshot.run, { timeoutMs: within }), (error: Error) => error.name === "TimeoutError");
      assert.ok(Date.now() - started < within + 1000);
      const sent = tracer.sent(`"op":"result"`).length - before;
      assert.ok(sent <= 3, `a wait within ${within} ms sent ${sent} result requests`);
    }
    block.release();
  });

  test("closing fails calls in flight and later calls", async (t) => {
    const block = blocker();
    const toolThenFinish = (call: { event: { type: string } }) =>
      call.event.type === "start" ? { action: callTool("block", {}) } : { action: finish(true) };
    const { client } = await connect(t, { controllers: { ttf: toolThenFinish }, tools: [block] });
    const snapshot = await client.start({ task: {}, config: { controller: hosted("ttf"), tools: ["block"], policy: staticPolicy("allow") } }, step());
    await block.started;
    const waiting = client.result(snapshot.run, { waitMs: 30_000 });
    const subscription = await client.subscribe(snapshot.run, 0, step());
    const closing = client.close();
    await assert.rejects(waiting, ClosedError);
    await closing;
    assert.ok((await block.ended) instanceof Error, "the tool's signal was aborted");
    await assert.rejects(client.result(snapshot.run), ClosedError);
    assert.ok(client.error instanceof ClosedError);
    assert.ok((await client.done) instanceof ClosedError);
    const drained: string[] = [];
    await assert.rejects(
      (async () => {
        for await (const event of subscription) drained.push(event.type);
      })(),
      ClosedError,
    );
    await client.close();
  });
});

describe("the runtime process", () => {
  test("finding the runtime", (t) => {
    const dir = tempDir(t, "reins-ts-find-");
    assert.throws(() => findRuntime(join(dir, "missing")), /missing/);
    mkdirSync(join(dir, "folder"));
    assert.throws(() => findRuntime(join(dir, "folder")), /is a directory/);
    const fake = join(dir, programFile("reins-runtime"));
    writeFileSync(fake, "#!/bin/sh\nexit 0\n", { mode: 0o755 });
    assert.equal(findRuntime(fake), fake);
    const saved = { path: process.env["PATH"], runtime: process.env["REINS_RUNTIME"] };
    try {
      delete process.env["REINS_RUNTIME"];
      process.env["PATH"] = dir;
      assert.equal(findRuntime(), fake);
      assert.equal(findRuntime("reins-runtime"), fake);
      process.env["PATH"] = join(dir, "folder");
      assert.throws(() => findRuntime(), /not in PATH/);
      process.env["REINS_RUNTIME"] = fake;
      assert.equal(findRuntime(), fake);
    } finally {
      process.env["PATH"] = saved.path;
      if (saved.runtime === undefined) delete process.env["REINS_RUNTIME"];
      else process.env["REINS_RUNTIME"] = saved.runtime;
    }
  });

  test("on Windows the runtime's name stands for its .exe file too", () => {
    assert.deepEqual(programFiles("reins-runtime", true), ["reins-runtime.exe", "reins-runtime"]);
    assert.deepEqual(programFiles("C:\\bin\\reins-runtime.EXE", true), ["C:\\bin\\reins-runtime.EXE"]);
    assert.deepEqual(programFiles("/bin/reins-runtime", false), ["/bin/reins-runtime"]);
  });

  test("the runtime's flags", () => {
    assert.deepEqual(
      runtimeArgs({
        settings: "/s.json",
        store: "sqlite:/runs.db",
        stateDir: "/state",
        recover: true,
        leaseMs: 30000,
        allowEndpoint: ["http://127.0.0.1:1/v1"],
        allowEndpointKey: { LOCAL_KEY: "http://127.0.0.1:2/v1" },
        allowKeyEnv: ["PROVIDER_KEY"],
        allowEnvFrom: ["WORKER_TOKEN"],
        isolationClaims: "refuse",
        runtimeLog: true,
        args: ["--extra"],
      }),
      [
        "--settings", "/s.json", "--store", "sqlite:/runs.db", "--state-dir", "/state", "--recover", "--lease-ms", "30000",
        "--allow-endpoint", "http://127.0.0.1:1/v1", "--allow-endpoint-key", "LOCAL_KEY=http://127.0.0.1:2/v1",
        "--allow-key-env", "PROVIDER_KEY", "--allow-env-from", "WORKER_TOKEN", "--isolation-claims", "refuse", "--log", "--extra",
      ],
    );
  });

  test("isolationClaims reaches the runtime", { skip }, async (t) => {
    // --isolation-claims refuse (revision 1.4): a host tool that declares process isolation is
    // disabled with isolation_unavailable and data.reason not_contained, and never invoked; by
    // default (accept) the same tool runs.
    const ran: unknown[] = [];
    const boxed = tool(
      { name: "boxed", description: "Claims to run in a separate process.", input_schema: { type: "object" }, idempotent: true, isolation: "process" },
      (call) => {
        ran.push(call.args);
        return { value: { ran: true } };
      },
    );
    const tryBoxed = (call: { event: { type: string; value?: unknown; error?: { code: string; data?: unknown } } }) => {
      if (call.event.type === "start") return { action: callTool("boxed", {}) };
      const error = call.event.error;
      return { action: finish(error === undefined ? { ran: call.event.value ?? null } : { code: error.code, data: error.data ?? null }) };
    };
    const attempt = async (isolationClaims: "refuse" | undefined) => {
      const { client } = await connect(t, { isolationClaims, controllers: { tryBoxed }, tools: [boxed] });
      const snapshot = await client.start({ config: { controller: hosted("tryBoxed"), tools: ["boxed"], policy: staticPolicy("allow") } }, step());
      const result = await client.wait(snapshot.run, step());
      await client.close();
      assert.equal(result.status, "completed", JSON.stringify(result));
      return result.output;
    };
    assert.deepEqual(await attempt("refuse"), { code: "isolation_unavailable", data: { reason: "not_contained", tool: "boxed", isolation: "process" } });
    assert.deepEqual(ran, []);
    assert.deepEqual(await attempt(undefined), { ran: { ran: true } });
    assert.deepEqual(ran, [{}]);
  });

  test("a runtime that refuses its arguments says how it ended", { skip }, async () => {
    const started = Date.now();
    await assert.rejects(
      Client.connect({ runtime: needRuntime(), args: ["--no-such-flag"], signal: AbortSignal.timeout(30_000) }),
      (error: Error) => error instanceof ClosedError && /exited with code 2/.test(error.message) && /no-such-flag/.test(error.message),
    );
    assert.ok(Date.now() - started < 10_000);
    await assert.rejects(Client.connect({ runtime: "/nonexistent/reins-runtime" }), /nonexistent/);
  });
});

// Release test "run without a terminal": a host program in a new session (no controlling
// terminal), with standard input closed and an empty environment, runs a run whose tool call
// needs an approval, answers it through the API, and prints only the structured result.
const HEADLESS_HOST = `
import { openSync, closeSync } from "node:fs";
import { isatty } from "node:tty";

const reins = await import(process.argv[2]);
if ([0, 1, 2].some((fd) => isatty(fd))) throw new Error("a standard stream is a terminal");
let tty;
try {
  tty = openSync("/dev/tty", "r");
} catch {
  tty = undefined;
}
if (tty !== undefined) {
  closeSync(tty);
  throw new Error("this process has a controlling terminal");
}

const note = reins.tool({ name: "note", description: "Record a note.", effects: [], idempotent: true }, (call) => ({ value: { noted: call.args.text } }));
const controller = reins.script(async (ctx) => ctx.success(await ctx.tool("note", { text: "ship it" })));
const client = await reins.Client.connect({ runtime: process.argv[3], controllers: { s: controller }, tools: [note], log: () => {} });
try {
  const snapshot = await client.start({
    task: { goal: "note something" },
    config: { controller: reins.hosted("s"), tools: ["note"], policy: reins.staticPolicy("deny", { tool: "note", decision: "defer" }) },
  });
  let asked = 0;
  for await (const event of await client.subscribe(snapshot.run, 0)) {
    if (reins.isEvent(event, "approval.requested")) {
      asked += 1;
      await client.resolve(snapshot.run, event.id, reins.allow({ reason: "approved by the host program" }));
    }
  }
  const result = await client.wait(snapshot.run);
  process.stdout.write(JSON.stringify({ status: result.status, output: result.output, asked }) + "\\n");
} finally {
  await client.close();
}
`;

describe("headless hosts", { skip }, () => {
  test("a host program runs without a terminal or input", async (t) => {
    const dir = tempDir(t, "reins-headless-");
    const host = join(dir, "host.mjs");
    writeFileSync(host, HEADLESS_HOST);
    const index = pathToFileURL(fileURLToPath(new URL("../src/index.ts", import.meta.url))).href;
    const child = spawn(process.execPath, [host, index, needRuntime()], { detached: true, env: {}, stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (text: string) => (stdout += text));
    child.stderr.setEncoding("utf8").on("data", (text: string) => (stderr += text));
    const code = await new Promise<number | null>((resolve) => child.on("close", resolve));
    assert.equal(code, 0, stderr);
    assert.equal(stderr, "");
    assert.deepEqual(JSON.parse(stdout), { status: "completed", output: { noted: "ship it" }, asked: 1 });
  });
});
