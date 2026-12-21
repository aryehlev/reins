// The scripts of the cross-language script journal tests: repair, probe, echo, unstable,
// deferred, children and mcp, line for line the scripts of the Rust helper
// bindings/go/testdata/scriptjournal/src/main.rs and of the Go tests
// (bindings/go/script_journal_test.go, bindings/go/script_edge_test.go). They are in a module of
// their own so that the TypeScript journal helper (journal-helper.ts), which the Python journal
// tests run, can import them without the test support.

import { ReinsError } from "../src/errors.ts";
import { JsonNumber, type JsonValue, isTreeObject } from "../src/json.ts";
import { type Outcome, type ScriptContext, ScriptController, script } from "../src/script.ts";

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

/**
 * The deferred script of the Rust helper: two actions created first and awaited in the other
 * order. An action is asked for when it is awaited, so b comes first; one never awaited is never
 * asked for.
 */
async function deferred(ctx: ScriptContext): Promise<Outcome> {
  const a = ctx.tool("a", { n: 1 });
  const b = ctx.tool("b", { n: 2 });
  const second = await b;
  const first = await a;
  void ctx.tool("never", {});
  return ctx.success({ a: first.value, b: second.value });
}

/** The children script of the Rust helper: spawn the task's children, join the first, then the rest. */
async function children(ctx: ScriptContext): Promise<Outcome> {
  const specs = field(ctx.rawTask, "children");
  let spawned;
  try {
    spawned = await ctx.spawn(Array.isArray(specs) ? specs : []);
  } catch (error) {
    return ctx.blocked("the spawn failed", { cause: rethrowUnless(error) });
  }
  let first: unknown;
  try {
    first = { ok: await ctx.join([spawned[0]!.run]) };
  } catch (error) {
    first = { error: rethrowUnless(error) };
  }
  let rest;
  try {
    rest = await ctx.join();
  } catch (error) {
    return ctx.blocked("the join failed", { cause: rethrowUnless(error) });
  }
  return ctx.success({ spawned, first, rest });
}

/** The mcp script of the Rust helper: mcpCall with the task's rounds (8 when it has none). */
async function mcp(ctx: ScriptContext): Promise<Outcome> {
  const given = field(ctx.rawTask, "rounds");
  const rounds = given instanceof JsonNumber && given.integerLiteral && !given.text.startsWith("-") ? Number(given.text) : 8;
  try {
    const output = await ctx.mcpCall("tracker", "create_issue", field(ctx.rawTask, "args"), { maxRounds: rounds });
    return ctx.success({ value: output.raw, evidence: output.evidence });
  } catch (error) {
    return ctx.success({ error: rethrowUnless(error) });
  }
}

export const SCRIPTS: Record<string, () => ScriptController> = {
  repair: () => script(repair),
  probe: () => script(probe),
  echo: () => script(echo),
  unstable: () => script(unstable),
  deferred: () => script(deferred),
  children: () => script(children),
  mcp: () => script(mcp),
};
