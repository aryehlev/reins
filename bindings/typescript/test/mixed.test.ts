// Workers of different languages in one run: a TypeScript controller worker
// (test/workers/mixed-controller-worker.ts) whose run uses a Python tool worker
// (bindings/python/tests/workers/text_tool_worker.py) and the built-in workspace tools. The runtime
// starts both workers from the run's configuration; the host only starts the run and reads it.
//
// The Python worker imports reins from this checkout (bindings/python/src, through PYTHONPATH in
// its env). Without a python3 of 3.10 or later the test is skipped, saying why.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import { disposable, fromWorker, staticPolicy } from "../src/index.ts";
import { connect, noRuntime, step, tempDir } from "./helpers.ts";
import { packageDir, repoRoot } from "./paths.ts";

const controller = join(packageDir, "test", "workers", "mixed-controller-worker.ts");
const pythonSource = join(repoRoot, "bindings", "python", "src");
const textTool = join(repoRoot, "bindings", "python", "tests", "workers", "text_tool_worker.py");

/** The absolute path of a python3 that can run the Python binding, or why there is none. */
function findPython(): { path?: string; missing?: string } {
  if (!existsSync(textTool) || !existsSync(pythonSource)) return { missing: `the Python binding is not at ${pythonSource}` };
  try {
    const out = execFileSync("python3", ["-c", "import sys; print(sys.executable); print(sys.version_info >= (3, 10))"], {
      encoding: "utf8",
    });
    const [path, recent] = out.trim().split(/\r?\n/);
    if (recent !== "True") return { missing: "python3 is older than 3.10" };
    return { path: path! };
  } catch {
    return { missing: "python3 is not installed: the Python worker cannot run" };
  }
}

const python = findPython();
const skip = noRuntime || python.missing || false;

const NOTES = "remember the milk\nand the bread\n";

type Raw = Record<string, unknown>;

describe("workers of different languages in one run", { skip }, () => {
  test("a TypeScript controller worker uses a Python tool worker and the built-in tools", async (t) => {
    const { client, tracer } = await connect(t);
    const source = tempDir(t, "reins-ts-mixed-");
    writeFileSync(join(source, "notes.txt"), NOTES);
    const snapshot = await client.start(
      {
        task: { goal: "Count the notes.", input: { path: "notes.txt" }, workspace: disposable(source, "fs.read", "fs.write") },
        config: {
          controller: fromWorker("count_file", "tsctl"),
          tools: ["workspace.read", "workspace.write", "text.stats"],
          workers: {
            tsctl: { command: [process.execPath, controller] },
            pyw: { command: [python.path!, textTool], env: { PYTHONPATH: pythonSource } },
          },
          policy: staticPolicy("allow"),
          grants: ["fs.read", "fs.write"],
        },
      },
      step(),
    );
    const result = await client.wait(snapshot.run, { timeoutMs: 60_000, ...step() });
    const page = await client.events(snapshot.run, 0, { limit: 1000, ...step() });
    const events = page.events as unknown as Raw[];
    assert.equal(result.status, "completed", JSON.stringify({ result, last: events.at(-1) }));
    assert.deepEqual(result.output, { path: "notes.txt.stats", lines: 2, words: 6, served_by: "python", change: "added" });
    // The calls went to the built-in tools and to the Python worker, in this order.
    const called = events.filter((event) => event["type"] === "tool.started").map((event) => event["tool"]);
    assert.deepEqual(called, ["workspace.read", "text.stats", "workspace.write"]);
    const custom = events.filter((event) => event["type"] === "custom").map((event) => [event["name"], event["data"]]);
    assert.deepEqual(custom, [["x_mixed.counted", { path: "notes.txt", served_by: "python" }]]);
    // The Python tool's evidence was recorded for the revision it was produced for.
    const recorded = events
      .filter((event) => event["type"] === "evidence.recorded")
      .map((event) => {
        const evidence = event["evidence"] as { name: string; passed: boolean; summary?: string };
        return [evidence.name, evidence.passed, evidence.summary];
      });
    assert.deepEqual(recorded, [["stats", true, "2 lines, 6 words"]]);
    // The new file is the run's diff; the source directory is untouched (a disposable workspace).
    assert.equal(result.diffs.length, 1);
    assert.deepEqual(result.diffs[0]!.files?.map((change) => change.path), ["notes.txt.stats"]);
    const { content } = await client.readArtifact(snapshot.run, result.diffs[0]!.ref, step());
    assert.match(new TextDecoder().decode(content), /^\+2 6$/m);
    assert.equal(existsSync(join(source, "notes.txt.stats")), false);
    assert.equal(readFileSync(join(source, "notes.txt"), "utf8"), NOTES);
    tracer.check();
  });
});
