// Warm decision latency of a controller served by the TypeScript binding: over pipes (the runtime
// started by Client.connect) and over HTTP (Client.connectHTTP, the controller served as a remote
// worker through leases). Every decision is a checkpoint, so each step is one decide round trip
// and one store commit. Writes raw samples as JSON; bench/summarize.py computes the statistics.
// See docs/benchmarks.md.
//
//     node bench/typescript/bench.ts --runtime target/release/reins-runtime --out typescript.json

import { type ChildProcess, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";

import { Client, type DecideCall, type Decision, checkpoint, finish, hosted } from "../../bindings/typescript/src/index.ts";

/** A controller that stamps every decide call and checkpoints until the task's step count. */
class Stamper {
  stamps: bigint[] = [];

  readonly decide = (call: DecideCall): Decision => {
    this.stamps.push(process.hrtime.bigint());
    const taken = typeof call.state["n"] === "number" ? call.state["n"] : 0;
    const steps = (call.input as { steps: number }).steps;
    if (taken < steps) return { state: { n: taken + 1 }, action: checkpoint() };
    return { state: { n: taken }, action: finish({ steps: taken }) };
  };

  intervals(): number[] {
    const out: number[] = [];
    for (let i = 1; i < this.stamps.length; i++) out.push(Number(this.stamps[i]! - this.stamps[i - 1]!) / 1000);
    return out;
  }
}

async function measure(client: Client, stamper: Stamper, prefix: string, steps: number, runs: number): Promise<number[][]> {
  const measured: number[][] = [];
  for (let index = 0; index <= runs; index++) {
    stamper.stamps = [];
    const run = `${prefix}-${index}`;
    await client.start({
      run,
      task: { input: { steps } },
      config: { controller: hosted("bench"), budget: { max_steps: steps + 10 }, deadlines: { decide_ms: 600_000 } },
    });
    const result = await client.wait(run, { timeoutMs: 120_000 });
    if (result.status !== "completed" || result.usage.steps !== steps + 1) {
      throw new Error(`the run ${run} ended ${result.status} after ${result.usage.steps} steps`);
    }
    if (index > 0) measured.push(stamper.intervals());
  }
  return measured;
}

function series(transport: "pipes" | "http", runs: number[][]): Record<string, unknown> {
  let span = "decide call to the next decide call of one run, in the served controller (checkpoint actions)";
  if (transport === "http") span += "; the controller is served as a remote worker through leases";
  return {
    name: `decide_latency/typescript/${transport}`,
    metric: "decide_latency",
    language: "typescript",
    transport,
    store: "memory",
    span,
    unit: "us",
    warmup: 1,
    runs,
  };
}

async function overPipes(runtime: string, steps: number, runs: number): Promise<Record<string, unknown>> {
  const stamper = new Stamper();
  const client = await Client.connect({
    runtime,
    args: ["--store", "memory"],
    stderr: (text) => process.stderr.write(text),
    controllers: { bench: stamper.decide },
  });
  try {
    return series("pipes", await measure(client, stamper, "pipes", steps, runs));
  } finally {
    await client.close();
  }
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * A runtime serving its HTTP endpoint on a free loopback port, with one principal whose token is
 * random and written to a file only (never to an argument or the output).
 */
class HttpRuntime {
  /** The runtimes started and not yet stopped: a signal stops them before this script exits. */
  static readonly live = new Set<HttpRuntime>();
  readonly token = "bench-token-" + randomBytes(28).toString("hex");
  readonly addressFile: string;
  endpoint = "";
  private readonly child: ChildProcess;
  private readonly exited: Promise<number | null>;
  private exitCode: number | null | undefined;

  constructor(runtime: string, dir: string) {
    const tokenFile = join(dir, "bench.token");
    writeFileSync(tokenFile, this.token + "\n", { mode: 0o600 });
    chmodSync(tokenFile, 0o600);
    const settings = {
      store: "memory",
      http: { principals: { bench: { tokens: [{ file: tokenFile }], host: true, workers: ["bench"] } } },
    };
    const settingsFile = join(dir, "settings.json");
    writeFileSync(settingsFile, JSON.stringify(settings), { mode: 0o600 });
    this.addressFile = join(dir, "address");
    this.child = spawn(runtime, ["--settings", settingsFile, "--http", "127.0.0.1:0", "--http-address-file", this.addressFile], {
      stdio: ["ignore", "ignore", "inherit"],
    });
    HttpRuntime.live.add(this);
    this.exited = new Promise((resolve) => {
      this.child.once("exit", (code) => {
        this.exitCode = code;
        HttpRuntime.live.delete(this);
        resolve(code);
      });
      this.child.once("error", () => {
        this.exitCode = -1;
        resolve(-1);
      });
    });
  }

  async ready(): Promise<void> {
    const deadline = Date.now() + 20_000;
    while (Date.now() < deadline) {
      let text = "";
      try {
        text = readFileSync(this.addressFile, "utf8");
      } catch {
        text = "";
      }
      if (text.endsWith("\n")) {
        this.endpoint = "http://" + text.trim();
        return;
      }
      if (this.exitCode !== undefined) throw new Error(`the HTTP runtime exited with ${this.exitCode}`);
      await delay(10);
    }
    throw new Error("the HTTP runtime did not write its address within 20 s");
  }

  /** SIGTERM, then wait for a clean exit (status 0); kill after 15 s. */
  async stop(): Promise<void> {
    if (this.exitCode === undefined) this.child.kill("SIGTERM");
    let timer: NodeJS.Timeout | undefined;
    const timedOut = new Promise<"timeout">((resolve) => {
      timer = setTimeout(() => resolve("timeout"), 15_000);
    });
    const outcome = await Promise.race([this.exited, timedOut]);
    clearTimeout(timer);
    if (outcome === "timeout") {
      this.child.kill("SIGKILL");
      await this.exited;
      throw new Error("the HTTP runtime did not exit within 15 s of SIGTERM and was killed");
    }
    if (outcome !== 0) throw new Error(`the HTTP runtime exited with ${outcome}`);
  }
}

async function overHTTP(runtime: string, steps: number, runs: number): Promise<Record<string, unknown>> {
  const dir = mkdtempSync(join(tmpdir(), "reins-bench-ts-"));
  try {
    const server = new HttpRuntime(runtime, dir);
    try {
      await server.ready();
      const stamper = new Stamper();
      const client = await Client.connectHTTP(server.endpoint, server.token, { worker: "bench", controllers: { bench: stamper.decide } });
      try {
        return series("http", await measure(client, stamper, "http", steps, runs));
      } finally {
        await client.close();
      }
    } finally {
      await server.stop();
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

async function main(): Promise<number> {
  const { values } = parseArgs({
    options: {
      runtime: { type: "string" },
      out: { type: "string" },
      steps: { type: "string", default: "200" },
      runs: { type: "string", default: "5" },
    },
    strict: true,
  });
  if (values.runtime === undefined) {
    process.stderr.write("usage: node bench/typescript/bench.ts --runtime PATH [--out FILE] [--steps N] [--runs N]\n");
    return 2;
  }
  const steps = Number.parseInt(values.steps, 10);
  const runs = Number.parseInt(values.runs, 10);
  if (!(steps > 0) || !(runs > 0)) {
    process.stderr.write("--steps and --runs must be positive integers\n");
    return 2;
  }
  const started = performance.now();
  const results = [await overPipes(values.runtime, steps, runs), await overHTTP(values.runtime, steps, runs)];
  const document = {
    bench: "bench/typescript",
    format: 1,
    language: "typescript",
    counts: { decide_steps: steps, decide_runs: runs },
    series: results,
    wall_ms: Math.round(performance.now() - started),
  };
  const text = JSON.stringify(document, null, 2) + "\n";
  if (values.out !== undefined) writeFileSync(values.out, text);
  else process.stdout.write(text);
  return 0;
}

// SIGTERM, SIGINT or SIGHUP stop the HTTP runtimes this script started, which would otherwise outlive it (they
// do not read standard input), and then end the script. The runtime of the pipes client ends by itself when
// its standard input closes with this process.
for (const [signal, number] of [["SIGTERM", 15], ["SIGINT", 2], ["SIGHUP", 1]] as const) {
  process.once(signal, () => {
    process.stderr.write(`bench/typescript: stopped by ${signal}\n`);
    void Promise.allSettled([...HttpRuntime.live].map((runtime) => runtime.stop())).then(() => process.exit(128 + number));
  });
}

main().then(
  (code) => {
    process.exitCode = code;
  },
  (error: unknown) => {
    process.stderr.write(`bench/typescript: ${error instanceof Error ? (error.stack ?? error.message) : String(error)}\n`);
    process.exitCode = 1;
  },
);
