// The runtime process under stress: killed in the middle of calls (every pending call, served
// handler and subscription ends promptly, saying how the process ended), recovery by another
// process over a SQLite store (after a clean close, and after the owner was killed), and many
// runs sharing one runtime, closed while calls wait.

import assert from "node:assert/strict";
import { join } from "node:path";
import type { Writable } from "node:stream";
import { describe, test } from "node:test";

import {
  Client,
  ClosedError,
  type ControllerFunction,
  type DecideCall,
  type Decision,
  ReinsError,
  askInput,
  callTool,
  finish,
  hosted,
  staticPolicy,
  tool,
  value,
} from "../src/index.ts";
import { KILLED, Tracer, connect, deferred, needRuntime, noRuntime, sleep, step, tempDir } from "./helpers.ts";

/** Asks for input on start and finishes with the answer. */
const asker: ControllerFunction = (call: DecideCall): Decision => {
  if (call.event.type === "start") return { state: { asked: true }, action: askInput("answer?") };
  return { action: finish({ answer: call.event.value ?? null, state: call.state }) };
};

/** Arguments of a SQLite store and a state directory in dir. */
const durable = (dir: string) => ({ store: `sqlite:${join(dir, "runs.db")}`, stateDir: join(dir, "state") });

describe("the runtime process", { skip: noRuntime }, () => {
  test("a failed write says how the runtime ended", async () => {
    const stall: ControllerFunction = (call) =>
      new Promise((_, reject) => {
        call.signal.addEventListener("abort", () => reject(call.signal.reason));
      });
    const client = await Client.connect({ runtime: needRuntime(), controllers: { stall }, log: () => undefined });
    const { run } = await client.start({ config: { controller: hosted("stall") } }, step());
    // Not answered before the runtime ends: the run is waiting for its controller.
    const waiting = client.result(run, { waitMs: 60_000 });
    // Writing can fail before the runtime's output ends.
    (client as unknown as { output: Writable }).output.destroy(new Error("broken pipe"));
    process.kill(client.pid!, "SIGKILL");
    await assert.rejects(waiting, KILLED);
    await assert.rejects(client.close(), KILLED);
  });

  for (const signal of ["SIGKILL", "SIGTERM"] as const) {
    test(`the runtime ended by ${signal} in the middle of calls`, async (t) => {
      const deciding = deferred();
      const decideEnded = deferred<unknown>();
      const stall: ControllerFunction = (call) => {
        deciding.resolve();
        return new Promise((_, reject) => {
          call.signal.addEventListener("abort", () => {
            decideEnded.resolve(call.signal.reason);
            reject(call.signal.reason);
          });
        });
      };
      // Not the helper's connect: close reports how the process ended, which the test checks.
      const tracer = new Tracer();
      const client = await Client.connect({
        runtime: needRuntime(),
        controllers: { stall },
        trace: tracer.trace,
        log: (message) => t.diagnostic(message),
        signal: AbortSignal.timeout(30_000),
      });
      t.after(() => client.kill().catch(() => undefined));
      const snapshot = await client.start({ config: { controller: hosted("stall") } }, step());
      await deciding.promise;
      const subscription = await client.subscribe(snapshot.run, 0, step());
      const streamed: string[] = [];
      const stream = (async () => {
        for await (const event of subscription) streamed.push(event.type);
      })();
      const calls = {
        result: client.result(snapshot.run, { waitMs: 60_000 }),
        wait: client.wait(snapshot.run),
        events: client.events(snapshot.run, snapshot.seq + 100, { waitMs: 60_000 }),
      };
      // Let the requests reach the runtime, then end it.
      await sleep(300);
      assert.equal(tracer.sent(`"op":"result"`).length, 2, "result and wait reached the runtime");
      process.kill(client.pid!, signal);
      const began = Date.now();
      for (const [name, call] of Object.entries(calls)) {
        await assert.rejects(call, (error) => {
          assert.ok(error instanceof ClosedError, `${name}: ${String(error)}`);
          if (signal === "SIGKILL") assert.match((error as Error).message, KILLED, name);
          return true;
        });
      }
      await assert.rejects(stream, ClosedError);
      assert.ok(streamed.includes("run.started"), streamed.join(" "));
      assert.ok(Date.now() - began < 5000, "every call ends promptly");
      // SIGKILL ends the connection under the handler; SIGTERM lets the runtime cancel it first.
      const reason = await decideEnded.promise;
      assert.ok(reason instanceof ClosedError || (reason as DOMException).name === "AbortError", String(reason));
      assert.ok((await client.done) instanceof ClosedError);
      await assert.rejects(client.result(snapshot.run, step()), ClosedError);
      if (signal === "SIGKILL") await assert.rejects(client.close(), KILLED);
      else await client.close().catch((error: Error) => assert.match(error.message, /the runtime/));
      tracer.check();
    });
  }

  test("another process resumes a run after a clean close", async (t) => {
    const dir = tempDir(t, "reins-ts-durable-");
    const first = (await connect(t, { ...durable(dir), controllers: { asker } })).client;
    const snapshot = await first.start({ config: { controller: hosted("asker") }, run: "run_durable" }, step());
    const waiting = await first.wait(snapshot.run, step());
    assert.equal(waiting.status, "awaiting_input");
    await first.close();
    await first.close();
    await assert.rejects(first.result(snapshot.run, step()), ClosedError);

    const second = (await connect(t, { ...durable(dir), controllers: { asker } })).client;
    const resumed = await second.resume(snapshot.run, step());
    assert.equal(resumed.status, "awaiting_input");
    assert.equal((await second.resume(snapshot.run, step())).run, snapshot.run);
    await second.resolve(snapshot.run, waiting.pending[0]!.id, value(42), step());
    const result = await second.wait(snapshot.run, step());
    assert.equal(result.status, "completed");
    assert.deepEqual(result.output, { answer: 42, state: { asked: true } });
    const page = await second.events(snapshot.run, 0, { limit: 1000, ...step() });
    assert.ok(page.done);
    assert.ok(page.events.some((event) => event.type === "run.resumed"), page.events.map((event) => event.type).join(" "));
  });

  test("another process resumes a run after its owner was killed", async (t) => {
    const dir = tempDir(t, "reins-ts-killed-");
    let attempts = 0;
    const started = deferred();
    const flaky = tool({ name: "flaky", description: "Hangs the first time.", effects: [], idempotent: true }, (call) => {
      attempts++;
      if (attempts === 1) {
        started.resolve();
        return new Promise((_, reject) => call.signal.addEventListener("abort", () => reject(call.signal.reason)));
      }
      return { value: { attempt: attempts } };
    });
    const controllers = {
      "tool-then-finish": (call: DecideCall): Decision =>
        call.event.type === "start" ? { action: callTool("flaky", {}) } : { action: finish(call.event.value) },
    };
    const options = { ...durable(dir), leaseMs: 300, controllers, tools: [flaky] };
    const first = (await connect(t, options)).client;
    const snapshot = await first.start(
      { config: { controller: hosted("tool-then-finish"), tools: ["flaky"], policy: staticPolicy("allow") } },
      step(),
    );
    await started.promise;
    await first.kill();
    assert.ok(first.error instanceof ClosedError);

    const second = (await connect(t, options)).client;
    const deadline = Date.now() + 30_000;
    let resumed;
    for (;;) {
      try {
        resumed = await second.resume(snapshot.run, step());
        break;
      } catch (error) {
        // The killed process still holds the lease, for at most leaseMs.
        if (!(error instanceof ReinsError) || error.code !== "conflict" || error.data?.["reason"] !== "run_owned" || Date.now() > deadline) throw error;
        await sleep(100);
      }
    }
    const result = await second.wait(resumed.run, step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { attempt: 2 });
  });

  test("many runs share one runtime, and close ends the calls that wait", async (t) => {
    const finisher: ControllerFunction = (call) => ({ action: finish({ input: call.input }) });
    const { client } = await connect(t, { controllers: { finisher, asker } });
    const results = await Promise.all(
      Array.from({ length: 32 }, async (_, index) => {
        const snapshot = await client.start({ task: { input: { index } }, config: { controller: hosted("finisher") } }, step());
        return client.wait(snapshot.run, step());
      }),
    );
    assert.deepEqual(
      results.map((result) => [result.status, (result.output as { input: { index: number } }).input.index]),
      Array.from({ length: 32 }, (_, index) => ["completed", index]),
    );
    const parked = await Promise.all(
      Array.from({ length: 8 }, async () => {
        const snapshot = await client.start({ config: { controller: hosted("asker") } }, step());
        assert.equal((await client.wait(snapshot.run, step())).status, "awaiting_input");
        return snapshot;
      }),
    );
    const inFlight = parked.map((snapshot) =>
      client.events(snapshot.run, snapshot.seq + 1000, { waitMs: 60_000 }).then(
        () => "answered",
        (error: unknown) => error,
      ),
    );
    await sleep(200);
    const began = Date.now();
    await client.close();
    for (const outcome of await Promise.all(inFlight)) assert.ok(outcome instanceof ClosedError, String(outcome));
    assert.ok(Date.now() - began < 5000);
  });
});
