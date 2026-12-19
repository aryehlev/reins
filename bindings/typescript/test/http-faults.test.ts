// Fault injection for the HTTP client and the remote-worker lease transport (protocol sections
// 11.3 to 11.7): a server that writes raw bytes breaks bodies, event streams, statuses and leases
// in the ways a network or a broken server can, and the client must answer each with a protocol
// error or a transport failure, never hang, leak a socket or a timer, lose or repeat a durable
// event, or show its token.

import assert from "node:assert/strict";
import { type AddressInfo, type Server, type Socket, createServer } from "node:net";
import { after, describe, test } from "node:test";
import { inspect } from "node:util";

import { Client, ReinsError, type ReinsEvent, TransportError, allow, builtin, tool, type Subscription } from "../src/index.ts";
import { deferred, eventually, sleep } from "./helpers.ts";
import { newToken } from "./http-runtime.ts";

const ZERO_USAGE = { steps: 0, input_tokens: 0, output_tokens: 0, cost_usd: 0, elapsed_ms: 0 };
const RUNNING = JSON.stringify({ run: "r", status: "running", diffs: [], evidence: [], pending: [], usage: ZERO_USAGE });
const SSE_HEAD = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";

function answer(status: number, body: string, extra: string[] = [], contentType = "application/json"): string {
  let head = `HTTP/1.1 ${status} X\r\nContent-Type: ${contentType}\r\nConnection: close\r\n`;
  for (const line of extra) head += line + "\r\n";
  return head + `Content-Length: ${Buffer.byteLength(body)}\r\n\r\n` + body;
}

function note(seq: number, run = "r"): string {
  return `id: ${seq}\nevent: test.note\ndata: {"type":"test.note","run":"${run}","seq":${seq}}\n\n`;
}

function cancelled(seq: number): string {
  return `id: ${seq}\nevent: run.cancelled\ndata: ${JSON.stringify({ type: "run.cancelled", run: "r", seq, usage: ZERO_USAGE })}\n\n`;
}

interface RawRequest {
  method: string;
  target: string;
  headers: Record<string, string>;
  body: string;
}

/** The connection of one request: the handler writes raw bytes to it. */
class Conn {
  readonly socket: Socket;
  readonly closed = deferred();

  constructor(socket: Socket) {
    this.socket = socket;
    socket.on("close", () => this.closed.resolve());
  }

  /** Writes and reports whether the client still reads. */
  write(data: string | Buffer): Promise<boolean> {
    if (this.socket.destroyed) return Promise.resolve(false);
    return new Promise((resolve) => {
      const flushed = this.socket.write(data, (error) => resolve(error === undefined || error === null));
      if (!flushed) {
        const timer = setTimeout(() => resolve(false), 10_000);
        this.socket.once("drain", () => clearTimeout(timer));
      }
    });
  }

  /** Waits until the client closes the connection. */
  hold(): Promise<void> {
    return this.closed.promise;
  }
}

/** Answers every request with handle(request, conn), one request per connection, and counts the open connections. */
class RawServer {
  readonly requests: RawRequest[] = [];
  url = "";
  open = 0;
  arrived = deferred();
  handle: (request: RawRequest, conn: Conn) => Promise<void>;
  private readonly server: Server = createServer((socket) => this.serve(socket));
  private readonly sockets = new Set<Socket>();

  constructor(handle: (request: RawRequest, conn: Conn) => Promise<void>) {
    this.handle = handle;
  }

  async start(): Promise<this> {
    servers.add(this);
    await new Promise<void>((resolve) => this.server.listen(0, "127.0.0.1", resolve));
    this.url = `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`;
    return this;
  }

  close(): Promise<void> {
    servers.delete(this);
    for (const socket of this.sockets) socket.destroy();
    return new Promise((resolve) => this.server.close(() => resolve()));
  }

  async waitOpen(atMost: number): Promise<void> {
    await eventually(() => this.open <= atMost, 10_000, `at most ${atMost} open connections (${this.open})`);
  }

  private serve(socket: Socket): void {
    this.sockets.add(socket);
    this.open++;
    const conn = new Conn(socket);
    let data = Buffer.alloc(0);
    let started = false;
    socket.on("close", () => {
      this.sockets.delete(socket);
      this.open--;
    });
    socket.on("error", () => undefined);
    socket.on("data", (chunk: Buffer) => {
      if (started) return;
      data = Buffer.concat([data, chunk]);
      const end = data.indexOf("\r\n\r\n");
      if (end < 0) return;
      const lines = data.subarray(0, end).toString("latin1").split("\r\n");
      const headers: Record<string, string> = {};
      for (const line of lines.slice(1)) {
        const colon = line.indexOf(":");
        if (colon > 0) headers[line.slice(0, colon).trim().toLowerCase()] = line.slice(colon + 1).trim();
      }
      const length = Number(headers["content-length"] ?? "0");
      if (data.length < end + 4 + length) return;
      started = true;
      const [method, target] = lines[0]!.split(" ");
      const request = { method: method!, target: target!, headers, body: data.subarray(end + 4, end + 4 + length).toString("utf8") };
      this.requests.push(request);
      this.arrived.resolve();
      void this.handle(request, conn).finally(() => socket.destroy());
    });
  }
}

/** Servers a failed test left open. */
const servers = new Set<RawServer>();
after(async () => {
  for (const server of [...servers]) await server.close();
});

const step = () => ({ signal: AbortSignal.timeout(60_000) });

async function collect(subscription: Subscription): Promise<{ seqs: number[]; error: unknown }> {
  const seqs: number[] = [];
  const signal = AbortSignal.timeout(30_000);
  try {
    for (;;) {
      const event: ReinsEvent | undefined = await subscription.next({ signal });
      if (event === undefined) return { seqs, error: undefined };
      if (event.ephemeral !== true) seqs.push(event.seq);
    }
  } catch (error) {
    return { seqs, error };
  }
}

describe("HTTP faults", () => {
  test("bodies that break or never end are transport failures", async () => {
    let written = 0;
    let respond: (conn: Conn) => Promise<void> = async () => undefined;
    const server = await new RawServer((_request, conn) => respond(conn)).start();
    const send = (data: string) => async (conn: Conn) => {
      await conn.write(data);
    };
    const cases: Record<string, (conn: Conn) => Promise<void>> = {
      "closed mid-body": send('HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{"run":'),
      "closed inside a chunk": send('HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n40\r\n{"run":'),
      "closed inside the head": send("HTTP/1.1 200 OK\r\nContent-Ty"),
      "not HTTP": send("SSH-2.0-OpenSSH_9.6\r\n"),
      "a chunked body that never ends": async (conn) => {
        await conn.write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
        const chunk = (64 * 1024).toString(16) + "\r\n" + " ".repeat(64 * 1024) + "\r\n";
        while (await conn.write(chunk)) written += chunk.length;
      },
      "an error body that never ends": async (conn) => {
        await conn.write("HTTP/1.1 404 X\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
        const chunk = (64 * 1024).toString(16) + "\r\n" + " ".repeat(64 * 1024) + "\r\n";
        while (await conn.write(chunk)) written += chunk.length;
      },
      "200 text/plain": send(answer(200, RUNNING, [], "text/plain")),
      "200 JSON in latin-1": send(answer(200, RUNNING, [], "application/json; charset=iso-8859-1")),
      "409 text/html": send(answer(409, "<p>no</p>", [], "text/html")),
      "502 from a proxy": send(answer(502, '{"error":{"code":"internal","message":"bad gateway"}}')),
      "503 from a proxy": send(answer(503, '{"error":{"code":"internal","message":"unavailable"}}', ["Retry-After: 1"])),
      "a redirect": send(answer(307, "", ["Location: http://127.0.0.1:1/"])),
      "204 to a result": send("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"),
      "an error body of an array": send(answer(404, "[1]")),
    };
    const client = await Client.connectHTTP(server.url, newToken());
    try {
      for (const [name, act] of Object.entries(cases)) {
        written = 0;
        respond = act;
        const began = Date.now();
        await assert.rejects(client.result("r", step()), TransportError, name);
        assert.ok(Date.now() - began < 20_000, `${name} took ${Date.now() - began} ms`);
        assert.ok(written < 24 * 1024 * 1024, `${name}: the client read ${written} bytes`);
        respond = send(answer(200, RUNNING));
        assert.equal((await client.result("r", step())).status, "running", name);
      }
      // A subscription whose stream is refused with an endless error body fails as well.
      written = 0;
      respond = cases["an error body that never ends"]!;
      const began = Date.now();
      await assert.rejects(client.subscribe("r", 0, step()), TransportError);
      assert.ok(Date.now() - began < 20_000 && written < 24 * 1024 * 1024, `an endless refusal of a stream: ${Date.now() - began} ms, ${written} bytes`);
    } finally {
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("statuses, Retry-After and the token", async () => {
    const token = newToken();
    const answers: string[] = [];
    const server = await new RawServer(async (_request, conn) => {
      await eventually(() => answers.length > 0, 10_000, "an answer");
      await conn.write(answers.shift()!);
    }).start();
    const logs: string[] = [];
    const client = await Client.connectHTTP(server.url, token, { log: (line) => logs.push(line) });
    try {
      answers.push(
        answer(
          401,
          JSON.stringify({
            error: { code: "unauthorized", message: `the token Bearer ${token} is not known`, data: { reason: "token_invalid", token, [token]: [token] } },
          }),
          ['WWW-Authenticate: Bearer error="invalid_token"'],
        ),
      );
      await assert.rejects(client.result("r", step()), (error: ReinsError) => {
        assert.equal(error.code, "unauthorized");
        assert.equal(error.data?.["reason"], "token_invalid");
        const shown = `${String(error)} ${inspect(error, { depth: Infinity })} ${JSON.stringify(error)} ${JSON.stringify(error.toJSON?.() ?? null)}`;
        assert.ok(!shown.includes(token), "the token is in an error");
        return true;
      });
      answers.push(answer(410, '{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l1"}}}'));
      await assert.rejects(client.cancel("r", step()), (error: ReinsError) => error.code === "lease_expired" && !(error instanceof TransportError));
      const busy = answer(500, '{"error":{"code":"internal","message":"busy","retryable":true,"data":{"reason":"too_many_requests"}}}', ["Retry-After: 1"]);
      answers.push(busy, answer(200, RUNNING));
      let began = Date.now();
      assert.equal((await client.result("r", step())).status, "running");
      assert.ok(Date.now() - began >= 900);
      // A Retry-After far in the future does not outlast the caller's own limit.
      answers.push(busy.replace("Retry-After: 1", "Retry-After: 2147483647"));
      began = Date.now();
      await assert.rejects(client.result("r", { signal: AbortSignal.timeout(500) }));
      assert.ok(Date.now() - began < 5000);
      // One longer than the request timeout (120 s) is not waited for, even without a deadline of
      // the caller's: the refusal is the answer.
      answers.push(busy.replace("Retry-After: 1", "Retry-After: 121"));
      began = Date.now();
      await assert.rejects(
        client.result("r", step()),
        (error: ReinsError) => error.code === "internal" && error.data?.["reason"] === "too_many_requests" && !(error instanceof TransportError),
      );
      assert.ok(Date.now() - began < 5000, `the refusal took ${Date.now() - began} ms`);
      // Retry-After values that are not a number of seconds are ignored.
      for (const value of ["Wed, 21 Oct 2037 07:28:00 GMT", "-1", "1e9", "9".repeat(400)]) {
        answers.push(busy.replace("Retry-After: 1", `Retry-After: ${value}`), answer(200, RUNNING));
        assert.equal((await client.result("r", step())).status, "running", value);
      }
      for (const shown of [inspect(client, { depth: Infinity, showHidden: true }), String(client), JSON.stringify(client) ?? ""]) {
        assert.ok(!shown.includes(token), "the token is in the client's description");
      }
    } finally {
      await client.close();
      await server.close();
    }
    assert.ok(!logs.some((line) => line.includes(token)), "the token is in the diagnostics");
  });

  test("cancelled calls close their requests and leave nothing behind", async () => {
    const server = await new RawServer((_request, conn) => conn.hold()).start();
    const client = await Client.connectHTTP(server.url, newToken());
    const sockets = () => process.getActiveResourcesInfo().filter((kind) => kind.startsWith("TCP")).length;
    const before = sockets();
    const calls: Record<string, (signal: AbortSignal) => Promise<unknown>> = {
      start: (signal) => client.start({ run: "r", config: { controller: builtin("one-pass") } }, { signal }),
      events: (signal) => client.events("r", 0, { waitMs: 20_000, signal }),
      subscribe: (signal) => client.subscribe("r", 0, { signal }),
      signal: (signal) => client.signal("r", { x: 1 }, { signal }),
      resolve: (signal) => client.resolve("r", "q", allow(), { signal }),
      cancel: (signal) => client.cancel("r", { signal }),
      resume: (signal) => client.resume("r", { signal }),
      result: (signal) => client.result("r", { waitMs: 20_000, signal }),
      artifact: (signal) => client.artifact("r", "a", { signal }),
    };
    try {
      for (const [name, call] of Object.entries(calls)) {
        server.arrived = deferred();
        const abort = new AbortController();
        const pending = call(abort.signal);
        pending.catch(() => undefined);
        await server.arrived.promise;
        abort.abort();
        await assert.rejects(pending, (error: Error) => error.name === "AbortError", name);
        await server.waitOpen(0);
      }
      await eventually(() => sockets() <= before, 5000, "the sockets of the cancelled requests closing");
    } finally {
      await client.close();
      await server.close();
    }
  });

  test("event streams lose and repeat nothing", async () => {
    let streams: ((conn: Conn) => Promise<void>)[] = [];
    const lastEventIds: (string | undefined)[] = [];
    const server = await new RawServer(async (request, conn) => {
      lastEventIds.push(request.headers["last-event-id"]);
      const next = streams.shift();
      if (next === undefined) {
        await conn.write(answer(404, '{"error":{"code":"not_found","message":"no more"}}'));
        return;
      }
      await next(conn);
    }).start();
    const stream = (text: string, hold = false) => async (conn: Conn) => {
      await conn.write(SSE_HEAD + text);
      if (hold) await conn.hold();
    };
    const token = newToken();
    const client = await Client.connectHTTP(server.url, token, { streamIdleMs: 2000 });
    try {
      streams = [
        stream(note(1) + ": heartbeat\n\n" + note(2) + note(3).slice(0, -1)),
        stream("retry: 10\nretry: " + "9".repeat(400) + "\n\n" + note(2) + note(3) + 'event: x.progress\ndata: {"type":"x.progress","run":"r","seq":3,"ephemeral":true}\n\n'),
        stream(note(4) + cancelled(5)),
      ];
      lastEventIds.length = 0;
      const subscription = await client.subscribe("r", 0, step());
      const { seqs, error } = await collect(subscription);
      assert.deepEqual(seqs, [1, 2, 3, 4, 5]);
      assert.equal(error, undefined);
      assert.ok(subscription.ended);
      assert.deepEqual(lastEventIds, [undefined, "2", "3"]);
      const broken: Record<string, string> = {
        "a skipped durable event": note(1) + note(3),
        "an event of another run": note(1) + note(2, "other"),
        "data that is not JSON": note(1) + 'id: 2\nevent: test.note\ndata: {"type":\n\n',
        "an id that is not the seq": note(1) + 'id: 7\nevent: test.note\ndata: {"type":"test.note","run":"r","seq":2}\n\n',
      };
      for (const [name, text] of Object.entries(broken)) {
        streams = [stream(text, true)];
        const subscription = await client.subscribe("r", 0, step());
        const { seqs, error } = await collect(subscription);
        assert.deepEqual(seqs, [1], name);
        assert.ok(error instanceof ReinsError && error.code === "invalid_message", `${name}: ${String(error)}`);
      }
      // The request of an open stream carries the token in its headers: no description shows it.
      streams = [stream(note(1), true)];
      const open = await client.subscribe("r", 0, step());
      assert.equal((await open.next(step()))?.seq, 1);
      for (const shown of [inspect(client, { depth: Infinity, showHidden: true }), inspect(open, { depth: Infinity, showHidden: true })]) {
        assert.ok(!shown.includes(token), "the token is in the description of a client with an open stream");
      }
      await open.close();
    } finally {
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("oversized event streams are refused", async () => {
    let written = 0;
    let part = "";
    const server = await new RawServer(async (_request, conn) => {
      if (!(await conn.write(SSE_HEAD + note(1)))) return;
      for (let i = 0; i < 256; i++) {
        if (!(await conn.write(part))) break;
        written += part.length;
      }
      await conn.hold();
    }).start();
    const client = await Client.connectHTTP(server.url, newToken(), { reconnectTimeoutMs: 1000 });
    try {
      for (const [name, text] of Object.entries({ "data lines without an end": "data: " + "x".repeat(1 << 20) + "\n", "a line without an end": "y".repeat(1 << 20) })) {
        written = 0;
        part = text;
        const subscription = await client.subscribe("r", 0, step());
        const { error } = await collect(subscription);
        assert.ok(error instanceof ReinsError && error.code === "invalid_message", `${name}: ${String(error)}`);
        assert.ok(written < 40 * 1024 * 1024, `${name}: the client read ${written} bytes`);
      }
    } finally {
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("leases under slow, late, stuck, Unicode and huge handlers", async () => {
    const queue: string[] = [];
    const renewals = new Map<string, number>();
    const posts = new Map<string, string[]>();
    let renew = (lease: string) => answer(200, lease === "l-slow" ? '{"expires_in_ms":400}' : '{"expires_in_ms":30000}');
    const server = await new RawServer(async (request, conn) => {
      const path = request.target;
      if (path.endsWith("/hello")) {
        await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}'));
      } else if (path.endsWith("/lease")) {
        const next = queue.shift();
        if (next === undefined) {
          await sleep(50);
          await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
          return;
        }
        await conn.write(answer(200, next));
      } else if (path.endsWith("/renew")) {
        const lease = path.split("/")[5]!;
        renewals.set(lease, (renewals.get(lease) ?? 0) + 1);
        await conn.write(renew(lease));
      } else {
        const parts = path.split("/");
        const key = parts[5] + "/" + parts[6];
        posts.set(key, [...(posts.get(key) ?? []), request.body]);
        await conn.write(answer(200, "{}"));
      }
    }).start();
    const offer = (lease: string, expiresMs: number, call: string, name: string, args: unknown = {}) =>
      queue.push(
        JSON.stringify({
          lease,
          expires_in_ms: expiresMs,
          request: { v: 1, op: "invoke", id: call, capability: "tool:" + name, run: "r", args, deadline_ms: 600000, effect: "r/" + call },
        }),
      );
    const posted = async (key: string) => {
      await eventually(() => posts.has(key), 30_000, `a post to ${key}`);
      return posts.get(key)!;
    };
    const unicode = 'é😀\u2028\u0000"\\</script>' + "ß".repeat(1000);
    const late: string[] = [];
    let release = () => {};
    const stuck = new Promise<void>((resolve) => (release = resolve));
    const client = await Client.connectHTTP(server.url, newToken(), {
      worker: "w",
      leases: 1,
      shutdownTimeoutMs: 500,
      tools: [
        tool({ name: "slow", description: "Slow.", input_schema: { type: "object" }, idempotent: true }, async () => {
          await sleep(1500);
          return { value: { slow: true } };
        }),
        tool({ name: "late", description: "Late.", input_schema: { type: "object" } }, async (call) => {
          await new Promise<void>((resolve) => call.signal.addEventListener("abort", () => resolve(), { once: true }));
          late.push("cancelled");
          return { value: "too late" };
        }),
        tool({ name: "stuck", description: "Never returns.", input_schema: { type: "object" } }, async () => {
          await stuck;
          return { value: null };
        }),
        tool({ name: "unicode", description: "Unicode.", input_schema: { type: "object" } }, (call) => ({ value: { text: unicode, args: call.args } })),
        tool({ name: "huge", description: "Too large.", input_schema: { type: "object" } }, () => ({ value: "€".repeat(6 << 20) })),
      ],
    });
    try {
      offer("l-slow", 400, "c1", "slow");
      const slow = await posted("l-slow/reply");
      assert.ok((renewals.get("l-slow") ?? 0) >= 2, `renewals ${renewals.get("l-slow")}`);
      assert.deepEqual(JSON.parse(slow[0]!).value, { slow: true });
      renew = (lease) => {
        if (lease === "l-late") return answer(410, '{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-late"}}}');
        if (lease === "l-stuck") return answer(409, '{"error":{"code":"cancelled","message":"run r was cancelled","data":{"lease":"l-stuck"}}}');
        return answer(200, '{"expires_in_ms":400}');
      };
      offer("l-late", 200, "c2", "late");
      await eventually(() => late.length > 0, 30_000, "the late handler's cancellation");
      offer("l-stuck", 200, "c3", "stuck");
      offer("l-unicode", 30000, "c4", "unicode", { q: "é😀" });
      const reply = JSON.parse((await posted("l-unicode/reply"))[0]!);
      assert.equal(reply.id, "c4");
      assert.deepEqual(reply.value, { text: unicode, args: { q: "é😀" } });
      offer("l-huge", 30000, "c5", "huge");
      const huge = (await posted("l-huge/reply"))[0]!;
      assert.ok(huge.includes('"error"') && huge.length < 1 << 20, huge.slice(0, 200));
      assert.ok(!posts.has("l-late/reply"), "a reply was posted after its lease expired");
    } finally {
      const began = Date.now();
      await client.close();
      assert.ok(Date.now() - began < 5000, `close took ${Date.now() - began} ms`);
      release();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("renewals are bounded", async () => {
    // A runtime that answers renewals with a tiny expires_in_ms does not make the worker renew in a
    // tight loop: renewals are at least 100 ms apart. A renewal that gets no answer is bounded by the
    // lease's expiry (at least a second), not by the request timeout: the handler stops once the
    // lease is over.
    const queue: string[] = [];
    const renewals = new Map<string, number>();
    const posts = new Map<string, string[]>();
    const server = await new RawServer(async (request, conn) => {
      const path = request.target;
      if (path.endsWith("/hello")) {
        await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}'));
      } else if (path.endsWith("/lease")) {
        const next = queue.shift();
        if (next === undefined) {
          await sleep(50);
          await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
          return;
        }
        await conn.write(answer(200, next));
      } else if (path.endsWith("/renew")) {
        const lease = path.split("/")[5]!;
        renewals.set(lease, (renewals.get(lease) ?? 0) + 1);
        if (lease === "l-hung") await conn.hold();
        else await conn.write(answer(200, '{"expires_in_ms":1}'));
      } else {
        const parts = path.split("/");
        const key = parts[5] + "/" + parts[6];
        posts.set(key, [...(posts.get(key) ?? []), request.body]);
        await conn.write(answer(200, "{}"));
      }
    }).start();
    const offer = (lease: string, expiresMs: number, call: string, name: string) =>
      queue.push(
        JSON.stringify({
          lease,
          expires_in_ms: expiresMs,
          request: { v: 1, op: "invoke", id: call, capability: "tool:" + name, run: "r", args: {}, deadline_ms: 600000, effect: "r/" + call },
        }),
      );
    let stopped = false;
    const client = await Client.connectHTTP(server.url, newToken(), {
      worker: "w",
      leases: 1,
      shutdownTimeoutMs: 500,
      log: () => {},
      tools: [
        tool({ name: "second", description: "Takes a second.", input_schema: { type: "object" }, idempotent: true }, async () => {
          await sleep(1000);
          return { value: "done" };
        }),
        tool({ name: "hung", description: "Runs until its lease is over.", input_schema: { type: "object" } }, async (call) => {
          await new Promise<void>((resolve) => call.signal.addEventListener("abort", () => resolve(), { once: true }));
          stopped = true;
          return { value: null };
        }),
      ],
    });
    try {
      // Tiny: every renewal says the lease expires in 1 ms, while the handler takes a second.
      offer("l-tiny", 1, "c1", "second");
      await eventually(() => posts.has("l-tiny/reply"), 30_000, "the reply of l-tiny");
      assert.equal(JSON.parse(posts.get("l-tiny/reply")![0]!).value, "done");
      const tiny = renewals.get("l-tiny") ?? 0;
      assert.ok(tiny >= 2 && tiny <= 20, `${tiny} renewals in a second, want 2 to 20`);
      // Hung: the renewal of a 400 ms lease is never answered (the request timeout is 120 s).
      offer("l-hung", 400, "c2", "hung");
      await eventually(() => stopped, 15_000, "the hung handler stopped when its lease expired");
      assert.ok(!posts.has("l-hung/reply"), "a reply was posted after its lease expired");
    } finally {
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("the lease loop keeps working through a transport failure of renew", async () => {
    // The worker capability durable_leases (section 11.6, revision 1.4): the announcement lists it,
    // and a renewal, delta or reply that fails with a transport failure (the runtime is restarting)
    // leaves the handler running and is sent again after a growing pause (50 ms, doubled up to 1 s)
    // until it is answered: the handler is not aborted, the delta is not dropped, and the reply
    // arrives.
    const queue: string[] = [];
    const posts = new Map<string, string[]>();
    // How many more times a step fails: the connection closes without an answer.
    const fail = new Map<string, number>([
      ["l-d/renew", 3],
      ["l-d/delta", 2],
      ["l-d/reply", 3],
    ]);
    const attempts = new Map<string, number[]>();
    const renewed = deferred();
    const broken = (key: string) => {
      attempts.set(key, [...(attempts.get(key) ?? []), performance.now()]);
      const left = fail.get(key) ?? 0;
      if (left > 0) fail.set(key, left - 1);
      return left > 0;
    };
    const server = await new RawServer(async (request, conn) => {
      const path = request.target;
      if (path.endsWith("/hello")) {
        await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}'));
      } else if (path.endsWith("/lease")) {
        const next = queue.shift();
        if (next === undefined) {
          await sleep(50);
          await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
          return;
        }
        await conn.write(answer(200, next));
      } else {
        const parts = path.split("/");
        const key = parts[5] + "/" + parts[6];
        if (broken(key)) return;
        if (parts[6] === "renew") {
          renewed.resolve();
          await conn.write(answer(200, '{"expires_in_ms":2000}'));
          return;
        }
        posts.set(key, [...(posts.get(key) ?? []), request.body]);
        await conn.write(answer(200, "{}"));
      }
    }).start();
    let aborted = false;
    const client = await Client.connectHTTP(server.url, newToken(), {
      worker: "w",
      leases: 1,
      shutdownTimeoutMs: 500,
      log: () => {},
      tools: [
        tool({ name: "durable", description: "Works through a restart.", input_schema: { type: "object" } }, async (call, progress) => {
          progress({ step: 1 });
          call.signal.addEventListener("abort", () => (aborted = true), { once: true });
          await renewed.promise;
          return { value: "kept" };
        }),
      ],
    });
    const gaps = (times: number[]) => times.slice(1).map((time, i) => time - times[i]!);
    try {
      const hello = server.requests.find((request) => request.target.endsWith("/hello"))!;
      assert.ok(JSON.parse(hello.body).capabilities.includes("durable_leases"), hello.body);
      // The lease expires in 2 s, so the first renewal is sent after 1 s; it and the next two fail.
      queue.push(
        JSON.stringify({
          lease: "l-d",
          expires_in_ms: 2000,
          request: { v: 1, op: "invoke", id: "c1", capability: "tool:durable", run: "r", args: {}, deadline_ms: 600000, effect: "r/c1" },
        }),
      );
      await eventually(() => posts.has("l-d/reply"), 30_000, "the reply of l-d");
      assert.deepEqual(JSON.parse(posts.get("l-d/reply")![0]!), { v: 1, id: "c1", value: "kept" });
      assert.equal(aborted, false);
      assert.deepEqual(
        posts.get("l-d/delta")!.map((body) => JSON.parse(body).delta),
        [{ step: 1 }],
      );
      assert.equal(attempts.get("l-d/delta")!.length, 3);
      assert.equal(attempts.get("l-d/renew")!.length, 4);
      assert.equal(attempts.get("l-d/reply")!.length, 4);
      // The pauses grow: 50, 100 and 200 ms (timers only fire late, so each is at least its pause).
      for (const step of ["l-d/renew", "l-d/reply"]) {
        const pauses = gaps(attempts.get(step)!);
        assert.ok(pauses[0]! >= 45 && pauses[1]! >= 95 && pauses[2]! >= 195, `${step}: ${pauses}`);
        assert.ok(pauses[2]! > pauses[0]! + 50, `${step}: ${pauses}`);
      }
    } finally {
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("a lease keeps a bounded backlog of deltas while the runtime does not take them", async () => {
    // While the runtime does not take a lease's deltas (a transport failure: it is restarting), the
    // deltas the handler writes wait behind the one being sent again, but at most 64 of them and at
    // most 1 MiB together: the oldest are dropped to make room for a new one (a delta is progress),
    // the dropping is logged once, the newest arrive in order once the runtime answers again, and
    // the reply is never dropped.
    const queue: string[] = [];
    const posts = new Map<string, string[]>();
    // Steps that fail with a transport failure (the connection closes without an answer).
    const failing = new Set<string>();
    const attempts = new Map<string, number>();
    const server = await new RawServer(async (request, conn) => {
      const path = request.target;
      if (path.endsWith("/hello")) {
        await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}'));
      } else if (path.endsWith("/lease")) {
        const next = queue.shift();
        if (next === undefined) {
          await sleep(50);
          await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
          return;
        }
        await conn.write(answer(200, next));
      } else {
        const parts = path.split("/");
        const key = parts[5] + "/" + parts[6];
        attempts.set(key, (attempts.get(key) ?? 0) + 1);
        if (failing.has(key)) return;
        if (parts[6] === "renew") {
          await conn.write(answer(200, '{"expires_in_ms":30000}'));
          return;
        }
        posts.set(key, [...(posts.get(key) ?? []), request.body]);
        await conn.write(answer(200, "{}"));
      }
    }).start();
    let release = deferred();
    const logs: string[] = [];
    const client = await Client.connectHTTP(server.url, newToken(), {
      worker: "w",
      leases: 1,
      shutdownTimeoutMs: 500,
      log: (message) => logs.push(message),
      tools: [
        tool({ name: "chatty", description: "Reports often.", input_schema: { type: "object" } }, async (call, progress) => {
          const args = call.args as { count: number; pad: number };
          for (let step = 0; step < args.count; step++) progress({ step, pad: "x".repeat(args.pad) });
          await release.promise;
          return { value: "done" };
        }),
      ],
    });
    try {
      // 500 small deltas keep the newest 64; 40 of about 100 kB keep the newest 10 (1 MiB). The one
      // being sent again when the backlog filled may arrive too.
      for (const [lease, count, pad, most] of [
        ["l-n", 500, 0, 64],
        ["l-b", 40, 100_000, 10],
      ] as const) {
        release = deferred();
        failing.add(lease + "/delta");
        const call = "c-" + lease;
        queue.push(
          JSON.stringify({
            lease,
            expires_in_ms: 30000,
            request: { v: 1, op: "invoke", id: call, capability: "tool:chatty", run: "r", args: { count, pad }, deadline_ms: 600000, effect: "r/" + call },
          }),
        );
        await eventually(() => (attempts.get(lease + "/delta") ?? 0) >= 3, 30_000, `three attempts of a delta of ${lease}`);
        failing.delete(lease + "/delta");
        release.resolve();
        await eventually(() => posts.has(lease + "/reply"), 30_000, `the reply of ${lease}`);
        assert.deepEqual(JSON.parse(posts.get(lease + "/reply")![0]!), { v: 1, id: call, value: "done" });
        const steps = posts.get(lease + "/delta")!.map((body) => JSON.parse(body).delta.step as number);
        assert.ok(steps.length >= most && steps.length <= most + 1, `${lease}: ${steps.length} deltas arrived`);
        assert.deepEqual(steps, [...new Set(steps)].sort((a, b) => a - b), `${lease}: ${steps}`);
        assert.deepEqual(
          steps.slice(-most),
          Array.from({ length: most }, (_, i) => count - most + i),
          `${lease}: ${steps}`,
        );
      }
      assert.equal(logs.filter((line) => line.includes("the oldest waiting deltas are dropped")).length, 2, logs.join("\n"));
    } finally {
      release.resolve();
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });

  test("a lease counts its time from its answer", async () => {
    // A lease's expires_in_ms counts from the response (section 11.6), so the first renewal is due
    // half a lease after the head of the lease's answer arrived, however long the rest of the
    // answer takes to arrive and be read. Here the body of a 2 s lease arrives 1.5 s after its
    // head, as a large request does on a slow link or a loaded machine: the renewal still comes
    // before the lease expires, and the handler, which takes as long again, keeps its lease and
    // replies. Counted from when the answer had been read, the renewal would come 2.5 s into the
    // lease, after it expired.
    const leaseMs = 2000;
    const slowMs = 1500;
    const expired = answer(410, '{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-slow"}}}');
    let leased = false;
    let granted = 0; // when the lease was granted or last renewed, by the server's clock
    const renewals: number[] = []; // the time since then, at each renewal
    const late: string[] = [];
    let reply: string | undefined;
    const server = await new RawServer(async (request, conn) => {
      const path = request.target;
      if (path.endsWith("/hello")) {
        await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail","durable_leases"]}'));
      } else if (path.endsWith("/lease")) {
        if (leased) {
          await sleep(50);
          await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
          return;
        }
        leased = true;
        granted = performance.now();
        const whole = answer(
          200,
          JSON.stringify({
            lease: "l-slow",
            expires_in_ms: leaseMs,
            request: { v: 1, op: "invoke", id: "c1", capability: "tool:steady", run: "r", args: {}, deadline_ms: 600000, effect: "r/c1" },
          }),
        );
        const head = whole.indexOf("\r\n\r\n") + 4;
        await conn.write(whole.slice(0, head + 10));
        await sleep(slowMs);
        await conn.write(whole.slice(head + 10));
      } else if (path.endsWith("/renew")) {
        const since = performance.now() - granted;
        renewals.push(since);
        if (since >= leaseMs) {
          late.push("renewal");
          await conn.write(expired);
          return;
        }
        granted = performance.now();
        await conn.write(answer(200, JSON.stringify({ expires_in_ms: leaseMs })));
      } else if (path.endsWith("/reply")) {
        if (performance.now() - granted >= leaseMs) {
          late.push("reply");
          await conn.write(expired);
          return;
        }
        reply = request.body;
        await conn.write(answer(200, "{}"));
      } else {
        await conn.write(answer(200, "{}"));
      }
    }).start();
    const client = await Client.connectHTTP(server.url, newToken(), {
      worker: "w",
      leases: 1,
      shutdownTimeoutMs: 500,
      log: () => {},
      tools: [
        tool({ name: "steady", description: "Takes a while.", input_schema: { type: "object" } }, async () => {
          await sleep(slowMs);
          return { value: "kept" };
        }),
      ],
    });
    try {
      await eventually(() => reply !== undefined || late.length > 0, 20_000, "the reply or a late step");
      assert.deepEqual(late, [], `the ${late[0]} came after the lease expired; the renewals came ${renewals} ms after the grant or the renewal before`);
      assert.deepEqual(JSON.parse(reply!), { v: 1, id: "c1", value: "kept" });
    } finally {
      await client.close();
    }
    await server.waitOpen(0);
    await server.close();
  });
});
