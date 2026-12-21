// Support of the cross-language script journal tests.
//
// * The TypeScript scripts (journal-scripts.ts), line for line the scripts of the Rust helper
//   bindings/go/testdata/scriptjournal/src/main.rs and of the Go tests.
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
import { type Tree, type TreeObject, isTreeObject, jsonEqual, parseTree, toTree, writeWire } from "../src/json.ts";
import { decideCall, decisionReply } from "../src/served.ts";
import { packageDir, repoRoot } from "./paths.ts";
import { programFile, validateOutbound } from "./helpers.ts";

export { SCRIPTS, asI64, field, resetUnstable } from "./journal-scripts.ts";
import { SCRIPTS } from "./journal-scripts.ts";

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

  constructor(name: string, path: string, args: readonly string[] = []) {
    this.name = name;
    this.#child = spawn(path, [...args], { stdio: ["pipe", "pipe", "pipe"] });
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
  args?: string[];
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
      rustBuilt = { path: join(repoRoot, "target", "debug", programFile("reins-ts-journal-check")) };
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
    const output = join(repoRoot, "target", "reins-ts-journal-go", programFile("reins-ts-journal-go"));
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

let pythonFound: Built | undefined;

/**
 * The Python script runner (bindings/python/tests/journal_helper.py, the Python binding's scripts),
 * run with python3 3.10 or later; skip says why when there is none.
 */
export function pythonHelperPath(): Built {
  if (pythonFound !== undefined) return pythonFound;
  const helper = join(repoRoot, "bindings", "python", "tests", "journal_helper.py");
  if (!existsSync(helper)) {
    pythonFound = { skip: `the Python binding's journal helper ${helper} is not there` };
    return pythonFound;
  }
  try {
    const version = execFileSync("python3", ["-c", "import sys; print(int(sys.version_info >= (3, 10)))"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    pythonFound = version === "1" ? { path: "python3", args: [helper] } : { skip: "python3 is older than 3.10" };
  } catch {
    pythonFound = { skip: "python3 is not available: the Python script runner is left out of the journal tests" };
  }
  return pythonFound;
}

/** Why the cross-language tests cannot run, or false. */
export function journalSkip(): string | false {
  const rust = rustHelperPath();
  if (rust.skip !== undefined) return rust.skip;
  const go = goHelperPath();
  if (go.skip !== undefined) return go.skip;
  return false;
}

/** The helper processes of the other languages. */
export interface Helpers {
  rust: Helper;
  go: Helper;
  /** The Python helper, when python3 3.10 or later is available (pythonHelperPath). */
  python: Helper | undefined;
  close(): Promise<void>;
}

/** Fresh Rust, Go and (when available) Python helper processes. */
export function startHelpers(): Helpers {
  const rust = new Helper("Rust", rustHelperPath().path!);
  const go = new Helper("Go", goHelperPath().path!);
  const found = pythonHelperPath();
  const python = found.path === undefined ? undefined : new Helper("Python", found.path, found.args);
  return {
    rust,
    go,
    python,
    close: async () => void (await Promise.all([rust.close(), go.close(), python?.close()])),
  };
}

/**
 * Every language decides one request and all must agree with Rust exactly (state, action and
 * custom events, or code, message and data). The decisions in a fixed order: Rust, Go,
 * TypeScript, then Python when it takes part.
 */
export async function decideEverywhere(helpers: Helpers, name: string, request: string, label: string): Promise<Decided[]> {
  const fromRust = await helpers.rust.decide(name, request);
  const fromGo = await helpers.go.decide(name, request);
  const fromTs = await tsDecide(name, request);
  assert.ok(sameDecision(fromRust, fromTs), `${label}: TypeScript disagrees\nRust: ${show(fromRust)}\nTS:   ${show(fromTs)}`);
  assert.ok(sameDecision(fromRust, fromGo), `${label}: Go disagrees\nRust: ${show(fromRust)}\nGo:   ${show(fromGo)}`);
  const decided = [fromRust, fromGo, fromTs];
  if (helpers.python !== undefined) {
    const fromPython = await helpers.python.decide(name, request);
    assert.ok(sameDecision(fromRust, fromPython), `${label}: Python disagrees\nRust: ${show(fromRust)}\nPython: ${show(fromPython)}`);
    decided.push(fromPython);
  }
  return decided;
}

/** Answers an action with the event of its outcome (a JSON text). */
export type Responder = (step: number, action: TreeObject) => string;

/**
 * Drives a script through decide requests. At every step Rust, Go, TypeScript and Python (when
 * available) decide on the same request and must agree exactly; the next state is taken from
 * each of them in turn, so each language continues the others' journals.
 */
export async function journalScenario(helpers: Helpers, name: string, input: string, respond: Responder): Promise<Decided[]> {
  let state = "{}";
  let event = `{"type":"start"}`;
  const decisions: Decided[] = [];
  for (let step = 0; step < 40; step++) {
    const request = requestText(`run/${step}`, input, state, event);
    const decided = await decideEverywhere(helpers, name, request, `${name} step ${step}`);
    const fromRust = decided[0]!;
    decisions.push(fromRust);
    const reply = member(fromRust, "reply");
    if (reply === undefined) return decisions;
    const action = member(reply, "action") as TreeObject;
    if (action["type"] === "finish" || action["type"] === "fail") return decisions;
    const source = decided[step % decided.length]!;
    state = writeWire(member(member(source, "reply"), "state")!);
    event = respond(step, action);
  }
  assert.fail(`${name} did not end`);
}
