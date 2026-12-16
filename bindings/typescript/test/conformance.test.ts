// The TypeScript runner of the compatibility suite: every scenario of conformance/scenarios through
// the public API of this package (conformance/README.md, "Writing a runner").
//
// REINS_CONFORMANCE_ONLY=a,b runs only the scenarios whose names contain one of the substrings, and
// then writes no results file; REINS_CONFORMANCE_RESULTS=dir writes dir/typescript.json after an
// unfiltered run; REINS_RUNTIME names the runtime (see helpers.ts).

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";

import { VERSION } from "../src/index.ts";
import { type JsonMap, isObject } from "./conformance-patterns.ts";
import { knownFailure, runScenario } from "./conformance-runner.ts";
import { needRuntime, noRuntime } from "./helpers.ts";
import { repoRoot } from "./paths.ts";

const RUNNER = "typescript";
const CONFORMANCE = join(repoRoot, "conformance");
/** Scenarios that run at once. */
const PARALLEL = 8;

interface Verdict {
  name: string;
  digest: string;
  outcome: string;
  detail?: string;
  ms: number;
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
      .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
      .map(({ name, digest, outcome, detail }) => (detail === undefined ? { digest, name, outcome } : { detail, digest, name, outcome })),
    transports: ["pipes", "attach", "raw"],
    version: VERSION,
  };
  mkdirSync(directory, { recursive: true });
  writeFileSync(join(directory, `${RUNNER}.json`), `${JSON.stringify(report, null, 2)}\n`, "utf8");
}

test("conformance", { skip: noRuntime }, async (t) => {
  const runtime = needRuntime();
  const scenarios = loadScenarios();
  const verdicts: Verdict[] = [];
  const queue = [...scenarios];
  const worker = async () => {
    for (let next = queue.shift(); next !== undefined; next = queue.shift()) {
      const { doc, digest } = next;
      const started = Date.now();
      const name = String(doc["name"]);
      const failure = await runScenario(doc, runtime);
      const expected = knownFailure(doc, RUNNER);
      const verdict: Verdict = { name, digest, outcome: "passed", ms: Date.now() - started };
      if (failure !== undefined && expected) Object.assign(verdict, { outcome: "expected_failure", detail: failure });
      else if (failure !== undefined) Object.assign(verdict, { outcome: "failed", detail: failure });
      else if (expected) Object.assign(verdict, { outcome: "unexpected_pass", detail: "the scenario is marked expected_failure but passed" });
      verdicts.push(verdict);
    }
  };
  await Promise.all(Array.from({ length: PARALLEL }, worker));
  const directory = process.env["REINS_CONFORMANCE_RESULTS"] ?? "";
  if (directory !== "" && only().length === 0) writeResults(directory, verdicts);
  for (const verdict of [...verdicts].sort((a, b) => (a.name < b.name ? -1 : 1))) {
    await t.test(`${verdict.name} (${verdict.outcome} in ${verdict.ms} ms)`, () => {
      assert.ok(
        verdict.outcome !== "failed" && verdict.outcome !== "unexpected_pass",
        `${verdict.name}: ${verdict.outcome}: ${verdict.detail ?? ""}`,
      );
    });
  }
});
