// Test support: a runtime serving HTTP (protocol section 11) on a loopback port, with principals
// whose tokens are generated for the test and written to files the settings name (the tokens
// appear nowhere else).

import { type ChildProcess, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { chmodSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

/** An obviously fake token of the test: 66 characters, random. */
export function newToken(): string {
  return "test-token-" + randomBytes(28).toString("hex");
}

/** A principal of the runtime's http settings. */
export interface Principal {
  name: string;
  host?: boolean;
  workers?: string[];
  actForOthers?: boolean;
  processWorkers?: boolean;
  /** The run scope (protocol section 11.2, revision 1.4): absent means every run, "own" the runs it started. */
  runs?: "all" | "own";
}

/** Options of an HttpRuntime. */
export interface HttpRuntimeOptions {
  runtime: string;
  /** Where the settings, token files, address file and standard error go. */
  dir: string;
  principals: Principal[];
  /** More members of the settings' http object (lease_ms, heartbeat_ms, ...). */
  http?: Record<string, unknown>;
  /** More top-level settings. */
  settings?: Record<string, unknown>;
  /** More arguments of the runtime. */
  args?: string[];
  /** The runtime's working directory. */
  cwd?: string;
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * A runtime process with `--http 127.0.0.1:0`. endpoint is its URL and tokens the token of each
 * principal. restart starts it again on the same port (after a kill), as a crash and a restart
 * would.
 */
export class HttpRuntime {
  readonly options: HttpRuntimeOptions;
  readonly tokens = new Map<string, string>();
  endpoint = "";
  private address = "";
  private child: ChildProcess | undefined;
  private exited: Promise<number | null> = Promise.resolve(null);

  constructor(options: HttpRuntimeOptions) {
    this.options = options;
  }

  get addressFile(): string {
    return join(this.options.dir, "address");
  }

  get stderrFile(): string {
    return join(this.options.dir, "stderr.log");
  }

  /** What the runtime wrote on standard error so far. */
  stderr(): string {
    try {
      return readFileSync(this.stderrFile, "utf8");
    } catch {
      return "";
    }
  }

  /** The file holding the token of a principal. */
  tokenFile(principal: string): string {
    return join(this.options.dir, `${principal}.token`);
  }

  async start(): Promise<this> {
    mkdirSync(this.options.dir, { recursive: true });
    const principals: Record<string, unknown> = {};
    for (const principal of this.options.principals) {
      const token = newToken();
      this.tokens.set(principal.name, token);
      const path = this.tokenFile(principal.name);
      writeFileSync(path, token + "\n", { mode: 0o600 });
      const entry: Record<string, unknown> = { tokens: [{ file: path }] };
      if (principal.host === true) entry["host"] = true;
      if (principal.workers !== undefined && principal.workers.length > 0) entry["workers"] = principal.workers;
      if (principal.actForOthers === true) entry["act_for_others"] = true;
      if (principal.processWorkers === true) entry["process_workers"] = true;
      if (principal.runs !== undefined) entry["runs"] = principal.runs;
      principals[principal.name] = entry;
    }
    const settings = { http: { principals, ...this.options.http }, ...this.options.settings };
    const path = join(this.options.dir, "settings.json");
    writeFileSync(path, JSON.stringify(settings, null, 2), { mode: 0o600 });
    chmodSync(path, 0o600);
    await this.launch("127.0.0.1:0", []);
    return this;
  }

  private async launch(listen: string, extra: string[]): Promise<void> {
    rmSync(this.addressFile, { force: true });
    const argv = [
      "--settings",
      join(this.options.dir, "settings.json"),
      "--http",
      listen,
      "--http-address-file",
      this.addressFile,
      ...(this.options.args ?? []),
      ...extra,
    ];
    // Windows has no SIGTERM: there the runtime also serves a pipe (--stdio), and stops at its end.
    const closeInput = process.platform === "win32";
    if (closeInput) argv.push("--stdio");
    const stderr = openSync(this.stderrFile, "a");
    let child: ChildProcess;
    try {
      child = spawn(this.options.runtime, argv, { stdio: [closeInput ? "pipe" : "ignore", "ignore", stderr], ...(this.options.cwd === undefined ? {} : { cwd: this.options.cwd }) });
    } finally {
      closeSync(stderr);
    }
    this.child = child;
    child.stdin?.on("error", () => undefined); // it ended already; its exit tells
    let status: number | null | undefined;
    this.exited = new Promise((resolve) => {
      child.once("exit", (code) => {
        status = code;
        resolve(code);
      });
      child.once("error", () => {
        status = null;
        resolve(null);
      });
    });
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline) {
      let text = "";
      if (existsSync(this.addressFile)) text = readFileSync(this.addressFile, "utf8");
      if (text.endsWith("\n")) {
        this.address = text.trim();
        this.endpoint = "http://" + this.address;
        return;
      }
      if (status !== undefined) throw new Error(`the runtime exited with ${String(status)} before it listened:\n${this.stderr()}`);
      await delay(20);
    }
    child.kill("SIGKILL");
    await this.exited;
    throw new Error(`the runtime did not write its address within 30s:\n${this.stderr()}`);
  }

  /** Kills the runtime (SIGKILL), as a crash would. */
  async kill(): Promise<void> {
    const child = this.child;
    if (child === undefined) return;
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await this.exited;
  }

  /** SIGTERM, or on Windows the end of its input; the exit status (the runtime exits 0). */
  async stop(): Promise<number | null> {
    const child = this.child;
    if (child === undefined) return 0;
    if (child.exitCode === null && child.signalCode === null) {
      if (child.stdin !== null) child.stdin.end();
      else child.kill("SIGTERM");
    }
    let timer: NodeJS.Timeout | undefined;
    const timeout = new Promise<"timeout">((resolve) => (timer = setTimeout(resolve, 10_000, "timeout")));
    const status = await Promise.race([this.exited, timeout]);
    clearTimeout(timer); // or it would keep the process of the tests alive
    if (status === "timeout") {
      await this.kill();
      throw new Error("the runtime did not exit within 10s of the request to stop");
    }
    return status;
  }

  /** Kills the runtime and starts it again on the same address, with extra arguments. */
  async restart(...extra: string[]): Promise<void> {
    await this.kill();
    let problem: unknown;
    for (let attempt = 0; attempt < 50; attempt++) {
      try {
        await this.launch(this.address, extra);
        return;
      } catch (error) {
        problem = error;
        await delay(100);
      }
    }
    throw new Error(`the runtime did not start again: ${String(problem)}`);
  }

  async close(): Promise<void> {
    await this.kill();
  }
}
