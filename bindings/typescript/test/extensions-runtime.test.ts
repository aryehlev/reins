// Protocol revision 1.4 end to end against the real runtime, over a pipe and over HTTP (the client
// then serves as the remote worker "ts-host"): per-controller capability sets and run
// information, provide (over HTTP the remote worker's next announcement) with deferred items and
// serve, context builders and observers the host serves, artifacts of host-served tools with
// media and structured requests, trials that discard their fork at their end, and the worker SDK
// serving a controller, a tool, a model, a context builder and an observer as a process worker
// over a pipe and as a remote worker over HTTP. The TypeScript twin of
// bindings/go/phase4_test.go.

import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test, type TestContext } from "node:test";

import {
  Agent,
  ARTIFACTS,
  Client,
  type ClientOptions,
  type ContextRequest,
  type Controller,
  type DecideCall,
  type Decision,
  type HttpClientOptions,
  type ModelCall,
  type ObserverBatch,
  PROVIDE,
  type ReinsEvent,
  ReinsError,
  type RunConfig,
  type RunResult,
  askInput,
  disposable,
  finish,
  hostLoop,
  hosted,
  isEvent,
  script,
  staticPolicy,
  tool,
  value,
} from "../src/index.ts";
import * as tools from "../src/tools.ts";
import { TERMINATED, connect, eventually, needRuntime, noRuntime, step, tempDir } from "./helpers.ts";
import { HttpRuntime } from "./http-runtime.ts";
import { packageDir } from "./paths.ts";

const skip = noRuntime;
const TRANSPORTS = ["pipes", "http"] as const;
type Transport = (typeof TRANSPORTS)[number];
const SERVED_WORKER = join(packageDir, "test", "workers", "served-worker.ts");
const PIXEL_BASE64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP438AAAAQBAYD718vxAAAAAElFTkSuQmCC";
const PIXEL = Buffer.from(PIXEL_BASE64, "base64");

/**
 * A runtime with a host principal "host" that may serve the remote worker "ts-host" and a
 * principal "workers" that may serve "tsw".
 */
async function startHTTP(t: TestContext): Promise<HttpRuntime> {
  const dir = tempDir(t, "reins-ts-ext-http-");
  const server = new HttpRuntime({
    runtime: needRuntime(),
    dir: join(dir, "http"),
    principals: [
      { name: "host", host: true, workers: ["ts-host"] },
      { name: "workers", workers: ["tsw"] },
    ],
  });
  t.after(() => server.close());
  await server.start();
  return server;
}

/** A client that serves what options serve: over a pipe, or over HTTP as the remote worker ts-host. */
async function serving(t: TestContext, transport: Transport, options: ClientOptions & HttpClientOptions = {}): Promise<Client> {
  if (transport === "pipes") return (await connect(t, options)).client;
  const server = await startHTTP(t);
  const client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, {
    ...options,
    worker: "ts-host",
    log: (line) => t.diagnostic(line),
    signal: AbortSignal.timeout(30_000),
  });
  t.after(() => client.close());
  return client;
}

function completed(result: RunResult): unknown {
  assert.equal(result.status, "completed", JSON.stringify(result));
  return result.output;
}

/** Asks for input, then finishes with what finished makes of the decide request with the response. */
function asker(capabilities: string[], finished: (call: DecideCall) => unknown): Controller {
  return {
    capabilities,
    decide: (call: DecideCall): Decision => (call.event.type === "start" ? { action: askInput("Steer?") } : { action: finish(finished(call)) }),
  };
}

const note = tool({ name: "note", description: "Records a note.", input_schema: { type: "object" }, idempotent: true }, (call) => ({
  value: { noted: call.args },
}));

const timeoutMs = 60_000;

for (const transport of TRANSPORTS) {
  describe(`revision 1.4 over ${transport}`, { skip }, () => {
    test("each controller has its own capabilities and run information", async (t) => {
      // G3 and run_info: each controller's runs are governed by base ∪ (declared ∩ the
      // connection's); one that declares run_info sees the run information, one that does not
      // sees none, and a signal to the run of a controller that does not declare signal is
      // unsupported_capability.
      const steer = asker(["input", "signal", "run_info"], (call) => ({
        signals: call.signals.map((signal) => signal.input),
        tools: call.runInfo?.tools.map((spec) => spec.name),
        options: call.runInfo?.options ?? null,
      }));
      const plain = asker(["input"], (call) => ({ run_info: call.runInfo !== undefined, signals: call.signals.length }));
      const client = await serving(t, transport, {
        capabilities: ["model", "tool", "finish", "fail", "input", "signal", "run_info", PROVIDE],
        controllers: { steer, plain },
        tools: [note],
      });
      assert.deepEqual(client.controllerCapabilities("plain"), ["model", "tool", "finish", "fail", "input"]);
      for (const capability of ["signal", "run_info"]) assert.ok(client.controllerCapabilities("steer").includes(capability));
      for (const name of ["steer", "plain"]) {
        const config: RunConfig = {
          version: 1,
          controller: { kind: "host", name, options: { attempts: 2 } },
          tools: ["note"],
          policy: staticPolicy("allow"),
        };
        await client.start({ task: {}, config, run: name }, step());
        const waiting = await client.wait(name, { timeoutMs });
        assert.equal(waiting.status, "awaiting_input", JSON.stringify(waiting));
        if (name === "steer") {
          await client.signal(name, "left", step());
        } else {
          await assert.rejects(
            client.signal(name, "left", step()),
            (error: unknown) => error instanceof ReinsError && error.code === "unsupported_capability" && error.data?.["capability"] === "signal",
          );
        }
        await client.resolve(name, waiting.pending[0]!.id, value(true), step());
      }
      assert.deepEqual(completed(await client.wait("steer", { timeoutMs })), { signals: ["left"], tools: ["note"], options: { attempts: 2 } });
      assert.deepEqual(completed(await client.wait("plain", { timeoutMs })), { run_info: false, signals: 0 });
    });

    test("provide adds and withdraws what the host serves", async (t) => {
      // G2: a deferred tool is unknown until a provide names it; serve adds a controller after the
      // connection is made; a withdrawn tool makes the configuration that names it invalid; an
      // agent given the client provides its loop's controller. Over HTTP each change is a new
      // announcement of the remote worker.
      const added = tool({ name: "added", description: "Added later.", input_schema: { type: "object" }, idempotent: true }, () => ({
        value: { added: true },
      }));
      const late = script(async (ctx) => ctx.success((await ctx.tool("added", {})).value));
      const finisher: Controller = { decide: (call) => ({ action: finish({ echo: call.input }) }) };
      const config: RunConfig = { version: 1, controller: hosted("late"), tools: ["added"], policy: staticPolicy("allow") };
      const client = await serving(t, transport, { tools: [note, added], deferred: { tools: ["added"] } });
      assert.ok(client.canServe);
      await assert.rejects(client.start({ task: {}, config, run: "before" }, step()), (error: unknown) => error instanceof ReinsError && error.code === "validation_failed");
      let names = await client.serve({ controllers: { late } }, step());
      assert.deepEqual([names.controllers, names.tools], [["late"], ["note"]]);
      names = await client.provide(client.provisionFor({ tools: ["added"] }), undefined, step());
      assert.deepEqual(names.tools, ["added", "note"]);
      const after = await client.start({ task: {}, config, run: "after" }, step());
      assert.deepEqual(completed(await client.wait(after.run, { timeoutMs })), { added: true });
      assert.throws(() => client.provisionFor({ tools: ["never"] }), (error: unknown) => error instanceof ReinsError && error.code === "not_found");
      names = await client.provide(undefined, { tools: ["added"] }, step());
      assert.deepEqual(names.tools, ["note"]);
      await assert.rejects(client.start({ task: {}, config, run: "withdrawn" }, step()), (error: unknown) => error instanceof ReinsError && error.code === "validation_failed");
      const agent = new Agent({ client, loop: hostLoop("finisher", finisher) });
      const run = await agent.start({ goal: "echo" }, step());
      assert.deepEqual(completed(await run.wait({ timeoutMs })), { echo: { task: "echo" } });
      await agent.close();
      // The agent was given the client: closing it leaves the client open.
      assert.equal((await client.wait(after.run, { timeoutMs })).status, "completed");
    });

    test("a context builder and an observer the host serves", async (t) => {
      // P8: a context builder the host serves assembles the input of a model call, and an
      // observer the host serves receives the run's committed events, redacted.
      const builds: unknown[] = [];
      const observed: ReinsEvent[] = [];
      const notes = (request: ContextRequest) => {
        builds.push([request.role, request.options, request.maxTokens]);
        const args = { ...request.args } as Record<string, unknown>;
        args["messages"] = [{ role: "user", content: "Notes: keep it short." }, ...(args["messages"] as unknown[])];
        return { args: args as never, items: [{ source: "rule", ref: "notes", bytes: 21, selected: true }] };
      };
      const audit = (batch: ObserverBatch) => {
        observed.push(...batch.events);
      };
      const coder = { call: (call: ModelCall) => ({ text: (call.args as { messages: { content: string }[] }).messages[0]!.content, stop: "end" }) };
      const ask = script(async (ctx) => {
        const reply = (await ctx.model("coder", { messages: [{ role: "user", content: "Summarize." }], max_tokens: 64 })) as { text: string };
        return ctx.success(reply.text);
      });
      const client = await serving(t, transport, { controllers: { ask }, models: { coder }, contextBuilders: { notes }, observers: { audit } });
      const config: RunConfig = {
        version: 1,
        controller: hosted("ask"),
        models: { coder: { provider: "coder" } },
        context: { builder: "notes", max_tokens: 1000, options: { style: "short" } },
      };
      await client.start({ task: {}, config, run: "notes" }, step());
      assert.equal(completed(await client.wait("notes", { timeoutMs })), "Notes: keep it short.");
      assert.deepEqual(builds, [["coder", { style: "short" }, 1000]]);
      // Delivery to an observer is best effort and after the commit: wait for the end.
      await eventually(() => observed.some((event) => event.type === "run.completed"), 15_000, "run.completed at the observer");
      const end = observed.find((event) => event.type === "run.completed")!;
      assert.equal(end.run, "notes");
      assert.ok(!JSON.stringify(end).includes("keep it short"), JSON.stringify(end));
      assert.equal(observed[0]!.type, "run.started");
    });

    test("artifacts, media and structured requests", async (t) => {
      // P1, S1 and rich content: a host-served tool puts an image as an artifact of its call
      // (put_artifact over a pipe, the lease step artifact_put over HTTP) and reads it back; the
      // script sends it to a model that declares the chat feature image, which receives it as
      // base64; it asks a model that declares structured with ctx.structured, and one that does
      // not with ctx.ask; the run information carries the features.
      const requests: Record<string, unknown>[] = [];
      const snapshot = tool({ name: "snapshot", description: "Takes a picture.", input_schema: { type: "object" }, idempotent: true }, async (call) => {
        const artifacts = call.artifacts!;
        const ref = await artifacts.putValue("binary", new Uint8Array(PIXEL), "image/png");
        const { content, artifact } = await artifacts.readAll(ref.ref);
        let missing = "read";
        try {
          await artifacts.read(`sha256:${"0".repeat(64)}`);
        } catch (error) {
          missing = error instanceof ReinsError ? error.code : String(error);
        }
        return { value: { image: ref.ref, same: Buffer.from(content).equals(PIXEL), bytes: artifact.bytes, missing } };
      });
      const record = (answer: unknown) => (call: ModelCall) => {
        requests.push(call.args as Record<string, unknown>);
        return answer;
      };
      const vision = { features: ["image"], call: record({ text: "one pixel", stop: "end" }) };
      const planner = { features: ["structured"], call: record({ stop: "end", structured: { steps: ["read", "write"] } }) };
      const plain = { call: record({ stop: "tool_calls", tool_calls: [{ id: "c1", name: "answer", args: { ok: true } }] }) };
      const look = script(async (ctx) => {
        const snap = (await ctx.tool("snapshot", {})).value as Record<string, unknown>;
        const seen = (await ctx.model("eyes", {
          messages: [
            {
              role: "user",
              content: [
                { type: "text", text: "What is in the image?" },
                { type: "image", source: { type: "artifact", ref: snap["image"] } },
              ],
            },
          ],
          max_tokens: 16,
        })) as { text: string };
        const schema = { type: "object", properties: { steps: { type: "array" } }, required: ["steps"] };
        const plan = await ctx.structured("planner", "plan", { goal: "port" }, schema);
        const answer = await ctx.ask("plain", "answer", { question: "ok?" });
        return ctx.success({ ...snap, seen: seen.text, plan, answer, eyes: ctx.features("eyes") ?? null, plain: ctx.features("plain") ?? null });
      });
      const client = await serving(t, transport, { controllers: { look }, tools: [snapshot], models: { vision, planner, plain } });
      if (transport === "pipes") for (const capability of [ARTIFACTS, PROVIDE]) assert.ok(client.hasCapability(capability), capability);
      const config: RunConfig = {
        version: 1,
        controller: hosted("look"),
        tools: ["snapshot"],
        models: { eyes: { provider: "vision" }, planner: { provider: "planner" }, plain: { provider: "plain" } },
        policy: staticPolicy("allow"),
      };
      await client.start({ task: {}, config, run: "look" }, step());
      const output = completed(await client.wait("look", { timeoutMs })) as Record<string, unknown>;
      const image = output["image"] as string;
      delete output["image"];
      assert.deepEqual(output, {
        same: true,
        bytes: PIXEL.length,
        missing: "not_found",
        seen: "one pixel",
        plan: { steps: ["read", "write"] },
        answer: { ok: true },
        eyes: ["image"],
        plain: [],
      });
      const { content, artifact } = await client.readArtifact("look", image, step());
      assert.ok(Buffer.from(content).equals(PIXEL));
      assert.deepEqual([artifact.media_type, artifact.kind], ["image/png", "binary"]);
      const [eyes, plan, ask] = requests as [Record<string, unknown>, Record<string, unknown>, Record<string, unknown>];
      const block = ((eyes["messages"] as { content: unknown[] }[])[0]!.content as unknown[])[1];
      assert.deepEqual(block, { type: "image", source: { type: "base64", media_type: "image/png", data: PIXEL_BASE64 } });
      assert.equal((plan["structured"] as { name: string }).name, "plan");
      assert.deepEqual((ask["tools"] as { name: string }[]).map((spec) => spec.name), ["answer"]);
    });

    test("a trial discards its fork at its end", async (t) => {
      // P7: a trial that was not selected discards its fork when it ends, because the run
      // information lists workspace.discard; without the tool in the run the fork stays.
      const source = join(tempDir(t, "reins-ts-trial-"), "source");
      mkdirSync(source);
      writeFileSync(join(source, "a.txt"), "a\n");
      const trial = script(async (ctx) => {
        const attempt = await ctx.workspace.trial();
        let read;
        try {
          read = await attempt.tool(tools.READ, { path: "a.txt" });
        } finally {
          await attempt[Symbol.asyncDispose]();
        }
        return ctx.success({ fork: attempt.workspace, read: read.value });
      });
      const client = await serving(t, transport);
      for (const [name, set] of [
        ["with-discard", tools.builtin(tools.READ, tools.FORK, tools.DISCARD)],
        ["without-discard", tools.builtin(tools.READ, tools.FORK)],
      ] as const) {
        const agent = new Agent({ client, tools: set, loop: hostLoop(`trial-${name}`, trial), policy: staticPolicy("allow"), grants: tools.grants(set) });
        const run = await agent.start({ workspace: disposable(source, "fs.read", "fs.write") }, step());
        const output = completed(await run.wait({ timeoutMs })) as { fork: string; read: unknown };
        assert.ok(output.fork !== "" && JSON.stringify(output.read).includes("a"), JSON.stringify(output));
        const page = await run.events(0, { limit: 1000, ...step() });
        const called = page.events.filter((event) => isEvent(event, "tool.completed")).map((event) => (event as { tool: string }).tool);
        assert.deepEqual(called, [tools.FORK, tools.READ, ...(name === "with-discard" ? [tools.DISCARD] : [])], name);
        await agent.close();
      }
    });

    test("the worker SDK serves extensions", async (t) => {
      // The worker SDK end to end: test/workers/served-worker.ts serves a controller that
      // declares run_info and reads an artifact in its decide request, a tool that puts and reads
      // an artifact of its call, a model that declares the chat feature image, a context builder
      // and an observer; over a pipe as a process worker, over HTTP as the remote worker tsw
      // (lease steps for the artifacts, the second announcement for what needs the worker
      // capability provide). The observer sees the run end before the worker stops.
      const observed = join(tempDir(t, "reins-ts-observed-"), "observed.jsonl");
      let client: Client;
      let worker: RunConfig["workers"];
      if (transport === "pipes") {
        client = (await connect(t)).client;
        worker = { tsw: { command: [process.execPath, SERVED_WORKER], env: { REINS_TEST_OBSERVED: observed } } };
      } else {
        const server = await startHTTP(t);
        const child: ChildProcess = spawn(process.execPath, [SERVED_WORKER], {
          env: {
            PATH: process.env["PATH"] ?? "",
            REINS_URL: server.endpoint,
            REINS_TOKEN_FILE: server.tokenFile("workers"),
            REINS_WORKER: "tsw",
            REINS_TEST_OBSERVED: observed,
          },
          stdio: ["ignore", "pipe", "pipe"],
        });
        const exited = new Promise<number | null>((resolve) => child.once("exit", (code) => resolve(code)));
        t.after(async () => {
          if (child.exitCode === null && child.signalCode === null) {
            child.kill("SIGTERM");
            assert.equal(await exited, TERMINATED);
          }
        });
        let stdout = "";
        let stderr = "";
        child.stdout!.on("data", (chunk: Buffer) => (stdout += chunk.toString()));
        child.stderr!.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
        await eventually(() => stdout.includes("ready\n") || child.exitCode !== null, 30_000, "the worker's ready line");
        assert.equal(stdout, "ready\n", stderr);
        client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, { log: (line) => t.diagnostic(line), signal: AbortSignal.timeout(30_000) });
        t.after(() => client.close());
        worker = { tsw: { kind: "remote" } };
      }
      const config: RunConfig = {
        version: 1,
        controller: { kind: "worker", worker: "tsw", name: "look" },
        tools: ["snap"],
        models: { eyes: { provider: "eyes" } },
        context: { builder: "brief" },
        workers: worker,
        policy: staticPolicy("allow"),
      };
      await client.start({ task: {}, config, run: "served" }, step());
      const output = completed(await client.wait("served", { timeoutMs })) as Record<string, unknown>;
      assert.equal(output["seen"], `Brief.|image/png|${PIXEL.length}`, JSON.stringify(output));
      assert.deepEqual([output["features"], output["read"], output["put"]], [["image"], 8, "conflict"]);
      const { content, artifact } = await client.readArtifact("served", output["image"] as string, step());
      assert.ok(Buffer.from(content).equals(PIXEL));
      assert.equal(artifact.media_type, "image/png");
      const types = (await client.events("served", 0, { limit: 1000, ...step() })).events.map((event) => event.type);
      assert.ok(types.includes("context.assembled") && types.at(-1) === "run.completed", types.join(" "));
      const batches = () =>
        existsSync(observed)
          ? readFileSync(observed, "utf8")
              .split("\n")
              .filter((line) => line !== "")
              .map((line) => JSON.parse(line) as { run: string; types: string[]; events: unknown[] })
          : [];
      await eventually(() => batches().some((batch) => batch.types.includes("run.completed")), 15_000, "run.completed at the worker's observer");
      const seen = batches().flatMap((batch) => batch.types);
      assert.deepEqual([...new Set(batches().map((batch) => batch.run))], ["served"]);
      assert.equal(seen[0], "run.started");
      // Redacted: the observer never sees a payload such as the model's text.
      assert.ok(!JSON.stringify(batches().map((batch) => batch.events)).includes("Brief."));
    });
  });
}
