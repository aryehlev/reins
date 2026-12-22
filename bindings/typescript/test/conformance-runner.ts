// The TypeScript runner of the compatibility suite (conformance/README.md). It plays each scenario
// of conformance/scenarios through the public API of this package: Client.connect for transport
// "runtime", Client.attach over in-process streams for transport "fake" (the other end plays the
// scenario's transcript), and a plain child process for transport "raw". What the scenario's host
// serves is served with the binding's own handler types, and every handler records what it saw.
//
// Over HTTP (runScenario(..., true)) the runtime serves its HTTP endpoint only, with the runner's
// principals (test/http-runtime.ts); the host is a client of Client.connectHTTP that serves the
// host's controllers, tools and models as the remote worker "conformance-host", steps that name
// another principal go through clients of their own, and the scenario's remote_workers are
// processes that serve over the endpoint (conformance/README.md, "Transports").

import { type ChildProcess, spawn } from "node:child_process";
import { accessSync, constants, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, isAbsolute, join, resolve, sep } from "node:path";
import { PassThrough } from "node:stream";

import {
  type Action,
  type ArtifactPut,
  Client,
  type ClientOptions,
  type ContextRequest,
  type ContextValue,
  type Controller,
  type DecideCall,
  type Decision,
  type EmitItem,
  type ModelCall,
  type ObserverBatch,
  type PolicyDecision,
  type PolicyQuery,
  type Provision,
  ClosedError,
  type HttpClientOptions,
  type Subscription,
  ReinsError,
  type Response,
  type RunConfig,
  type Task,
  type Tool,
  type ToolCall,
  type ToolSpec,
  type Withdrawal,
  allow,
  deny,
  policyDeny,
  stringify,
  tool,
  value as inputValue,
} from "../src/index.ts";
import {
  type Json,
  type JsonMap,
  NO_SOURCE,
  ScenarioError,
  asInt,
  check,
  equal,
  expand,
  isObject,
  pointer,
  short,
} from "./conformance-patterns.ts";
import { fireAt } from "../src/internal/timer.ts";
import { HttpRuntime, type Principal, newToken } from "./http-runtime.ts";
import { repoRoot } from "./paths.ts";

const DEFAULT_TIMEOUT_MS = 10_000;
/** The remote worker name the host announces over HTTP. */
const HOST_WORKER = "conformance-host";
/**
 * What the host offers in hello when the scenario's host lists no capabilities: all of version 1
 * up to deadline (conformance/README.md, "The host"), without run_info and the host capabilities
 * of revision 1.4.
 */
const DEFAULT_CAPABILITIES: readonly string[] = [
  "model",
  "tool",
  "finish",
  "fail",
  "input",
  "checkpoint",
  "signal",
  "emit",
  "children",
  "verify",
  "workspaces",
  "budget",
  "deadline",
];
/** The kinds of items a host provides (protocol section 8.15). */
const KINDS = ["controllers", "tools", "models", "policies", "context_builders", "observers"] as const;
/**
 * The endpoint's principals other than the host, by the scenario's name for them ("unknown" has
 * none: its token is in no settings).
 */
const PRINCIPALS: Readonly<Record<string, string>> = {
  restricted: "conformance-restricted",
  limited: "conformance-limited",
  tenant: "conformance-tenant",
  unknown: "",
};
/** Bounds every host operation. */
const CALL_TIMEOUT_MS = 30_000;
/** The longest the build of the Go test workers may take. */
const GO_BUILD_TIMEOUT_MS = 600_000;
/**
 * The longest a hold reply waits for its release (or a cancellation) before it gives up with
 * deadline_exceeded: a bound, so that a scenario that never releases it leaves no handler behind
 * for long.
 */
const HOLD_LIMIT_MS = 120_000;
const FINAL = new Set(["completed", "failed", "cancelled"]);

/** What the runner could not do (not a protocol error). */
export class Problem extends Error {}

function timeoutOf(step: JsonMap): number {
  return step["timeout_ms"] !== undefined ? asInt(step["timeout_ms"], "timeout_ms") : DEFAULT_TIMEOUT_MS;
}

/** Whether the scenario is marked expected_failure for the runner. */
export function knownFailure(doc: JsonMap, runner: string): boolean {
  const known = doc["expected_failure"];
  if (!isObject(known)) return false;
  const runners = known["runners"];
  return !Array.isArray(runners) || runners.includes(runner);
}

/** The repository's root. */
const REPO = realpathSync(repoRoot);

/** The first executable file called `program` (`program.exe` on Windows) in a directory of PATH. */
function onPath(program: string): string | undefined {
  for (const dir of (process.env["PATH"] ?? "").split(delimiter)) {
    if (dir === "") continue;
    const candidate = resolve(dir, process.platform === "win32" ? `${program}.exe` : program);
    try {
      accessSync(candidate, constants.X_OK);
      if (statSync(candidate).isFile()) return candidate;
    } catch {
      // not here
    }
  }
  return undefined;
}

/** The build of the Go test workers: started by the first scenario that names {gobin}. */
let goTestWorkersBuild: Promise<string> | undefined;

/**
 * The directory of the Go test workers (controller, texttool and remote), built once per runner
 * process with `go -C {repo}/bindings/go build -o <dir>/ ./worker/internal/testworkers/...` by the
 * go on PATH, into a temporary directory removed when the process exits. A build that fails fails
 * every scenario that names {gobin}, with what go said.
 */
function goTestWorkers(): Promise<string> {
  goTestWorkersBuild ??= new Promise<string>((resolvePromise, reject) => {
    const go = onPath("go");
    if (go === undefined) {
      reject(new Problem("the scenario needs a Go toolchain for {gobin}, and there is no go on PATH"));
      return;
    }
    const dir = mkdtempSync(join(tmpdir(), "reins-conformance-gobin-"));
    process.once("exit", () => rmSync(dir, { recursive: true, force: true }));
    // A trailing separator makes -o a directory for every package of the pattern.
    const child = spawn(go, ["-C", join(REPO, "bindings", "go"), "build", "-o", dir + sep, "./worker/internal/testworkers/..."], {
      stdio: ["ignore", "ignore", "pipe"],
    });
    let said = "";
    child.stderr!.on("data", (chunk: Buffer) => {
      said = (said + chunk.toString("utf8")).slice(-8192);
    });
    const cancel = fireAt(Date.now() + GO_BUILD_TIMEOUT_MS, () => child.kill("SIGKILL"));
    child.once("error", (error) => {
      cancel();
      reject(new Problem(`{gobin}: running go: ${error.message}`));
    });
    child.once("close", (code, signal) => {
      cancel();
      if (code === 0) resolvePromise(dir);
      else reject(new Problem(`{gobin}: go build of the Go test workers failed (${signal ?? `status ${code}`}): ${said.trim()}`));
    });
  });
  return goTestWorkersBuild;
}

/**
 * The values of the placeholders a scenario uses: {tmp} (the scenario directory), {repo} (the
 * repository's root), the interpreters {node} (the one running this runner) and {python} (python3
 * on PATH, looked up only when the scenario names it), and {gobin} (the Go test workers,
 * goTestWorkers).
 */
async function placeholders(doc: JsonMap, tmp: string): Promise<[string, string][]> {
  const values: [string, string][] = [
    ["{tmp}", tmp],
    ["{repo}", REPO],
    ["{node}", process.execPath],
  ];
  const text = JSON.stringify(doc);
  if (text.includes("{python}")) {
    const python = onPath("python3");
    if (python === undefined) throw new Problem("the scenario needs a Python 3.10 or later for {python}, and there is no python3 on PATH");
    values.push(["{python}", python]);
  }
  if (text.includes("{gobin}")) values.push(["{gobin}", await goTestWorkers()]);
  return values;
}

/**
 * The programs and scripts that the scenario's worker commands name (config.workers and
 * remote_workers) and that do not exist: an absolute executable, and every argument in the
 * repository or in {gobin}, sorted.
 */
export function missingPrograms(doc: JsonMap, values: [string, string][]): string[] {
  const roots = values.filter(([placeholder]) => placeholder === "{repo}" || placeholder === "{gobin}").map(([, value]) => value);
  const missing = new Set<string>();
  const walk = (value: Json | undefined): void => {
    if (Array.isArray(value)) {
      for (const member of value) walk(member);
      return;
    }
    if (!isObject(value)) return;
    const command = value["command"];
    if (Array.isArray(command) && command.length > 0 && command.every((item) => typeof item === "string")) {
      (command as string[]).forEach((item, index) => {
        const named = isAbsolute(item) && (index === 0 || roots.some((root) => item.startsWith(root + sep)));
        // Windows: the runtime finds a program named without its .exe too.
        const found = existsSync(item) || (process.platform === "win32" && existsSync(`${item}.exe`));
        if (named && !found) missing.add(item);
      });
    }
    for (const member of Object.values(value)) walk(member);
  };
  walk(doc["steps"]);
  walk(doc["remote_workers"]);
  return [...missing].sort();
}

/** Replaces the placeholders in every string value. */
function substitute(value: Json, values: [string, string][]): Json {
  if (typeof value === "string") return values.reduce((text, [placeholder, replacement]) => text.replaceAll(placeholder, replacement), value);
  if (Array.isArray(value)) return value.map((item) => substitute(item, values));
  if (isObject(value)) {
    const out: JsonMap = {};
    for (const [key, item] of Object.entries(value)) out[key] = substitute(item, values);
    return out;
  }
  return value;
}

/** A value of the binding (a result, an event, an error) in its wire form. */
function wire(value: unknown): Json {
  if (value instanceof ReinsError) return JSON.parse(stringify(value.toJSON())) as Json;
  if (value === undefined) return null;
  return JSON.parse(stringify(value)) as Json;
}

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** The value of promise, or undefined when it does not settle within ms; the timer never outlives the race. */
async function before<T>(promise: Promise<T>, ms: number): Promise<T | undefined> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([promise, new Promise<undefined>((resolve) => (timer = setTimeout(resolve, ms, undefined)))]);
  } finally {
    clearTimeout(timer);
  }
}

/** Rejects with a Problem when promise does not settle within ms. */
async function within<T>(promise: Promise<T>, ms: number, what: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(() => reject(new Problem(`${what} did not finish within ${ms} ms`)), ms);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

// ---------------------------------------------------------------------------------------------
// The host

interface Record_ {
  invoked: number;
  cancelled: number;
  requests: Json[];
}

/** Serves what a scenario's host describes and records what each handler saw, across restarts. */
export class Host {
  private readonly spec: JsonMap;
  private readonly records = new Map<string, Record_>();
  readonly problems: string[] = [];
  private waiters: (() => void)[] = [];
  /** The holds a release step named, kept across restarts. */
  private readonly released = new Set<string>();

  constructor(spec: Json | undefined) {
    this.spec = isObject(spec) ? spec : {};
  }

  problem(text: string): void {
    this.problems.push(text);
  }

  firstProblem(): string | undefined {
    return this.problems[0];
  }

  private record(kind: string, name: string): Record_ {
    const key = `${kind}\u0000${name}`;
    let record = this.records.get(key);
    if (record === undefined) {
      record = { invoked: 0, cancelled: 0, requests: [] };
      this.records.set(key, record);
    }
    return record;
  }

  private notify(): void {
    for (const wake of this.waiters.splice(0)) wake();
  }

  invoked(kind: string, name: string, request: Json): number {
    const record = this.record(kind, name);
    record.invoked++;
    record.requests.push(request);
    this.notify();
    return record.invoked - 1;
  }

  countCancel(kind: string, name: string): void {
    this.record(kind, name).cancelled++;
    this.notify();
  }

  /** The step release: every reply waiting on hold goes, and every later one at once. */
  release(hold: string): void {
    this.released.add(hold);
    this.notify();
  }

  /**
   * Waits until hold is released ("released"), signal aborts ("aborted") or HOLD_LIMIT_MS passes
   * ("limit").
   */
  private async hold(hold: string, signal: AbortSignal): Promise<"released" | "aborted" | "limit"> {
    const deadline = Date.now() + HOLD_LIMIT_MS;
    for (;;) {
      if (this.released.has(hold)) return "released";
      if (signal.aborted) return "aborted";
      if (Date.now() >= deadline) return "limit";
      await new Promise<void>((resolvePromise) => {
        const wake = () => {
          cancel();
          signal.removeEventListener("abort", wake);
          resolvePromise();
        };
        const cancel = fireAt(deadline, wake);
        signal.addEventListener("abort", wake, { once: true });
        this.waiters.push(wake);
      });
    }
  }

  view(kind: string, name: string): Json {
    const record = this.record(kind, name);
    const view: JsonMap = { invoked: record.invoked, cancelled: record.cancelled, requests: [...record.requests] };
    if (kind === "observer") {
      // The events of all the observer's batches in arrival order, however the runtime cut them.
      view["events"] = record.requests.flatMap((request) => (isObject(request) && Array.isArray(request["events"]) ? request["events"] : []));
    }
    return view;
  }

  /** Wakes the waiters of calls steps: a request recorded earlier changed. */
  changed(): void {
    this.notify();
  }

  async wait(kind: string, name: string, expect: Json, timeoutMs: number): Promise<Json> {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const view = this.view(kind, name);
      const problem = check(expect, view);
      if (problem === undefined) return view;
      const left = deadline - Date.now();
      if (left <= 0) throw new Problem(`the ${kind} ${name} did not reach the expected calls within ${timeoutMs} ms: ${problem}`);
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, left);
        this.waiters.push(() => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }

  private section(name: string): JsonMap {
    const section = this.spec[name];
    return isObject(section) ? section : {};
  }

  /** The options of Client.connect, Client.attach and Client.connectHTTP that serve the host. */
  options(): ClientOptions {
    const options: ClientOptions = {};
    const capabilities = this.spec["capabilities"];
    options.capabilities = Array.isArray(capabilities) ? (capabilities as string[]) : [...DEFAULT_CAPABILITIES];
    const controllers = this.section("controllers");
    if (Object.keys(controllers).length > 0) {
      const served: Record<string, Controller> = {};
      for (const name of Object.keys(controllers).sort()) {
        const spec = controllers[name] as JsonMap;
        const controller = this.controller(name, spec);
        // What the controller declares (revision 1.4), which the binding provides after hello.
        if (Array.isArray(spec["capabilities"])) controller.capabilities = spec["capabilities"] as string[];
        served[name] = controller;
      }
      options.controllers = served;
    }
    const tools = this.section("tools");
    if (Object.keys(tools).length > 0) {
      const served: Tool[] = [];
      for (const name of Object.keys(tools).sort()) {
        const spec = tools[name] as JsonMap;
        const toolSpec: ToolSpec = {
          name,
          description: String(spec["description"] ?? ""),
          input_schema: spec["input_schema"] as ToolSpec["input_schema"],
          effects: (spec["effects"] as string[]) ?? [],
          idempotent: spec["idempotent"] === true,
        };
        if (spec["output_schema"] !== undefined) toolSpec.output_schema = spec["output_schema"] as ToolSpec["output_schema"];
        if (typeof spec["isolation"] === "string") toolSpec.isolation = spec["isolation"];
        served.push(tool(toolSpec, (call, progress) => this.tool(name, spec, call, progress)));
      }
      options.tools = served;
    }
    const models = this.section("models");
    if (Object.keys(models).length > 0) {
      const served: Record<string, { call: (call: ModelCall, delta: (item: unknown) => void) => Promise<Json>; features?: string[] }> = {};
      for (const name of Object.keys(models).sort()) {
        const spec = models[name] as JsonMap;
        served[name] = { call: (call: ModelCall, delta: (item: unknown) => void) => this.model(name, spec, call, delta) };
        // The chat features the model declares (revision 1.4), provided after hello.
        if (Array.isArray(spec["features"])) served[name].features = spec["features"] as string[];
      }
      options.models = served;
    }
    const policies = this.section("policies");
    if (Object.keys(policies).length > 0) {
      const served: Record<string, { decide: (query: PolicyQuery) => Promise<PolicyDecision> }> = {};
      for (const name of Object.keys(policies).sort()) {
        const spec = policies[name] as JsonMap;
        served[name] = { decide: (query: PolicyQuery) => this.policy(name, spec, query) };
      }
      options.policies = served;
    }
    const builders = this.section("context_builders");
    if (Object.keys(builders).length > 0) {
      const served: Record<string, (request: ContextRequest) => Promise<ContextValue>> = {};
      for (const name of Object.keys(builders).sort()) {
        const spec = builders[name] as JsonMap;
        served[name] = (request: ContextRequest) => this.contextBuilder(name, spec, request);
      }
      options.contextBuilders = served;
    }
    const observers = this.section("observers");
    if (Object.keys(observers).length > 0) {
      const served: Record<string, (batch: ObserverBatch) => Promise<void>> = {};
      for (const name of Object.keys(observers).sort()) {
        const spec = observers[name] as JsonMap;
        served[name] = (batch: ObserverBatch) => this.observer(name, spec, batch);
      }
      options.observers = served;
    }
    const deferred = this.section("deferred");
    if (Object.keys(deferred).length > 0) {
      const selection: Partial<Record<(typeof KINDS)[number], string[]>> = {};
      for (const kind of KINDS) {
        if (Array.isArray(deferred[kind])) selection[kind] = deferred[kind] as string[];
      }
      options.deferred = selection;
    }
    return options;
  }

  private controller(name: string, spec: JsonMap): Controller {
    const decisions = (spec["decisions"] as JsonMap[]) ?? [];
    return {
      decide: async (call: DecideCall): Promise<Decision> => {
        const request: JsonMap = { id: call.id, run: call.run };
        if (call.controller !== undefined) request["controller"] = call.controller;
        request["input"] = wire(call.raw.input);
        request["state"] = wire(call.raw.state);
        request["event"] = wire(call.raw.event);
        if (call.signals.length > 0) request["signals"] = wire(call.signals);
        if (call.budget !== undefined) request["budget"] = wire(call.budget);
        if (call.deadlineMs !== undefined) request["deadline_ms"] = call.deadlineMs;
        if (call.runInfo !== undefined) request["run_info"] = wire(call.runInfo);
        this.invoked("controller", name, request);
        const state = isObject(request["state"]) ? request["state"] : {};
        const step = state["step"] ?? 0;
        if (typeof step !== "number" || !Number.isInteger(step) || step < 0 || step >= decisions.length) {
          this.problem(`the controller ${name} has no decision ${short(step)}; the request was ${short(request)}`);
          throw new ReinsError("internal", `the scenario has no decision ${short(step)}`);
        }
        const decision = decisions[step]!;
        if (decision["expect"] !== undefined) {
          const problem = check(decision["expect"], request);
          if (problem !== undefined) {
            this.problem(`decide request ${step} of ${name} does not match: ${problem}`);
            throw new ReinsError("internal", `unexpected decide request: ${problem}`);
          }
        }
        if (decision["error"] !== undefined) {
          throw ReinsError.fromObject(decision["error"] as unknown as Parameters<typeof ReinsError.fromObject>[0]);
        }
        const next: JsonMap = { step: step + 1, ...(isObject(decision["state"]) ? decision["state"] : {}) };
        let action: Action;
        let emit: EmitItem[] | undefined;
        try {
          action = expand(decision["action"], new Map(), request) as unknown as Action;
          if (decision["emit"] !== undefined) emit = expand(decision["emit"], new Map(), request) as unknown as EmitItem[];
        } catch (error) {
          this.problem(`decision ${step} of ${name}: ${(error as Error).message}`);
          throw new ReinsError("internal", (error as Error).message);
        }
        return emit === undefined ? { state: next, action } : { state: next, action, emit };
      },
    };
  }

  private reply(spec: JsonMap, index: number): JsonMap {
    const replies = (spec["replies"] as JsonMap[]) ?? [];
    return replies[Math.min(index, replies.length - 1)]!;
  }

  private async answer(
    kind: string,
    name: string,
    reply: JsonMap,
    request: Json,
    call: { signal: AbortSignal; deadline: number },
    progress: (delta: unknown) => void,
    before?: () => Promise<void>,
  ): Promise<{ value: Json; evidence: JsonMap[] }> {
    for (const delta of (reply["progress"] as Json[]) ?? []) {
      try {
        progress(expand(delta, new Map(), request));
      } catch (error) {
        this.problem(`${kind} ${name}: ${(error as Error).message}`);
      }
    }
    if (before !== undefined) await before();
    if (reply["block"] === true) {
      const signal = call.signal;
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, Math.min(60_000, Math.max(0, call.deadline - Date.now())));
        signal.addEventListener(
          "abort",
          () => {
            clearTimeout(timer);
            resolve();
          },
          { once: true },
        );
      });
      if (signal.aborted) {
        // The binding aborts the handler for the runtime's cancel notification (an AbortError), for
        // the deadline (a TimeoutError) and when the connection ends.
        const reason = signal.reason as { name?: string } | undefined;
        if (reason?.name === "AbortError") this.countCancel(kind, name);
        throw new ReinsError("cancelled", `${kind} ${name} was cancelled`);
      }
      throw new ReinsError("deadline_exceeded", `${kind} ${name} was not cancelled`);
    }
    if (typeof reply["hold"] === "string") {
      // Over HTTP the invocation is a lease of the host's remote worker, which keeps it (and this
      // handler) alive while it waits, across a restart of the runtime too (durable_leases).
      const held = await this.hold(reply["hold"], call.signal);
      if (held === "aborted") {
        const reason = call.signal.reason as { name?: string } | undefined;
        if (reason?.name === "AbortError") this.countCancel(kind, name);
        throw new ReinsError("cancelled", `${kind} ${name} was cancelled`);
      }
      if (held === "limit") throw new ReinsError("deadline_exceeded", `${kind} ${name} was not released`);
    }
    if (reply["error"] !== undefined) {
      throw ReinsError.fromObject(reply["error"] as unknown as Parameters<typeof ReinsError.fromObject>[0]);
    }
    let value: Json;
    try {
      value = expand(reply["value"], new Map(), request);
    } catch (error) {
      this.problem(`${kind} ${name}: ${(error as Error).message}`);
      throw new ReinsError("internal", (error as Error).message);
    }
    return { value, evidence: (reply["evidence"] as JsonMap[]) ?? [] };
  }

  private async tool(name: string, spec: JsonMap, call: ToolCall, progress: (delta: unknown) => void) {
    const request: JsonMap = { args: wire(call.args) };
    if (call.workspace !== undefined) request["workspace"] = wire(call.workspace);
    const puts = Array.isArray(spec["puts"]) ? (spec["puts"] as JsonMap[]) : undefined;
    const refs: Json[] = [];
    if (puts !== undefined) request["puts"] = refs;
    const index = this.invoked("tool", name, request);
    // Revision 1.4: each put of the tool, in order, after the progress items and before the reply or
    // the hold; the view (and its record) gains the references.
    const putAll = async (): Promise<void> => {
      for (const item of puts ?? []) {
        if (call.artifacts === undefined) {
          this.problem(`tool ${name}: the binding gives the call no artifacts`);
          throw new ReinsError("internal", "the call has no artifacts");
        }
        try {
          refs.push(wire(await call.artifacts.put(item as unknown as ArtifactPut)));
        } catch (error) {
          if (error instanceof ReinsError) this.problem(`tool ${name}: a put failed: ${error.code}: ${error.message}`);
          throw error;
        }
        this.changed();
      }
    };
    const { value, evidence } = await this.answer("tool", name, this.reply(spec, index), request, call, progress, puts !== undefined ? putAll : undefined);
    return { value, evidence: evidence as never };
  }

  private async contextBuilder(name: string, spec: JsonMap, context: ContextRequest): Promise<ContextValue> {
    const args: JsonMap = { role: context.role, args: wire(context.args) };
    if (context.maxTokens !== undefined) args["max_tokens"] = context.maxTokens;
    if (context.maxBytes !== undefined) args["max_bytes"] = context.maxBytes;
    const request: JsonMap = { args };
    if (context.options !== undefined) request["options"] = wire(context.options);
    if (context.workspace !== undefined) request["workspace"] = wire(context.workspace);
    const index = this.invoked("context_builder", name, request);
    const { value } = await this.answer("context_builder", name, this.reply(spec, index), request, context, () => undefined);
    return value as unknown as ContextValue;
  }

  private async observer(name: string, spec: JsonMap, batch: ObserverBatch): Promise<void> {
    const request: JsonMap = { events: batch.events.map((event) => wire(event)) };
    if (batch.dropped > 0) request["dropped"] = batch.dropped;
    const index = this.invoked("observer", name, request);
    if (Array.isArray(spec["replies"]) && spec["replies"].length > 0) {
      await this.answer("observer", name, this.reply(spec, index), request, batch, () => undefined);
    }
  }

  private async model(name: string, spec: JsonMap, call: ModelCall, delta: (item: unknown) => void): Promise<Json> {
    const request: JsonMap = { args: wire(call.args) };
    const index = this.invoked("model", name, request);
    const { value } = await this.answer("model", name, this.reply(spec, index), request, call, delta);
    return value;
  }

  private async policy(name: string, spec: JsonMap, query: PolicyQuery): Promise<PolicyDecision> {
    const request: JsonMap = { effect: query.effect, tool: query.tool, args: wire(query.args), args_hash: query.args_hash, effects: wire(query.effects) };
    for (const member of ["workspace", "workspace_revision", "paths", "patch_ref"] as const) {
      if (query[member] !== undefined) request[member] = wire(query[member]);
    }
    this.invoked("policy", name, request);
    for (const rule of (spec["rules"] as JsonMap[]) ?? []) {
      if (rule["when"] !== undefined && check(rule["when"], request) !== undefined) continue;
      if (rule["block"] === true) {
        // A rule with block never answers: it waits for the runtime's cancel (counted) or for the
        // query's deadline, as a block reply of a tool does.
        const call = { signal: query.signal, deadline: query.deadline ?? Date.now() + 60_000 };
        await this.answer("policy", name, { block: true }, request, call, () => undefined);
      }
      const decision: PolicyDecision = { decision: String(rule["decision"]) };
      if (typeof rule["reason"] === "string") decision.reason = rule["reason"];
      if (typeof rule["deadline_ms"] === "number") decision.deadline_ms = rule["deadline_ms"];
      return decision;
    }
    return policyDeny("no rule of the scenario's policy matches");
  }
}

// ---------------------------------------------------------------------------------------------
// Lines

/** Splits a byte stream into lines. */
class Lines {
  private buffer = Buffer.alloc(0);
  private readonly queue: (Buffer | null)[] = [];
  private waiter: (() => void) | undefined;
  private ended = false;

  constructor(stream: NodeJS.ReadableStream) {
    stream.on("data", (chunk: Buffer) => {
      this.buffer = Buffer.concat([this.buffer, chunk]);
      let at: number;
      while ((at = this.buffer.indexOf(0x0a)) >= 0) {
        this.queue.push(this.buffer.subarray(0, at));
        this.buffer = this.buffer.subarray(at + 1);
      }
      this.wake();
    });
    const end = () => {
      if (this.ended) return;
      this.ended = true;
      if (this.buffer.length > 0) this.queue.push(this.buffer);
      this.buffer = Buffer.alloc(0);
      this.queue.push(null);
      this.wake();
    };
    stream.on("end", end);
    stream.on("close", end);
    stream.on("error", end);
  }

  private wake(): void {
    const waiter = this.waiter;
    this.waiter = undefined;
    waiter?.();
  }

  /** The next line, null at the end, undefined when nothing arrives within ms. */
  async next(ms = Infinity): Promise<Buffer | null | undefined> {
    const deadline = Date.now() + ms;
    for (;;) {
      if (this.queue.length > 0) {
        const line = this.queue[0]!;
        if (line !== null) this.queue.shift();
        return line;
      }
      const left = deadline - Date.now();
      if (left <= 0) return undefined;
      await new Promise<void>((resolve) => {
        const timer = Number.isFinite(left) ? setTimeout(resolve, left) : undefined;
        this.waiter = () => {
          clearTimeout(timer);
          resolve();
        };
      });
    }
  }
}

function parseLine(line: Buffer): { message?: JsonMap; text: string; error?: string } {
  const text = line.toString("utf8").replace(/\r$/, "");
  try {
    const value = JSON.parse(text) as Json;
    return isObject(value) ? { message: value, text } : { text, error: "not an object" };
  } catch (error) {
    return { text, error: (error as Error).message };
  }
}

// ---------------------------------------------------------------------------------------------
// The fake runtime

/** Plays a transcript on the runtime's side of a connection made with Client.attach. */
class FakeRuntime {
  readonly toHost = new PassThrough();
  readonly fromHost = new PassThrough();
  error: string | undefined;
  private finished = false;
  private readonly settled: Promise<void>;
  private readonly lines: Lines;

  constructor(transcript: JsonMap[]) {
    this.lines = new Lines(this.fromHost);
    this.settled = this.play(transcript);
  }

  private fail(text: string): void {
    this.error = text;
    this.finished = true;
    this.closeOutput();
  }

  private async play(transcript: JsonMap[]): Promise<void> {
    let last: Json | typeof NO_SOURCE = NO_SOURCE;
    const unmatched: Json[] = [];
    for (let index = 0; index < transcript.length; index++) {
      const item = transcript[index]!;
      if (item["recv"] !== undefined) {
        const wanted = item["recv"];
        let found = false;
        for (let position = 0; position < unmatched.length; position++) {
          if (check(wanted, unmatched[position]!) === undefined) {
            last = unmatched[position]!;
            unmatched.splice(position, 1);
            found = true;
            break;
          }
        }
        while (!found) {
          const line = await this.lines.next();
          if (line === null || line === undefined) {
            this.fail(`fake transcript item ${index}: the binding ended the connection without a message like ${short(wanted)}; unmatched: ${short(unmatched)}`);
            return this.drain();
          }
          let message: Json;
          try {
            message = JSON.parse(line.toString("utf8")) as Json;
          } catch (error) {
            this.fail(`fake transcript item ${index}: the binding sent a line that is not JSON (${(error as Error).message}): ${line.toString("utf8")}`);
            return this.drain();
          }
          if (check(wanted, message) === undefined) {
            last = message;
            found = true;
          } else {
            unmatched.push(message);
          }
        }
        continue;
      }
      let data: string;
      if (item["send"] !== undefined) {
        try {
          data = JSON.stringify(expand(item["send"], new Map(), last));
        } catch (error) {
          this.fail(`fake transcript item ${index}: ${(error as Error).message}`);
          return this.drain();
        }
      } else {
        data = String(item["send_line"]);
      }
      if (this.toHost.writableEnded) {
        this.fail(`fake transcript item ${index}: the fake runtime could not write: its output is closed`);
        return this.drain();
      }
      this.toHost.write(`${data}\n`);
    }
    this.finished = true;
    return this.drain();
  }

  /** Reads the host's lines until its output ends, then ends the fake's output as a runtime does at the end of its input. */
  private async drain(): Promise<void> {
    while ((await this.lines.next()) !== null);
    this.closeOutput();
  }

  async wait(ms: number): Promise<void> {
    const deadline = Date.now() + ms;
    while (!this.finished) {
      if (Date.now() >= deadline) throw new Problem(`the fake runtime's transcript did not end within ${ms} ms`);
      await sleep(5);
    }
    if (this.error !== undefined) throw new Problem(this.error);
  }

  failure(): string | undefined {
    return this.finished ? this.error : undefined;
  }

  closeOutput(): void {
    if (!this.toHost.writableEnded) this.toHost.end();
  }

  async join(): Promise<void> {
    this.fromHost.end();
    await before(this.settled, 5000);
  }
}

// ---------------------------------------------------------------------------------------------
// The raw connection

/** A runtime process whose lines the runner writes and reads itself. */
export class RawConnection {
  readonly buffer: Json[] = [];
  eof = false;
  stderr = "";
  /** Whether a write met a runtime that no longer reads its input. */
  inputBroken = false;
  private readonly lines: Lines;
  private readonly exited: Promise<number>;

  private readonly child: ChildProcess;

  constructor(child: ChildProcess) {
    this.child = child;
    this.lines = new Lines(child.stdout!);
    child.stderr!.on("data", (chunk: Buffer) => {
      this.stderr += chunk.toString("utf8");
    });
    this.exited = new Promise((resolve) => {
      child.once("exit", (code, signal) => resolve(code ?? (signal === null ? 0 : -1)));
    });
    child.stdin!.on("error", () => undefined);
  }

  static start(runtime: string, args: string[], cwd: string): RawConnection {
    return new RawConnection(spawn(runtime, args, { cwd, stdio: ["pipe", "pipe", "pipe"] }));
  }

  async write(data: Buffer): Promise<void> {
    const stdin = this.child.stdin!;
    if (stdin.writableEnded) throw new Problem("writing to the runtime: its input is closed");
    // Node destroys the pipe once the other end is closed and the runtime has exited.
    if (stdin.destroyed) this.inputBroken = true;
    if (this.inputBroken) return;
    await new Promise<void>((resolve, reject) => {
      stdin.write(data, (error) => {
        const code = (error as NodeJS.ErrnoException | null | undefined)?.code;
        if (code === "EPIPE" || code === "EOF" || code === "ECONNRESET" || code === "ERR_STREAM_DESTROYED") {
          // The runtime stopped reading, as it does after a connection fault (conformance/README.md:
          // "the runtime stops reading and exits 0"), before it read all of this (a line of 16 MiB and
          // one byte, say). What it did not read is dropped; the next step (closed, receive) says
          // whether that was right.
          this.inputBroken = true;
          resolve();
        } else if (error) reject(new Problem(`writing to the runtime: ${error.message}`));
        else resolve();
      });
    });
  }

  closeInput(): void {
    if (!this.child.stdin!.writableEnded) this.child.stdin!.end();
  }

  async receive(wanted: Json, ms: number): Promise<Json> {
    for (let index = 0; index < this.buffer.length; index++) {
      if (check(wanted, this.buffer[index]!) === undefined) return this.buffer.splice(index, 1)[0]!;
    }
    const deadline = Date.now() + ms;
    for (;;) {
      if (this.eof) throw new Problem(`the runtime ended its output without a message like ${short(wanted)}`);
      const line = await this.lines.next(Math.max(0, deadline - Date.now()));
      if (line === undefined) throw new Problem(`no message like ${short(wanted)} within ${ms} ms`);
      if (line === null) {
        this.eof = true;
        continue;
      }
      const parsed = parseLine(line);
      if (parsed.message === undefined) throw new Problem(`the runtime wrote a line that is not a message: ${parsed.text}`);
      if (check(wanted, parsed.message) === undefined) return parsed.message;
      this.buffer.push(parsed.message);
    }
  }

  async closed(ms: number): Promise<number> {
    const deadline = Date.now() + ms;
    while (!this.eof) {
      const line = await this.lines.next(Math.max(0, deadline - Date.now()));
      if (line === undefined) throw new Problem("the runtime did not end its output");
      if (line === null) {
        this.eof = true;
        continue;
      }
      const parsed = parseLine(line);
      if (parsed.message === undefined) throw new Problem(`the runtime wrote a line that is not a message: ${parsed.text}`);
      this.buffer.push(parsed.message);
    }
    return this.exitCode(Math.max(0, deadline - Date.now()));
  }

  async exitCode(ms: number): Promise<number> {
    const code = await before(this.exited, ms);
    if (code === undefined) {
      this.child.kill("SIGKILL");
      await this.exited;
      throw new Problem(`the runtime did not exit within ${ms} ms and was killed`);
    }
    return code;
  }

  async close(): Promise<void> {
    this.closeInput();
    await this.exitCode(DEFAULT_TIMEOUT_MS);
  }
}

// ---------------------------------------------------------------------------------------------
// Over HTTP

/**
 * The events of a background subscription (a subscribe step with background), read as they arrive
 * until a collect step takes them.
 */
class Collector {
  readonly subscription: Subscription;
  readonly durable: Json[] = [];
  readonly ephemeral: Json[] = [];
  ended = false;
  error: unknown;
  done = false;
  private readonly stop = new AbortController();
  private waiters: (() => void)[] = [];
  private readonly reading: Promise<void>;

  constructor(subscription: Subscription) {
    this.subscription = subscription;
    this.reading = this.read();
  }

  private wake(): void {
    for (const wake of this.waiters.splice(0)) wake();
  }

  private async read(): Promise<void> {
    try {
      for (;;) {
        const event = await this.subscription.next({ signal: this.stop.signal });
        if (event === undefined) {
          this.ended = this.subscription.ended;
          if (!this.ended) this.error = this.subscription.error;
          return;
        }
        (event.ephemeral === true ? this.ephemeral : this.durable).push(wire(event));
        this.wake();
      }
    } catch (error) {
      this.error = error;
    } finally {
      this.done = true;
      this.wake();
    }
  }

  /** Resolves when an event arrives or the subscription ends, or after ms. */
  changed(ms: number): Promise<void> {
    return new Promise((resolve) => {
      const timer = setTimeout(resolve, Math.max(0, ms));
      this.waiters.push(() => {
        clearTimeout(timer);
        resolve();
      });
    });
  }

  async close(): Promise<void> {
    this.stop.abort();
    await before(this.subscription.close().catch(() => undefined), 5000);
    await before(this.reading, 5000);
  }
}

/**
 * A remote worker process of a scenario: it gets the endpoint in REINS_URL, a file with the token of
 * the principal conformance-workers in REINS_TOKEN_FILE and its name in REINS_WORKER, and prints
 * "ready" once announced.
 */
class RemoteWorker {
  readonly name: string;
  stderr = "";
  private readonly child: ChildProcess;
  private readonly exited: Promise<void>;

  private constructor(name: string, child: ChildProcess) {
    this.name = name;
    this.child = child;
    this.exited = new Promise((resolve) => child.once("exit", () => resolve()));
    child.stderr!.on("data", (chunk: Buffer) => {
      this.stderr = (this.stderr + chunk.toString("utf8")).slice(-8192);
    });
  }

  static async start(name: string, spec: JsonMap, server: HttpRuntime): Promise<RemoteWorker> {
    const tokenFile = join(server.options.dir, `worker-${name}.token`);
    writeFileSync(tokenFile, `${server.tokens.get("conformance-workers")!}\n`, { mode: 0o600 });
    const env: Record<string, string> = {};
    for (const [key, value] of Object.entries(process.env)) if (value !== undefined) env[key] = value;
    Object.assign(env, { REINS_URL: server.endpoint, REINS_TOKEN_FILE: tokenFile, REINS_WORKER: name });
    for (const [key, value] of Object.entries(isObject(spec["env"]) ? spec["env"] : {})) env[key] = String(value);
    const command = ((spec["command"] as Json[]) ?? []).map(String);
    const child = spawn(command[0]!, command.slice(1), { env, stdio: ["ignore", "pipe", "pipe"] });
    child.on("error", () => undefined);
    const worker = new RemoteWorker(name, child);
    const lines = new Lines(child.stdout!);
    const deadline = Date.now() + 30_000;
    for (;;) {
      const line = await lines.next(Math.max(0, deadline - Date.now()));
      if (line === undefined) {
        await worker.stop();
        throw new Problem(`the remote worker ${name} did not print ready within 30 s: ${worker.stderr}`);
      }
      if (line === null) {
        await before(worker.exited, 1000);
        await worker.stop();
        throw new Problem(`the remote worker ${name} ended its output without printing ready: ${worker.stderr}`);
      }
      if (line.toString("utf8").trim() === "ready") break;
    }
    // What it writes after ready is read and dropped, so that it never blocks on a full pipe.
    child.stdout!.on("data", () => undefined);
    return worker;
  }

  /**
   * Kills the worker by its process ID; one that has already exited (as the Python worker does in a
   * call of text.crash) is only reaped.
   */
  async stop(): Promise<void> {
    if (this.child.exitCode === null && this.child.signalCode === null) this.child.kill("SIGKILL");
    await before(this.exited, 5000);
  }
}

// ---------------------------------------------------------------------------------------------
// The runner

interface Outcome {
  value?: Json;
  failure?: Json;
  none?: boolean;
}

/**
 * The protocol error object an operation failed with: a ReinsError, or the ReinsError that made
 * a connection fault (a ClosedError says why in its cause). Undefined for anything else.
 */
function protocolError(error: unknown): ReinsError | undefined {
  if (error instanceof ReinsError) return error;
  if (error instanceof ClosedError && error.cause instanceof ReinsError) return error.cause;
  return undefined;
}

/** Awaits a binding call: its wire result, or the protocol error it failed with. */
async function outcomeOf(call: Promise<unknown>): Promise<Outcome> {
  try {
    return { value: wire(await within(call, CALL_TIMEOUT_MS, "the call")) };
  } catch (error) {
    const failure = protocolError(error);
    if (failure !== undefined) return { failure: wire(failure) };
    throw error;
  }
}

/** The binding's Task for a task in wire form. */
function taskOf(value: Json | undefined): Task {
  if (!isObject(value)) throw new Problem(`the binding cannot express the task ${short(value)}`);
  const unknown = Object.keys(value).filter((key) => !["input", "workspace", "controller"].includes(key));
  if (unknown.length > 0) throw new Problem(`the binding cannot express the task members ${unknown.join(", ")}`);
  const task: Task = { input: value["input"] ?? null };
  if (value["workspace"] !== undefined) task.workspace = value["workspace"] as unknown as NonNullable<Task["workspace"]>;
  if (typeof value["controller"] === "string") task.controller = value["controller"];
  return task;
}

/** The binding's Response for a response in wire form. */
function responseOf(value: Json | undefined): Response {
  if (!isObject(value)) throw new Problem(`the binding cannot express the response ${short(value)}`);
  const identity = typeof value["identity"] === "string" ? { identity: value["identity"] } : {};
  const reason = typeof value["reason"] === "string" ? { reason: value["reason"] } : {};
  if (value["decision"] !== undefined) {
    if (value["decision"] === "allow") return allow({ ...reason, ...identity });
    if (value["decision"] === "deny") return deny({ ...reason, ...identity });
    throw new Problem(`the binding cannot express the decision ${short(value["decision"])}`);
  }
  if (Object.hasOwn(value, "value")) return inputValue(value["value"], identity);
  throw new Problem(`the binding cannot express the response ${short(value)}`);
}

class Runner {
  readonly saved = new Map<string, Json>();
  client: Client | undefined;
  raw: RawConnection | undefined;
  fake: FakeRuntime | undefined;
  private readonly runtime: string;
  private readonly tmp: string;
  private readonly args: string[];
  /** The setting http.lease_ms, over HTTP; the runtime's default when the scenario has none. */
  private readonly httpLeaseMs: number | undefined;
  readonly host: Host;
  // Over HTTP: the runtime serving the endpoint, the clients of the other principals, the
  // background subscriptions and the remote worker processes.
  private readonly http: boolean;
  private readonly remote: JsonMap;
  private server: HttpRuntime | undefined;
  private readonly principals = new Map<string, Client>();
  private readonly background = new Map<string, Collector>();
  private readonly workers: RemoteWorker[] = [];

  constructor(runtime: string, tmp: string, args: string[], host: Host, http = false, remote: JsonMap = {}, httpLeaseMs?: number) {
    this.runtime = runtime;
    this.tmp = tmp;
    this.args = args;
    this.httpLeaseMs = httpLeaseMs;
    this.host = host;
    this.http = http;
    this.remote = remote;
  }

  connect(): Promise<Client> {
    if (this.http) return this.connectHTTP();
    return within(
      Client.connect({ runtime: this.runtime, args: this.args, cwd: this.tmp, stderr: () => undefined, ...this.host.options() }),
      CALL_TIMEOUT_MS,
      "connecting",
    );
  }

  private async connectHTTP(): Promise<Client> {
    if (this.server === undefined) await this.startServer();
    const server = this.server!;
    const served = this.host.options();
    const options: HttpClientOptions = { worker: HOST_WORKER };
    if (served.capabilities !== undefined) options.capabilities = served.capabilities;
    if (served.controllers !== undefined) options.controllers = served.controllers;
    if (served.tools !== undefined) options.tools = served.tools;
    if (served.models !== undefined) options.models = served.models;
    // The remote worker serves the host's policies too: it announces them a second time once the
    // response lists the worker capability policies (protocol section 11.6, revision 1.4).
    if (served.policies !== undefined) options.policies = served.policies;
    if (served.contextBuilders !== undefined) options.contextBuilders = served.contextBuilders;
    if (served.observers !== undefined) options.observers = served.observers;
    if (served.deferred !== undefined) options.deferred = served.deferred;
    return within(Client.connectHTTP(server.endpoint, server.tokens.get("conformance-host")!, options), CALL_TIMEOUT_MS, "connecting");
  }

  /** Starts the runtime with the runner's principals, then the scenario's remote workers. */
  private async startServer(): Promise<void> {
    const remote = Object.keys(this.remote).sort();
    const principals: Principal[] = [
      { name: "conformance-host", host: true, workers: [HOST_WORKER], actForOthers: true, processWorkers: true },
      { name: "conformance-restricted", workers: ["conformance-nobody"] },
      { name: "conformance-limited", host: true },
      { name: "conformance-tenant", host: true, runs: "own" },
    ];
    if (remote.length > 0) principals.push({ name: "conformance-workers", workers: remote });
    const server = new HttpRuntime({
      runtime: this.runtime,
      dir: join(this.tmp, ".http"),
      principals,
      http: { heartbeat_ms: 1000, ...(this.httpLeaseMs === undefined ? {} : { lease_ms: this.httpLeaseMs }) },
      args: this.args,
      cwd: this.tmp,
    });
    this.server = server;
    try {
      await server.start();
    } catch (error) {
      throw new Problem(`starting the runtime: ${(error as Error).message}`);
    }
    for (const name of remote) this.workers.push(await RemoteWorker.start(name, this.remote[name] as JsonMap, server));
  }

  /** The client of another principal of the endpoint. */
  private async principalClient(principal: string): Promise<Client> {
    if (!this.http || this.server === undefined) throw new Problem(`the step names the principal ${JSON.stringify(principal)}, which exists only over HTTP`);
    const known = this.principals.get(principal);
    if (known !== undefined) return known;
    if (!Object.hasOwn(PRINCIPALS, principal)) throw new Problem(`unknown principal ${JSON.stringify(principal)}`);
    const name = PRINCIPALS[principal]!;
    const token = name !== "" ? this.server.tokens.get(name)! : newToken();
    const client = await Client.connectHTTP(this.server.endpoint, token);
    this.principals.set(principal, client);
    return client;
  }

  async startFake(transcript: JsonMap[]): Promise<Client> {
    this.fake = new FakeRuntime(transcript);
    return within(Client.attach(this.fake.toHost, this.fake.fromHost, { shutdownTimeoutMs: 2000, ...this.host.options() }), CALL_TIMEOUT_MS, "attaching");
  }

  async play(doc: JsonMap): Promise<void> {
    const transport = doc["transport"];
    const connect = doc["connect"];
    if (transport === "raw") {
      this.raw = RawConnection.start(this.runtime, this.args, this.tmp);
    } else {
      let connectError: unknown;
      try {
        this.client = transport === "fake" ? await this.startFake((doc["fake"] as JsonMap[]) ?? []) : await this.connect();
      } catch (error) {
        connectError = error;
      }
      if (connectError === undefined && isObject(connect)) throw new Problem("connecting succeeded, but the scenario expects it to fail");
      if (connectError !== undefined && isObject(connect)) {
        if (!(connectError instanceof ReinsError)) throw new Problem(`connecting failed without a protocol error: ${String(connectError)}`);
        const problem = check(connect["error"]!, wire(connectError));
        if (problem !== undefined) throw new Problem(`connecting failed differently: ${problem}`);
      } else if (connectError !== undefined) {
        throw new Problem(`connecting failed: ${String(connectError)}`);
      }
    }
    const steps = (doc["steps"] as JsonMap[]) ?? [];
    for (let index = 0; index < steps.length; index++) {
      const step = steps[index]!;
      const op = String(step["op"]);
      try {
        await this.step(step, op, transport === "raw");
      } catch (error) {
        let text = `step ${index} (${op}): ${(error as Error).message}`;
        const failure = op !== "transcript" ? this.fake?.failure() : undefined;
        if (failure !== undefined) text += `; ${failure}`;
        throw new Problem(text);
      }
      const problem = this.host.firstProblem();
      if (problem !== undefined) throw new Problem(`after step ${index} (${op}): ${problem}`);
    }
  }

  private async step(rawStep: JsonMap, op: string, raw: boolean): Promise<void> {
    const step = expand(rawStep, this.saved) as JsonMap;
    const result = raw ? await this.rawStep(op, step) : await this.bindingStep(op, step);
    if (result.none) return;
    if (step["error"] !== undefined) {
      if (result.failure === undefined) throw new Problem(`expected an error like ${short(step["error"])}, but the step succeeded: ${short(result.value)}`);
      const problem = check(step["error"], result.failure);
      if (problem !== undefined) throw new Problem(`the error does not match: ${problem}; it was ${short(result.failure)}`);
      return;
    }
    if (result.failure !== undefined) throw new Problem(`failed: ${short(result.failure)}`);
    if (step["expect"] !== undefined) {
      const problem = check(step["expect"], result.value);
      if (problem !== undefined) throw new Problem(`${problem}; the outcome was ${short(result.value)}`);
    }
    if (step["types"] !== undefined) {
      const events = isObject(result.value) && Array.isArray(result.value["events"]) ? (result.value["events"] as JsonMap[]) : [];
      const actual = events.filter((event) => event["ephemeral"] !== true).map((event) => event["type"]!);
      if (!equal(step["types"], actual)) throw new Problem(`the event types are ${short(actual)}, expected ${short(step["types"])}`);
    }
    if (isObject(step["save"])) {
      for (const [name, path] of Object.entries(step["save"])) {
        const [found, value] = pointer(result.value ?? null, String(path));
        if (!found) throw new Problem(`save ${name}: the outcome has nothing at ${JSON.stringify(path)}`);
        this.saved.set(name, value);
      }
    }
  }

  private needClient(): Client {
    if (this.client === undefined) throw new Problem("there is no connection");
    return this.client;
  }

  private async bindingStep(op: string, step: JsonMap): Promise<Outcome> {
    const run = typeof step["run"] === "string" ? step["run"] : "";
    switch (op) {
      case "calls":
        return { value: await this.host.wait(String(step["kind"]), String(step["name"]), step["expect"] ?? {}, timeoutOf(step)) };
      case "restart":
        await this.restart(String(step["mode"] ?? "close"));
        return { none: true };
      case "files": {
        const files: JsonMap = {};
        for (const path of Object.keys(isObject(step["expect"]) ? step["expect"] : {})) {
          const target = join(this.tmp, ...path.split("/"));
          files[path] = existsSync(target) ? readFileSync(target, "utf8") : null;
        }
        return { value: files };
      }
      case "transcript":
        if (this.fake === undefined) throw new Problem("there is no fake runtime");
        await this.fake.wait(timeoutOf(step));
        return { none: true };
      case "collect":
        return this.collect(step);
      case "release":
        if (typeof step["hold"] !== "string") throw new Problem("a release step names its hold");
        this.host.release(step["hold"]);
        return { none: true };
    }
    let client = this.needClient();
    if (step["principal"] !== undefined) client = await this.principalClient(String(step["principal"]));
    switch (op) {
      case "hello": {
        const hello = wire(client.hello) as JsonMap;
        hello["negotiated"] = [...client.capabilities];
        return { value: hello };
      }
      case "start":
        return outcomeOf(client.start({ task: taskOf(step["task"]), config: step["config"] as unknown as RunConfig, ...(run === "" ? {} : { run }) }));
      case "events":
        return outcomeOf(
          client.events(run, asInt(step["after"] ?? 0, "after"), {
            ...(step["limit"] !== undefined ? { limit: asInt(step["limit"], "limit") } : {}),
            ...(step["wait_ms"] !== undefined ? { waitMs: asInt(step["wait_ms"], "wait_ms") } : {}),
          }),
        );
      case "subscribe":
        if (step["background"] !== undefined) return this.subscribeBackground(client, run, String(step["background"]), step);
        return this.subscribe(client, run, step);
      case "signal":
        return outcomeOf(client.signal(run, step["input"] ?? null));
      case "resolve":
        return outcomeOf(client.resolve(run, String(step["request"]), responseOf(step["response"])));
      case "cancel":
        return outcomeOf(client.cancel(run, typeof step["reason"] === "string" ? { reason: step["reason"] } : {}));
      case "resume":
        return this.resume(client, run, step);
      case "result":
        return outcomeOf(client.result(run, step["wait_ms"] !== undefined ? { waitMs: asInt(step["wait_ms"], "wait_ms") } : {}));
      case "artifact":
        return outcomeOf(
          client.artifact(run, String(step["ref"]), {
            ...(step["offset"] !== undefined ? { offset: asInt(step["offset"], "offset") } : {}),
            ...(step["limit"] !== undefined ? { limit: asInt(step["limit"], "limit") } : {}),
          }),
        );
      case "read_artifact": {
        let read: { content: Uint8Array; artifact: unknown };
        try {
          read = await within(client.readArtifact(run, String(step["ref"])), CALL_TIMEOUT_MS, "read_artifact");
        } catch (error) {
          const failure = protocolError(error);
          if (failure !== undefined) return { failure: wire(failure) };
          throw error;
        }
        const members: JsonMap = { artifact: wire(read.artifact), size: read.content.length, text: null };
        let text: string | undefined;
        try {
          text = new TextDecoder("utf-8", { fatal: true }).decode(read.content);
        } catch {
          text = undefined;
        }
        if (text !== undefined) {
          members["text"] = text;
          try {
            members["json"] = JSON.parse(text) as Json;
          } catch {
            // not JSON
          }
        }
        return { value: members };
      }
      case "await":
        return this.await(client, run, step);
      case "provide":
        return this.provide(client, step);
    }
    throw new Problem(`unknown step ${JSON.stringify(op)}`);
  }

  /**
   * The step provide (revision 1.4): the named items of the host as hello and the provide that
   * follows it would send them, and the names to withdraw, through the binding's provide (over
   * HTTP the remote worker announces again).
   */
  private async provide(client: Client, step: JsonMap): Promise<Outcome> {
    let provision: Provision | undefined;
    try {
      if (isObject(step["provides"])) provision = client.provisionFor(step["provides"] as Record<string, string[]>);
    } catch (error) {
      if (error instanceof ReinsError) return { failure: wire(error) };
      throw new Problem(`the binding cannot express the provide: ${(error as Error).message}`);
    }
    const withdrawal = isObject(step["withdraw"]) ? (step["withdraw"] as unknown as Withdrawal) : undefined;
    const outcome = await outcomeOf(client.provide(provision, withdrawal));
    if (outcome.failure === undefined) outcome.value = { provides: outcome.value ?? null };
    return outcome;
  }

  private async subscribe(client: Client, run: string, step: JsonMap): Promise<Outcome> {
    const count = step["count"] !== undefined ? asInt(step["count"], "count") : -1;
    const timeout = timeoutOf(step);
    let subscription;
    try {
      subscription = await within(client.subscribe(run, asInt(step["after"] ?? 0, "after")), CALL_TIMEOUT_MS, "subscribe");
    } catch (error) {
      const failure = protocolError(error);
      if (failure !== undefined) return { failure: wire(failure) };
      throw error;
    }
    const durable: Json[] = [];
    const ephemeral: Json[] = [];
    let ended = false;
    const deadline = AbortSignal.timeout(timeout);
    while (count < 0 || durable.length < count) {
      let event;
      try {
        event = await subscription.next({ signal: deadline });
      } catch (error) {
        if (deadline.aborted) {
          await subscription.close().catch(() => undefined);
          throw new Problem(`the subscription delivered ${durable.length} durable events and no end within ${timeout} ms`);
        }
        // Ended by the binding with an error (an invalid notification, a fault of the
        // connection): the step's outcome is that error.
        const failure = protocolError(error);
        if (failure !== undefined) return { failure: wire(failure) };
        throw new Problem(`the subscription failed: ${(error as Error).message}`);
      }
      if (event === undefined) {
        if (!subscription.ended) throw new Problem(`the subscription closed without an end: ${String(subscription.error)}`);
        ended = true;
        break;
      }
      (event.ephemeral === true ? ephemeral : durable).push(wire(event));
    }
    if (!ended) {
      try {
        await subscription.close();
      } catch (error) {
        const failure = protocolError(error);
        if (failure !== undefined) return { failure: wire(failure) };
        throw error;
      }
    }
    return { value: { events: durable, ephemeral, ended } };
  }

  private async subscribeBackground(client: Client, run: string, name: string, step: JsonMap): Promise<Outcome> {
    if (this.background.has(name)) throw new Problem(`a background subscription ${JSON.stringify(name)} is open already`);
    let subscription: Subscription;
    try {
      subscription = await within(client.subscribe(run, asInt(step["after"] ?? 0, "after")), CALL_TIMEOUT_MS, "subscribe");
    } catch (error) {
      const failure = protocolError(error);
      if (failure !== undefined) return { failure: wire(failure) };
      throw error;
    }
    this.background.set(name, new Collector(subscription));
    return { value: {} };
  }

  /** The events a background subscription delivered: until count durable events, its end or its failure. */
  private async collect(step: JsonMap): Promise<Outcome> {
    const name = String(step["subscription"]);
    const collector = this.background.get(name);
    if (collector === undefined) throw new Problem(`no background subscription ${JSON.stringify(name)}`);
    const count = step["count"] !== undefined ? asInt(step["count"], "count") : -1;
    const timeout = timeoutOf(step);
    const deadline = Date.now() + timeout;
    while (!collector.done && (count < 0 || collector.durable.length < count)) {
      const left = deadline - Date.now();
      if (left <= 0) throw new Problem(`the subscription ${name} delivered ${collector.durable.length} durable events and no end within ${timeout} ms`);
      await collector.changed(left);
    }
    this.background.delete(name);
    let ended = false;
    if (collector.done) {
      ended = collector.ended;
      const failure = protocolError(collector.error);
      if (!ended && failure !== undefined) return { failure: wire(failure) };
    } else {
      await collector.close();
    }
    return { value: { events: [...collector.durable], ephemeral: [...collector.ephemeral], ended } };
  }

  private async resume(client: Client, run: string, step: JsonMap): Promise<Outcome> {
    const retry = step["retry_ms"] !== undefined ? asInt(step["retry_ms"], "retry_ms") : 0;
    const deadline = Date.now() + retry;
    for (;;) {
      const outcome = await outcomeOf(client.resume(run));
      const failure = outcome.failure;
      const owned = isObject(failure) && failure["code"] === "conflict" && isObject(failure["data"]) && failure["data"]["reason"] === "run_owned";
      if (!owned || Date.now() >= deadline) return outcome;
      await sleep(50);
    }
  }

  private async await(client: Client, run: string, step: JsonMap): Promise<Outcome> {
    const timeout = timeoutOf(step);
    const deadline = Date.now() + timeout;
    if (typeof step["status"] === "string") {
      const status = step["status"];
      for (;;) {
        const waitMs = Math.min(1000, deadline - Date.now());
        let current;
        try {
          current = await within(client.result(run, waitMs > 0 ? { waitMs } : {}), CALL_TIMEOUT_MS, "result");
        } catch (error) {
          throw new Problem(`result failed: ${(error as Error).message}`);
        }
        if (current.status === status) return { value: wire(current) };
        if (FINAL.has(current.status) || Date.now() >= deadline) {
          throw new Problem(`the run did not become ${status} (it is ${current.status}): ${short(wire(current))}`);
        }
        if (current.status !== "running") await sleep(20);
      }
    }
    const wanted = step["event"] ?? {};
    let after = 0;
    const seen: string[] = [];
    for (;;) {
      const waitMs = Math.min(1000, deadline - Date.now());
      let page;
      try {
        page = await within(client.events(run, after, { limit: 1000, ...(waitMs > 0 ? { waitMs } : {}) }), CALL_TIMEOUT_MS, "events");
      } catch (error) {
        throw new Problem(`events failed: ${(error as Error).message}`);
      }
      for (const event of page.events) {
        const tree = wire(event);
        if (check(wanted, tree) === undefined) return { value: tree };
        seen.push(String(event.type));
      }
      after = page.next;
      if (page.done || Date.now() >= deadline) throw new Problem(`no event matches ${short(wanted)}; the run has ${short(seen)}`);
    }
  }

  private async restart(mode: string): Promise<void> {
    if (this.raw !== undefined) {
      await this.raw.close();
      this.raw = RawConnection.start(this.runtime, this.args, this.tmp);
      return;
    }
    if (this.http) {
      await this.restartHTTP(mode);
      return;
    }
    if (this.client === undefined) throw new Problem("there is no runtime to restart");
    const client = this.client;
    this.client = undefined;
    try {
      await (mode === "kill" ? client.kill() : client.close());
    } catch (error) {
      throw new Problem(`stopping the runtime: ${(error as Error).message}`);
    }
    try {
      this.client = await this.connect();
    } catch (error) {
      throw new Problem(`the new runtime: ${(error as Error).message}`);
    }
  }

  /**
   * Stops the runtime (kill: SIGKILL; close: SIGTERM, which must end it with status 0) and starts it
   * again on the same address, store and arguments. The clients stay: they reconnect, and the
   * host's remote worker announces itself again.
   */
  private async restartHTTP(mode: string): Promise<void> {
    const server = this.server;
    if (server === undefined) throw new Problem("there is no runtime to restart");
    if (mode === "kill") {
      await server.kill();
    } else {
      let code: number | null;
      try {
        code = await server.stop();
      } catch (error) {
        throw new Problem(`stopping the runtime: ${(error as Error).message}`);
      }
      if (code !== 0) throw new Problem(`stopping the runtime: it exited with ${String(code)}: ${server.stderr().slice(-2000)}`);
    }
    try {
      await server.restart();
    } catch (error) {
      throw new Problem(`the new runtime: ${(error as Error).message}`);
    }
  }

  private async rawStep(op: string, step: JsonMap): Promise<Outcome> {
    if (op === "restart") {
      await this.restart("close");
      return { none: true };
    }
    const raw = this.raw!;
    switch (op) {
      case "send": {
        let data: Buffer;
        if (typeof step["line"] === "string") data = Buffer.from(step["line"], "utf8");
        else if (step["message"] !== undefined) data = Buffer.from(JSON.stringify(step["message"]), "utf8");
        else data = Buffer.from(String(step["base64"] ?? ""), "base64");
        if (step["newline"] !== false) data = Buffer.concat([data, Buffer.from("\n")]);
        await raw.write(data);
        return { none: true };
      }
      case "close_input":
        raw.closeInput();
        return { none: true };
      case "receive":
        return { value: await raw.receive(step["match"] ?? {}, timeoutOf(step)) };
      case "closed": {
        const code = await raw.closed(timeoutOf(step));
        if (step["exit_code"] !== undefined && code !== asInt(step["exit_code"], "exit_code")) {
          throw new Problem(`the runtime exited with ${code}, expected ${String(step["exit_code"])}: ${raw.stderr}`);
        }
        if (raw.buffer.length > 0) throw new Problem(`messages no step received: ${short(raw.buffer)}`);
        return { none: true };
      }
    }
    throw new Problem(`unknown raw step ${JSON.stringify(op)}`);
  }

  private async finishHTTP(): Promise<string | undefined> {
    let first: string | undefined;
    for (const collector of this.background.values()) await collector.close();
    this.background.clear();
    for (const client of this.principals.values()) await client.close().catch(() => undefined);
    this.principals.clear();
    for (const worker of this.workers.splice(0)) await worker.stop();
    if (this.client !== undefined) {
      const client = this.client;
      this.client = undefined;
      try {
        await client.close();
      } catch (error) {
        first = `closing the client: ${(error as Error).message}`;
      }
    }
    if (this.server !== undefined) {
      const server = this.server;
      this.server = undefined;
      try {
        const code = await server.stop();
        if (code !== 0) first ??= `stopping the runtime: it exited with ${String(code)}: ${server.stderr().slice(-2000)}`;
      } catch (error) {
        first ??= `stopping the runtime: ${(error as Error).message}`;
      }
    }
    return first;
  }

  /** Stops what the scenario started; the first problem in doing so. */
  async finish(): Promise<string | undefined> {
    if (this.http) return this.finishHTTP();
    let first: string | undefined;
    this.fake?.closeOutput();
    if (this.client !== undefined) {
      const client = this.client;
      this.client = undefined;
      try {
        await client.close();
      } catch (error) {
        if (this.fake === undefined) first = `closing the runtime: ${(error as Error).message}`;
      }
    }
    if (this.fake !== undefined) await this.fake.join();
    if (this.raw !== undefined) {
      const raw = this.raw;
      this.raw = undefined;
      try {
        await raw.close();
      } catch (error) {
        first ??= (error as Error).message;
      }
    }
    return first;
  }
}

/** Plays one scenario, over HTTP when http: undefined when it passed, otherwise why it failed. */
export async function runScenario(source: JsonMap, runtime: string, http = false): Promise<string | undefined> {
  const tmp = realpathSync(mkdtempSync(join(tmpdir(), "reins-conformance-")));
  try {
    let values: [string, string][];
    try {
      values = await placeholders(source, tmp);
    } catch (error) {
      return (error as Error).message;
    }
    const doc = substitute(source, values) as JsonMap;
    const missing = missingPrograms(doc, values);
    if (missing.length > 0) return `the scenario's worker programs are missing: ${missing.join(", ")}`;
    for (const [path, content] of Object.entries(isObject(doc["files"]) ? doc["files"] : {})) {
      const target = join(tmp, ...path.split("/"));
      mkdirSync(dirname(target), { recursive: true });
      writeFileSync(target, String(content), "utf8");
    }
    const runtimeSpec = isObject(doc["runtime"]) ? doc["runtime"] : {};
    const args = Array.isArray(runtimeSpec["args"]) ? (runtimeSpec["args"] as string[]) : [];
    const host = new Host(doc["host"]);
    const leaseMs = typeof runtimeSpec["http_lease_ms"] === "number" ? runtimeSpec["http_lease_ms"] : undefined;
    const runner = new Runner(runtime, tmp, args, host, http, isObject(doc["remote_workers"]) ? doc["remote_workers"] : {}, leaseMs);
    let failure: string | undefined;
    try {
      await runner.play(doc);
    } catch (error) {
      failure = error instanceof Problem || error instanceof ScenarioError ? error.message : `the runner failed: ${String((error as Error)?.stack ?? error)}`;
    }
    const closing = await runner.finish();
    return failure ?? closing ?? host.firstProblem();
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}
