// The TypeScript runner of the compatibility suite: every scenario of conformance/scenarios through
// the public API of this package (conformance/README.md, "Writing a runner"), once over the
// scenario's own transport (pipes, attach or raw) and once over HTTP. A scenario that declares
// not_applicable for a transport is recorded as not applicable there, with its reason, and skipped.
//
// REINS_CONFORMANCE_ONLY=a,b runs only the scenarios whose names contain one of the substrings, and
// then writes no results file; REINS_CONFORMANCE_RESULTS=dir writes dir/typescript.json after an
// unfiltered run; REINS_RUNTIME names the runtime (see helpers.ts).

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { VERSION } from "../src/index.ts";
import { type Json, type JsonMap, isObject } from "./conformance-patterns.ts";
import { Host, RawConnection, knownFailure, runScenario } from "./conformance-runner.ts";
import { needRuntime, noRuntime } from "./helpers.ts";
import { repoRoot } from "./paths.ts";

const RUNNER = "typescript";
const CONFORMANCE = join(repoRoot, "conformance");
/** Scenarios that run at once. */
const PARALLEL = 8;

interface Verdict {
  name: string;
  transport: string;
  digest: string;
  outcome: string;
  detail?: string;
  ms: number;
}

/** How the package reaches the runtime in a scenario's run other than HTTP. */
function nativeTransport(doc: JsonMap): string {
  const transport = doc["transport"];
  return transport === "fake" ? "attach" : transport === "raw" ? "raw" : "pipes";
}

/** The scenario's reason why it cannot be played over the transport, or undefined. */
function notApplicable(doc: JsonMap, transport: string): string | undefined {
  const declared = doc["not_applicable"];
  if (!isObject(declared)) return undefined;
  const reason = declared[transport === "http" ? "http" : "pipes"];
  return typeof reason === "string" ? reason : undefined;
}

function compare(a: Verdict, b: Verdict): number {
  if (a.name !== b.name) return a.name < b.name ? -1 : 1;
  return a.transport < b.transport ? -1 : a.transport > b.transport ? 1 : 0;
}

function only(): string[] {
  return (process.env["REINS_CONFORMANCE_ONLY"] ?? "")
    .split(",")
    .map((name) => name.trim())
    .filter((name) => name !== "");
}

/**
 * The scenarios, sorted by name. The binding has no general JSON Schema validator for the scenario
 * format (its validator covers the protocol's schemas), so the runner checks format and name.
 */
function loadScenarios(): { doc: JsonMap; digest: string }[] {
  const directory = join(CONFORMANCE, "scenarios");
  const names = readdirSync(directory)
    .filter((name) => name.endsWith(".json"))
    .sort();
  assert.ok(names.length > 0, `no scenarios in ${directory}`);
  const filter = only();
  const scenarios: { doc: JsonMap; digest: string }[] = [];
  for (const file of names) {
    const stem = file.slice(0, -".json".length);
    const data = readFileSync(join(directory, file), "utf8");
    const doc = JSON.parse(data) as unknown;
    assert.ok(isObject(doc) && doc["name"] === stem, `${file}: the scenario's name must be its file's stem`);
    assert.equal(doc["format"], 1, `${file}: format ${String(doc["format"])} is not 1`);
    if (filter.length === 0 || filter.some((name) => stem.includes(name))) scenarios.push({ doc, digest: digestOf(data) });
  }
  return scenarios;
}

/**
 * The digest of a scenario file in the results file: the SHA-256 of its text with every CR LF turned
 * into LF, in lowercase hex (conformance/README.md). matrix.py marks a result whose digest is not the
 * scenario's as stale.
 */
function digestOf(text: string): string {
  return createHash("sha256").update(text.replaceAll("\r\n", "\n"), "utf8").digest("hex");
}

function writeResults(directory: string, verdicts: Verdict[]): void {
  const report = {
    format: 1,
    language: `Node.js ${process.versions.node}`,
    package: "reins (bindings/typescript)",
    runner: RUNNER,
    scenarios: [...verdicts]
      .sort(compare)
      .map(({ name, transport, digest, outcome, detail }) =>
        detail === undefined ? { digest, name, outcome, transport } : { detail, digest, name, outcome, transport },
      ),
    transports: ["pipes", "attach", "raw", "http"],
    version: VERSION,
  };
  mkdirSync(directory, { recursive: true });
  writeFileSync(join(directory, `${RUNNER}.json`), `${JSON.stringify(report, null, 2)}\n`, "utf8");
}

test("conformance", { skip: noRuntime }, async (t) => {
  const runtime = needRuntime();
  const scenarios = loadScenarios();
  const verdicts: Verdict[] = [];
  const queue = scenarios.flatMap((scenario) => [nativeTransport(scenario.doc), "http"].map((transport) => ({ ...scenario, transport })));
  // Those that wait for a lease to be renewed or to expire first: at the end they would hold the suite
  // up alone.
  const waits = (doc: JsonMap) => isObject(doc["runtime"]) && "http_lease_ms" in doc["runtime"];
  queue.sort((a, b) => Number(waits(b.doc)) - Number(waits(a.doc)));
  const worker = async () => {
    for (let next = queue.shift(); next !== undefined; next = queue.shift()) {
      const { doc, digest, transport } = next;
      const name = String(doc["name"]);
      const reason = notApplicable(doc, transport);
      if (reason !== undefined) {
        verdicts.push({ name, transport, digest, outcome: "not_applicable", detail: reason, ms: 0 });
        continue;
      }
      const started = Date.now();
      const failure = await runScenario(doc, runtime, transport === "http");
      const expected = knownFailure(doc, RUNNER);
      const verdict: Verdict = { name, transport, digest, outcome: "passed", ms: Date.now() - started };
      if (failure !== undefined && expected) Object.assign(verdict, { outcome: "expected_failure", detail: failure });
      else if (failure !== undefined) Object.assign(verdict, { outcome: "failed", detail: failure });
      else if (expected) Object.assign(verdict, { outcome: "unexpected_pass", detail: "the scenario is marked expected_failure but passed" });
      verdicts.push(verdict);
    }
  };
  await Promise.all(Array.from({ length: PARALLEL }, worker));
  const directory = process.env["REINS_CONFORMANCE_RESULTS"] ?? "";
  if (directory !== "" && only().length === 0) writeResults(directory, verdicts);
  for (const verdict of [...verdicts].sort(compare)) {
    const label = `${verdict.name}/${verdict.transport}`;
    if (verdict.outcome === "not_applicable") {
      await t.test(label, { skip: `not applicable over ${verdict.transport}: ${verdict.detail ?? ""}` }, () => undefined);
      continue;
    }
    await t.test(`${label} (${verdict.outcome} in ${verdict.ms} ms)`, () => {
      assert.ok(verdict.outcome !== "failed" && verdict.outcome !== "unexpected_pass", `${label}: ${verdict.outcome}: ${verdict.detail ?? ""}`);
    });
  }
});

test("a runner that stands still is not called twice", { skip: noRuntime }, async (t) => {
  // On a loaded machine a runner stands still for a while. Over HTTP a call whose lease expires
  // meanwhile is offered again, and the counts of the scenarios would take that for a fault
  // (conformance/README.md, "Leases").
  const invoked = Host.prototype.invoked;
  let stalls = 0;
  t.mock.method(Host.prototype, "invoked", function (this: Host, kind: string, name: string, request: Json) {
    // It stops the event loop, and so the renewals too.
    if (stalls++ === 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1500);
    return invoked.call(this, kind, name, request);
  });
  const file = join(CONFORMANCE, "scenarios", "controller-decide-no-deadline.json");
  assert.equal(await runScenario(JSON.parse(readFileSync(file, "utf8")) as JsonMap, needRuntime(), true), undefined);
  assert.ok(stalls > 0);
});

test("a send the runtime stopped reading is not a failure", async () => {
  // After a connection fault the runtime stops reading and exits 0 (conformance/README.md), possibly
  // before it read the whole of the line that caused it, so the rest of a send step meets a closed
  // pipe: that is not the runner's failure, and the next step (closed) checks the exit. A process
  // that closes its input, waits a moment and exits stands in for the runtime: the first write fails
  // while it runs (EPIPE), the second once it has exited.
  const raw = RawConnection.start(process.execPath, ["-e", "require('node:fs').closeSync(0); setTimeout(() => {}, 500)"], tmpdir());
  try {
    await raw.write(Buffer.concat([Buffer.alloc(1 << 20, "x"), Buffer.from("\n")]));
    assert.equal(raw.inputBroken, true);
    assert.equal(await raw.exitCode(30_000), 0);
    await raw.write(Buffer.from("more\n"));
    assert.equal(await raw.closed(30_000), 0);
    assert.deepEqual(raw.buffer, []);
  } finally {
    await raw.close();
  }
});
