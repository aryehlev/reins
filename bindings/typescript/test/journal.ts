// Support of the cross-language script journal tests.
//
// * The TypeScript scripts repair, probe, echo and unstable, line for line the scripts of the Rust
//   helper bindings/go/testdata/scriptjournal/src/main.rs and of the Go tests
//   (bindings/go/script_journal_test.go, bindings/go/script_edge_test.go).
// * The Rust helper, built from that source in target/reins-ts-journal-check with a generated
//   manifest (cargo build --offline), and the Go helper test/gojournal (the Go binding's scripts),
//   built in target/reins-ts-journal-go. Both read {"script", "request"} lines and write
//   {"reply"} or {"error"} lines.
// * journalScenario: every language decides every request and all must agree exactly; the state
//   that the next request carries is taken from each language in turn, so each continues the
//   others' journals.

import assert from "node:assert/strict";
import { execFileSync, spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

import { ReinsError } from "../src/errors.ts";
import { JsonNumber, type JsonValue, type Tree, type TreeObject, isTreeObject, jsonEqual, parseTree, toTree, writeWire } from "../src/json.ts";
import { type Outcome, type ScriptContext, ScriptController, script } from "../src/script.ts";
import { decideCall, decisionReply } from "../src/served.ts";
import { packageDir, repoRoot } from "./paths.ts";
import { validateOutbound } from "./helpers.ts";

// --- the scripts ---------------------------------------------------------------------------------

/** serde_json's value[key]: null unless value is an object with that member. */
export function field(value: unknown, key: string): any {
  if (typeof value !== "object" || value === null || Array.isArray(value) || value instanceof JsonNumber) return null;
  return Object.hasOwn(value, key) ? (value as Record<string, unknown>)[key] : null;
}

const I64_MIN = -(2n ** 63n);
const I64_MAX = 2n ** 63n - 1n;

/** serde_json's as_i64, of a lossless tree: an integer literal that fits an i64. */
export function asI64(value: unknown): bigint | undefined {
  if (!(value instanceof JsonNumber) || !value.integerLiteral) return undefined;
  const n = BigInt(value.text);
  return n >= I64_MIN && n <= I64_MAX ? n : undefined;
}

/** serde_json's as_str().unwrap_or(""). */
function text(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function rethrowUnless(error: unknown): ReinsError {
  if (error instanceof ReinsError) return error;
  throw error;
}

/** core/tests/script.rs's repair_script. */
async function repair(ctx: ScriptContext): Promise<Outcome> {
  const task = field(ctx.rawTask, "task");
  const maxAttempts = asI64(field(ctx.rawTask, "max_attempts")) ?? 1n;
  let args: Record<string, unknown> = { task };
  let attempt = 1n;
  for (;;) {
    let proposal: JsonValue;
    try {
      proposal = await ctx.model("coder", args);
    } catch (error) {
      return ctx.blocked("model action failed", { cause: rethrowUnless(error) });
    }
    const patch = field(proposal, "patch");
    let report;
    try {
      report = await ctx.tool("check_patch", { patch });
    } catch (error) {
      return ctx.blocked("tool action failed", { cause: rethrowUnless(error) });
    }
    if (field(report.value, "passed") === true) {
      return ctx.success({ patch, attempts: attempt });
    }
    const failure = field(report.value, "failure");
    if (attempt < maxAttempts) {
      attempt++;
      args = { task, feedback: failure };
      continue;
    }
    return ctx.blocked(`check_patch still fails after ${attempt} attempts`, { failure });
  }
}

/**
 * Every feature of the script context: emits before, between and after actions, null arguments,
 * a tool on a named workspace, checkpoints with and without a label, input, the three ways to end
 * and an error passed up.
 */
async function probe(ctx: ScriptContext): Promise<Outcome> {
  const n = asI64(field(ctx.rawTask, "n")) ?? 1n;
  ctx.emit("x_begin", { n });
  const notes: unknown[] = [];
  for (let i = 0n; i < n; i++) {
    ctx.emit("x_step", i);
    const out = await ctx.model("coder", { i, ratio: 0.5, text: "é <&>\u{1F600}" });
    notes.push(field(out, "note"));
  }
  ctx.emit("x_models_done");
  const read = await ctx.tool("workspace.read", null);
  let other: unknown;
  try {
    other = (await ctx.toolIn("ws_2", "workspace.read", { path: "a.txt" })).raw;
  } catch (error) {
    other = { code: rethrowUnless(error).code };
  }
  await ctx.checkpoint("half");
  await ctx.checkpoint();
  const answer = await ctx.input("which ending?");
  if (answer === "blocked") {
    return ctx.blocked("asked to stop", "a detail that is not an object");
  }
  if (answer === "workspace") {
    return ctx.successIn("ws_2", { notes });
  }
  if (answer === "fail") {
    return ctx.fail({ code: "x_probe", message: "asked to fail", retryable: false, data: {} });
  }
  if (answer === "tool error") {
    await ctx.tool("missing", {});
  }
  return ctx.success({ notes, read: read.raw, evidence: read.evidence, other, answer });
}

/** Performs the calls its input lists, in order, and returns what each gave. */
async function echo(ctx: ScriptContext): Promise<Outcome> {
  const calls = field(ctx.rawTask, "calls");
  const results: unknown[] = [];
  for (const call of Array.isArray(calls) ? calls : []) {
    const kind = text(field(call, "kind"));
    const name = text(field(call, "name"));
    const args = field(call, "args");
    let value: unknown;
    try {
      switch (kind) {
        case "model":
          value = await ctx.model(name, args);
          break;
        case "tool": {
          const output = await ctx.tool(name, args);
          value = { value: output.raw, evidence: output.evidence };
          break;
        }
        case "tool_in": {
          const output = await ctx.toolIn(text(field(call, "workspace")), name, args);
          value = { value: output.raw, evidence: output.evidence };
          break;
        }
        case "input":
          value = await ctx.input(text(field(call, "prompt")));
          break;
        case "checkpoint": {
          const label = field(call, "label");
          await ctx.checkpoint(typeof label === "string" ? label : null);
          value = null;
          break;
        }
        case "emit":
          if (isTreeObject(call) && Object.hasOwn(call, "data")) ctx.emit(name, call["data"]);
          else ctx.emit(name);
          value = null;
          break;
        default:
          return ctx.blocked(`unknown kind ${kind}`, null);
      }
      results.push({ ok: value });
    } catch (error) {
      results.push({ error: rethrowUnless(error) });
    }
  }
  return ctx.success({ results });
}

/** How many times the unstable script ran in this process. */
let unstableRuns = 0;

export function resetUnstable(): void {
  unstableRuns = 0;
}

/** A script that breaks the determinism rule on every other run, in the way its input's mode names. */
async function unstable(ctx: ScriptContext): Promise<Outcome> {
  const odd = unstableRuns++ % 2 === 1;
  const mode = text(field(ctx.rawTask, "mode"));
  if (mode === "order" && odd) {
    await ctx.tool("b", { n: 2 });
    await ctx.tool("a", { n: 1 });
  } else if (mode === "args" && odd) {
    await ctx.tool("a", { n: 1, at: "second run" });
    await ctx.tool("b", { n: 2 });
  } else if (mode === "fewer" && odd) {
    // Nothing.
  } else if (mode === "extra" && odd) {
    await ctx.checkpoint("extra");
    await ctx.tool("a", { n: 1 });
    await ctx.tool("b", { n: 2 });
  } else {
    await ctx.tool("a", { n: 1 });
    await ctx.tool("b", { n: 2 });
  }
  return ctx.success(null);
}

export const SCRIPTS: Record<string, () => ScriptController> = {
  repair: () => script(repair),
  probe: () => script(probe),
  echo: () => script(echo),
  unstable: () => script(unstable),
};

// --- decisions -----------------------------------------------------------------------------------

/** A decision or an error, in wire form, from any language: {"reply": ...} or {"error": ...}. */
export type Decided = TreeObject;

/** A decide request line, with input, state and event as JSON texts kept verbatim. */
export function requestText(id: string, input: string, state: string, event: string): string {
  return `{"v":1,"op":"decide","id":${JSON.stringify(id)},"run":"run","input":${input},"state":${state},"event":${event}}`;
}

/** The TypeScript script's decision on a request, in the helpers' form. */
export async function tsDecide(name: string, request: string): Promise<Decided> {
  const call = decideCall(request);
  let reply: TreeObject;
  try {
    reply = decisionReply(call.id, await SCRIPTS[name]!().decide(call));
  } catch (error) {
    if (!(error instanceof ReinsError)) throw error;
    const out: TreeObject = Object.create(null);
    out["error"] = toTree(error.toJSON());
    return out;
  }
  const line = writeWire(reply);
  const problem = validateOutbound(line);
  assert.equal(problem, undefined, `the TypeScript decision does not validate: ${problem}\n${line.slice(0, 2000)}`);
  const out: TreeObject = Object.create(null);
  out["reply"] = parseTree(line).value;
  return out;
}

function member(value: Tree | undefined, key: string): Tree | undefined {
  return isTreeObject(value) && Object.hasOwn(value, key) ? value[key] : undefined;
}

/** Whether two decisions are the same: state, action and custom events, or code, message and data. */
export function sameDecision(a: Decided, b: Decided): boolean {
  const aError = member(a, "error");
  const bError = member(b, "error");
  const aReply = member(a, "reply");
  const bReply = member(b, "reply");
  if ((aError === undefined) !== (bError === undefined) || (aReply === undefined) !== (bReply === undefined)) return false;
  if (aError !== undefined) {
    return (
      jsonEqual(member(aError, "code"), member(bError, "code")) &&
      jsonEqual(member(aError, "message"), member(bError, "message")) &&
      jsonEqual(member(aError, "data") ?? null, member(bError, "data") ?? null)
    );
  }
  return ["state", "action", "emit"].every((key) => jsonEqual(member(aReply, key) ?? null, member(bReply, key) ?? null));
}

export function errorMessage(decided: Decided): string {
  const message = member(member(decided, "error"), "message");
  return typeof message === "string" ? message : "";
}

export function show(decided: Decided, limit = 600): string {
  return writeWire(decided).slice(0, limit);
}

// --- the helpers ---------------------------------------------------------------------------------

/** A helper process: one request line in, one decision line out. */
export class Helper {
  readonly name: string;
  readonly #child: ChildProcessWithoutNullStreams;
  readonly #lines: string[] = [];
  readonly #waiting: ((line: string | undefined) => void)[] = [];
  #ended = false;
  #stderr = "";

  constructor(name: string, path: string) {
    this.name = name;
    this.#child = spawn(path, [], { stdio: ["pipe", "pipe", "pipe"] });
    this.#child.stderr.setEncoding("utf8");
    this.#child.stderr.on("data", (chunk: string) => {
      this.#stderr = (this.#stderr + chunk).slice(-8192);
    });
    const reader = createInterface({ input: this.#child.stdout, crlfDelay: Infinity });
    reader.on("line", (line) => {
      const waiter = this.#waiting.shift();
      if (waiter !== undefined) waiter(line);
      else this.#lines.push(line);
    });
    reader.on("close", () => {
      this.#ended = true;
      for (const waiter of this.#waiting.splice(0)) waiter(undefined);
    });
  }

  async decide(script: string, request: string): Promise<Decided> {
    this.#child.stdin.write(`{"script":${JSON.stringify(script)},"request":${request}}\n`);
    const line =
      this.#lines.shift() ??
      (this.#ended ? undefined : await new Promise<string | undefined>((resolve) => this.#waiting.push(resolve)));
    if (line === undefined) throw new Error(`the ${this.name} script runner stopped: ${this.#stderr}`);
    const value = parseTree(line, Number.MAX_SAFE_INTEGER).value;
    assert.ok(isTreeObject(value), `${this.name}: ${line.slice(0, 300)}`);
    return value;
  }

  /** Closes its input and waits for it to exit. */
  async close(): Promise<void> {
    if (this.#child.exitCode !== null || this.#child.signalCode !== null) return;
    const exited = new Promise<void>((resolve) => this.#child.once("exit", () => resolve()));
    this.#child.stdin.end();
    await exited;
  }
}

function writeIfChanged(path: string, content: string | Buffer): void {
  if (existsSync(path) && readFileSync(path).equals(Buffer.from(content))) return;
  writeFileSync(path, content);
}

function which(command: string, fallback?: string): string | undefined {
  try {
    execFileSync(command, ["version"], { stdio: "ignore" });
    return command;
  } catch {
    try {
      execFileSync(command, ["--version"], { stdio: "ignore" });
      return command;
    } catch {
      return fallback !== undefined && existsSync(fallback) ? fallback : undefined;
    }
  }
}

interface Built {
  path?: string;
  skip?: string;
}

let rustBuilt: Built | undefined;
let goBuilt: Built | undefined;

/**
 * Builds the Rust script runner of bindings/go/testdata/scriptjournal against the workspace's
 * reins-core, in target/reins-ts-journal-check (outside the source tree).
 */
export function rustHelperPath(): Built {
  if (rustBuilt !== undefined) return rustBuilt;
  const cargo = which("cargo");
  const source = join(repoRoot, "bindings", "go", "testdata", "scriptjournal", "src", "main.rs");
  if (cargo === undefined) {
    rustBuilt = { skip: "cargo is not available: the cross-language journal test needs it to build the Rust script runner" };
  } else if (!existsSync(source) || !existsSync(join(repoRoot, "core", "Cargo.toml"))) {
    rustBuilt = { skip: `the Rust workspace or ${source} is not there` };
  } else {
    const dir = join(repoRoot, "target", "reins-ts-journal-check");
    mkdirSync(dir, { recursive: true });
    const manifest = `[package]
name = "reins-ts-journal-check"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]

[[bin]]
name = "reins-ts-journal-check"
path = ${JSON.stringify(source)}

[dependencies]
reins-core = { path = ${JSON.stringify(join(repoRoot, "core"))} }
reins-protocol = { path = ${JSON.stringify(join(repoRoot, "protocol"))} }
serde_json = "1"
`;
    writeIfChanged(join(dir, "Cargo.toml"), manifest);
    if (!existsSync(join(dir, "Cargo.lock"))) copyFileSync(join(repoRoot, "Cargo.lock"), join(dir, "Cargo.lock"));
    try {
      execFileSync(cargo, ["build", "--quiet", "--offline", "--manifest-path", join(dir, "Cargo.toml")], {
        env: { ...process.env, CARGO_TARGET_DIR: join(repoRoot, "target") },
        stdio: ["ignore", "pipe", "pipe"],
        maxBuffer: 64 << 20,
      });
      rustBuilt = { path: join(repoRoot, "target", "debug", "reins-ts-journal-check") };
    } catch (error) {
      throw new Error(`building the Rust script runner failed:\n${String((error as { stderr?: unknown }).stderr ?? error)}`);
    }
  }
  return rustBuilt;
}

/** Builds the Go script runner test/gojournal against bindings/go, in target/reins-ts-journal-go. */
export function goHelperPath(): Built {
  if (goBuilt !== undefined) return goBuilt;
  const go = which("go", "/usr/local/go/bin/go");
  if (go === undefined) {
    goBuilt = { skip: "go is not available: the cross-language journal test needs it to build the Go script runner" };
  } else if (!existsSync(join(repoRoot, "bindings", "go", "go.mod"))) {
    goBuilt = { skip: "the Go binding is not at bindings/go" };
  } else {
    const output = join(repoRoot, "target", "reins-ts-journal-go", "reins-ts-journal-go");
    try {
      execFileSync(go, ["build", "-o", output, "."], {
        cwd: join(packageDir, "test", "gojournal"),
        env: { ...process.env, GOTOOLCHAIN: "local", GOPROXY: "off", GOWORK: "off", GOFLAGS: "-mod=readonly" },
        stdio: ["ignore", "pipe", "pipe"],
      });
      goBuilt = { path: output };
    } catch (error) {
      throw new Error(`building the Go script runner failed:\n${String((error as { stderr?: unknown }).stderr ?? error)}`);
    }
  }
  return goBuilt;
}

/** Why the cross-language tests cannot run, or false. */
export function journalSkip(): string | false {
  const rust = rustHelperPath();
  if (rust.skip !== undefined) return rust.skip;
  const go = goHelperPath();
  if (go.skip !== undefined) return go.skip;
  return false;
}

/** Fresh Rust and Go helper processes. */
export function startHelpers(): { rust: Helper; go: Helper; close(): Promise<void> } {
  const rust = new Helper("Rust", rustHelperPath().path!);
  const go = new Helper("Go", goHelperPath().path!);
  return { rust, go, close: async () => void (await Promise.all([rust.close(), go.close()])) };
}

/** Answers an action with the event of its outcome (a JSON text). */
export type Responder = (step: number, action: TreeObject) => string;

/**
 * Drives a script through decide requests. At every step Rust, Go and TypeScript decide on the
 * same request and must agree exactly; the next state is taken from Rust, Go and TypeScript in
 * turn, so each language continues the others' journals.
 */
export async function journalScenario(
  helpers: { rust: Helper; go: Helper },
  name: string,
  input: string,
  respond: Responder,
): Promise<Decided[]> {
  let state = "{}";
  let event = `{"type":"start"}`;
  const decisions: Decided[] = [];
  for (let step = 0; step < 40; step++) {
    const request = requestText(`run/${step}`, input, state, event);
    const fromRust = await helpers.rust.decide(name, request);
    const fromGo = await helpers.go.decide(name, request);
    const fromTs = await tsDecide(name, request);
    assert.ok(sameDecision(fromRust, fromTs), `${name} step ${step}: TypeScript disagrees\nRust: ${show(fromRust)}\nTS:   ${show(fromTs)}`);
    assert.ok(sameDecision(fromRust, fromGo), `${name} step ${step}: Go disagrees\nRust: ${show(fromRust)}\nGo:   ${show(fromGo)}`);
    decisions.push(fromRust);
    const reply = member(fromRust, "reply");
    if (reply === undefined) return decisions;
    const action = member(reply, "action") as TreeObject;
    if (action["type"] === "finish" || action["type"] === "fail") return decisions;
    const source = [fromRust, fromGo, fromTs][step % 3]!;
    state = writeWire(member(member(source, "reply"), "state")!);
    event = respond(step, action);
  }
  assert.fail(`${name} did not end`);
}
