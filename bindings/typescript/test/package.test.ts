// The package as a consumer gets it: dist/ built with tsc (ESM and declarations), imported
// through node_modules by its name and subpath exports ("reins", "reins/worker", "reins/tools",
// "reins/coding"), type-checked by a consumer's tsc, a worker written against dist that answers
// hello, and the README's quick start (examples/quickstart.ts), which imports the package by its name:
// it runs here because dist/ is not there while the build above replaces it.

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";

import { noRuntime, runtimePath } from "./helpers.ts";
import { packageDir, repoRoot } from "./paths.ts";

const tsc = join(packageDir, "node_modules", "typescript", "bin", "tsc");
// npm is a batch file on Windows, which only a shell runs.
const windows = process.platform === "win32";
const npm = windows ? "npm.cmd" : "npm";
const consumer = mkdtempSync(join(tmpdir(), "reins-ts-consumer-"));

/** Why the quick start cannot run here, or false. */
function noQuickstart(): string | false {
  if (spawnSync("cargo", ["--version"], { stdio: "ignore" }).status !== 0) return "the example's check is `cargo test`, and there is no cargo";
  return noRuntime;
}

describe("the built package", () => {
  before(() => {
    // A file an earlier build left in dist/, for a source removed since: the package's own build (which
    // prepack runs) must not let it ship.
    mkdirSync(join(packageDir, "dist"), { recursive: true });
    writeFileSync(join(packageDir, "dist", "removed-since-the-last-build.js"), "export {};\n");
    execFileSync(npm, ["run", "--silent", "build"], { cwd: packageDir, stdio: ["ignore", "pipe", "pipe"], shell: windows });
    mkdirSync(join(consumer, "node_modules", "@types"), { recursive: true });
    symlinkSync(packageDir, join(consumer, "node_modules", "reins"), "junction");
    symlinkSync(join(packageDir, "node_modules", "@types", "node"), join(consumer, "node_modules", "@types", "node"), "junction");
    writeFileSync(join(consumer, "package.json"), JSON.stringify({ name: "consumer", private: true, type: "module" }));
  });
  after(() => rmSync(consumer, { recursive: true, force: true }));

  test("dist holds JavaScript and declarations for every export, with no TypeScript sources", () => {
    const manifest = JSON.parse(readFileSync(join(packageDir, "package.json"), "utf8")) as {
      exports: Record<string, { types: string; default: string } | string>;
      dependencies?: unknown;
      files: string[];
      license: string;
    };
    assert.equal(manifest.dependencies, undefined, "the package has no runtime dependencies");
    assert.deepEqual(manifest.files, ["dist", "README.md", "LICENSE"]);
    assert.equal(manifest.license, "Apache-2.0");
    assert.ok(readFileSync(join(packageDir, "LICENSE"), "utf8").includes("Apache License"), "the package carries the licence text");
    for (const [path, target] of Object.entries(manifest.exports)) {
      if (typeof target === "string") continue;
      assert.ok(existsSync(join(packageDir, target.types)), `${path}: ${target.types}`);
      assert.ok(existsSync(join(packageDir, target.default)), `${path}: ${target.default}`);
    }
    const walk = (dir: string): string[] =>
      readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
        entry.isDirectory() ? walk(join(dir, entry.name)) : [join(dir, entry.name).slice(packageDir.length + 1)],
      );
    const files = walk(join(packageDir, "dist"));
    assert.deepEqual(
      files.filter((file) => !file.endsWith(".js") && !file.endsWith(".d.ts")),
      [],
    );
    const sources = new Set(
      walk(join(packageDir, "src"))
        .filter((file) => file.endsWith(".ts"))
        .map((file) => file.slice("src/".length, -".ts".length)),
    );
    for (const file of files) {
      const module = file.slice("dist/".length).replace(/(\.d\.ts|\.js)$/, "");
      assert.ok(sources.has(module), `${file} has no source in src/: a stale build output would be packed`);
    }
    for (const file of files.filter((name) => name.endsWith(".js"))) {
      const text = readFileSync(join(packageDir, file), "utf8");
      assert.doesNotMatch(text, /from "\.{1,2}\/[^"]*\.ts"/, `${file} imports a .ts file`);
    }
  });

  test("npm pack holds dist, the README, the licence and package.json, and nothing else", () => {
    const output = execFileSync(npm, ["pack", "--dry-run", "--json", "--ignore-scripts"], { cwd: packageDir, shell: windows, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    const files = (JSON.parse(output) as { files: { path: string }[] }[])[0]!.files.map((file) => file.path);
    for (const needed of ["README.md", "LICENSE", "package.json", "dist/index.js", "dist/index.d.ts", "dist/worker.js", "dist/worker.d.ts", "dist/tools.js", "dist/coding.js"]) {
      assert.ok(files.includes(needed), `${needed} is not packed: ${files.join(" ")}`);
    }
    assert.deepEqual(
      files.filter((file) => !file.startsWith("dist/") && file !== "README.md" && file !== "LICENSE" && file !== "package.json"),
      [],
    );
  });

  test("the quick start prints what the README shows", { skip: noQuickstart() }, () => {
    const env: NodeJS.ProcessEnv = { ...process.env, REINS_RUNTIME: runtimePath };
    // The runtime of the repository is the one the example finds by itself, as a newcomer runs it.
    const built = join(repoRoot, "target", "debug", windows ? "reins-runtime.exe" : "reins-runtime");
    if (runtimePath === built) delete env["REINS_RUNTIME"];
    const done = spawnSync(process.execPath, ["examples/quickstart.ts"], { cwd: packageDir, env, encoding: "utf8", timeout: 240_000 });
    assert.equal(done.status, 0, done.stderr);
    const lines = (text: string) => text.replaceAll("\r\n", "\n").replace(/in \d+\.\d s/g, "in N s").trimEnd().split("\n");
    const readme = readFileSync(join(packageDir, "README.md"), "utf8").replaceAll("\r\n", "\n");
    const shown = /^```text\n(check:[^]*?)^```/m.exec(readme);
    assert.ok(shown, "the README shows the output");
    const expected = lines(shown[1]!);
    const printed = lines(done.stdout);
    assert.deepEqual(printed.slice(0, expected.length), expected);
    assert.ok(printed.includes("    a + b") && !printed.includes("    a - b"), `the diff was applied to the project:\n${done.stdout}`);
  });

  test("the quick start takes a project by a relative path, and one that needs no change", { skip: noQuickstart() }, () => {
    // The definitions of the example, and another program.
    const source = readFileSync(join(packageDir, "examples", "quickstart.ts"), "utf8").replaceAll("\r\n", "\n");
    const end = source.indexOf('\nprocess.env["REINS_RUNTIME"]');
    assert.ok(end > 0);
    writeFileSync(
      join(consumer, "quickstart.ts"),
      `${source.slice(0, end)}
async function fix(project: string, files: Record<string, string>, model: reins.ModelBinding): Promise<Record<string, string>> {
  mkdirSync(join(project, "src"), { recursive: true });
  for (const [path, text] of Object.entries(files)) writeFileSync(join(project, path), text);
  await fixTests(project, model);
  return Object.fromEntries(Object.keys(files).map((path) => [path, readFileSync(join(project, path), "utf8")]));
}
const repaired = { ...FILES, "src/lib.rs": FILES["src/lib.rs"].replace("a - b", "a + b") };
const after = await fix("path/to/project", FILES, reins.servedModel("scripted", scriptedModel));
assert.equal(after["src/lib.rs"], repaired["src/lib.rs"]);

// As Cargo writes it. Cargo rewrites any other lock file, which is a change.
repaired["Cargo.lock"] = "# This file is automatically @generated by Cargo.\\n# It is not intended for manual editing.\\n" + FILES["Cargo.lock"];
const usage = { input_tokens: 0, output_tokens: 0 };
const nothing = reins.servedModel("scripted", () => ({ text: "Nothing to do.", tool_calls: [], stop: "end", usage }));
assert.deepEqual(await fix("path/to/repaired", repaired, nothing), repaired);
`.replace('import { mkdirSync', 'import assert from "node:assert/strict";\nimport { mkdirSync'),
    );
    const env = { ...process.env, REINS_RUNTIME: runtimePath };
    const done = spawnSync(process.execPath, ["quickstart.ts"], { cwd: consumer, env, encoding: "utf8", timeout: 240_000 });
    assert.equal(done.status, 0, done.stderr);
    assert.equal(done.stdout.match(/^result:  completed$/gm)?.length, 2, done.stdout);
  });

  test("the README links to the repository with absolute links, because the package page has no repository around it", () => {
    const links = [...readFileSync(join(packageDir, "README.md"), "utf8").matchAll(/\]\(([^)\s]+)\)/g)].map((match) => match[1]!);
    assert.ok(links.length > 0);
    assert.deepEqual(links.filter((link) => !/^(https:\/\/|#)/.test(link)), []);
  });

  test("a consumer imports the package by name and its subpath exports", () => {
    writeFileSync(
      join(consumer, "imports.mjs"),
      `import * as reins from "reins";
import { serve } from "reins/worker";
import * as tools from "reins/tools";
import * as coding from "reins/coding";
const agent = new reins.Agent({ tools: tools.editing(), loop: coding.repair({ maxRepairs: 1 }), verify: coding.requireEvidence("tests") });
console.log(JSON.stringify({
  serve: typeof serve,
  client: typeof reins.Client.connect,
  script: typeof reins.script,
  error: new reins.ReinsError("not_found", "x").code,
  codes: reins.Code.NotFound,
  config: agent.runConfig(),
}));
`,
    );
    const output = execFileSync(process.execPath, ["imports.mjs"], { cwd: consumer, encoding: "utf8" });
    const value = JSON.parse(output) as Record<string, unknown>;
    assert.equal(value["serve"], "function");
    assert.equal(value["client"], "function");
    assert.equal(value["script"], "function");
    assert.equal(value["error"], "not_found");
    assert.equal(value["codes"], "not_found");
    assert.deepEqual((value["config"] as { controller: unknown }).controller, {
      kind: "builtin",
      name: "coding.repair",
      options: { max_repairs: 1, checks: ["tests"] },
    });
  });

  test("a consumer's tsc type-checks against the declarations", () => {
    writeFileSync(
      join(consumer, "consumer.ts"),
      `import { Agent, type ChatOutput, type ModelCall, ReinsError, script, servedModel, staticPolicy, tool } from "reins";
import { serve, type ServeOptions } from "reins/worker";
import * as tools from "reins/tools";
import * as coding from "reins/coding";

const lint = tool({ name: "lint", description: "Lint.", effects: ["fs.read"] }, async (call) => ({ value: { run: call.run } }));
const controller = script(async (ctx) => {
  const reply = await ctx.model("coder", { messages: [] });
  const linted = await ctx.tool("lint", {});
  if (linted.evidence === null) return ctx.blocked("no evidence", { reply });
  return ctx.success({ linted: linted.value });
});
const model = (call: ModelCall): ChatOutput => ({ text: call.role, tool_calls: [], stop: "end", usage: { input_tokens: 0, output_tokens: 0 } });
export const agent: Agent = new Agent({
  model: servedModel("local", model),
  tools: tools.combine(tools.readOnly(), tools.host(lint)),
  loop: coding.review({ maxCorrections: 1 }),
  policy: staticPolicy("allow"),
});
export const options: ServeOptions = { controllers: { controller }, tools: [lint], graceMs: 10 };
export const started: (options?: ServeOptions) => Promise<boolean> = serve;
export const code: string = new ReinsError("x_mine", "m").code;
`,
    );
    writeFileSync(
      join(consumer, "tsconfig.json"),
      JSON.stringify({
        compilerOptions: {
          target: "es2023",
          lib: ["es2024", "esnext.disposable"],
          module: "nodenext",
          moduleResolution: "nodenext",
          types: ["node"],
          strict: true,
          noEmit: true,
          skipLibCheck: false,
        },
        files: ["consumer.ts"],
      }),
    );
    const result = spawnSync(process.execPath, [tsc, "-p", "tsconfig.json"], { cwd: consumer, encoding: "utf8" });
    assert.equal(result.status, 0, `tsc failed:\n${result.stdout}${result.stderr}`);
  });

  test("a worker written against dist answers hello and exits at the end of its input", () => {
    writeFileSync(
      join(consumer, "worker.mjs"),
      `import { tool } from "reins";
import { serve } from "reins/worker";
const ping = tool({ name: "ping", description: "Pong.", effects: [] }, () => ({ value: "pong" }));
await serve({ tools: [ping], name: "dist-worker" });
`,
    );
    const input =
      JSON.stringify({ v: 1, op: "hello", id: "hello", protocol: { min: 1, max: 1 }, runtime: { name: "t", version: "0" }, capabilities: [] }) +
      "\n" +
      JSON.stringify({ v: 1, op: "invoke", id: "c1", capability: "tool:ping", run: "r", args: {}, deadline_ms: 1000 }) +
      "\n";
    const result = spawnSync(process.execPath, ["worker.mjs"], { cwd: consumer, input, encoding: "utf8", timeout: 20_000 });
    assert.equal(result.status, 0, result.stderr);
    const lines = result.stdout.trimEnd().split("\n").map((line) => JSON.parse(line) as Record<string, unknown>);
    assert.deepEqual(lines[0], {
      v: 1,
      id: "hello",
      result: {
        protocol: 1,
        worker: { name: "dist-worker", version: "0.1.0" },
        capabilities: ["model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit", "children", "verify", "workspaces", "budget", "deadline", "run_info"],
        provides: { tools: [{ name: "ping", description: "Pong.", input_schema: { type: "object" }, effects: [], idempotent: false }] },
      },
    });
    assert.deepEqual(lines[1], { v: 1, id: "c1", value: "pong" });
  });
});
