// Helpers of the tests: the runtime they use, a tracer that validates every line the binding
// sends, and a fake runtime for the tests that need a peer that misbehaves.

import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import type { TestContext } from "node:test";

import { Client, type ClientOptions } from "../src/client.ts";
import { RUNTIME_ENV } from "../src/client.ts";
import { parseMessage } from "../src/json.ts";
import { def, validator } from "../src/internal/schema.ts";
import { repoRoot } from "./paths.ts";

interface Located {
  path: string | undefined;
  missing: string;
  broken: boolean;
}

/**
 * Finds the runtime: REINS_RUNTIME when set (it must exist); otherwise it builds the workspace's
 * reins-runtime with cargo (target/debug/reins-runtime). Without cargo it uses that binary if it
 * exists. Tests that need a runtime skip, with the reason, only when there is neither.
 */
function locate(): Located {
  const named = process.env[RUNTIME_ENV];
  if (named !== undefined && named !== "") {
    if (!existsSync(named)) return { path: undefined, missing: `${RUNTIME_ENV}=${named} does not exist`, broken: true };
    return { path: named, missing: "", broken: false };
  }
  if (!existsSync(join(repoRoot, "runtime", "Cargo.toml"))) {
    return { path: undefined, missing: `the Rust workspace is not at ../.. and ${RUNTIME_ENV} is not set`, broken: false };
  }
  const binary = join(repoRoot, "target", "debug", programFile("reins-runtime"));
  let cargo = true;
  try {
    execFileSync("cargo", ["--version"], { stdio: "ignore" });
  } catch {
    cargo = false;
  }
  if (!cargo) {
    if (existsSync(binary)) return { path: binary, missing: "", broken: false };
    return {
      path: undefined,
      missing: `cargo is not available, ${RUNTIME_ENV} is not set and ${binary} does not exist; the tests that need a runtime are skipped`,
      broken: false,
    };
  }
  try {
    execFileSync("cargo", ["build", "--quiet", "-p", "reins-runtime", "--bin", "reins-runtime"], {
      cwd: repoRoot,
      stdio: ["ignore", "pipe", "pipe"],
      maxBuffer: 64 << 20,
    });
  } catch (error) {
    const output = String((error as { stderr?: unknown }).stderr ?? "");
    if (existsSync(binary)) {
      process.stderr.write(`reins tests: cargo build failed; using the existing ${binary}\n${output}\n`);
      return { path: binary, missing: "", broken: false };
    }
    return { path: undefined, missing: `cargo build -p reins-runtime failed:\n${output}`, broken: true };
  }
  return { path: binary, missing: "", broken: false };
}

const located = locate();

/** The runtime of the tests, when there is one. */
export const runtimePath = located.path;

/** Whether a runtime is available; when not, why (for the skip option of a test). */
export const noRuntime: string | false = located.path === undefined && !located.broken ? located.missing : false;

/** The runtime's path; fails the test when cargo could not build it. */
export function needRuntime(): string {
  if (located.broken) throw new Error(located.missing);
  if (located.path === undefined) throw new Error(located.missing);
  return located.path;
}

/** The modification time of the runtime, to tell whether a build changed it. */
export function runtimeStamp(): number {
  return located.path === undefined ? 0 : statSync(located.path).mtimeMs;
}

const REQUESTS: Record<string, string> = {
  hello: "HostHelloRequest",
  start: "StartRequest",
  events: "EventsRequest",
  subscribe: "SubscribeRequest",
  unsubscribe: "UnsubscribeRequest",
  signal: "SignalRequest",
  resolve: "ResolveRequest",
  cancel: "CancelRequest",
  resume: "ResumeRequest",
  result: "ResultRequest",
  artifact: "ArtifactRequest",
  provide: "ProvideRequest",
  put_artifact: "PutArtifactRequest",
};

/** Checks a line a host sent: a host request, a decide reply, an invoke reply, a delta or an error reply. */
export function validateOutbound(line: string): string | undefined {
  let message;
  try {
    message = parseMessage(line).message;
  } catch (error) {
    return (error as Error).message;
  }
  let definition: string;
  if (Object.hasOwn(message, "op")) definition = def("host.schema.json", REQUESTS[String(message["op"])] ?? "Nothing");
  else if (Object.hasOwn(message, "error")) definition = def("common.schema.json", "ErrorReply");
  else if (Object.hasOwn(message, "action")) definition = def("controller.schema.json", "DecideReply");
  else if (Object.hasOwn(message, "value")) definition = def("adapter.schema.json", "InvokeReply");
  else if (Object.hasOwn(message, "delta")) definition = def("adapter.schema.json", "InvokeDelta");
  else return "an outbound message of no known class";
  return validator().validate(definition, message)?.message;
}

/** Validates every line the binding sends against the protocol's schemas and keeps a transcript. */
export class Tracer {
  readonly lines: string[] = [];
  readonly bad: string[] = [];
  private readonly invalid: string[] = [];

  /** Lets lines that contain the fragment fail validation (a test sends them on purpose). */
  allowInvalid(fragment: string): void {
    this.invalid.push(fragment);
  }

  readonly trace = (direction: "send" | "recv", line: string): void => {
    this.lines.push(`${direction} ${line}`);
    if (direction !== "send") return;
    const problem = validateOutbound(line);
    if (problem !== undefined && !this.invalid.some((fragment) => line.includes(fragment))) {
      this.bad.push(`${problem}: ${line.slice(0, 2000)}`);
    }
  };

  /** Lines sent that contain the fragment. */
  sent(fragment: string): string[] {
    return this.lines.filter((line) => line.startsWith("send ") && line.includes(fragment));
  }

  check(): void {
    if (this.bad.length > 0) {
      throw new Error(`the binding sent lines that do not validate:\n${this.bad.join("\n")}`);
    }
  }
}

/** Connects to the test runtime and closes the connection when the test ends. */
export async function connect(t: TestContext, options: ClientOptions = {}): Promise<{ client: Client; tracer: Tracer }> {
  const tracer = new Tracer();
  const client = await Client.connect({
    runtime: needRuntime(),
    trace: tracer.trace,
    log: (message) => t.diagnostic(message),
    stderr: (text) => {
      for (const line of text.split("\n")) if (line.trim() !== "") t.diagnostic(`runtime: ${line}`);
    },
    signal: AbortSignal.timeout(30_000),
    ...options,
  });
  t.after(async () => {
    await client.close();
    tracer.check();
  });
  return { client, tracer };
}

const tempDirs: string[] = [];

/**
 * A new directory under the system's temporary directory, removed when the test ends; on Windows,
 * where a file in use cannot be removed, when the test file ends (the hooks of a test run in the
 * order they were added, so this one before the one that ends a runtime working in the directory).
 */
export function tempDir(t: TestContext, prefix: string): string {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  if (process.platform !== "win32") {
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
  }
  if (tempDirs.length === 0) {
    process.once("exit", () => {
      for (const path of tempDirs) rmSync(path, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
    });
  }
  tempDirs.push(dir);
  return dir;
}

/** The exit status of a worker that serves over HTTP after `kill("SIGTERM")`: Windows has no such signal, and it ends at once. */
export const TERMINATED: number | null = process.platform === "win32" ? null : 0;

/** What an error says of a runtime ended by `kill("SIGKILL")`: Windows ends it with exit code 1. */
export const KILLED: RegExp = process.platform === "win32" ? /exited with code 1/ : /killed by SIGKILL/;

/** The name of a program's file: with `.exe` on Windows. */
export function programFile(name: string): string {
  return process.platform === "win32" ? `${name}.exe` : name;
}

/** A signal for one step of a test. */
export function step(ms = 60_000): { signal: AbortSignal } {
  return { signal: AbortSignal.timeout(ms) };
}

/** Resolves after ms. */
export function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** A promise with its resolve and reject. */
export function deferred<T = void>(): { promise: Promise<T>; resolve: (value: T) => void; reject: (error: unknown) => void } {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

/** Waits until the condition holds, polling. */
export async function eventually(condition: () => boolean, ms = 10_000, what = "the condition"): Promise<void> {
  const deadline = Date.now() + ms;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error(`${what} did not hold within ${ms} ms`);
    await sleep(5);
  }
}

type Message = Record<string, unknown>;

/** A fake runtime on the other end of attach: the test reads what the client sends and writes what it receives. */
export class FakeRuntime {
  /** What the fake writes: the client's input. */
  readonly toClient = new PassThrough();
  /** What the client writes. */
  readonly fromClient = new PassThrough();
  readonly received: Message[] = [];
  private buffer = "";
  private waiters: { from: number; match: (message: Message) => boolean; resolve: (message: Message) => void }[] = [];

  constructor() {
    this.fromClient.setEncoding("utf8");
    this.fromClient.on("data", (text: string) => {
      this.buffer += text;
      for (;;) {
        const lf = this.buffer.indexOf("\n");
        if (lf < 0) break;
        const line = this.buffer.slice(0, lf);
        this.buffer = this.buffer.slice(lf + 1);
        const message = JSON.parse(line) as Message;
        this.received.push(message);
        for (const waiter of [...this.waiters]) {
          const index = this.received.length - 1;
          if (index >= waiter.from && waiter.match(message)) {
            this.waiters.splice(this.waiters.indexOf(waiter), 1);
            waiter.resolve(message);
          }
        }
      }
    });
  }

  /** Writes a message (an object, or a raw line without its line feed). */
  send(message: Message | string): void {
    this.toClient.write((typeof message === "string" ? message : JSON.stringify(message)) + "\n");
  }

  /** The first message from index from on that matches, waiting for it. */
  await(match: (message: Message) => boolean, from = 0, ms = 10_000): Promise<Message> {
    for (let index = from; index < this.received.length; index++) {
      if (match(this.received[index]!)) return Promise.resolve(this.received[index]!);
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`no matching message within ${ms} ms`)), ms);
      this.waiters.push({
        from,
        match,
        resolve: (message) => {
          clearTimeout(timer);
          resolve(message);
        },
      });
    });
  }

  /** Ends the fake's output, as a runtime that exits. */
  end(): void {
    this.toClient.end();
  }
}

/** Matches a request with the op. */
export function op(name: string): (message: Message) => boolean {
  return (message) => message["op"] === name;
}

/** Attaches a client to a fake runtime that answers hello; the client is closed when the test ends. */
export async function attachFake(
  t: TestContext,
  options: ClientOptions = {},
  capabilities: string[] = ["model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit", "verify", "workspaces", "budget"],
): Promise<{ client: Client; fake: FakeRuntime; tracer: Tracer }> {
  const fake = new FakeRuntime();
  const tracer = new Tracer();
  const attaching = Client.attach(fake.toClient, fake.fromClient, {
    trace: tracer.trace,
    log: (message) => t.diagnostic(message),
    shutdownTimeoutMs: 200,
    ...options,
  });
  const hello = await fake.await(op("hello"));
  fake.send({ v: 1, id: hello["id"], result: { protocol: 1, runtime: { name: "fake", version: "0" }, capabilities } });
  const client = await attaching;
  t.after(async () => {
    await client.close();
    tracer.check();
  });
  return { client, fake, tracer };
}
