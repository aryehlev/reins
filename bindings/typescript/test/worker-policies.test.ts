// Policies a worker serves (protocol sections 7.2, 9 and 11.6, revision 1.4), with wire-level
// fakes: a worker of "reins/worker" lists the worker capability policies, and provides its
// policies, only when the runtime's hello offers it; a remote worker announces without them, then
// again with them once the runtime's answer lists the capability, and again after the runtime asks
// for a new announcement; a policy query ends at its deadline and on cancel; workerPolicy names
// such a policy in a run configuration; and a host offers the host capability worker_policies.

import assert from "node:assert/strict";
import { type IncomingMessage, type ServerResponse, createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { PassThrough } from "node:stream";
import { after, describe, test } from "node:test";

import {
  ALL_CAPABILITIES,
  ARTIFACTS,
  Agent,
  BASE_CAPABILITIES,
  Client,
  type ContextRequest,
  HOST_CAPABILITIES,
  type HelloResult,
  POLICIES,
  PROVIDE,
  type PolicyDecision,
  type PolicyQuery,
  REMOTE_WORKERS,
  ReinsError,
  type RunConfig,
  WORKER_POLICIES,
  builtin,
  hostPolicy,
  remoteWorker,
  staticPolicy,
  tool,
  workerLoop,
  workerPolicy,
} from "../src/index.ts";
import { configWire } from "../src/client.ts";
import { def, validator } from "../src/internal/schema.ts";
import { parseMessage, parseTree, toPlain } from "../src/json.ts";
import { type ServeOptions, serve, serveHTTP } from "../src/worker.ts";
import { attachFake, deferred, eventually, op, sleep } from "./helpers.ts";
import { newToken } from "./http-runtime.ts";

type Message = Record<string, unknown>;

/** Fails with the schema's message when value does not validate against the definition. */
function validates(schema: string, name: string, value: unknown, what: string): void {
  const tree = typeof value === "string" ? parseMessage(value).message : parseTree(JSON.stringify(value)).value;
  const problem = validator().validate(def(schema, name), tree);
  assert.equal(problem, undefined, `${what} does not validate against ${name}: ${problem?.message}`);
}

/** A worker served over in-memory streams; every hello reply is checked against WorkerHelloReply. */
class PipeWorker {
  readonly input = new PassThrough();
  readonly output = new PassThrough();
  readonly lines: Message[] = [];
  readonly done: Promise<boolean>;

  constructor(options: ServeOptions) {
    let buffer = "";
    this.output.setEncoding("utf8");
    this.output.on("data", (text: string) => {
      buffer += text;
      for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 1);
        const message = toPlain(parseMessage(line).message) as Message;
        if (Object.hasOwn(message, "result")) validates("adapter.schema.json", "WorkerHelloReply", line, "a hello reply");
        this.lines.push(message);
      }
    });
    this.done = serve({ ...options, input: this.input, output: this.output, log: () => {} });
  }

  send(message: Message): void {
    this.input.write(JSON.stringify(message) + "\n");
  }

  find(id: string): Message | undefined {
    return this.lines.find((message) => message["id"] === id && !Object.hasOwn(message, "delta"));
  }

  async reply(id: string): Promise<Message> {
    await eventually(() => this.find(id) !== undefined, 10_000, `a reply to ${id}`);
    return this.find(id)!;
  }

  async end(): Promise<boolean> {
    this.input.end();
    return await this.done;
  }
}

const hello = (id: string, capabilities: readonly string[]): Message => {
  const message = { v: 1, op: "hello", id, protocol: { min: 1, max: 1 }, runtime: { name: "fake", version: "0" }, capabilities };
  validates("adapter.schema.json", "WorkerHelloRequest", message, "the test's hello");
  return message;
};

/** A policy query of the run run_1 (an invoke policy:<name>, section 7.2). */
const query = (id: string, name: string, deadlineMs = 10_000): Message => {
  const message = {
    v: 1,
    op: "invoke",
    id,
    capability: `policy:${name}`,
    run: "run_1",
    args: {
      effect: "run_1/3",
      tool: "workspace.write",
      args: { path: "a.txt", content: "a" },
      args_hash: "sha256:" + "0".repeat(64),
      effects: ["fs.write"],
      workspace: "ws_1",
      workspace_revision: "rev_1",
      paths: ["a.txt"],
    },
    deadline_ms: deadlineMs,
  };
  validates("adapter.schema.json", "InvokeRequest", message, "the test's policy query");
  return message;
};

const DEFERRED: PolicyDecision = { decision: "defer", reason: "run tool", deadline_ms: 5000 };

/** A policy that defers every action and records the queries it saw. */
function reviewPolicy(): { review: (query: PolicyQuery) => PolicyDecision; seen: PolicyQuery[] } {
  const seen: PolicyQuery[] = [];
  return {
    seen,
    review: (query) => {
      seen.push(query);
      return DEFERRED;
    },
  };
}

const code = (message: Message) => (message["error"] as Message | undefined)?.["code"];

describe("a worker's policies over a pipe", () => {
  test("are listed and provided only when the runtime's hello offers the capability", async () => {
    const { review, seen } = reviewPolicy();
    const worker = new PipeWorker({ policies: { review } });

    // Not offered: the reply has neither the capability nor provides.policies, and a query is unsupported.
    worker.send(hello("h1", ALL_CAPABILITIES));
    const first = (await worker.reply("h1"))["result"] as Message;
    assert.ok(!(first["capabilities"] as string[]).includes(POLICIES));
    assert.ok(!Object.hasOwn(first["provides"] as Message, "policies"));
    worker.send(query("q1", "review"));
    assert.equal(code(await worker.reply("q1")), "unsupported_capability");

    // Offered: both, and the query is answered with the policy's decision.
    worker.send(hello("h2", [...ALL_CAPABILITIES, POLICIES]));
    const second = (await worker.reply("h2"))["result"] as Message;
    assert.deepEqual(second["capabilities"], [...ALL_CAPABILITIES, POLICIES]);
    assert.deepEqual((second["provides"] as Message)["policies"], [{ name: "review" }]);
    worker.send(query("run_1/3/policy", "review"));
    assert.deepEqual(await worker.reply("run_1/3/policy"), { v: 1, id: "run_1/3/policy", value: DEFERRED });
    assert.equal(seen.length, 1);
    assert.equal(seen[0]!.run, "run_1");
    assert.equal(seen[0]!.effect, "run_1/3");
    assert.equal(seen[0]!.tool, "workspace.write");
    assert.deepEqual(seen[0]!.paths, ["a.txt"]);

    // A later hello without it withdraws them.
    worker.send(hello("h3", ALL_CAPABILITIES));
    const third = (await worker.reply("h3"))["result"] as Message;
    assert.ok(!(third["capabilities"] as string[]).includes(POLICIES));
    worker.send(query("q3", "review"));
    assert.equal(code(await worker.reply("q3")), "unsupported_capability");
    assert.equal(seen.length, 1);
    assert.equal(await worker.end(), true);
  });

  test("a worker without policies never lists the capability, even when given it", async () => {
    const worker = new PipeWorker({ capabilities: ["model", "tool", "finish", "fail", POLICIES] });
    worker.send(hello("h", [...ALL_CAPABILITIES, POLICIES]));
    const result = (await worker.reply("h"))["result"] as Message;
    assert.deepEqual(result["capabilities"], ["model", "tool", "finish", "fail"]);
    assert.deepEqual(result["provides"], {});
    assert.equal(await worker.end(), true);
  });

  test("a policy query ends at its deadline and on cancel", async () => {
    const started = new Map<string, { promise: Promise<void>; resolve: () => void }>();
    const ended = new Map<string, string>();
    const slow = async (query: PolicyQuery): Promise<PolicyDecision> => {
      const key = String((query.args as Message)["path"]);
      started.get(key)?.resolve();
      await new Promise<void>((resolve) => query.signal.addEventListener("abort", () => resolve(), { once: true }));
      ended.set(key, (query.signal.reason as DOMException).name);
      // As a handler that passes its signal on (fetch, timers/promises) does.
      throw query.signal.reason;
    };
    const worker = new PipeWorker({ policies: { slow } });
    worker.send(hello("h", [...ALL_CAPABILITIES, POLICIES]));
    await worker.reply("h");

    // The deadline: the handler's signal aborts with a TimeoutError and the reply is deadline_exceeded.
    worker.send(query("d1", "slow", 200));
    assert.equal(code(await worker.reply("d1")), "deadline_exceeded");
    assert.equal(ended.get("a.txt"), "TimeoutError");

    // Cancel: the handler's signal aborts and no reply is sent.
    const cancelled = query("c1", "slow", 60_000);
    ((cancelled["args"] as Message)["args"] as Message)["path"] = "b.txt";
    started.set("b.txt", deferred<void>());
    worker.send(cancelled);
    await started.get("b.txt")!.promise;
    worker.send({ v: 1, op: "cancel", id: "c1" });
    await eventually(() => ended.has("b.txt"), 10_000, "the handler of c1 ended");
    assert.equal(ended.get("b.txt"), "AbortError");
    await sleep(100);
    assert.equal(worker.find("c1"), undefined, "a cancelled query was answered");
    assert.equal(await worker.end(), true);
  });
});

/**
 * The runtime's side of the remote-worker protocol (section 11.6): it answers announcements with
 * `capabilities`, hands out the queued leases (or a 409 conflict hello_required), renews every
 * lease and records the replies.
 */
class LeaseFake {
  static readonly HELLO_REQUIRED = "hello_required";
  /** The capabilities of the answer to an announcement. */
  capabilities: string[];
  readonly announcements: Message[] = [];
  readonly queue: (Message | typeof LeaseFake.HELLO_REQUIRED)[] = [];
  readonly replies = new Map<string, Message>();
  /** Leases whose renewal is answered 409 cancelled, as when the run was cancelled. */
  readonly cancelled = new Set<string>();
  /**
   * When set, an announcement that carries context builders is refused with invalid_message and
   * this data.path (a runtime that listed provide but refuses its members, or a proxy that strips
   * them).
   */
  refuseProvide: string | undefined;
  url = "";
  private readonly server = createServer((request, response) => void this.handle(request, response));

  constructor(capabilities: string[]) {
    this.capabilities = capabilities;
  }

  async start(): Promise<this> {
    fakes.add(this);
    await new Promise<void>((resolve) => this.server.listen(0, "127.0.0.1", resolve));
    this.url = `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`;
    return this;
  }

  close(): Promise<void> {
    fakes.delete(this);
    this.server.closeAllConnections();
    return new Promise((resolve) => this.server.close(() => resolve()));
  }

  /** Queues a lease of request; its lease ID is "l-" + the request's id with "-" for "/". */
  offer(request: Message, expiresMs = 30_000): void {
    const lease = { lease: `l-${String(request["id"]).replaceAll("/", "-")}`, expires_in_ms: expiresMs, request };
    validates("adapter.schema.json", "Lease", lease, "the test's lease");
    this.queue.push(lease);
  }

  async reply(id: string): Promise<Message> {
    const lease = `l-${id.replaceAll("/", "-")}`;
    await eventually(() => this.replies.has(lease), 10_000, `the reply to ${id}`);
    return this.replies.get(lease)!;
  }

  private async handle(request: IncomingMessage, response: ServerResponse): Promise<void> {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk as Buffer);
    const body = Buffer.concat(chunks).toString("utf8");
    const json = (status: number, value: unknown) => {
      response.writeHead(status, { "Content-Type": "application/json" }).end(JSON.stringify(value));
    };
    const path = request.url ?? "";
    if (path.endsWith("/hello")) {
      validates("adapter.schema.json", "WorkerAnnouncement", body, "an announcement");
      const announcement = JSON.parse(body) as Message;
      this.announcements.push(announcement);
      if (this.refuseProvide !== undefined && Object.hasOwn(announcement["provides"] as Message, "context_builders")) {
        json(400, { error: { code: "invalid_message", message: "unknown member", data: { path: this.refuseProvide } } });
        return;
      }
      json(200, { protocol: 1, runtime: { name: "fake", version: "0" }, capabilities: this.capabilities });
    } else if (path.endsWith("/lease")) {
      const next = this.queue.shift();
      if (next === undefined) {
        await sleep(20);
        response.writeHead(204).end();
      } else if (next === LeaseFake.HELLO_REQUIRED) {
        json(409, { error: { code: "conflict", message: "the worker must announce again", data: { reason: "hello_required" } } });
      } else {
        json(200, next);
      }
    } else if (path.endsWith("/renew")) {
      if (this.cancelled.has(path.split("/").at(-2)!)) json(409, { error: { code: "cancelled", message: "the run was cancelled" } });
      else json(200, { expires_in_ms: 30_000 });
    } else if (path.endsWith("/reply")) {
      this.replies.set(path.split("/").at(-2)!, JSON.parse(body) as Message);
      json(200, {});
    } else {
      json(200, {});
    }
  }
}

/** Fakes a failed test left open. */
const fakes = new Set<LeaseFake>();
after(async () => {
  for (const fake of [...fakes]) await fake.close();
});

const WITH_POLICIES = ["tool", "finish", "fail", "durable_leases", POLICIES];
const WITHOUT_POLICIES = ["tool", "finish", "fail", "durable_leases"];

describe("a remote worker's policies", () => {
  test("are announced in a second announcement when the answer lists the capability, and again after hello_required", async () => {
    const fake = await new LeaseFake(WITH_POLICIES).start();
    const { review, seen } = reviewPolicy();
    const stop = new AbortController();
    let announcedWhenReady = -1;
    let answer: HelloResult | undefined;
    const serving = serveHTTP({
      url: fake.url,
      token: newToken(),
      worker: "w",
      policies: { review },
      signal: stop.signal,
      exit: false,
      log: () => {},
      ready: (hello) => {
        announcedWhenReady = fake.announcements.length;
        answer = hello;
      },
    });
    try {
      await eventually(() => answer !== undefined, 10_000, "ready");
      assert.equal(announcedWhenReady, 2, "ready was called before the second announcement");
      const [first, second] = fake.announcements as [Message, Message];
      // Both list the capability; only the second provides the policies.
      for (const announcement of [first, second]) {
        assert.ok((announcement["capabilities"] as string[]).includes(POLICIES));
        assert.ok((announcement["capabilities"] as string[]).includes("durable_leases"));
      }
      assert.ok(!Object.hasOwn(first["provides"] as Message, "policies"));
      assert.deepEqual((second["provides"] as Message)["policies"], [{ name: "review" }]);
      assert.deepEqual({ ...first, provides: {} }, { ...second, provides: {} }, "the announcements differ beyond provides.policies");

      fake.offer(query("run_1/3/policy", "review"));
      assert.deepEqual(await fake.reply("run_1/3/policy"), { v: 1, id: "run_1/3/policy", value: DEFERRED });
      assert.equal(seen.length, 1);

      // The runtime restarted: both announcements again, then queries are answered again.
      fake.queue.push(LeaseFake.HELLO_REQUIRED);
      await eventually(() => fake.announcements.length === 4, 10_000, "two more announcements");
      assert.ok(!Object.hasOwn(fake.announcements[2]!["provides"] as Message, "policies"));
      assert.deepEqual((fake.announcements[3]!["provides"] as Message)["policies"], [{ name: "review" }]);
      fake.offer(query("run_1/4/policy", "review"));
      assert.deepEqual((await fake.reply("run_1/4/policy"))["value"], DEFERRED);
    } finally {
      stop.abort();
      assert.equal(await serving, true);
      await fake.close();
    }
  });

  test("are not provided, nor answered, when the answer does not list the capability", async () => {
    const fake = await new LeaseFake(WITHOUT_POLICIES).start();
    const { review, seen } = reviewPolicy();
    const counter = tool({ name: "count", description: "Counts.", input_schema: { type: "object" }, idempotent: true }, () => ({ value: 1 }));
    const stop = new AbortController();
    const ready = deferred();
    const serving = serveHTTP({
      url: fake.url,
      token: newToken(),
      worker: "w",
      tools: [counter],
      policies: { review },
      signal: stop.signal,
      exit: false,
      log: () => {},
      ready: () => ready.resolve(),
    });
    try {
      await ready.promise;
      assert.equal(fake.announcements.length, 1);
      assert.ok((fake.announcements[0]!["capabilities"] as string[]).includes(POLICIES));
      assert.ok(!Object.hasOwn(fake.announcements[0]!["provides"] as Message, "policies"));
      fake.offer(query("run_1/3/policy", "review"));
      assert.equal(code(await fake.reply("run_1/3/policy")), "unsupported_capability");
      assert.equal(seen.length, 0);
      fake.offer({ v: 1, op: "invoke", id: "c1", capability: "tool:count", run: "run_1", args: {}, deadline_ms: 10_000, effect: "run_1/5" });
      assert.deepEqual(await fake.reply("c1"), { v: 1, id: "c1", value: 1 });
      assert.equal(fake.announcements.length, 1);
    } finally {
      stop.abort();
      assert.equal(await serving, true);
      await fake.close();
    }
  });

  test("a leased policy query ends at its deadline and when its renewal answers cancelled", async () => {
    const fake = await new LeaseFake(WITH_POLICIES).start();
    const ended = new Map<string, string>();
    const slow = async (query: PolicyQuery): Promise<PolicyDecision> => {
      await new Promise<void>((resolve) => query.signal.addEventListener("abort", () => resolve(), { once: true }));
      ended.set(query.effect, (query.signal.reason as DOMException).name);
      throw query.signal.reason;
    };
    const stop = new AbortController();
    const ready = deferred();
    const serving = serveHTTP({
      url: fake.url,
      token: newToken(),
      worker: "w",
      policies: { slow },
      signal: stop.signal,
      exit: false,
      log: () => {},
      ready: () => ready.resolve(),
    });
    try {
      await ready.promise;
      fake.offer(query("run_1/3/policy", "slow", 300));
      assert.equal(code(await fake.reply("run_1/3/policy")), "deadline_exceeded");
      assert.equal(ended.get("run_1/3"), "TimeoutError");

      // The renewal, at half of the 400 ms lease, answers cancelled: the signal aborts.
      const cancelled = query("run_1/4/policy", "slow", 600_000);
      (cancelled["args"] as Message)["effect"] = "run_1/4";
      fake.cancelled.add("l-run_1-4-policy");
      fake.offer(cancelled, 400);
      await eventually(() => ended.has("run_1/4"), 10_000, "the cancelled query's signal aborted");
      assert.equal(ended.get("run_1/4"), "AbortError");
    } finally {
      stop.abort();
      assert.equal(await serving, true);
      await fake.close();
    }
  });

  test("Client.connectHTTP serves policies as its remote worker", async () => {
    await assert.rejects(Client.connectHTTP("http://127.0.0.1:9", newToken(), { policies: { gate: () => ({ decision: "allow" }) } }), /options\.worker/);
    const fake = await new LeaseFake(WITH_POLICIES).start();
    const { review } = reviewPolicy();
    const client = await Client.connectHTTP(fake.url, newToken(), { worker: "w", policies: { review }, log: () => {}, shutdownTimeoutMs: 500 });
    try {
      assert.equal(fake.announcements.length, 2);
      assert.deepEqual((fake.announcements[1]!["provides"] as Message)["policies"], [{ name: "review" }]);
      // Over HTTP every host capability is in effect; none is in the negotiated set.
      assert.equal(client.hasCapability(WORKER_POLICIES), true);
      assert.equal(client.hasCapability(REMOTE_WORKERS), true);
      assert.ok(!client.capabilities.some((name) => HOST_CAPABILITIES.includes(name)));
      fake.offer(query("run_1/3/policy", "review"));
      assert.deepEqual((await fake.reply("run_1/3/policy"))["value"], DEFERRED);
    } finally {
      await client.close();
      await fake.close();
    }
  });
});

describe("a remote worker's provide members", () => {
  const brief = (request: ContextRequest) => ({ args: request.args, items: [] });
  const counter = tool({ name: "count", description: "Counts.", input_schema: { type: "object" }, idempotent: true }, () => ({ value: 1 }));

  test("are announced again without them when the runtime refuses them", async () => {
    // Revision 1.4: the answer lists provide, so the worker announces again with its context
    // builders; that announcement is refused with invalid_message whose data.path points into a
    // member that needs provide, so it announces once more without them and serves the rest.
    const fake = await new LeaseFake(["tool", "finish", "fail", "durable_leases", PROVIDE]).start();
    fake.refuseProvide = "/provides/context_builders";
    const stop = new AbortController();
    const ready = deferred();
    const said: string[] = [];
    const serving = serveHTTP({
      url: fake.url,
      token: newToken(),
      worker: "w",
      tools: [counter],
      contextBuilders: { brief },
      signal: stop.signal,
      exit: false,
      log: (line) => said.push(line),
      ready: () => ready.resolve(),
    });
    try {
      await ready.promise;
      const [first, refused, last] = fake.announcements as [Message, Message, Message];
      assert.equal(fake.announcements.length, 3);
      assert.ok(!Object.hasOwn(first["provides"] as Message, "context_builders"));
      assert.deepEqual((refused["provides"] as Message)["context_builders"], [{ name: "brief" }]);
      assert.ok(!Object.hasOwn(last["provides"] as Message, "context_builders"));
      assert.deepEqual(((last["provides"] as Message)["tools"] as Message[]).map((spec) => spec["name"]), ["count"]);
      assert.ok(said.some((line) => line.includes("refused the provide members")), said.join("\n"));
      fake.offer({ v: 1, op: "invoke", id: "c1", capability: "tool:count", run: "run_1", args: {}, deadline_ms: 10_000, effect: "run_1/5" });
      assert.deepEqual(await fake.reply("c1"), { v: 1, id: "c1", value: 1 });
    } finally {
      stop.abort();
      assert.equal(await serving, true);
      await fake.close();
    }
  });

  test("a refusal that points elsewhere is not hidden", async () => {
    const fake = await new LeaseFake(["tool", "finish", "fail", "durable_leases", PROVIDE]).start();
    fake.refuseProvide = "/provides/tools/0";
    const stop = new AbortController();
    try {
      await assert.rejects(
        serveHTTP({ url: fake.url, token: newToken(), worker: "w", tools: [counter], contextBuilders: { brief }, signal: stop.signal, exit: false, log: () => {} }),
        (error: unknown) => error instanceof ReinsError && error.code === "invalid_message",
      );
      // The first announcement and the refused one; none without the members after it.
      assert.equal(fake.announcements.length, 2);
    } finally {
      stop.abort();
      await fake.close();
    }
  });
});

describe("worker policies in a run configuration", () => {
  const wire = (config: RunConfig): Message => {
    const tree = configWire(config);
    const problem = validator().validate(def("config.schema.json", "RunConfig"), tree);
    assert.equal(problem, undefined, `the configuration does not validate: ${problem?.message}`);
    return toPlain(tree) as Message;
  };

  test("workerPolicy names a policy of a worker of the run", () => {
    assert.deepEqual(workerPolicy("reviewer", "review"), { kind: "worker", worker: "reviewer", name: "review" });
    const value = wire({
      controller: builtin("one-pass"),
      workers: {
        reviewer: { command: ["python3", "-m", "reviewer"] },
        fixed: { command: ["reviewer"], handshake: false, provides: { policies: [{ name: "review", description: "Reviews writes." }] } },
      },
      policy: workerPolicy("reviewer", "review"),
    });
    assert.deepEqual(value["policy"], { kind: "worker", worker: "reviewer", name: "review" });
    // The other forms keep theirs.
    assert.deepEqual(wire({ controller: builtin("one-pass"), policy: hostPolicy("gate") })["policy"], { kind: "host", name: "gate" });
    assert.deepEqual(wire({ controller: builtin("one-pass"), policy: staticPolicy("deny") })["policy"], { default: "deny" });
  });

  test("an Agent passes a worker policy through", () => {
    const agent = new Agent({ loop: workerLoop("loop", "ci", remoteWorker()), policy: workerPolicy("ci", "review") });
    const value = wire(agent.runConfig());
    assert.deepEqual(value["policy"], { kind: "worker", worker: "ci", name: "review" });
    assert.deepEqual(value["workers"], { ci: { kind: "remote" } });
  });
});

describe("the host capability worker_policies", () => {
  const helloOf = (received: Message[]) => (received.find(op("hello"))!["params"] as Message)["capabilities"] as string[];

  test("is offered by default and negotiated for the connection, not for its controllers", async (t) => {
    const answered = [...ALL_CAPABILITIES, WORKER_POLICIES, REMOTE_WORKERS];
    const { client, fake } = await attachFake(t, {}, answered);
    assert.deepEqual(helloOf(fake.received), [...ALL_CAPABILITIES, WORKER_POLICIES, PROVIDE, ARTIFACTS]);
    assert.equal(client.hasCapability(WORKER_POLICIES), true);
    // remote_workers was answered but not offered.
    assert.equal(client.hasCapability(REMOTE_WORKERS), false);
    assert.deepEqual(client.capabilities, [...ALL_CAPABILITIES]);
  });

  test("a runtime that does not answer it leaves it off", async (t) => {
    const { client } = await attachFake(t, {}, [...ALL_CAPABILITIES]);
    assert.equal(client.hasCapability(WORKER_POLICIES), false);
    assert.deepEqual(client.capabilities, [...ALL_CAPABILITIES]);
  });

  test("a set given in options is offered as it is", async (t) => {
    const given = [...BASE_CAPABILITIES, REMOTE_WORKERS];
    const { client, fake } = await attachFake(t, { capabilities: given }, [...ALL_CAPABILITIES, WORKER_POLICIES, REMOTE_WORKERS]);
    assert.deepEqual(helloOf(fake.received), given);
    assert.equal(client.hasCapability(REMOTE_WORKERS), true);
    assert.equal(client.hasCapability(WORKER_POLICIES), false);
    assert.deepEqual(client.capabilities, [...BASE_CAPABILITIES]);
  });
});
