// Breaking the binding on purpose: every call abandoned through its AbortSignal, close with
// everything in flight, the runtime killed in the middle of calls, thousands of concurrent calls
// and invokes, slow subscribers (bounded memory, no durable event lost), handlers that throw what
// cannot be described or return what would not validate, every registry code from a handler, and
// a worker process fed malformed input, lone surrogates, oversized values and a handler that
// never returns.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { getEventListeners } from "node:events";
import { join } from "node:path";
import { describe, test } from "node:test";

import {
  CODES,
  type ChatOutput,
  Client,
  ClosedError,
  type Decision,
  type DecideCall,
  type ModelCall,
  ReinsError,
  type ReinsEvent,
  type Subscription,
  allow,
  builtin,
  checkpoint,
  finish,
  hosted,
  script,
  tool,
} from "../src/index.ts";
import { MAX_LINE, parseMessage, toPlain } from "../src/json.ts";
import { def, validator } from "../src/internal/schema.ts";
import { type FakeRuntime, KILLED, attachFake, connect, deferred, eventually, needRuntime, noRuntime, op, sleep, step } from "./helpers.ts";
import { packageDir } from "./paths.ts";

type Message = Record<string, unknown>;

const USAGE = { steps: 0, input_tokens: 0, output_tokens: 0, cost_usd: 0, elapsed_ms: 0 };
const RESULT = { run: "run_1", status: "running", usage: USAGE, diffs: [], evidence: [], pending: [] };
const SNAPSHOT = { run: "run_1", status: "running", seq: 1 };
const CHUNK = {
  artifact: { ref: "art_1", kind: "log", bytes: 2, digest: `sha256:${"0".repeat(64)}`, media_type: "text/plain" },
  offset: 0,
  next: 2,
  eof: true,
  encoding: "utf8",
  content: "ok",
};

/** Each host operation: a call of it with the signal, the op it sends and the result the fake answers. */
const OPERATIONS: Record<string, [(client: Client, signal: AbortSignal) => Promise<unknown>, string, unknown]> = {
  start: [(c, signal) => c.start({ task: { goal: "x" }, config: { controller: builtin("repair") } }, { signal }), "start", SNAPSHOT],
  events: [(c, signal) => c.events("run_1", 0, { signal, waitMs: 30_000 }), "events", { events: [], next: 0, status: "running", done: false }],
  subscribe: [(c, signal) => c.subscribe("run_1", 0, { signal }), "subscribe", { sub: "sub_late" }],
  unsubscribe: [(c, signal) => c.unsubscribe("sub_1", { signal }), "unsubscribe", {}],
  signal: [(c, signal) => c.signal("run_1", { stop: true }, { signal }), "signal", { signal: "sig_1", seq: 2 }],
  resolve: [(c, signal) => c.resolve("run_1", "req_1", allow(), { signal }), "resolve", { run: "run_1", request: "req_1", status: "running", seq: 3 }],
  cancel: [(c, signal) => c.cancel("run_1", { signal }), "cancel", SNAPSHOT],
  resume: [(c, signal) => c.resume("run_1", { signal }), "resume", SNAPSHOT],
  result: [(c, signal) => c.result("run_1", { signal, waitMs: 30_000 }), "result", RESULT],
  artifact: [(c, signal) => c.artifact("run_1", "art_1", { signal }), "artifact", CHUNK],
  readArtifact: [(c, signal) => c.readArtifact("run_1", "art_1", { signal }), "artifact", CHUNK],
  wait: [(c, signal) => c.wait("run_1", { signal }), "result", RESULT],
};

function custom(seq: number, pad = ""): Message {
  return { type: "custom", run: "run_1", seq, ts: "2026-01-01T00:00:00Z", name: "x_step", data: { pad } };
}

function delta(seq: number, text: string): Message {
  return { type: "model.delta", run: "run_1", seq, ts: "2026-01-01T00:00:00Z", ephemeral: true, call: "c", name: "coder", delta: { text } };
}

const notify = (fake: FakeRuntime, sub: string, event: Message) => fake.send({ v: 1, op: "event", sub, event });

/** Subscribes through the fake, which answers with the subscription ID sub. */
async function subscribed(client: Client, fake: FakeRuntime, sub: string, after = 0): Promise<Subscription> {
  const from = fake.received.length;
  const subscribing = client.subscribe("run_1", after, step());
  const request = await fake.await(op("subscribe"), from);
  assert.deepEqual(request["params"], { run: "run_1", after });
  fake.send({ v: 1, id: request["id"], result: { sub } });
  return subscribing;
}

/** The private state of a subscription that the bounds are about. */
function held(subscription: Subscription): { queued: number; durable: number; durableBytes: number; ephemeralBytes: number } {
  const inner = subscription as unknown as { queue: unknown[]; durable: number; durableBytes: number; ephemeralBytes: number };
  return { queued: inner.queue.length, durable: inner.durable, durableBytes: inner.durableBytes, ephemeralBytes: inner.ephemeralBytes };
}

function pendingCalls(client: Client): number {
  return (client as unknown as { calls: Map<string, unknown> }).calls.size;
}

/** Collects the process's unhandled rejections while body runs. */
async function noUnhandledRejections(body: () => Promise<void>): Promise<void> {
  const seen: unknown[] = [];
  const listener = (reason: unknown) => seen.push(reason);
  process.on("unhandledRejection", listener);
  try {
    await body();
    await sleep(50);
  } finally {
    process.off("unhandledRejection", listener);
  }
  assert.deepEqual(seen.map(String), [], "unhandled rejections");
}

describe("calls abandoned, a connection closed or killed, and many calls at once", () => {
  for (const how of ["abort", "timeout"] as const) {
    test(`every call can be abandoned (${how}) without a leaked listener or pending call`, async (t) => {
      const { client, fake } = await attachFake(t);
      // AbortSignal.timeout's timer does not keep the process alive, and the fake's streams do not.
      const alive = setInterval(() => undefined, 1000);
      t.after(() => clearInterval(alive));
      const longLived = new AbortController();
      for (const [name, [call, wire, result]] of Object.entries(OPERATIONS)) {
        const from = fake.received.length;
        const controller = new AbortController();
        const signal = how === "abort" ? controller.signal : AbortSignal.timeout(50);
        const waiting = call(client, signal);
        const request = await fake.await(op(wire), from);
        if (how === "abort") controller.abort();
        await assert.rejects(waiting, (error: unknown) => (error as Error).name === (how === "abort" ? "AbortError" : "TimeoutError"), name);
        assert.equal(getEventListeners(signal, "abort").length, 0, `${name}: a listener is left on the signal`);
        // The late reply is discarded; an abandoned subscribe is unsubscribed when it comes.
        fake.send({ v: 1, id: request["id"], result });
        if (name === "subscribe") {
          const unsubscribe = await fake.await(op("unsubscribe"), from);
          assert.deepEqual(unsubscribe["params"], { sub: "sub_late" });
          fake.send({ v: 1, id: unsubscribe["id"], result: {} });
        }
        // The connection goes on, and the calls of a signal that lives on leave nothing on it.
        const probeFrom = fake.received.length;
        const probing = client.events("run_1", 0, { signal: longLived.signal });
        const probe = await fake.await(op("events"), probeFrom);
        fake.send({ v: 1, id: probe["id"], result: { events: [], next: 7, status: "running", done: false } });
        assert.equal((await probing).next, 7);
        assert.equal(pendingCalls(client), 0, name);
        assert.equal(getEventListeners(longLived.signal, "abort").length, 0, name);
      }
      // Nothing asked the runtime to cancel the run, and the connection is healthy.
      assert.equal(fake.received.filter(op("cancel")).length, 1, "only the cancel operation itself");
      assert.equal(client.error, undefined);
    });
  }

  test("close fails what is in flight at once, aborts handlers and ends subscriptions", async (t) => {
    const aborted: unknown[] = [];
    const blocks = tool({ name: "blocks", description: "Blocks until aborted." }, (call) => {
      return new Promise((_, reject) =>
        call.signal.addEventListener("abort", () => {
          aborted.push(call.signal.reason);
          reject(call.signal.reason);
        }),
      );
    });
    const { client, fake } = await attachFake(t, { tools: [blocks] });
    const subscription = await subscribed(client, fake, "sub_1");
    notify(fake, "sub_1", custom(1));
    const queued = await subscribed(client, fake, "sub_2");
    notify(fake, "sub_2", custom(1));
    notify(fake, "sub_2", custom(2));
    assert.equal((await subscription.next(step()))?.seq, 1);
    const reading = subscription.next();
    for (let index = 0; index < 5; index++) {
      fake.send({ v: 1, op: "invoke", id: `b${index}`, run: "run_1", capability: "tool:blocks", args: {}, deadline_ms: 60_000 });
    }
    const signal = new AbortController().signal;
    const calls = Object.values(OPERATIONS).map(([call]) => call(client, signal));
    // Their outcomes are taken now: they settle during close.
    const outcomes = Promise.allSettled(calls);
    const read = reading.then(
      () => assert.fail("the reader got an event"),
      (error: unknown) => error,
    );
    await eventually(() => fake.received.filter((m) => m["op"] !== "hello").length >= 2 + Object.keys(OPERATIONS).length, 5000, "every call sent");
    await eventually(() => (client as unknown as { responder: { inbound: Map<string, unknown> } }).responder.inbound.size === 5, 5000, "the handlers to start");
    const sent = fake.received.length;

    const began = Date.now();
    await client.close();
    assert.ok(Date.now() - began < 2000, `close took ${Date.now() - began} ms`);
    for (const outcome of await outcomes) {
      assert.equal(outcome.status, "rejected");
      assert.ok((outcome as PromiseRejectedResult).reason instanceof ClosedError, String((outcome as PromiseRejectedResult).reason));
    }
    assert.ok((await read) instanceof ClosedError);
    assert.equal(aborted.length, 5);
    assert.ok(aborted.every((reason) => reason instanceof ClosedError));
    // The queued events are still delivered, then the error.
    assert.equal((await queued.next())?.seq, 1);
    assert.equal((await queued.next())?.seq, 2);
    await assert.rejects(queued.next(), ClosedError);
    // Nothing is written after close (the output ended), later calls fail at once.
    await sleep(50);
    assert.equal(fake.received.length, sent);
    await assert.rejects(client.events("run_1", 0), ClosedError);
    assert.equal(getEventListeners(signal, "abort").length, 0);
    assert.equal(pendingCalls(client), 0);
  });

  test("2000 concurrent calls and 500 concurrent invokes are matched by ID", async (t) => {
    const echo = tool({ name: "echo", description: "Echoes after a while." }, async (call) => {
      await sleep((call.args as { n: number }).n % 7);
      return { value: call.args };
    });
    const { client, fake } = await attachFake(t, { tools: [echo] });
    const from = fake.received.length;
    const calls = Array.from({ length: 2000 }, (_, index) => client.events(`run_${index}`, index, step()));
    for (let index = 0; index < 500; index++) {
      fake.send({ v: 1, op: "invoke", id: `i${index}`, run: "run_1", capability: "tool:echo", args: { n: index, text: `\u{1F600}${index}` }, deadline_ms: 60_000 });
    }
    await eventually(() => fake.received.slice(from).filter(op("events")).length === 2000, 20_000, "every events request");
    const requests = fake.received.slice(from).filter(op("events"));
    // Answer in a shuffled order (a fixed permutation, so the test is deterministic).
    const order = requests.map((_, index) => (index * 7919) % requests.length);
    assert.equal(new Set(order).size, requests.length);
    for (const index of order) {
      const request = requests[index]!;
      const params = request["params"] as { run: string; after: number };
      fake.send({ v: 1, id: request["id"], result: { events: [], next: params.after, status: "running", done: false } });
    }
    const pages = await Promise.all(calls);
    pages.forEach((page, index) => assert.equal(page.next, index));
    await eventually(() => fake.received.filter((m) => typeof m["id"] === "string" && (m["id"] as string).startsWith("i") && "value" in m).length === 500, 20_000, "every invoke reply");
    const replies = fake.received.filter((m) => typeof m["id"] === "string" && (m["id"] as string).startsWith("i") && ("value" in m || "error" in m));
    assert.equal(replies.length, 500);
    for (const reply of replies) {
      const n = Number((reply["id"] as string).slice(1));
      assert.deepEqual(reply["value"], { n, text: `\u{1F600}${n}` });
    }
    assert.equal(pendingCalls(client), 0);
  });
});

describe("slow subscribers", () => {
  test("a slow reader holds bounded memory and loses no durable event", async (t) => {
    const total = 130;
    const bound = 50;
    const { client, fake } = await attachFake(t, { maxQueuedEvents: bound });
    const subscription = await subscribed(client, fake, "sub_1");
    const seqs: number[] = [];
    let ephemeral = 0;
    let deltas = 0;
    const take = (event: ReinsEvent | undefined) => {
      assert.ok(event !== undefined);
      if (event.ephemeral === true) ephemeral++;
      else seqs.push(event.seq);
    };
    const drain = async () => {
      while (held(subscription).queued > 0) {
        assert.ok(held(subscription).durable <= bound);
        take(await subscription.next(step()));
      }
    };
    /** What the runtime does for a subscription after after: every later event, then the end. */
    const replay = async (sub: string, after: number) => {
      const from = fake.received.length;
      for (let seq = after + 1; seq <= total; seq++) {
        notify(fake, sub, custom(seq));
        notify(fake, sub, delta(seq, "d"));
        deltas++;
      }
      fake.send({ v: 1, op: "end", sub });
      if (total - after > bound + 1) {
        const unsubscribe = await fake.await(op("unsubscribe"), from);
        assert.deepEqual(unsubscribe["params"], { sub });
        fake.send({ v: 1, id: unsubscribe["id"], result: {} });
        await sleep(100);
        assert.ok(held(subscription).durable >= bound - 1 && held(subscription).durable <= bound, String(held(subscription).durable));
      }
    };

    await replay("sub_1", 0);
    await drain();
    const resubscribed: number[] = [];
    for (let number = 2; !subscription.over; number++) {
      const from = fake.received.length;
      const reading = subscription.next(step());
      const request = await fake.await(op("subscribe"), from);
      assert.deepEqual(request["params"], { run: "run_1", after: seqs.at(-1) });
      const after = (request["params"] as { after: number }).after;
      resubscribed.push(after);
      fake.send({ v: 1, id: request["id"], result: { sub: `sub_${number}` } });
      await replay(`sub_${number}`, after);
      take(await reading);
      await drain();
      if (total - after <= bound + 1) break;
    }
    for await (const event of subscription) take(event);
    assert.deepEqual(seqs, Array.from({ length: total }, (_, index) => index + 1));
    assert.deepEqual(resubscribed, [bound, 2 * bound]);
    assert.equal(subscription.id, "sub_3");
    assert.ok(subscription.ended && subscription.error === undefined);
    // Every delta was delivered, dropped and counted, or lost with an unsubscribed subscription.
    assert.ok(ephemeral + subscription.dropped < deltas && ephemeral + subscription.dropped >= bound, `${ephemeral} ${subscription.dropped} ${deltas}`);
    assert.equal(fake.received.filter(op("unsubscribe")).length, 2);
  });

  test("large events are bounded by bytes, durable and ephemeral alike", async (t) => {
    const { client, fake } = await attachFake(t, { maxQueuedBytes: 4 << 20 });
    const subscription = await subscribed(client, fake, "sub_1");
    // An event larger than the bound is held when nothing else is; the next one overflows.
    notify(fake, "sub_1", custom(1, "x".repeat(5 << 20)));
    for (let seq = 2; seq < 8; seq++) notify(fake, "sub_1", custom(seq, "y".repeat(1 << 20)));
    const unsubscribe = await fake.await(op("unsubscribe"));
    fake.send({ v: 1, id: unsubscribe["id"], result: {} });
    await sleep(200);
    assert.equal(held(subscription).durable, 1);
    assert.ok(held(subscription).durableBytes > 5 << 20);
    assert.equal((await subscription.next(step()))?.seq, 1);
    assert.equal(held(subscription).durableBytes, 0);
    const from = fake.received.length;
    const reading = subscription.next(step());
    const request = await fake.await(op("subscribe"), from);
    assert.deepEqual(request["params"], { run: "run_1", after: 1 });
    fake.send({ v: 1, id: request["id"], result: { sub: "sub_2" } });
    for (let seq = 2; seq < 8; seq++) notify(fake, "sub_2", custom(seq, "y".repeat(1 << 20)));
    fake.send({ v: 1, op: "end", sub: "sub_2" });
    const second = await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_2", from);
    fake.send({ v: 1, id: second["id"], result: {} });
    assert.equal((await reading)?.seq, 2);
    // Whether seq 2 waited in the queue depends on when the reader resumed; either way at most
    // 4 MiB of events are held, and they come in order.
    assert.ok(held(subscription).durableBytes <= 4 << 20);
    const rest: number[] = [];
    while (held(subscription).queued > 0) rest.push((await subscription.next(step()))!.seq);
    assert.ok(rest.length >= 2 && rest.length <= 3, String(rest));
    assert.deepEqual(rest, Array.from({ length: rest.length }, (_, index) => index + 3));
    await subscription.close();

    // Ephemeral events have a budget of their own: beyond it they are dropped and counted.
    const deltas = await subscribed(client, fake, "sub_9");
    notify(fake, "sub_9", custom(1));
    for (let index = 0; index < 7; index++) notify(fake, "sub_9", delta(1, "z".repeat(1 << 20)));
    notify(fake, "sub_9", custom(2));
    fake.send({ v: 1, op: "end", sub: "sub_9" });
    await eventually(() => deltas.over, 10_000, "the end");
    assert.ok(held(deltas).ephemeralBytes <= 4 << 20);
    const types: string[] = [];
    for await (const event of deltas) types.push(event.type);
    assert.deepEqual(types, ["custom", "model.delta", "model.delta", "model.delta", "custom"]);
    assert.equal(deltas.dropped, 4);
    assert.equal(held(deltas).ephemeralBytes, 0);
  });

  test("an overflowed subscription: an aborted wait, close while it subscribes again, two readers, the end of the connection", async (t) => {
    const { client, fake } = await attachFake(t, { maxQueuedEvents: 2 });
    const subscription = await subscribed(client, fake, "sub_1");
    for (let seq = 1; seq <= 4; seq++) notify(fake, "sub_1", custom(seq));
    const unsubscribe = await fake.await(op("unsubscribe"));
    fake.send({ v: 1, id: unsubscribe["id"], result: {} });
    assert.equal((await subscription.next(step()))?.seq, 1);
    assert.equal((await subscription.next(step()))?.seq, 2);

    // A wait aborted while subscribing again: the reply is unsubscribed, the next wait asks again.
    let from = fake.received.length;
    const controller = new AbortController();
    const aborted = subscription.next({ signal: controller.signal });
    const first = await fake.await(op("subscribe"), from);
    assert.deepEqual(first["params"], { run: "run_1", after: 2 });
    controller.abort();
    await assert.rejects(aborted, { name: "AbortError" });
    fake.send({ v: 1, id: first["id"], result: { sub: "sub_2" } });
    const dropped = await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_2", from);
    fake.send({ v: 1, id: dropped["id"], result: {} });
    assert.equal(getEventListeners(controller.signal, "abort").length, 0);

    // Closed while subscribing again: the new subscription is unsubscribed, the wait ends.
    from = fake.received.length;
    const waiting = subscription.next(step());
    const second = await fake.await(op("subscribe"), from);
    assert.deepEqual(second["params"], { run: "run_1", after: 2 });
    const closing = subscription.close();
    fake.send({ v: 1, id: second["id"], result: { sub: "sub_3" } });
    await closing;
    assert.equal(await waiting, undefined);
    const third = await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_3", from);
    fake.send({ v: 1, id: third["id"], result: {} });
    notify(fake, "sub_3", custom(3));
    assert.equal(await subscription.next(), undefined);

    // Two readers at once subscribe again once (two subscriptions would deliver every event twice).
    const shared = await subscribed(client, fake, "sub_5");
    for (let seq = 1; seq <= 4; seq++) notify(fake, "sub_5", custom(seq));
    const fifth = await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_5");
    fake.send({ v: 1, id: fifth["id"], result: {} });
    assert.equal((await shared.next(step()))?.seq, 1);
    assert.equal((await shared.next(step()))?.seq, 2);
    from = fake.received.length;
    const readers = [shared.next(step()), shared.next(step())];
    const once = await fake.await(op("subscribe"), from);
    await sleep(100);
    assert.equal(fake.received.slice(from).filter(op("subscribe")).length, 1);
    fake.send({ v: 1, id: once["id"], result: { sub: "sub_6" } });
    notify(fake, "sub_6", custom(3));
    notify(fake, "sub_6", custom(4));
    fake.send({ v: 1, op: "end", sub: "sub_6" });
    assert.deepEqual((await Promise.all(readers)).map((event) => event?.seq).sort(), [3, 4]);
    assert.equal(await shared.next(), undefined);
    assert.ok(shared.ended);
    assert.equal(fake.received.slice(from).filter(op("subscribe")).length, 1);

    // The connection ends while a subscription is overflowed: its reader gets the error.
    const other = await subscribed(client, fake, "sub_4");
    for (let seq = 1; seq <= 4; seq++) notify(fake, "sub_4", custom(seq));
    await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_4");
    fake.end();
    await eventually(() => client.error !== undefined, 5000, "the end of the connection");
    assert.equal((await other.next())?.seq, 1);
    assert.equal((await other.next())?.seq, 2);
    await assert.rejects(other.next(), ClosedError);
    assert.ok(other.error instanceof ClosedError);
  });
});

describe("handlers that throw or return what cannot be sent", () => {
  test("a thrown value without a string form gets one error reply and does not end the process", async (t) => {
    await noUnhandledRejections(async () => {
      const opaque = () => {
        throw Object.create(null);
      };
      const toStringThrows = () => {
        throw {
          toString() {
            throw new Error("no string");
          },
        };
      };
      const hostile = () => {
        const trap = () => {
          throw new Error("trap");
        };
        throw new Proxy({}, { get: trap, getPrototypeOf: trap, ownKeys: trap, getOwnPropertyDescriptor: trap });
      };
      const logged: string[] = [];
      const { fake } = await attachFake(t, {
        tools: [tool({ name: "opaque", description: "o" }, opaque), tool({ name: "string", description: "s" }, toStringThrows), tool({ name: "hostile", description: "h" }, hostile)],
        models: { opaque, hostile },
        policies: { opaque },
        controllers: { opaque, hostile, script: script(async () => opaque()) },
        log: (message) => logged.push(message),
      });
      const invokes: Record<string, string> = {
        "tool:opaque": "tool_failed",
        "tool:string": "tool_failed",
        "tool:hostile": "tool_failed",
        "model:opaque": "model_failed",
        "model:hostile": "model_failed",
        "policy:opaque": "internal",
      };
      for (const capability of Object.keys(invokes)) {
        const args = capability.startsWith("policy:") ? { effect: "run_1/3", tool: "t", args: {}, args_hash: `sha256:${"0".repeat(64)}`, effects: [] } : {};
        fake.send({ v: 1, op: "invoke", id: capability, run: "run_1", capability, args, deadline_ms: 30_000 });
      }
      for (const name of ["opaque", "hostile", "script"]) {
        fake.send({ v: 1, op: "decide", id: `decide/${name}`, run: "run_1", controller: name, input: {}, state: {}, event: { type: "start" } });
      }
      for (const [capability, code] of Object.entries({ ...invokes, "decide/opaque": "internal", "decide/hostile": "internal", "decide/script": "internal" })) {
        const reply = await fake.await((m) => m["id"] === capability && "error" in m);
        assert.equal((reply["error"] as { code: string }).code, code, `${capability}: ${JSON.stringify(reply)}`);
      }
      await sleep(100);
      for (const id of [...Object.keys(invokes), "decide/opaque", "decide/hostile", "decide/script"]) {
        assert.equal(fake.received.filter((m) => m["id"] === id).length, 1, id);
      }
      const scripted = fake.received.find((m) => m["id"] === "decide/script")!;
      assert.match((scripted["error"] as { message: string }).message, /the script threw a thrown Object that cannot be converted to a string/);
      assert.ok(logged.some((line) => line.includes("cannot be converted to a string")), logged.join("\n"));
    });
  });

  test("results that would not validate become one error reply with the path", async (t) => {
    const results: Record<string, unknown> = {
      "evidence-string": { value: 1, evidence: "not a list" },
      "evidence-numbers": { value: 1, evidence: [1, 2] },
      "evidence-member": { value: 1, evidence: [{ name: "e", passed: "yes" }] },
      number: 42,
      text: "a bare value",
      list: [1],
    };
    const tools = Object.entries(results).map(([name, result]) => tool({ name, description: name }, () => result as never));
    const decisions: Record<string, unknown> = {
      "tool-name": { action: { type: "tool", name: 5, args: {} } },
      "finish-workspace": { action: { type: "finish", workspace: 7 } },
      "emit-name": { action: finish(), emit: [{ name: 3 }] },
    };
    const controllers = Object.fromEntries(Object.entries(decisions).map(([name, decision]) => [name, () => decision as Decision]));
    const { fake } = await attachFake(t, { tools, controllers });
    for (const name of Object.keys(results)) {
      fake.send({ v: 1, op: "invoke", id: name, run: "run_1", capability: `tool:${name}`, args: {}, deadline_ms: 30_000 });
    }
    for (const name of Object.keys(decisions)) {
      fake.send({ v: 1, op: "decide", id: name, run: "run_1", controller: name, input: {}, state: {}, event: { type: "start" } });
    }
    const want: Record<string, [string, RegExp, string?]> = {
      "evidence-string": ["tool_failed", /not valid: \/evidence: /, "/evidence"],
      "evidence-numbers": ["tool_failed", /not valid: \/evidence\/0: /, "/evidence/0"],
      "evidence-member": ["tool_failed", /not valid: \/evidence\/0\/passed: /, "/evidence/0/passed"],
      number: ["tool_failed", /the tool returned a number, not a ToolResult/],
      text: ["tool_failed", /the tool returned a string, not a ToolResult/],
      list: ["tool_failed", /the tool returned an array, not a ToolResult/],
      "tool-name": ["internal", /the decision is not valid: \/action/],
      "finish-workspace": ["internal", /the decision is not valid: \/action/],
      "emit-name": ["internal", /the decision is not valid: \/emit\/0/],
    };
    for (const [id, [code, message, path]] of Object.entries(want)) {
      const reply = await fake.await((m) => m["id"] === id);
      const error = reply["error"] as { code: string; message: string; data?: { path?: string } };
      assert.ok(error !== undefined, `${id}: ${JSON.stringify(reply)}`);
      assert.equal(error.code, code, `${id}: ${JSON.stringify(error)}`);
      assert.match(error.message, message, id);
      if (path !== undefined) assert.equal(error.data?.path, path, id);
    }
  });

  test("every registry code and an application code a handler throws reach the runtime", async (t) => {
    const codes = [...CODES, "x_app_specific"];
    const throws = tool({ name: "throws", description: "Throws the code it is given." }, (call) => {
      const code = (call.args as { code: string }).code;
      throw new ReinsError(code, `thrown ${code}`, { retryable: true, data: { code } });
    });
    const { fake } = await attachFake(t, { tools: [throws] });
    for (const code of codes) {
      fake.send({ v: 1, op: "invoke", id: code, run: "run_1", capability: "tool:throws", args: { code }, deadline_ms: 30_000 });
    }
    for (const code of codes) {
      const reply = await fake.await((m) => m["id"] === code);
      assert.deepEqual(reply["error"], { code, message: `thrown ${code}`, retryable: true, data: { code } });
    }
  });
});

describe("the runtime", { skip: noRuntime }, () => {
  test("killed under a subscription, a streamed model and a wait", async (t) => {
    const streaming = deferred();
    const modelAborted = deferred<unknown>();
    const slow = (call: ModelCall, deltaOf: (item: unknown) => void): Promise<ChatOutput> => {
      deltaOf({ text: "partial" });
      streaming.resolve();
      return new Promise((_, reject) =>
        call.signal.addEventListener("abort", () => {
          modelAborted.resolve(call.signal.reason);
          reject(call.signal.reason);
        }),
      );
    };
    const controller = script(async (ctx) => {
      await ctx.model("coder", { messages: [{ role: "user", content: "hi" }] });
      return ctx.success({});
    });
    // Not the helper's connect: close rejects here, since the runtime did not exit cleanly.
    const client = await Client.connect({ runtime: needRuntime(), controllers: { script: controller }, models: { slow }, log: (message) => t.diagnostic(message) });
    t.after(() => client.close().catch(() => undefined));
    const snapshot = await client.start({ config: { controller: hosted("script"), models: { coder: { provider: "slow" } } } }, step());
    const subscription = await client.subscribe(snapshot.run, 0, step());
    const waiting = client.wait(snapshot.run);
    await streaming.promise;
    let sawDelta = false;
    for (;;) {
      const event = await subscription.next(step());
      if (event?.type === "model.delta") {
        sawDelta = true;
        break;
      }
    }
    assert.ok(sawDelta);
    const pid = (client as unknown as { proc: { child: { pid: number } } }).proc.child.pid;
    process.kill(pid, "SIGKILL");
    const killed = (error: unknown) => error instanceof ClosedError && KILLED.test(error.message);
    await assert.rejects(waiting, killed);
    for (;;) {
      try {
        if ((await subscription.next(step())) === undefined) assert.fail("the subscription ended without an error");
      } catch (error) {
        assert.ok(killed(error), String(error));
        break;
      }
    }
    assert.ok((await modelAborted.promise) instanceof ClosedError);
    await assert.rejects(client.events(snapshot.run, 0), killed);
    assert.ok(killed(client.error));
    await assert.rejects(client.close(), KILLED);
  });

  test("a slow reader resubscribes against the runtime's log", async (t) => {
    const many = (call: DecideCall): Decision => {
      const stepNumber = typeof call.state["step"] === "number" ? call.state["step"] : 0;
      if (stepNumber >= 40) return { state: { step: stepNumber }, action: finish({ steps: stepNumber }) };
      return { state: { step: stepNumber + 1 }, action: checkpoint(`c${stepNumber}`), emit: [{ name: "x_step", data: stepNumber }] };
    };
    const { client, tracer } = await connect(t, { controllers: { many }, maxQueuedEvents: 7 });
    const snapshot = await client.start({ config: { controller: hosted("many") } }, step());
    const done = await client.wait(snapshot.run, step());
    assert.equal(done.status, "completed");
    const page = await client.events(snapshot.run, 0, { ...step(), limit: 1000 });
    const subscription = await client.subscribe(snapshot.run, 0, step());
    const seqs: number[] = [];
    for await (const event of subscription) {
      seqs.push(event.seq);
      await sleep(2);
    }
    assert.deepEqual(seqs, page.events.map((event) => event.seq));
    assert.ok(seqs.length > 100, String(seqs.length));
    assert.ok(subscription.ended);
    // It fell behind and subscribed again; how often depends on how fast the machine is.
    assert.ok(tracer.sent(`"op":"subscribe"`).length > 1);
  });
});

// --- a worker process -------------------------------------------------------------------------------

const workerPath = join(packageDir, "test", "workers", "adversarial-worker.ts");

/** Checks a line a worker wrote against the adapter schema. */
function validWorkerLine(line: string): string | undefined {
  const message = parseMessage(line).message;
  let definition: string;
  if (Object.hasOwn(message, "result")) definition = def("adapter.schema.json", "WorkerHelloReply");
  else if (Object.hasOwn(message, "error")) definition = def("common.schema.json", "ErrorReply");
  else if (Object.hasOwn(message, "value")) definition = def("adapter.schema.json", "InvokeReply");
  else if (Object.hasOwn(message, "delta")) definition = def("adapter.schema.json", "InvokeDelta");
  else return `a line of no known class: ${line.slice(0, 200)}`;
  return validator().validate(definition, message)?.message;
}

/** The adversarial worker in a process of its own, driven line by line. */
class WorkerProcess {
  readonly child;
  readonly exited: Promise<number | null>;
  readonly lines: string[] = [];
  stderr = "";
  private buffer = "";

  constructor() {
    this.child = spawn(process.execPath, [workerPath], { stdio: ["pipe", "pipe", "pipe"] });
    // "close" comes after the process exited and its standard output and error were read to the end.
    this.exited = new Promise((resolve) => this.child.once("close", (code) => resolve(code)));
    this.child.stdout.setEncoding("utf8").on("data", (text: string) => {
      this.buffer += text;
      for (;;) {
        const end = this.buffer.indexOf("\n");
        if (end < 0) break;
        this.lines.push(this.buffer.slice(0, end));
        this.buffer = this.buffer.slice(end + 1);
      }
    });
    this.child.stderr.setEncoding("utf8").on("data", (text: string) => (this.stderr += text));
    this.child.stdin.on("error", () => undefined);
  }

  /** Stops the worker if a test left it running; it was started by this test, so its PID is ours. */
  stop(): void {
    if (this.child.exitCode === null && this.child.signalCode === null) this.child.kill("SIGKILL");
  }

  write(data: string | Uint8Array): void {
    this.child.stdin.write(data);
  }

  send(message: unknown): void {
    this.write(JSON.stringify(message) + "\n");
  }

  invoke(id: string, capability: string, args: unknown = {}, extra: Message = {}): void {
    this.send({ v: 1, op: "invoke", id, run: "run_1", capability, args, deadline_ms: 30_000, effect: `run_1/${id}`, ...extra });
  }

  messages(id: string): Message[] {
    return this.lines.map((line) => toPlain(parseMessage(line).message) as Message).filter((message) => message["id"] === id);
  }

  async reply(id: string): Promise<Message> {
    let found: Message | undefined;
    await eventually(() => (found = this.messages(id).find((message) => !Object.hasOwn(message, "delta"))) !== undefined, 20_000, `the reply to ${id}`);
    return found!;
  }

  async end(): Promise<number | null> {
    this.child.stdin.end();
    const code = await this.exited;
    for (const line of this.lines) assert.equal(validWorkerLine(line), undefined, line.slice(0, 300));
    return code;
  }
}

const hello = { v: 1, op: "hello", id: "hello", protocol: { min: 1, max: 1 }, runtime: { name: "test", version: "0" }, capabilities: ["tool"] };

// Text whose every character must come back exactly: no normalization, no replacement.
const TEXT = {
  nfc: "\u{e9}",
  nfd: "e\u{301}",
  emoji: "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
  separators: "\u{2028}\u{2029}",
  controls: "\u{0}\u{1}\u{1f}\u{7f}",
  bom: "\u{feff}",
  last: "\u{ffff}\u{10ffff}",
  rtl: "\u{5e9}\u{5dc}\u{5d5}\u{5dd}",
  quotes: `"\\/`,
};

describe("a worker given what it cannot use", () => {
  test("malformed lines are described and the worker goes on; text comes back exactly", async (t) => {
    const worker = new WorkerProcess();
    t.after(() => worker.stop());
    worker.send(hello);
    await worker.reply("hello");
    worker.write("not json\n");
    worker.write(new Uint8Array([0x7b, 0xff, 0xfe, 0x7d, 0x0a]));
    worker.write("[1,2]\n");
    worker.write(`{"v":1,"op":"invoke"}\n`);
    worker.write(`{"v":1,"op":"invoke","id":"\\ud800","run":"run_1","capability":"tool:echo","args":{},"deadline_ms":1000}\n`);
    worker.write(`{"x":"${"a".repeat(MAX_LINE)}"}\n`);
    worker.write(`{"v":1,"op":"invoke","id":"lone","run":"run_1","capability":"tool:echo","args":{"text":"a\\udc00b"},"deadline_ms":30000}\n`);
    worker.invoke("text", "tool:echo", TEXT);
    const lone = (await worker.reply("lone"))["error"] as { code: string; data: { path: string } };
    assert.equal(lone.code, "invalid_message");
    assert.equal(lone.data.path, "/args/text");
    assert.deepEqual((await worker.reply("text"))["value"], TEXT);
    // The raw line keeps the characters as UTF-8, not escaped or replaced.
    const raw = worker.lines.find((line) => line.includes(`"id":"text"`))!;
    assert.ok(raw.includes("\u{1F468}\u{200D}\u{1F469}") && raw.includes("e\u{301}") && !raw.includes("\u{fffd}"), raw);
    assert.equal(await worker.end(), 0);
    assert.equal(worker.messages("\ud800").length, 0);
    assert.match(worker.stderr, /malformed line: .*not valid UTF-8/);
    assert.match(worker.stderr, /longer than 16 MiB/);
    assert.match(worker.stderr, /without a readable string id/);
    assert.ok((worker.stderr.match(/discarded a malformed line/g) ?? []).length >= 2, worker.stderr);
  });

  test("what cannot be sent is answered once, and nothing ends the worker", async (t) => {
    const worker = new WorkerProcess();
    t.after(() => worker.stop());
    worker.send(hello);
    for (const name of ["huge", "surrogate", "spam", "opaque", "hostile", "evidence"]) worker.invoke(name, `tool:${name}`);
    const error = async (id: string) => (await worker.reply(id))["error"] as { code: string; message: string; data?: { path: string } };
    assert.match((await error("huge")).message, /cannot be sent: the message needs \d+ bytes/);
    assert.match((await error("surrogate")).message, /unpaired surrogate/);
    await worker.reply("spam");
    assert.deepEqual(
      worker.messages("spam").map((message) => message["delta"] ?? message["value"]),
      [{ ok: true }, { done: true }],
    );
    assert.match((await error("opaque")).message, /cannot be converted to a string/);
    assert.equal((await error("hostile")).code, "tool_failed");
    assert.equal((await error("evidence")).data?.path, "/evidence/0/passed");
    for (const id of ["huge", "surrogate", "opaque", "hostile", "evidence"]) {
      assert.equal(worker.messages(id).length, 1, id);
      assert.equal((await error(id)).code, "tool_failed", id);
    }
    // Still serving.
    worker.invoke("after", "tool:echo", { still: "here" });
    assert.deepEqual((await worker.reply("after"))["value"], { still: "here" });
    assert.equal(await worker.end(), 0);
    assert.match(worker.stderr, /a delta of the tool spam cannot be sent/);
  });

  test("a handler that never returns: its deadline and a cancel abort it, the end of the input ends the worker", async (t) => {
    const worker = new WorkerProcess();
    t.after(() => worker.stop());
    worker.send(hello);
    await worker.reply("hello");
    worker.invoke("late", "tool:stubborn", {}, { deadline_ms: 100 });
    worker.invoke("cancelled", "tool:stubborn");
    await eventually(() => worker.stderr.includes("stubborn late ignored its TimeoutError"), 10_000, "the deadline to abort the handler");
    worker.send({ v: 1, op: "cancel", id: "cancelled" });
    await eventually(() => worker.stderr.includes("stubborn cancelled ignored its AbortError"), 10_000, "the cancel to abort the handler");
    worker.invoke("third", "tool:stubborn");
    await sleep(100);
    const began = Date.now();
    assert.equal(await worker.end(), 0);
    const took = Date.now() - began;
    assert.ok(took >= 900 && took < 10_000, `the worker exited ${took} ms after the end of its input`);
    assert.match(worker.stderr, /did not return within 1000 ms of the end of the input/);
    assert.match(worker.stderr, /stubborn third ignored its AbortError/);
    // A cancelled request gets no reply; one past its deadline whose handler never returns gets none from the worker either.
    for (const id of ["late", "cancelled", "third"]) assert.deepEqual(worker.messages(id), [], id);
  });
});
