// What a host serves: controllers (a script among them), tools with progress, model providers
// with deltas, and policies, against the runtime; and handlers that misbehave, against a fake
// runtime. Every request that is not cancelled gets exactly one valid reply; a cancelled one
// gets none and its handler is aborted.

import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  type ChatOutput,
  type DecideCall,
  type Decision,
  type ModelCall,
  type PolicyQuery,
  ReinsError,
  type ReinsEvent,
  SCRIPT_CAPABILITIES,
  type ToolCall,
  allow,
  chatRequest,
  deny,
  disposable,
  finish,
  hostPolicy,
  hosted,
  isCode,
  isEvent,
  isEphemeral,
  policyAllow,
  policyDefer,
  script,
  staticPolicy,
  tool,
  userText,
  value,
} from "../src/index.ts";
import { ALL_CAPABILITIES } from "../src/types.ts";
import { fireAt, timeoutSignal } from "../src/internal/timer.ts";
import { setTimeout as sleepFor } from "node:timers/promises";
import { attachFake, connect, deferred, noRuntime, sleep, step, tempDir } from "./helpers.ts";

const skip = noRuntime;

/** A script that asks for input and then finishes with the answer. */
const askThenFinish = () =>
  script(async (ctx) => {
    const answer = await ctx.input("go on?");
    return ctx.success({ answer });
  });

describe("served handlers with the runtime", { skip }, () => {
  test("a script controller with host tools, models and a policy", async (t) => {
    const subscribed = deferred();
    const lint = tool(
      { name: "lint", description: "Lint.", input_schema: { type: "object" }, effects: ["fs.read"], idempotent: true },
      async (call, progress) => {
        if (call.workspace === undefined || JSON.stringify(call.workspace.grants) !== `["fs.read"]`) {
          throw new ReinsError("internal", `the call's workspace handle: ${JSON.stringify(call.workspace)}`);
        }
        await subscribed.promise;
        progress({ done: 1, of: 2 });
        progress({ done: 2, of: 2 });
        return { value: { warnings: 0 }, evidence: [{ name: "lint", passed: true }] };
      },
    );
    const guardedCalls: ToolCall[] = [];
    const guarded = tool({ name: "guarded", description: "Needs approval.", effects: ["fs.write"] }, (call) => {
      guardedCalls.push(call);
      return { value: { wrote: (call.args as { path: string }).path } };
    });
    const modelCalls: ModelCall[] = [];
    const model = (call: ModelCall, delta: (item: unknown) => void): ChatOutput => {
      modelCalls.push(call);
      const request = chatRequest(call);
      delta({ text: "Hel" });
      delta({ text: "lo" });
      return { text: `Hello, ${request.messages[0]!.content as string}`, tool_calls: [], stop: "end", usage: { input_tokens: 3, output_tokens: 2 } };
    };
    const queries: PolicyQuery[] = [];
    const gate = (query: PolicyQuery) => {
      queries.push(query);
      return query.tool === "guarded" ? policyDefer("writes need approval") : policyAllow("read-only");
    };
    const controller = script(async (ctx) => {
      const task = (ctx.task as { task: string }).task;
      ctx.emit("begin", { task });
      const linted = await ctx.tool("lint", {});
      const reply = (await ctx.model("coder", { messages: [userText(task)], max_tokens: 64 })) as unknown as ChatOutput;
      const wrote = await ctx.tool("guarded", { path: "a.txt" });
      const choice = await ctx.input("which ending?");
      await ctx.checkpoint("half");
      ctx.emit("end");
      return ctx.success({ lint: linted, evidence: linted.evidence?.length ?? 0, text: reply.text, wrote, choice });
    });

    const { client } = await connect(t, {
      controllers: { script: controller, finisher: () => ({ action: finish() }) },
      tools: [lint, guarded],
      models: { scripted: model },
      policies: { gate },
    });
    for (const name of ["signal", "verify", "budget"]) assert.equal(client.hasCapability(name), false, name);
    const snapshot = await client.start(
      {
        task: { goal: "world", workspace: disposable(tempDir(t, "reins-ts-"), "fs.read", "fs.write") },
        config: {
          controller: hosted("script"),
          models: { coder: { provider: "scripted", model: "m1" } },
          tools: ["lint", "guarded"],
          policy: hostPolicy("gate"),
          grants: ["fs.read", "fs.write"],
        },
      },
      step(),
    );
    const subscription = await client.subscribe(snapshot.run, 0, step());
    assert.equal(subscription.run, snapshot.run);
    subscribed.resolve();
    const events: ReinsEvent[] = [];
    const approvals: string[] = [];
    const inputs: string[] = [];
    for await (const event of subscription) {
      events.push(event);
      if (isEvent(event, "approval.requested")) {
        approvals.push(event.id);
        assert.equal(event.tool, "guarded");
        assert.deepEqual(event.args, { path: "a.txt" });
        await client.resolve(snapshot.run, event.id, allow({ reason: "looks fine" }), step());
      } else if (isEvent(event, "input.requested")) {
        inputs.push(event.id);
        assert.equal(event.prompt, "which ending?");
        const waiting = await client.result(snapshot.run, step());
        assert.equal(waiting.status, "awaiting_input");
        assert.deepEqual(
          waiting.pending.map((pending) => [pending.kind, pending.id]),
          [["input", event.id]],
        );
        await client.resolve(snapshot.run, event.id, value("b"), step());
        await assert.rejects(client.resolve(snapshot.run, event.id, value("b"), step()), (error) => isCode(error, "already_resolved"));
      }
    }
    assert.ok(subscription.ended && subscription.error === undefined);
    assert.deepEqual([approvals.length, inputs.length], [1, 1]);
    const types = events.map((event) => event.type);
    for (const type of ["tool.progress", "model.delta", "custom", "checkpoint.saved", "approval.resolved", "input.resolved", "evidence.recorded", "run.completed"]) {
      assert.ok(types.includes(type), `no ${type} in ${types.join(" ")}`);
    }
    assert.equal(types.filter((type) => type === "custom").length, 2);
    for (const event of events) {
      assert.equal(isEphemeral(event), event.type === "model.delta" || event.type === "tool.progress", event.type);
      if (isEvent(event, "custom") && event.name === "begin") assert.deepEqual(event.data, { task: "world" });
      if (isEvent(event, "checkpoint.saved")) assert.equal(event.label, "half");
    }
    const result = await client.result(snapshot.run, step());
    assert.equal(result.status, "completed");
    assert.deepEqual(result.output, { lint: { warnings: 0 }, evidence: 1, text: "Hello, world", wrote: { wrote: "a.txt" }, choice: "b" });
    assert.deepEqual([result.usage.input_tokens, result.usage.output_tokens], [3, 2]);
    assert.equal(guardedCalls.length, 1);
    assert.deepEqual(
      modelCalls.map((call) => [call.role, call.model, call.provider, call.run]),
      [["coder", "m1", "scripted", snapshot.run]],
    );
    assert.deepEqual(
      queries.map((query) => query.tool),
      ["lint", "guarded"],
    );
    assert.match(queries[1]!.args_hash, /^sha256:[0-9a-f]{64}$/);
    assert.equal(queries[1]!.run, snapshot.run);
    assert.deepEqual(queries[1]!.effects, ["fs.write"]);
    const durable = (await client.events(snapshot.run, 0, { limit: 1000, ...step() })).events;
    assert.deepEqual(
      durable.map((event) => event.type),
      events.filter((event) => !isEphemeral(event)).map((event) => event.type),
    );
  });

  test("scripts and the verification gate", async (t) => {
    const controller = script(async (ctx) => {
      const answer = await ctx.input("ready?");
      await ctx.checkpoint();
      return ctx.success({ answer });
    });
    for (const capabilities of [SCRIPT_CAPABILITIES, ALL_CAPABILITIES]) {
      await t.test(`offering ${capabilities.length} capabilities`, async (t) => {
        const { client } = await connect(t, { controllers: { script: controller }, capabilities });
        for (const verify of [undefined, { require: ["tests"] }]) {
          const snapshot = await client.start({ config: { controller: hosted("script"), ...(verify ? { verify } : {}) } }, step());
          const waiting = await client.wait(snapshot.run, step());
          assert.equal(waiting.status, "awaiting_input");
          await client.resolve(snapshot.run, waiting.pending[0]!.id, value("yes"), step());
          const result = await client.wait(snapshot.run, step());
          if (verify === undefined) {
            assert.equal(result.status, "completed");
            assert.deepEqual(result.output, { answer: "yes" });
          } else {
            // No evidence named tests: the gate refuses the finish and the run fails.
            assert.equal(result.status, "failed");
            assert.equal(result.error?.code, "verification_failed");
          }
        }
      });
    }
  });

  test("served controllers narrow the offered capabilities", async (t) => {
    const cases: [string, Parameters<typeof connect>[1], string[], string[]][] = [
      ["a script", { controllers: { script: askThenFinish(), finisher: () => ({ action: finish() }) } }, ["input", "checkpoint", "emit", "workspaces"], ["signal", "verify", "budget"]],
      ["no script", { controllers: { finisher: () => ({ action: finish() }) } }, ["signal", "verify", "budget"], []],
      ["a script and every capability asked for", { controllers: { script: askThenFinish() }, capabilities: ALL_CAPABILITIES }, ["signal", "verify"], []],
    ];
    for (const [name, options, want, avoid] of cases) {
      await t.test(name, async (t) => {
        const { client } = await connect(t, options);
        for (const capability of want) assert.ok(client.hasCapability(capability), `${client.capabilities} without ${capability}`);
        for (const capability of avoid) assert.ok(!client.hasCapability(capability), `${client.capabilities} with ${capability}`);
      });
    }
    // A script run refuses signals: the runtime does not accept one.
    const { client } = await connect(t, { controllers: { s: askThenFinish() } });
    const snapshot = await client.start({ task: { goal: "ask" }, config: { controller: hosted("s") } }, step());
    const waiting = await client.wait(snapshot.run, step());
    await assert.rejects(client.signal(snapshot.run, { note: "stop" }, step()), (error) => isCode(error, "unsupported_capability"));
    await client.resolve(snapshot.run, waiting.pending[0]!.id, value(true), step());
    const result = await client.wait(snapshot.run, step());
    assert.deepEqual(result.output, { answer: true });
  });

  test("path_args bind a served tool's paths", async (t) => {
    // A served tool names the paths of a call with path_args (protocol 1.3): rules with paths
    // match it, its approval requests carry the paths, and a path outside the workspace fails
    // the call before policy is asked.
    const wrote: string[] = [];
    const edit = tool(
      { name: "docs.edit", description: "Edit documents.", effects: ["net"], idempotent: true, path_args: ["/path", "/also"] },
      (call) => {
        wrote.push((call.args as { path: string }).path);
        return { value: { ok: true } };
      },
    );
    const controller = script(async (ctx) => {
      await ctx.tool("docs.edit", { path: "docs/a.md", also: ["docs/b.md"] });
      const codes: string[] = [];
      for (const args of [{ path: "docs/c.md", also: ["src/main.ts"] }, { path: "docs/../../etc/passwd" }]) {
        try {
          await ctx.tool("docs.edit", args);
          codes.push("ran");
        } catch (error) {
          codes.push(error instanceof ReinsError ? error.code : String(error));
        }
      }
      return ctx.success({ codes });
    });
    const { client } = await connect(t, { controllers: { s: controller }, tools: [edit] });
    const snapshot = await client.start(
      {
        task: { goal: "edit" },
        config: {
          controller: hosted("s"),
          tools: ["docs.edit"],
          policy: staticPolicy("deny", { tool: "docs.edit", paths: ["docs/**"], decision: "allow" }, { tool: "docs.edit", decision: "defer" }),
          grants: ["net"],
        },
      },
      step(),
    );
    const paths: unknown[] = [];
    const subscription = await client.subscribe(snapshot.run, 0, step());
    for await (const event of subscription) {
      if (isEvent(event, "approval.requested")) {
        paths.push(event.paths);
        await client.resolve(snapshot.run, event.id, deny(), step());
      }
    }
    const result = await client.wait(snapshot.run, step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { codes: ["denied", "validation_failed"] });
    assert.deepEqual(paths, [["docs/c.md", "src/main.ts"]]);
    assert.deepEqual(wrote, ["docs/a.md"]);
  });

  test("a cancelled run cancels the tool call in flight", async (t) => {
    const started = deferred();
    const aborted = deferred<unknown>();
    const slow = tool({ name: "slow", description: "Waits for its cancellation." }, async (call) => {
      started.resolve();
      await new Promise<void>((resolve) => call.signal.addEventListener("abort", () => resolve(), { once: true }));
      aborted.resolve(call.signal.reason);
      throw call.signal.reason;
    });
    const controller = script(async (ctx) => ctx.success((await ctx.tool("slow", {})).value));
    const { client } = await connect(t, { controllers: { s: controller }, tools: [slow] });
    const snapshot = await client.start({ config: { controller: hosted("s"), tools: ["slow"], policy: staticPolicy("allow") } }, step());
    await started.promise;
    await client.cancel(snapshot.run, { reason: "enough", ...step() });
    const reason = await aborted.promise;
    assert.ok(reason instanceof Error && reason.name === "AbortError", String(reason));
    const result = await client.wait(snapshot.run, step());
    assert.equal(result.status, "cancelled");
  });
});

describe("served handlers that misbehave", () => {
  test("every request that is not cancelled gets exactly one valid reply", async (t) => {
    let lateCalls = 0;
    const cancelled = deferred<unknown>();
    const plain = (name: string, invoke: Parameters<typeof tool>[1]) => tool({ name, description: name }, invoke);
    const tools = [
      plain("throws", () => {
        throw new Error("boom");
      }),
      plain("throws-nothing", () => {
        throw undefined;
      }),
      plain("bad-code", () => {
        throw new ReinsError("Not A Code", "made up");
      }),
      plain("x-code", () => {
        throw new ReinsError("x_rate_limited", "slow down", { data: { after_ms: 50 } });
      }),
      plain("bad-data", () => {
        throw new ReinsError("tool_failed", "the data is broken", { data: { ratio: Number.NaN } });
      }),
      plain("bad-value", () => ({ value: { f: Number.POSITIVE_INFINITY } })),
      plain("bad-evidence", () => ({ value: 1, evidence: [{ name: "e", passed: true, data: Number.NaN }] })),
      plain("empty-error", () => {
        throw new ReinsError("", "");
      }),
      plain("blocks", (call) => new Promise((_, reject) => call.signal.addEventListener("abort", () => reject(call.signal.reason), { once: true }))),
      plain("ignores-deadline", async () => {
        await sleep(400);
        lateCalls++;
        return { value: "late" };
      }),
      plain("cancelled", async (call, progress) => {
        progress("working");
        await new Promise((resolve) => call.signal.addEventListener("abort", resolve, { once: true }));
        cancelled.resolve(call.signal.reason);
        progress("after cancel");
        return { value: "after cancel" };
      }),
    ];
    const models = {
      throws: () => {
        throw new TypeError("model bug");
      },
      "bad-output": () => Number.NaN,
      cycle: () => {
        const output: Record<string, unknown> = {};
        output["self"] = output;
        return output;
      },
    };
    const policies = {
      throws: () => {
        throw new Error("policy bug");
      },
    };
    const controllers = {
      throws: () => {
        throw new Error("controller bug");
      },
      "bad-state": () => ({ state: "not an object", action: finish() }),
      "no-action": () => ({}) as Decision,
      "bad-emit": () => ({ action: finish(), emit: [{ name: "x", data: Number.NaN }] }),
      "bad-error-code": () => {
        throw new ReinsError("oops", "a code of my own");
      },
      "returns-nothing": () => undefined as unknown as Decision,
    };
    const logged: string[] = [];
    const { fake, tracer } = await attachFake(t, { tools, models, policies, controllers, log: (message) => logged.push(message) });
    tracer.allowInvalid("never");

    const invoke = (id: string, capability: string, args: unknown, deadlineMs: number) =>
      fake.send({ v: 1, op: "invoke", id, run: "run_1", capability, effect: `run_1/${id}`, args, deadline_ms: deadlineMs });
    const replyTo = (id: string) => fake.await((message) => message["id"] === id && ("error" in message || "value" in message || "action" in message));
    const invokes: Record<string, [string, string | RegExp]> = {
      "tool:throws": ["tool_failed", "boom"],
      "tool:throws-nothing": ["tool_failed", "the tool throws-nothing failed"],
      "tool:bad-code": ["tool_failed", `made up (the code "Not A Code" is neither in the registry nor an application code)`],
      "tool:x-code": ["x_rate_limited", "slow down"],
      "tool:bad-data": ["tool_failed", "the data is broken"],
      "tool:bad-value": ["tool_failed", "cannot be encoded"],
      "tool:bad-evidence": ["tool_failed", "cannot be encoded"],
      "tool:empty-error": ["tool_failed", ""],
      "tool:unknown": ["unsupported_capability", "this host does not provide tool:unknown"],
      "model:throws": ["model_failed", "model bug"],
      "model:bad-output": ["model_failed", "cannot be encoded"],
      "model:cycle": ["model_failed", "cyclic"],
      "policy:throws": ["internal", "policy bug"],
    };
    let index = 0;
    for (const capability of Object.keys(invokes)) {
      index++;
      const args = capability.startsWith("policy:")
        ? { effect: "run_1/3", tool: "t", args: {}, args_hash: `sha256:${"0".repeat(64)}`, effects: [] }
        : {};
      invoke(`call_${index}`, capability, args, 30_000);
    }
    index = 0;
    for (const [capability, [code, message]] of Object.entries(invokes)) {
      index++;
      const reply = await replyTo(`call_${index}`);
      const error = reply["error"] as { code: string; message: string; data?: unknown };
      assert.ok(error !== undefined, `${capability}: ${JSON.stringify(reply)}`);
      assert.equal(error.code, code, `${capability}: ${JSON.stringify(error)}`);
      if (typeof message === "string") assert.ok(error.message.includes(message), `${capability}: ${error.message}`);
      else assert.match(error.message, message);
      if (capability === "tool:x-code") assert.deepEqual(error.data, { after_ms: 50 });
    }

    const decides: Record<string, [string, string]> = {
      throws: ["internal", "controller bug"],
      "bad-state": ["internal", "the controller state must be a JSON object, not a string"],
      "no-action": ["internal", "the decision has no action"],
      "bad-emit": ["internal", "the custom events cannot be encoded: /0/data: NaN is not a JSON number"],
      "bad-error-code": ["internal", "oops"],
      "returns-nothing": ["internal", "the controller returned no decision"],
      nobody: ["not_found", "this host serves no controller"],
    };
    for (const name of Object.keys(decides)) {
      fake.send({ v: 1, op: "decide", id: `decide/${name}`, run: "run_1", controller: name, input: {}, state: {}, event: { type: "start" } });
    }
    for (const [name, [code, message]] of Object.entries(decides)) {
      const error = (await replyTo(`decide/${name}`))["error"] as { code: string; message: string; data?: unknown };
      assert.equal(error?.code, code, `${name}: ${JSON.stringify(error)}`);
      assert.ok(error.message.includes(message), `${name}: ${error.message}`);
      // A controller this host does not serve is named in data.controller (protocol section 13).
      if (code === "not_found") assert.deepEqual(error.data, { controller: name });
    }

    // A handler that blocks until its deadline gets deadline_exceeded, sent at the deadline.
    const began = Date.now();
    invoke("blocks", "tool:blocks", {}, 200);
    const blocked = (await replyTo("blocks"))["error"] as { code: string };
    assert.equal(blocked.code, "deadline_exceeded");
    assert.ok(Date.now() - began >= 150 && Date.now() - began < 5000, `${Date.now() - began} ms`);

    // A handler that ignores its deadline still gets exactly one reply (the runtime discards it).
    invoke("late", "tool:ignores-deadline", {}, 50);
    assert.equal((await replyTo("late"))["value"], "late");

    // A cancelled request gets no reply and no stream item after the cancel; its handler's
    // signal is aborted.
    invoke("cancelled", "tool:cancelled", {}, 30_000);
    await fake.await((message) => message["id"] === "cancelled" && message["delta"] === "working");
    const at = fake.received.length;
    fake.send({ v: 1, op: "cancel", id: "cancelled" });
    const reason = await cancelled.promise;
    assert.ok(reason instanceof Error && reason.name === "AbortError", String(reason));

    // A second request with the same ID while the first is in flight is ignored.
    invoke("twice", "tool:blocks", {}, 300);
    invoke("twice", "tool:x-code", {}, 300);
    await sleep(600);
    const after = fake.received.slice(at);
    assert.deepEqual(after.filter((message) => message["id"] === "cancelled"), []);
    const twice = after.filter((message) => message["id"] === "twice");
    assert.equal(twice.length, 1, JSON.stringify(twice));
    assert.equal((twice[0]!["error"] as { code: string }).code, "deadline_exceeded");
    assert.ok(logged.some((message) => message.includes("second request")), logged.join("\n"));
    assert.equal(lateCalls, 1);
  });

  test("deadlines beyond the longest timer are kept", async (t) => {
    // setTimeout runs a delay over 2^31-1 ms after 1 ms; a deadline that far away (deadline_ms goes
    // up to 2^53-1) must not abort the handler at once.
    const waits = tool({ name: "waits", description: "Waits 150 ms, honouring its signal." }, async (call) => {
      await sleepFor(150, undefined, { signal: call.signal });
      return { value: { ok: true } };
    });
    const { fake } = await attachFake(t, { tools: [waits] });
    const deadlines: Record<string, number> = { d31: 2 ** 31, d32: 2 ** 32, d33: 3_000_000_000, max: Number.MAX_SAFE_INTEGER, short: 40 };
    for (const [id, deadlineMs] of Object.entries(deadlines)) {
      fake.send({ v: 1, op: "invoke", id, run: "run_1", capability: "tool:waits", effect: `run_1/${id}`, args: {}, deadline_ms: deadlineMs });
    }
    for (const id of ["d31", "d32", "d33", "max"]) {
      const reply = await fake.await((message) => message["id"] === id && ("error" in message || "value" in message));
      assert.deepEqual(reply["value"], { ok: true }, `${id}: ${JSON.stringify(reply)}`);
    }
    // A handler that passes its signal on rejects with an AbortError when its deadline passes:
    // that is still deadline_exceeded, not cancelled.
    const short = await fake.await((message) => message["id"] === "short" && ("error" in message || "value" in message));
    assert.equal((short["error"] as { code: string }).code, "deadline_exceeded", JSON.stringify(short));
  });

  test("served controller signal aborts at deadline", async (t) => {
    // With capability deadline a decide request carries deadline_ms (section 6.1): the controller
    // sees it, its signal aborts at the deadline with a TimeoutError, and the request is answered
    // deadline_exceeded. Without it only a cancel aborts the signal. A host offers the capability.
    const seen: { id: string; deadlineMs: number | undefined; deadline: number | undefined; aborted: unknown }[] = [];
    const slow = (call: DecideCall) =>
      new Promise<Decision>((_, reject) => {
        const entry = { id: call.id, deadlineMs: call.deadlineMs, deadline: call.deadline, aborted: undefined as unknown };
        seen.push(entry);
        call.signal.addEventListener("abort", () => {
          entry.aborted = call.signal.reason;
          reject(call.signal.reason);
        });
      });
    const { fake } = await attachFake(t, { controllers: { slow } });
    assert.ok((fake.received[0]!["params"] as { capabilities: string[] }).capabilities.includes("deadline"));
    const began = Date.now();
    fake.send({ v: 1, op: "decide", id: "run_1/0", run: "run_1", input: null, state: {}, event: { type: "start" }, deadline_ms: 300 });
    const reply = await fake.await((message) => message["id"] === "run_1/0");
    const elapsed = Date.now() - began;
    assert.equal((reply["error"] as { code: string }).code, "deadline_exceeded", JSON.stringify(reply));
    assert.ok(elapsed >= 250 && elapsed < 3000, `answered after ${elapsed} ms`);
    assert.equal(seen[0]!.deadlineMs, 300);
    assert.ok(seen[0]!.deadline! >= began + 290 && seen[0]!.deadline! <= Date.now(), String(seen[0]!.deadline));
    assert.equal((seen[0]!.aborted as DOMException).name, "TimeoutError");
    // Without deadline_ms the decision runs until the runtime cancels it.
    const at = fake.received.length;
    fake.send({ v: 1, op: "decide", id: "run_1/1", run: "run_1", input: null, state: {}, event: { type: "start" } });
    await sleep(600);
    assert.deepEqual(
      { deadlineMs: seen[1]!.deadlineMs, deadline: seen[1]!.deadline, aborted: seen[1]!.aborted },
      { deadlineMs: undefined, deadline: undefined, aborted: undefined },
    );
    fake.send({ v: 1, op: "cancel", id: "run_1/1" });
    await sleep(100);
    assert.equal((seen[1]!.aborted as DOMException).name, "AbortError");
    assert.deepEqual(fake.received.slice(at).filter((message) => message["id"] === "run_1/1"), []);
  });

  test("chained timers fire at their time, not at the limit of one timer", async () => {
    const began = Date.now();
    let fired = 0;
    await new Promise<void>((resolve) =>
      fireAt(
        began + 120,
        () => {
          fired = Date.now() - began;
          resolve();
        },
        { limit: 25, keepAlive: true },
      ),
    );
    assert.ok(fired >= 115, `fired after ${fired} ms`);
    const cancelled = { value: false };
    const cancel = fireAt(Date.now() + 60, () => (cancelled.value = true), { limit: 20, keepAlive: true });
    await sleep(30);
    cancel();
    await sleep(80);
    assert.equal(cancelled.value, false);
    const far = timeoutSignal(2 ** 31);
    const farthest = timeoutSignal(Number.MAX_SAFE_INTEGER);
    const near = timeoutSignal(30, 10);
    await sleep(80);
    assert.equal(far.aborted, false);
    assert.equal(farthest.aborted, false);
    assert.equal(near.aborted, true);
    assert.equal((near.reason as DOMException).name, "TimeoutError");
  });

  test("decide requests that do not validate are refused", async (t) => {
    let calls = 0;
    const { fake } = await attachFake(t, {
      controllers: {
        only: () => {
          calls++;
          return { action: finish() };
        },
      },
    });
    fake.send({ v: 1, op: "decide", id: "d1", run: "run_1", input: {}, state: [], event: { type: "start" } });
    const error = (await fake.await((message) => message["id"] === "d1"))["error"] as { code: string; data: { path: string } };
    assert.equal(error.code, "invalid_message");
    assert.equal(error.data.path, "/state");
    // Without a controller name the only controller decides.
    fake.send({ v: 1, op: "decide", id: "d2", run: "run_1", input: {}, state: {}, event: { type: "start" } });
    const reply = await fake.await((message) => message["id"] === "d2");
    assert.deepEqual(reply["action"], { type: "finish" });
    assert.equal(calls, 1);
  });
});
