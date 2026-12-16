// The exit test of weeks 6-8 (plan, section 6): a coding loop, a reviewer and a migration harness
// through the same public API (Agent) on the same runtime, then the coding loop again with its
// provider replaced and with a tool replaced, the loop's configuration otherwise unchanged and the
// same outcomes asserted.
//
// One runtime process serves every run, through one connection:
//
// * coding.repair fixes a failing unit test in a disposable repository, with the built-in replay
//   provider (settings models.replay, a recording in file order) and the built-in check tool
//   running the check profile "unit" of the runtime's settings;
// * coding.review reviews that run's diff with another replay provider and the read-only tools;
// * the migration harness is a script controller of this host (portSlug): a reduced
//   examples/port that ports a POSIX shell script to a JavaScript module, with a host-served
//   editor model and two small host tools, capture and parity;
// * the provider is replaced by a scripted provider served by this host;
// * the tool is replaced by a host-served "unit" tool instead of the built-in check: the loop's
//   check "unit" resolves to the tool named "unit" when the run has one, so the loop's options
//   stay the same.
//
// No network, no credentials: every model is a recording or a script of this file. The unit tests
// of the repository are run with Node's test runner.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import {
  Agent,
  type ChatOutput,
  Client,
  type ModelCall,
  type ProposedCall,
  type Run,
  type RunResult,
  type ScriptContext,
  ReinsError,
  chatRequest,
  disposable,
  hostLoop,
  replay,
  script,
  servedModel,
  staticPolicy,
  tool,
} from "../src/index.ts";
import * as coding from "../src/coding.ts";
import * as tools from "../src/tools.ts";
import { Tracer, needRuntime, noRuntime, tempDir } from "./helpers.ts";

const UNIT_ARGV = [process.execPath, "--test", "--test-reporter=dot"];

const BROKEN_CALC = "export function add(a, b) {\n  return a - b;\n}\n";
const TEST_CALC = `import assert from "node:assert/strict";
import { test } from "node:test";

import { add } from "./calc.mjs";

test("add adds", () => {
  assert.equal(add(2, 3), 5);
});
`;
const FIX_CALC = `--- a/calc.mjs
+++ b/calc.mjs
@@ -1,3 +1,3 @@
 export function add(a, b) {
-  return a - b;
+  return a + b;
 }
`;
const FINDING = {
  path: "calc.mjs",
  line: 2,
  severity: "major",
  title: "add() subtracted its arguments",
  detail: "The body returned a - b; the change makes it return a + b, which calc.test.mjs expects.",
};

// The legacy program of the migration: the slug of its input (POSIX sh and tr).
const LEGACY_SLUG = `#!/bin/sh
# Prints the slug of standard input: letters and digits lower-cased, every other run of characters one dash,
# no dash at either end.
s=$(tr 'A-Z' 'a-z' | tr -cs 'a-z0-9' '-')
s=\${s#-}
s=\${s%-}
printf '%s\\n' "$s"
`;
const SKELETON_BODY = "  return text;";
const SLUG_SKELETON = (body: string): string =>
  [
    "// The port of legacy/slug.sh. It starts as the identity; the editor rewrites slug().",
    'import { readFileSync } from "node:fs";',
    "",
    "export function slug(text) {",
    body,
    "}",
    "",
    'process.stdout.write(slug(readFileSync(0, "utf8")) + "\\n");',
    "",
  ].join("\n");
// The editor's first attempt keeps punctuation; its second, given the smallest mismatch, is right.
const FIRST_BODY = '  return text.toLowerCase().split(/\\s+/).filter(Boolean).join("-");';
const SECOND_BODY = '  return text.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");';
const CORPUS: Record<string, string> = {
  "a-title.txt": "Hello, World!\n",
  "b-spaces.txt": "  Many   spaces here  \n",
  "c-mixed.txt": "Rust & Go: 2 languages\n",
  "d-plain.txt": "plain\n",
};

/** The patch that replaces the body of slug() (line 5 of the skeleton). */
function patchOf(body: string): string {
  return [
    "--- a/port/slug.mjs",
    "+++ b/port/slug.mjs",
    "@@ -4,3 +4,3 @@",
    " export function slug(text) {",
    `-${SKELETON_BODY}`,
    `+${body}`,
    " }",
    "",
  ].join("\n");
}

const usage = { input_tokens: 100, output_tokens: 20 };

function chatValue(text: string, calls: ProposedCall[] = []): ChatOutput {
  return { text, tool_calls: calls, stop: calls.length > 0 ? "tool_calls" : "end", usage };
}

/** A replay file answered in file order (sequential: keys are not looked up). */
function recording(path: string, provider: string, role: string, values: ChatOutput[]): void {
  const lines = values.map((value, index) => JSON.stringify({ v: 1, key: `sha256:${provider}-${index}`, role, provider, args: {}, value }));
  writeFileSync(path, lines.join("\n") + "\n");
}

const patchThenEnd = (): ChatOutput[] => [
  chatValue("", [{ id: "toolu_1", name: tools.APPLY_PATCH, args: { patch: FIX_CALC } }]),
  chatValue("Fixed add."),
];

let coderCalls = 0;
/**
 * The replacement provider: the same answers as the recording, chosen from the conversation (a
 * patch while no assistant turn exists, then the end of the turn), so it is deterministic whatever
 * runs before.
 */
function scriptedCoder(call: ModelCall): ChatOutput {
  coderCalls++;
  const request = chatRequest(call);
  if (request.messages.some((message) => message.role === "assistant")) return chatValue("Fixed add.");
  return patchThenEnd()[0]!;
}

/** The migration's editor: answers propose_patch with the first attempt, or the second when given feedback. */
const editorRequests: { attempt: number; feedback: { name: string } | null }[] = [];
function scriptedEditor(call: ModelCall): ChatOutput {
  const content = chatRequest(call).messages[0]!.content;
  const fields = JSON.parse(typeof content === "string" ? content : content.map((block) => ("text" in block ? block.text : "")).join(""));
  editorRequests.push(fields);
  const body = fields.feedback === null ? FIRST_BODY : SECOND_BODY;
  return { ...chatValue("", [{ id: `edit_${fields.attempt}`, name: "propose_patch", args: { patch: patchOf(body) } }]), usage: { input_tokens: 50, output_tokens: 50 } };
}

/** The workspace directory of a host tool's call. */
function rootOf(call: { workspace?: { root?: string } }): string {
  const root = call.workspace?.root;
  if (root === undefined || root === "") throw new ReinsError("tool_failed", "the call has no workspace directory");
  return root;
}

function runCase(argv: string[], cwd: string, input: Buffer): { stdout: string; exit_code: number } {
  const done = spawnSync(argv[0]!, argv.slice(1), { cwd, input, env: { PATH: process.env["PATH"] ?? "/usr/bin:/bin", LC_ALL: "C" }, timeout: 20_000 });
  return { stdout: done.stdout?.toString("utf8") ?? "", exit_code: done.status ?? -1 };
}

function corpus(root: string): string[] {
  return Object.keys(CORPUS)
    .sort()
    .map((name) => join(root, "corpus", name));
}

/** capture: runs legacy/slug.sh over corpus/ and returns the baseline. */
const capture = tool(
  { name: "capture", description: "Runs legacy/slug.sh over every file of corpus/.", input_schema: { type: "object" }, effects: ["fs.read", "exec"], idempotent: true },
  (call) => {
    const root = rootOf(call);
    const cases = corpus(root).map((path) => ({ name: path.slice(path.lastIndexOf("/") + 1), ...runCase(["sh", "legacy/slug.sh"], root, readFileSync(path)) }));
    return { value: { cases } };
  },
);

interface Case {
  name: string;
  stdout: string;
  exit_code: number;
}

/** parity: runs port/slug.mjs over corpus/ and compares its output with the baseline. */
const parity = tool(
  {
    name: "parity",
    description: "Runs port/slug.mjs over corpus/ and compares its output with the baseline.",
    input_schema: { type: "object", properties: { baseline: { type: "object" } }, required: ["baseline"] },
    effects: ["fs.read", "exec"],
    idempotent: true,
  },
  (call) => {
    const root = rootOf(call);
    const want = new Map(((call.args as unknown as { baseline: { cases: Case[] } }).baseline.cases ?? []).map((item) => [item.name, item]));
    const mismatches = [];
    for (const path of corpus(root)) {
      const name = path.slice(path.lastIndexOf("/") + 1);
      const input = readFileSync(path);
      const got = runCase([process.execPath, "port/slug.mjs"], root, input);
      const expected = want.get(name);
      if (expected === undefined || expected.stdout !== got.stdout || expected.exit_code !== got.exit_code) {
        mismatches.push({ name, bytes: input.length, input: input.toString("utf8"), want: expected?.stdout ?? null, got: got.stdout });
      }
    }
    const passed = mismatches.length === 0;
    const smallest = [...mismatches].sort((a, b) => a.bytes - b.bytes || a.name.localeCompare(b.name))[0] ?? null;
    const summary = passed ? `${want.size} cases match` : `${mismatches.length} of ${want.size} cases differ`;
    return { value: { passed, summary, mismatches: mismatches.length, smallest_mismatch: smallest }, evidence: [{ name: "parity", passed, summary }] };
  },
);

/** The migration harness: capture the legacy behaviour, then let the editor propose a port until parity. */
const portSlug = script(async (ctx: ScriptContext) => {
  const baseline = await ctx.tool("capture", {});
  let feedback: unknown = null;
  for (const attempt of [1, 2, 3]) {
    const proposal = (await ctx.ask("editor", "propose_patch", { attempt, feedback })) as { patch: string };
    const trial = await ctx.workspace.trial(proposal);
    const report = (await trial.tool("parity", { baseline })).value as { passed: boolean; summary: string; mismatches: number; smallest_mismatch: unknown };
    await ctx.emit("parity.checked", { attempt, passed: report.passed, mismatches: report.mismatches });
    if (report.passed) return ctx.success({ diff: trial.diff, attempts: attempt, parity: report.summary });
    feedback = report.smallest_mismatch;
  }
  return ctx.blocked("parity_failed", { evidence: feedback });
});

const unitCalls: string[] = [];
/** The replacement for the built-in check: the same command, served by this host. */
const unit = tool(
  { name: "unit", description: "Runs the unit tests of the workspace.", input_schema: { type: "object" }, effects: ["fs.read", "exec"] },
  (call) => {
    const root = rootOf(call);
    unitCalls.push(root);
    const done = spawnSync(UNIT_ARGV[0]!, UNIT_ARGV.slice(1), { cwd: root, encoding: "utf8", timeout: 60_000 });
    const passed = done.status === 0;
    return {
      value: { exit_code: done.status, stdout_tail: (done.stdout ?? "").slice(-2000), stderr_tail: (done.stderr ?? "").slice(-2000) },
      evidence: [{ name: "unit", passed, summary: `host unit tests ${passed ? "pass" : "fail"}` }],
    };
  },
);

function makeRepo(root: string): string {
  mkdirSync(root);
  writeFileSync(join(root, "calc.mjs"), BROKEN_CALC);
  writeFileSync(join(root, "calc.test.mjs"), TEST_CALC);
  return root;
}

function makePort(root: string): string {
  for (const dir of ["legacy", "port", "corpus"]) mkdirSync(join(root, dir), { recursive: true });
  writeFileSync(join(root, "legacy", "slug.sh"), LEGACY_SLUG);
  writeFileSync(join(root, "port", "slug.mjs"), SLUG_SKELETON(SKELETON_BODY));
  for (const [name, text] of Object.entries(CORPUS)) writeFileSync(join(root, "corpus", name), text);
  return root;
}

type Raw = Record<string, unknown>;

async function eventsOf(run: Run): Promise<Raw[]> {
  return (await run.events(0, { limit: 1000 })).events as unknown as Raw[];
}

async function settled(run: Run): Promise<RunResult> {
  const result = await run.wait({ timeoutMs: 120_000 });
  if (result.status !== "completed") {
    const events = await eventsOf(run);
    assert.fail(`${JSON.stringify(result)}\n${events.map((event) => event["type"]).join(" ")}\n${JSON.stringify(events.at(-1))}`);
  }
  return result;
}

async function toolsCalled(run: Run): Promise<unknown[]> {
  return (await eventsOf(run)).filter((event) => event["type"] === "tool.started").map((event) => event["tool"]);
}

/** What a repair run achieved, in the terms the test compares across providers and tools. */
async function repairOutcome(agent: Agent, repo: string): Promise<Record<string, unknown>> {
  const run = await agent.start({ goal: "Make the unit tests pass.", workspace: disposable(repo, "fs.read", "fs.write", "exec") });
  const result = await settled(run);
  const { content, artifact } = await run.readArtifact(result.diffs[0]!.ref);
  assert.equal(artifact.kind, "diff");
  const diff = new TextDecoder().decode(content);
  assert.equal(readFileSync(join(repo, "calc.mjs"), "utf8"), BROKEN_CALC, "a disposable workspace leaves the repository as it was");
  const output = result.output as { summary: string; attempts: number; checks: { name: string; passed: boolean }[] };
  return {
    status: result.status,
    summary: output.summary,
    attempts: output.attempts,
    checks: output.checks.map((check) => [check.name, check.passed]),
    files: result.diffs.flatMap((item) => (item.files ?? []).map((change) => change.path)),
    fixed: diff.includes("+  return a + b;") && diff.includes("-  return a - b;"),
    evidence: [...new Set(result.evidence.filter((item) => item.passed).map((item) => item.name))].sort(),
    tools: await toolsCalled(run),
    diff,
  };
}

describe("the exit test of weeks 6-8", { skip: noRuntime }, () => {
  test("a coding loop, a reviewer and a migration harness on one runtime; a provider and a tool replaced", async (t) => {
    const dir = tempDir(t, "reins-ts-exit-");
    recording(join(dir, "coder.jsonl"), "replay-coder", "coder", [...patchThenEnd(), ...patchThenEnd()]);
    const reviewCall = { id: "toolu_r1", name: "review.submit", args: { summary: "The change fixes add().", findings: [FINDING] } };
    recording(join(dir, "reviewer.jsonl"), "replay-reviewer", "reviewer", [chatValue("", [reviewCall])]);
    const settings = join(dir, "settings.json");
    writeFileSync(
      settings,
      JSON.stringify({
        models: {
          replay: {
            "replay-coder": { file: join(dir, "coder.jsonl"), sequential: true },
            "replay-reviewer": { file: join(dir, "reviewer.jsonl"), sequential: true },
          },
        },
        tools: { checks: { detect: "off", profiles: [{ name: "unit", argv: UNIT_ARGV }] } },
      }),
    );
    const tracer = new Tracer();
    const client = await Client.connect({
      runtime: needRuntime(),
      settings,
      stateDir: join(dir, "state"),
      controllers: { port: portSlug },
      tools: [unit, capture, parity],
      models: { "scripted-coder": scriptedCoder, "scripted-editor": scriptedEditor },
      trace: tracer.trace,
      log: (message) => t.diagnostic(message),
      signal: AbortSignal.timeout(30_000),
    });
    t.after(() => client.close());
    const policy = staticPolicy("allow");
    const loop = coding.repair({ maxRepairs: 1, maxTurns: 6 });
    const gate = coding.requireEvidence("unit");

    // 1. The default coding loop, with the built-in replay provider and the built-in check.
    const repair = new Agent({ client, model: replay("replay-coder"), tools: tools.editing(), loop, verify: gate, policy, grants: tools.grants(tools.editing()) });
    const first = await repairOutcome(repair, makeRepo(join(dir, "repo1")));
    assert.deepEqual(
      { ...first, tools: undefined, diff: undefined },
      { status: "completed", summary: "Fixed add.", attempts: 1, checks: [["unit", true]], files: ["calc.mjs"], fixed: true, evidence: ["unit"], tools: undefined, diff: undefined },
    );
    assert.deepEqual(first["tools"], ["check", tools.APPLY_PATCH, "check"]);

    // 2. The read-only reviewer reviews that diff.
    const reviewer = new Agent({
      client,
      model: replay("replay-reviewer"),
      tools: tools.readOnly(),
      loop: coding.review({ maxCorrections: 1, offerTools: [tools.READ, tools.LIST, tools.SEARCH], maxTurns: 4 }),
      policy,
      grants: ["fs.read"],
    });
    const reviewed = await reviewer.start({
      goal: "Review the change to add().",
      input: { changes: first["diff"] },
      workspace: disposable(makeRepo(join(dir, "review")), "fs.read"),
    });
    const review = await settled(reviewed);
    assert.deepEqual(review.output, { summary: "The change fixes add().", findings: [FINDING], unverified: [] });
    assert.deepEqual(review.diffs, []);
    assert.deepEqual(await toolsCalled(reviewed), [tools.READ]);

    // 3. The migration harness: a script controller of this host, small host parity tools, a served editor.
    const harnessTools = tools.combine(tools.builtin(tools.FORK, tools.APPLY_PATCH), tools.host(capture, parity));
    const migration = new Agent({
      client,
      models: { editor: servedModel("scripted-editor", scriptedEditor) },
      tools: harnessTools,
      loop: hostLoop("port", portSlug),
      policy,
      grants: ["fs.read", "fs.write", "exec"],
    });
    const portRoot = makePort(join(dir, "port"));
    const ported = await migration.start({ goal: "Port legacy/slug.sh to port/slug.mjs.", workspace: disposable(portRoot, "fs.read", "fs.write", "exec") });
    const portedResult = await settled(ported);
    assert.deepEqual(portedResult.output, { diff: { workspace: (portedResult.output as { diff: { workspace: string } }).diff.workspace }, attempts: 2, parity: "4 cases match" });
    const checked = (await eventsOf(ported)).filter((event) => event["type"] === "custom" && event["name"] === "parity.checked").map((event) => event["data"]);
    assert.deepEqual(checked, [
      { attempt: 1, passed: false, mismatches: 2 },
      { attempt: 2, passed: true, mismatches: 0 },
    ]);
    assert.deepEqual(editorRequests.map((request) => request.feedback && request.feedback.name), [null, "a-title.txt"]);
    assert.deepEqual(portedResult.diffs.flatMap((item) => (item.files ?? []).map((change) => change.path)), ["port/slug.mjs"]);
    const portDiff = new TextDecoder().decode((await ported.readArtifact(portedResult.diffs[0]!.ref)).content);
    assert.ok(portDiff.includes(`+${SECOND_BODY}`), portDiff);
    assert.ok(portedResult.evidence.some((item) => item.name === "parity" && item.passed));
    assert.equal(readFileSync(join(portRoot, "port", "slug.mjs"), "utf8"), SLUG_SKELETON(SKELETON_BODY));

    // 4. The provider replaced: a scripted provider served by this host, the rest unchanged.
    const served = new Agent({ client, model: servedModel("scripted-coder", scriptedCoder), tools: tools.editing(), loop, verify: gate, policy, grants: tools.grants(tools.editing()) });
    const second = await repairOutcome(served, makeRepo(join(dir, "repo2")));
    assert.equal(coderCalls, 2);
    assert.deepEqual(second, first);

    // 5. A tool replaced: the host's unit tool instead of the built-in check, the provider as in 1.
    const replacedTools = tools.combine(tools.readOnly(), tools.builtin(tools.WRITE, tools.APPLY_PATCH), tools.host(unit));
    const hosted = new Agent({ client, model: replay("replay-coder"), tools: replacedTools, loop, verify: gate, policy, grants: tools.grants(replacedTools) });
    const third = await repairOutcome(hosted, makeRepo(join(dir, "repo3")));
    assert.equal(unitCalls.length, 2);
    assert.deepEqual(third["tools"], ["unit", tools.APPLY_PATCH, "unit"]);
    assert.deepEqual({ ...third, tools: first["tools"] }, first);

    // The loop's configuration is the same in the three repair agents: only the provider or the tool changed.
    const configs = [repair, served, hosted].map((agent) => agent.runConfig());
    assert.deepEqual(configs[1]!.controller, configs[0]!.controller);
    assert.deepEqual(configs[2]!.controller, configs[0]!.controller);
    assert.deepEqual(configs[0]!.controller.options?.["checks"], ["unit"]);
    assert.deepEqual(configs[1]!.verify, configs[0]!.verify);
    assert.deepEqual(configs[2]!.verify, configs[0]!.verify);
    assert.deepEqual(configs.map((config) => config.models?.["coder"]?.provider), ["replay-coder", "scripted-coder", "replay-coder"]);
    assert.ok(configs[0]!.tools?.includes("check") && !configs[2]!.tools?.includes("check") && configs[2]!.tools?.includes("unit"));
    tracer.check();
  });
});
