// Policies served by workers under the real runtime (protocol sections 7.8, 9 and 11.6, revision
// 1.4): the policy worker test/workers/policy-worker.ts as a process worker over pipes and as a
// remote worker over HTTP, and a host over HTTP that serves its own policies as its remote worker
// (the policies option of Client.connectHTTP). Each run names its policy with workerPolicy: allow,
// deny and defer, a query that reaches the run's decide deadline (deny), and a query whose run is
// cancelled (the runtime cancels it and the handler's signal aborts).

import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, readFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { describe, test, type TestContext } from "node:test";

import {
  Client,
  Code,
  type ClientOptions,
  POLICIES,
  type PolicyDecision,
  type PolicyQuery,
  ReinsError,
  type RunConfig,
  SCRIPT_CAPABILITIES,
  type Tool,
  WORKER_POLICIES,
  type Worker,
  allow,
  hosted,
  policyAllow,
  policyDefer,
  policyDeny,
  remoteWorker,
  script,
  tool,
  workerPolicy,
} from "../src/index.ts";
import { TERMINATED, connect, eventually, needRuntime, noRuntime, step, tempDir } from "./helpers.ts";
import { HttpRuntime } from "./http-runtime.ts";
import { packageDir } from "./paths.ts";

const skip = noRuntime;
const WORKER = join(packageDir, "test", "workers", "policy-worker.ts");

/** The tools the runs call, served by the host; none has an effect. */
function policyTools(): Tool[] {
  return ["note", "erase", "ask"].map((name) =>
    tool({ name, description: `The tool ${name}.`, input_schema: { type: "object" }, effects: [], idempotent: true }, () => ({ value: { done: name } })),
  );
}

/** A host controller that calls each tool in turn and finishes with what became of each: "done", or the code of the error the call failed with. */
function callEach(...tools: string[]) {
  return script(async (ctx) => {
    const outcome: Record<string, string> = {};
    for (const name of tools) {
      try {
        await ctx.tool(name, {});
        outcome[name] = "done";
      } catch (error) {
        if (!(error instanceof ReinsError)) throw error;
        outcome[name] = error.code;
      }
    }
    return ctx.success(outcome);
  });
}

/** What a host serves for the runs: the controllers each and note, and the tools. */
function hostOptions(): Pick<ClientOptions, "controllers" | "tools"> {
  return { controllers: { each: callEach("note", "erase", "ask"), note: callEach("note") }, tools: policyTools() };
}

function processWorker(dir: string): Worker {
  return { command: [process.execPath, WORKER, dir] };
}

/** The tool, decision and reason of the run's policy.decided events. */
async function policyDecisions(client: Client, run: string): Promise<[string, string, string | undefined][]> {
  const page = await client.events(run, 0, { limit: 1000, ...step() });
  return page.events
    .filter((event) => event.type === "policy.decided")
    .map((event) => {
      const decided = event as unknown as { tool: string; decision: string; reason?: string };
      return [decided.tool, decided.decision, decided.reason];
    });
}

/** The file of the policy worker's directory, once it was written. */
async function readOnce(dir: string, name: string): Promise<string> {
  await eventually(() => existsSync(join(dir, name)), 20_000, `the policy worker's ${name}`);
  return readFileSync(join(dir, name), "utf8");
}

function config(policy: RunConfig["policy"], workers: Record<string, Worker>, controller: string, tools: string[], decideMs?: number): RunConfig {
  const value: RunConfig = { controller: hosted(controller), tools, workers, policy };
  if (decideMs !== undefined) value.deadlines = { decide_ms: decideMs };
  return value;
}

/** A run whose policy is review: note is allowed, erase denied, and ask deferred to a person, who allows it. */
async function playReview(client: Client, policy: RunConfig["policy"], workers: Record<string, Worker>, dir?: string): Promise<void> {
  const snapshot = await client.start({ task: {}, config: config(policy, workers, "each", ["note", "erase", "ask"]) }, step());
  const pending = await client.wait(snapshot.run, { timeoutMs: 60_000 });
  assert.equal(pending.status, "awaiting_approval", JSON.stringify(pending));
  assert.deepEqual(
    pending.pending.map((request) => request.tool),
    ["ask"],
  );
  await client.resolve(snapshot.run, pending.pending[0]!.id, allow(), step());
  const result = await client.wait(snapshot.run, { timeoutMs: 60_000 });
  assert.equal(result.status, "completed", JSON.stringify(result));
  assert.deepEqual(result.output, { note: "done", erase: Code.Denied, ask: "done" });
  assert.deepEqual(await policyDecisions(client, snapshot.run), [
    ["note", "allow", "reviewed"],
    ["erase", "deny", "erasing needs a person"],
    ["ask", "defer", "a person decides"],
  ]);
  if (dir !== undefined) assert.equal(await readOnce(dir, "review.log"), "note\nerase\nask\n");
}

/**
 * A run whose policy never answers, with a decide deadline of 1.5 s: the query denies at its
 * deadline, and the handler stops. It learns it from its own deadline or from the runtime, which
 * cancels a query it stopped waiting for (over HTTP: refuses the renewal of its lease), whichever
 * comes first.
 */
async function playDeadline(client: Client, policy: RunConfig["policy"], workers: Record<string, Worker>, dir?: string): Promise<void> {
  const snapshot = await client.start({ task: {}, config: config(policy, workers, "note", ["note"], 1500) }, step());
  const result = await client.wait(snapshot.run, { timeoutMs: 60_000 });
  assert.equal(result.status, "completed", JSON.stringify(result));
  assert.deepEqual(result.output, { note: Code.Denied });
  const decisions = await policyDecisions(client, snapshot.run);
  assert.deepEqual(
    decisions.map(([tool, decision]) => [tool, decision]),
    [["note", "deny"]],
  );
  if (dir !== undefined) assert.ok(["deadline\n", "cancelled\n"].includes(await readOnce(dir, "slow.ended")));
}

/** A run whose policy never answers, cancelled while the query waits: the runtime cancels the query, which the handler sees, and the tool never runs. */
async function playCancel(client: Client, policy: RunConfig["policy"], workers: Record<string, Worker>, asked: () => boolean, dir?: string): Promise<void> {
  const snapshot = await client.start({ task: {}, config: config(policy, workers, "note", ["note"]) }, step());
  await eventually(asked, 20_000, "the policy query");
  const cancelled = await client.cancel(snapshot.run, step());
  assert.equal(cancelled.status, "cancelled");
  if (dir !== undefined) assert.equal(await readOnce(dir, "slow.ended"), "cancelled\n");
  const page = await client.events(snapshot.run, 0, { limit: 1000, ...step() });
  assert.deepEqual(
    page.events.map((event) => event.type),
    ["run.started", "step.decided", "run.cancelled"],
  );
}

/** A runtime that serves HTTP, with the principal host (remote worker ts-host) and the principal workers (remote worker ts-guard); short leases make a leased query learn of a cancellation within a second. */
async function policyRuntime(t: TestContext): Promise<HttpRuntime> {
  const dir = tempDir(t, "reins-ts-policies-");
  const server = new HttpRuntime({
    runtime: needRuntime(),
    dir: join(dir, "http"),
    principals: [
      { name: "host", host: true, workers: ["ts-host"] },
      { name: "workers", workers: ["ts-guard"] },
    ],
    http: { lease_ms: 1000, heartbeat_ms: 1000 },
  });
  t.after(() => server.close());
  await server.start();
  return server;
}

describe("worker policies under the runtime", { skip }, () => {
  test("a process worker serves the policy of a run", async (t) => {
    // The runtime starts the policy worker from config.workers, offers it the worker capability
    // policies, and asks its policy review about each tool call of the run.
    const dir = tempDir(t, "reins-ts-policy-");
    const { client } = await connect(t, hostOptions());
    assert.ok(client.hasCapability(WORKER_POLICIES));
    await playReview(client, workerPolicy("guard", "review"), { guard: processWorker(dir) }, dir);
  });

  test("a process worker policy that does not answer denies", async (t) => {
    const dir = tempDir(t, "reins-ts-policy-");
    const { client } = await connect(t, hostOptions());
    await playDeadline(client, workerPolicy("guard", "slow"), { guard: processWorker(dir) }, dir);
  });

  test("cancelling a run cancels the process worker's policy query", async (t) => {
    // The runtime sends the worker cancel for the query of a run that is cancelled: the handler's
    // signal aborts before the query's deadline.
    const dir = tempDir(t, "reins-ts-policy-");
    const { client } = await connect(t, hostOptions());
    await playCancel(client, workerPolicy("guard", "slow"), { guard: processWorker(dir) }, () => existsSync(join(dir, "slow.log")), dir);
  });

  test("a pipe host without worker_policies cannot name a worker policy", async (t) => {
    // A host whose hello does not offer worker_policies (explicit capabilities without it) gets
    // unsupported_capability; a policy the worker does not serve fails the start at
    // /config/policy/name.
    const dir = tempDir(t, "reins-ts-policy-");
    const workers = { guard: processWorker(dir) };
    const { client } = await connect(t, { ...hostOptions(), capabilities: SCRIPT_CAPABILITIES });
    assert.ok(!client.hasCapability(WORKER_POLICIES));
    await assert.rejects(client.start({ task: {}, config: config(workerPolicy("guard", "review"), workers, "note", ["note"]) }, step()), (error: unknown) => {
      assert.ok(error instanceof ReinsError);
      assert.equal(error.code, Code.UnsupportedCapability);
      assert.equal((error.data as { capability?: string }).capability, WORKER_POLICIES);
      return true;
    });
    const { client: offering } = await connect(t, hostOptions());
    await assert.rejects(offering.start({ task: {}, config: config(workerPolicy("guard", "absent"), workers, "note", ["note"]) }, step()), (error: unknown) => {
      assert.ok(error instanceof ReinsError);
      assert.equal(error.code, Code.ValidationFailed);
      assert.equal((error.data as { path?: string }).path, "/config/policy/name");
      return true;
    });
  });

  test("a remote worker serves the policy of a run", async (t) => {
    // serveHTTP announces the policy worker twice (the second time with provides.policies, once
    // the answer listed the worker capability policies), and the runtime leases each policy query
    // to it: allow, deny and defer, a query that reaches its deadline, and a query whose run is
    // cancelled, which the worker learns when the renewal of its lease is refused.
    const server = await policyRuntime(t);
    const dir = tempDir(t, "reins-ts-policy-");
    const child: ChildProcess = spawn(process.execPath, [WORKER, dir], {
      env: { PATH: process.env["PATH"] ?? "", REINS_URL: server.endpoint, REINS_TOKEN_FILE: server.tokenFile("workers"), REINS_WORKER: "ts-guard" },
      stdio: ["ignore", "pipe", "pipe"],
    });
    const exited = new Promise<number | null>((resolve) => child.once("exit", (code) => resolve(code)));
    t.after(() => {
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    });
    let stdout = "";
    let stderr = "";
    child.stdout!.on("data", (chunk: Buffer) => (stdout += chunk.toString()));
    child.stderr!.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
    await eventually(() => stdout.includes("ready\n") || child.exitCode !== null, 30_000, "the worker's ready line");
    assert.equal(stdout, "ready\n", stderr);

    const client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, {
      worker: "ts-host",
      log: (line) => t.diagnostic(line),
      signal: AbortSignal.timeout(30_000),
      ...hostOptions(),
    });
    t.after(() => client.close());
    const workers = { "ts-guard": remoteWorker() };
    await playReview(client, workerPolicy("ts-guard", "review"), workers, dir);
    await playDeadline(client, workerPolicy("ts-guard", "slow"), workers, dir);
    for (const name of ["slow.log", "slow.ended"]) rmSync(join(dir, name));
    await playCancel(client, workerPolicy("ts-guard", "slow"), workers, () => existsSync(join(dir, "slow.log")), dir);
    await client.close();
    child.kill("SIGTERM");
    assert.equal(await exited, TERMINATED, stderr);
    for (const token of server.tokens.values()) assert.ok(!stderr.includes(token), "a token is in the worker's diagnostics");
  });

  test("connectHTTP serves its policies as its remote worker", async (t) => {
    // A host over HTTP serves its policies through its own remote worker (the policies option),
    // and its runs name them with workerPolicy. The query carries its deadline; the handler's
    // signal aborts at the deadline or when its run is cancelled.
    const server = await policyRuntime(t);
    const asked: string[] = [];
    const remaining: (number | undefined)[] = [];
    const ended: string[] = [];
    const review = (query: PolicyQuery): PolicyDecision => {
      asked.push(query.tool);
      if (query.tool === "erase") return policyDeny("erasing needs a person");
      if (query.tool === "ask") return policyDefer("a person decides");
      return policyAllow("reviewed");
    };
    const slow = async (query: PolicyQuery): Promise<PolicyDecision> => {
      asked.push(`slow:${query.tool}`);
      remaining.push(query.deadline === undefined ? undefined : query.deadline - Date.now());
      await new Promise<void>((resolve) => query.signal.addEventListener("abort", () => resolve(), { once: true }));
      ended.push(query.deadline !== undefined && Date.now() < query.deadline ? "cancelled" : "deadline");
      throw new Error("the slow policy never answers");
    };
    const client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, {
      worker: "ts-host",
      log: (line) => t.diagnostic(line),
      signal: AbortSignal.timeout(30_000),
      policies: { review, slow },
      ...hostOptions(),
    });
    t.after(() => client.close());
    // The answer to the announcements lists the worker capability policies; the host capability
    // worker_policies is in effect over HTTP.
    assert.ok(client.hello.capabilities.includes(POLICIES), JSON.stringify(client.hello.capabilities));
    assert.ok(client.hasCapability(WORKER_POLICIES));
    const workers = { "ts-host": remoteWorker() };

    await playReview(client, workerPolicy("ts-host", "review"), workers);
    assert.deepEqual(asked, ["note", "erase", "ask"]);

    await playDeadline(client, workerPolicy("ts-host", "slow"), workers);
    assert.deepEqual(asked.slice(3), ["slow:note"]);
    // The query's deadline is the run's decide deadline of 1.5 s.
    assert.ok(remaining[0] !== undefined && remaining[0] > 0 && remaining[0] <= 1500, String(remaining));
    await eventually(() => ended.length === 1, 20_000, "the handler's abort at the deadline");

    await playCancel(client, workerPolicy("ts-host", "slow"), workers, () => asked.length === 5);
    await eventually(() => ended.length === 2, 20_000, "the handler's abort after the run was cancelled");
    assert.equal(ended[1], "cancelled");
  });
});
