// The TypeScript runner of the compatibility suite (conformance/README.md). It plays each scenario
// of conformance/scenarios through the public API of this package: Client.connect for transport
// "runtime", Client.attach over in-process streams for transport "fake" (the other end plays the
// scenario's transcript), and a plain child process for transport "raw". What the scenario's host
// serves is served with the binding's own handler types, and every handler records what it saw.

import { type ChildProcess, spawn } from "node:child_process";
import { accessSync, constants, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";
import { PassThrough } from "node:stream";

import {
  ALL_CAPABILITIES,
  type Action,
  Client,
  type ClientOptions,
  type Controller,
  type DecideCall,
  type Decision,
  type EmitItem,
  type ModelCall,
  type PolicyDecision,
  type PolicyQuery,
  ClosedError,
  ReinsError,
  type Response,
  type RunConfig,
  type Task,
  type Tool,
  type ToolCall,
  type ToolSpec,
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
import { repoRoot } from "./paths.ts";

const DEFAULT_TIMEOUT_MS = 10_000;
/** Bounds every host operation. */
const CALL_TIMEOUT_MS = 30_000;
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

/** The first executable file called `program` in a directory of PATH. */
function onPath(program: string): string | undefined {
  for (const dir of (process.env["PATH"] ?? "").split(delimiter)) {
    if (dir === "") continue;
    const candidate = resolve(dir, program);
    try {
      accessSync(candidate, constants.X_OK);
      if (statSync(candidate).isFile()) return candidate;
    } catch {
      // not here
    }
  }
  return undefined;
}

/**
 * The values of the placeholders a scenario uses: {tmp} (the scenario directory), {repo} (the
 * repository's root) and the interpreters {node} (the one running this runner) and {python} (python3
 * on PATH, looked up only when the scenario names it).
 */
function placeholders(doc: JsonMap, tmp: string): [string, string][] {
  const values: [string, string][] = [
    ["{tmp}", tmp],
    ["{repo}", REPO],
    ["{node}", process.execPath],
  ];
  if (JSON.stringify(doc).includes("{python}")) {
    const python = onPath("python3");
    if (python === undefined) throw new Problem("the scenario needs a Python 3.10 or later for {python}, and there is no python3 on PATH");
    values.push(["{python}", python]);
  }
  return values;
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

  view(kind: string, name: string): Json {
    const record = this.record(kind, name);
    return { invoked: record.invoked, cancelled: record.cancelled, requests: [...record.requests] };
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

  /** The options of Client.connect and Client.attach that serve the host. */
  options(): ClientOptions {
    const options: ClientOptions = {};
    const capabilities = this.spec["capabilities"];
    options.capabilities = Array.isArray(capabilities) ? (capabilities as string[]) : [...ALL_CAPABILITIES];
    const controllers = this.section("controllers");
    if (Object.keys(controllers).length > 0) {
      const served: Record<string, Controller> = {};
      for (const name of Object.keys(controllers).sort()) served[name] = this.controller(name, controllers[name] as JsonMap);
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
      const served: Record<string, { call: (call: ModelCall, delta: (item: unknown) => void) => Promise<Json> }> = {};
      for (const name of Object.keys(models).sort()) {
        const spec = models[name] as JsonMap;
        served[name] = { call: (call: ModelCall, delta: (item: unknown) => void) => this.model(name, spec, call, delta) };
      }
      options.models = served;
    }
    const policies = this.section("policies");
    if (Object.keys(policies).length > 0) {
      const served: Record<string, { decide: (query: PolicyQuery) => PolicyDecision }> = {};
      for (const name of Object.keys(policies).sort()) {
        const spec = policies[name] as JsonMap;
        served[name] = { decide: (query: PolicyQuery) => this.policy(name, spec, query) };
      }
      options.policies = served;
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
  ): Promise<{ value: Json; evidence: JsonMap[] }> {
    for (const delta of (reply["progress"] as Json[]) ?? []) {
      try {
        progress(expand(delta, new Map(), request));
      } catch (error) {
        this.problem(`${kind} ${name}: ${(error as Error).message}`);
      }
    }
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
    const index = this.invoked("tool", name, request);
    const { value, evidence } = await this.answer("tool", name, this.reply(spec, index), request, call, progress);
    return { value, evidence: evidence as never };
  }

  private async model(name: string, spec: JsonMap, call: ModelCall, delta: (item: unknown) => void): Promise<Json> {
    const request: JsonMap = { args: wire(call.args) };
    const index = this.invoked("model", name, request);
    const { value } = await this.answer("model", name, this.reply(spec, index), request, call, delta);
    return value;
  }

  private policy(name: string, spec: JsonMap, query: PolicyQuery): PolicyDecision {
    const request: JsonMap = { effect: query.effect, tool: query.tool, args: wire(query.args), args_hash: query.args_hash, effects: wire(query.effects) };
    for (const member of ["workspace", "workspace_revision", "paths", "patch_ref"] as const) {
      if (query[member] !== undefined) request[member] = wire(query[member]);
    }
    this.invoked("policy", name, request);
    for (const rule of (spec["rules"] as JsonMap[]) ?? []) {
      if (rule["when"] !== undefined && check(rule["when"], request) !== undefined) continue;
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
class RawConnection {
  readonly buffer: Json[] = [];
  eof = false;
  stderr = "";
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
    await new Promise<void>((resolve, reject) => {
      stdin.write(data, (error) => (error ? reject(new Problem(`writing to the runtime: ${error.message}`)) : resolve()));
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
  readonly host: Host;

  constructor(runtime: string, tmp: string, args: string[], host: Host) {
    this.runtime = runtime;
    this.tmp = tmp;
    this.args = args;
    this.host = host;
  }

  connect(): Promise<Client> {
    return within(
      Client.connect({ runtime: this.runtime, args: this.args, cwd: this.tmp, stderr: () => undefined, ...this.host.options() }),
      CALL_TIMEOUT_MS,
      "connecting",
    );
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
    }
    const client = this.needClient();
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
    }
    throw new Problem(`unknown step ${JSON.stringify(op)}`);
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

  /** Stops what the scenario started; the first problem in doing so. */
  async finish(): Promise<string | undefined> {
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

/** Plays one scenario: undefined when it passed, otherwise why it failed. */
export async function runScenario(source: JsonMap, runtime: string): Promise<string | undefined> {
  const tmp = realpathSync(mkdtempSync(join(tmpdir(), "reins-conformance-")));
  try {
    let values: [string, string][];
    try {
      values = placeholders(source, tmp);
    } catch (error) {
      return (error as Error).message;
    }
    const doc = substitute(source, values) as JsonMap;
    for (const [path, content] of Object.entries(isObject(doc["files"]) ? doc["files"] : {})) {
      const target = join(tmp, ...path.split("/"));
      mkdirSync(dirname(target), { recursive: true });
      writeFileSync(target, String(content), "utf8");
    }
    const runtimeSpec = isObject(doc["runtime"]) ? doc["runtime"] : {};
    const args = Array.isArray(runtimeSpec["args"]) ? (runtimeSpec["args"] as string[]) : [];
    const host = new Host(doc["host"]);
    const runner = new Runner(runtime, tmp, args, host);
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
