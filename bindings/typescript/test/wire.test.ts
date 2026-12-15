// The client against a fake runtime: what a runtime may send that a host must handle, and what
// it must refuse.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { describe, test } from "node:test";

import { CODES, ClosedError, MAX_QUEUED_EPHEMERAL, ReinsError, isCode, isKnownEvent } from "../src/index.ts";
import { MAX_LINE } from "../src/json.ts";
import { attachFake, eventually, op, sleep, step } from "./helpers.ts";

const sha = (data: Uint8Array) => "sha256:" + createHash("sha256").update(data).digest("hex");

describe("what the runtime sends", () => {
  test("unknown events and members are kept", async (t) => {
    const { client, fake } = await attachFake(t);
    const unknown = `{"type":"run.paused","run":"run_1","seq":1,"ts":"2026-12-15T10:00:00Z","why":{"nested":[1,2.50,"é "]},"x_vendor":true}`;
    const known = `{"type":"tool.completed","run":"run_1","seq":2,"call":"call_1","effect":"run_1/1","tool":"echo","x_trace":{"span":"a1"},"duration_ms":3}`;
    const future = `{"type":"x_acme.audit","run":"run_1","seq":3,"who":"bot"}`;
    const reading = client.events("run_1", 0, step());
    const request = await fake.await(op("events"));
    fake.send(`{"v":1,"id":"${request["id"]}","result":{"events":[${unknown},${known},${future}],"next":3,"status":"running","done":false},"x_extra":1}`);
    const page = await reading;
    assert.equal(page.events.length, 3);
    assert.equal(page.next, 3);
    assert.deepEqual(page.events[0], JSON.parse(unknown));
    assert.deepEqual(page.events[1], JSON.parse(known));
    assert.deepEqual(page.events[2], JSON.parse(future));
    assert.deepEqual(page.events.map(isKnownEvent), [false, true, false]);

    // A member that is not defined and not an extension: invalid_message with its path; the
    // connection lives.
    const second = client.events("run_1", 3, step());
    const next = await fake.await((m) => m["op"] === "events" && (m["params"] as { after: number }).after === 3);
    fake.send(`{"v":1,"id":"${next["id"]}","result":{"events":[{"type":"tool.completed","run":"run_1","seq":4,"call":"c","effect":"e","tool":"t","surprise":1}],"next":4,"status":"running","done":false}}`);
    await assert.rejects(second, (error: unknown) => isCode(error, "invalid_message") && typeof (error as ReinsError).data?.["path"] === "string");
    assert.equal(client.error, undefined);

    // Through a subscription as well.
    const subscribing = client.subscribe("run_1", 0, step());
    const subscribe = await fake.await(op("subscribe"));
    fake.send({ v: 1, id: subscribe["id"], result: { sub: "sub_1" } });
    const subscription = await subscribing;
    fake.send(`{"v":1,"op":"event","sub":"sub_1","event":${unknown},"x_note":"n"}`);
    fake.send(`{"v":1,"op":"event","sub":"sub_1","event":${future}}`);
    fake.send({ v: 1, op: "end", sub: "sub_1" });
    const streamed = [];
    for await (const event of subscription) streamed.push(event);
    assert.deepEqual(streamed, [JSON.parse(unknown), JSON.parse(future)]);
    assert.equal(subscription.cursor, 3);
    assert.ok(subscription.ended);
  });

  test("every registry code maps to an error", async (t) => {
    const { client, fake } = await attachFake(t);
    const codes = [...CODES, "x_vendor_quota", "x_9"];
    for (const [index, code] of codes.entries()) {
      const resuming = client.resume(`run_${index}`, step());
      const request = await fake.await((m) => m["op"] === "resume" && (m["params"] as { run: string }).run === `run_${index}`);
      fake.send(
        `{"v":1,"id":"${request["id"]}","error":{"code":"${code}","message":"ünïcode ${index}","retryable":${index % 2 === 0},"data":{"big":12345678901234567890,"n":${index},"nested":{"list":[1.5]}}}}`,
      );
      await assert.rejects(resuming, (error: unknown) => {
        assert.ok(error instanceof ReinsError && !(error instanceof ClosedError));
        assert.equal(error.code, code);
        assert.equal(error.message, `ünïcode ${index}`);
        assert.equal(error.retryable, index % 2 === 0);
        assert.equal(error.data?.["big"], 12345678901234567890n);
        assert.equal(error.data?.["n"], index);
        assert.notEqual(error.registered, error.application);
        assert.deepEqual(JSON.parse(JSON.stringify({ ...error.toJSON(), data: undefined })), {
          code,
          message: `ünïcode ${index}`,
          retryable: index % 2 === 0,
        });
        return true;
      });
    }
    // A code that is not in the registry is not passed on as if it were.
    const bogus = client.resume("run_bogus", step());
    const request = await fake.await((m) => m["op"] === "resume" && (m["params"] as { run: string }).run === "run_bogus");
    fake.send({ v: 1, id: request["id"], error: { code: "made_up", message: "m" } });
    await assert.rejects(bogus, (error: unknown) => isCode(error, "invalid_message"));
    assert.equal(client.error, undefined);
    // An aborted signal is not a protocol error.
    const aborted = new AbortController();
    aborted.abort();
    await assert.rejects(client.resume("x", aborted), (error: unknown) => !(error instanceof ReinsError));
  });

  test("an artifact is checked against its descriptor", async (t) => {
    const stored = Uint8Array.of(...new TextEncoder().encode("caf"), 0xe9, ...new TextEncoder().encode(" ok"));
    const base64 = Buffer.from(stored).toString("base64");
    const descriptor = { ref: "log_1", kind: "log", bytes: stored.length, digest: sha(stored) };
    const chunk = (artifact: Record<string, unknown>, next: number, encoding: string, content: string) => ({
      artifact,
      offset: 0,
      next,
      eof: true,
      encoding,
      content,
    });
    const cases: [string, Record<string, unknown>, string][] = [
      ["the stored bytes as base64", chunk(descriptor, stored.length, "base64", base64), ""],
      ["U+FFFD in place of a byte", chunk(descriptor, stored.length, "utf8", "caf� ok"), "with 9 bytes of content, but the chunk says it runs from 0 to 7"],
      ["a wrong digest", chunk(descriptor, stored.length, "utf8", "cafe ok"), "has the digest sha256:"],
      ["fewer bytes than the descriptor", chunk({ ...descriptor, bytes: 8 }, 7, "base64", base64), "has 7 bytes; its descriptor says 8"],
      ["a digest absent", chunk({ ref: "log_1", kind: "log", bytes: stored.length }, stored.length, "base64", base64), ""],
    ];
    for (const [name, reply, want] of cases) {
      await t.test(name, async (t) => {
        const { client, fake } = await attachFake(t);
        const reading = client.readArtifact("r1", "log_1", step());
        const request = await fake.await(op("artifact"));
        fake.send({ v: 1, id: request["id"], result: reply });
        if (want === "") {
          const { content, artifact } = await reading;
          assert.deepEqual(content, stored);
          assert.equal(artifact.ref, "log_1");
          return;
        }
        await assert.rejects(reading, (error: unknown) => {
          assert.ok(isCode(error, "internal"), String(error));
          assert.ok((error as Error).message.includes(want), (error as Error).message);
          assert.deepEqual((error as ReinsError).data, { ref: "log_1", reason: "artifact_mismatch" });
          return true;
        });
      });
    }
  });

  test("subscriptions ended by either side", async (t) => {
    const { client, fake, tracer } = await attachFake(t);
    const subscribe = async (run: string, sub: string) => {
      const from = fake.received.length;
      const subscribing = client.subscribe(run, 0, step());
      const request = await fake.await(op("subscribe"), from);
      fake.send({ v: 1, id: request["id"], result: { sub } });
      return subscribing;
    };
    const durable = (sub: string, run: string, seq: number) => ({
      v: 1,
      op: "event",
      sub,
      event: { type: "tool.completed", run, seq, call: "c", effect: "e", tool: "t" },
    });
    const ephemeral = (sub: string, run: string, seq: number, n: number) => ({
      v: 1,
      op: "event",
      sub,
      event: { type: "tool.progress", run, seq, ephemeral: true, call: "c", tool: "t", delta: n },
    });

    // The runtime ends it: every queued event is delivered, then the iteration ends.
    const ended = await subscribe("run_1", "sub_1");
    for (let seq = 1; seq <= 3; seq++) fake.send(durable("sub_1", "run_1", seq));
    fake.send(ephemeral("sub_1", "run_1", 3, 0));
    fake.send({ v: 1, op: "end", sub: "sub_1" });
    // Late and foreign notifications are ignored.
    fake.send(durable("sub_1", "run_1", 4));
    fake.send(durable("sub_unknown", "run_1", 1));
    fake.send({ v: 1, op: "end", sub: "sub_unknown" });
    const got = [];
    for await (const event of ended) got.push(event.type);
    assert.deepEqual(got, ["tool.completed", "tool.completed", "tool.completed", "tool.progress"]);
    assert.ok(ended.ended && ended.error === undefined && ended.cursor === 3);
    await ended.close();
    assert.equal(tracer.sent(`"op":"unsubscribe"`).length, 0);

    // A consumer that falls behind loses ephemeral events, never durable ones.
    const slow = await subscribe("run_2", "sub_2");
    fake.send(durable("sub_2", "run_2", 1));
    for (let n = 0; n < MAX_QUEUED_EPHEMERAL + 10; n++) fake.send(ephemeral("sub_2", "run_2", 1, n));
    fake.send(durable("sub_2", "run_2", 2));
    fake.send({ v: 1, op: "end", sub: "sub_2" });
    await eventually(() => slow.over);
    let ephemeralCount = 0;
    let durableCount = 0;
    for await (const event of slow) {
      if (event.ephemeral === true) ephemeralCount++;
      else durableCount++;
    }
    assert.equal(ephemeralCount, MAX_QUEUED_EPHEMERAL - 1);
    assert.equal(durableCount, 2);
    assert.equal(slow.dropped, 11);

    // The host closes it: one unsubscribe, however many calls; no event after close.
    const closing = await subscribe("run_3", "sub_3");
    fake.send(durable("sub_3", "run_3", 1));
    assert.equal((await closing.next(step()))?.seq, 1);
    const from = fake.received.length;
    const closes = Array.from({ length: 8 }, () => closing.close());
    const unsubscribe = await fake.await(op("unsubscribe"), from);
    fake.send(durable("sub_3", "run_3", 2));
    fake.send({ v: 1, id: unsubscribe["id"], result: {} });
    await Promise.all(closes);
    assert.equal(await closing.next(), undefined);
    assert.ok(!closing.ended && closing.error === undefined);
    assert.equal(fake.received.slice(from).filter(op("unsubscribe")).length, 1);

    // An unsubscribe answered with not_found is not an error of close.
    const gone = await subscribe("run_4", "sub_4");
    const closingGone = gone.close();
    const request = await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_4");
    fake.send({ v: 1, id: request["id"], error: { code: "not_found", message: "no such subscription" } });
    await closingGone;

    // A notification that does not validate ends the subscription with an error and unsubscribes.
    const broken = await subscribe("run_5", "sub_5");
    fake.send({ v: 1, op: "event", sub: "sub_5", event: { type: "tool.completed", run: "run_5" } });
    await assert.rejects(broken.next(step()), (error: unknown) => isCode(error, "invalid_message"));
    assert.ok(broken.error instanceof ReinsError);
    await fake.await((m) => m["op"] === "unsubscribe" && (m["params"] as { sub: string }).sub === "sub_5");
    assert.equal(client.error, undefined);
  });

  test("unpaired surrogate escapes fail their own message", async (t) => {
    const { client, fake } = await attachFake(t);
    const reading = client.result("run_1", step());
    const request = await fake.await(op("result"));
    fake.send(
      `{"v":1,"id":"${request["id"]}","result":{"run":"run_1","status":"completed","output":{"text":"\\ud83d"},"diffs":[],"evidence":[],"usage":{"steps":0,"input_tokens":0,"output_tokens":0,"cost_usd":0,"elapsed_ms":0},"pending":[]}}`,
    );
    await assert.rejects(reading, (error: unknown) => isCode(error, "invalid_message") && (error as ReinsError).data?.["path"] === "/result/output/text");
    // A pair is fine.
    const again = client.result("run_1", step());
    const second = await fake.await(op("result"), fake.received.indexOf(request) + 1);
    fake.send(
      `{"v":1,"id":"${second["id"]}","result":{"run":"run_1","status":"completed","output":{"text":"\\ud83d\\ude00"},"diffs":[],"evidence":[],"usage":{"steps":0,"input_tokens":0,"output_tokens":0,"cost_usd":0,"elapsed_ms":0},"pending":[]}}`,
    );
    assert.deepEqual((await again).output, { text: "😀" });
    assert.equal(client.error, undefined);
    // In the id there is no id to read: a fault of the connection.
    const third = client.result("run_1", step());
    await fake.await(op("result"), fake.received.indexOf(second) + 1);
    fake.send(`{"v":1,"id":"h\\udc00","result":{}}`);
    await assert.rejects(third, ClosedError);
    assert.ok((client.error as Error | undefined) instanceof ClosedError);
  });

  test("tolerated and fatal lines", async (t) => {
    const { client, fake } = await attachFake(t);
    // Blank lines and CRLF are fine; a reply to no request is discarded.
    const reading = client.cancel("run_1", step());
    const request = await fake.await(op("cancel"));
    fake.send("   ");
    fake.send(`{"v":1,"id":"h999","result":{}}`);
    fake.send(`{"v":1,"id":"${request["id"]}","result":{"run":"run_1","status":"cancelled","seq":4}}\r`);
    assert.deepEqual(await reading, { run: "run_1", status: "cancelled", seq: 4 });
    // A reply in another version fails its request with unsupported_version.
    const versioned = client.cancel("run_2", step());
    const second = await fake.await((m) => m["op"] === "cancel" && (m["params"] as { run: string }).run === "run_2");
    fake.send({ v: 2, id: second["id"], result: { run: "run_2", status: "cancelled", seq: 1 } });
    await assert.rejects(versioned, (error: unknown) => isCode(error, "unsupported_version"));
    // A malformed line is a fault of the connection: calls in flight fail with it.
    const pending = client.cancel("run_3", step());
    await fake.await((m) => m["op"] === "cancel" && (m["params"] as { run: string }).run === "run_3");
    fake.send(`{"v":1,"id":"x","id":"y"}`);
    await assert.rejects(pending, (error: Error) => error instanceof ClosedError && /malformed/.test(error.message) && /twice/.test(error.message));
    await assert.rejects(client.cancel("run_4"), ClosedError);
  });

  test("a line longer than the limit is a fault", async (t) => {
    const { client, fake } = await attachFake(t);
    const pending = client.cancel("run_1", step());
    await fake.await(op("cancel"));
    fake.toClient.write(`{"v":1,"id":"h2","result":{"x":"${"a".repeat(MAX_LINE)}"}}\n`);
    await assert.rejects(pending, (error: Error) => error instanceof ClosedError && /longer than 16 MiB/.test(error.message));
  });

  test("a message too long to send fails its call, not the connection", async (t) => {
    const { client } = await attachFake(t);
    await assert.rejects(client.signal("run_1", "x".repeat(MAX_LINE)), (error: unknown) => isCode(error, "invalid_message"));
    await assert.rejects(client.signal("run_1", { bad: NaN }), TypeError);
    assert.equal(client.error, undefined);
    await sleep(1);
  });
});
