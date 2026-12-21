// Script helpers of revision 1.4: the run information of a decide request (never journaled),
// structured model calls (the Rust reference's ctx.structured, journal fixture
// echo-structured.jsonl) and trials that discard their fork at their end when the run has the tool
// workspace.discard (P7). The TypeScript port of bindings/python/tests/test_script_helpers.py.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import {
  type Decision,
  type Outcome,
  ReinsError,
  SCRIPT_CAPABILITIES,
  type ScriptContext,
  ScriptController,
  ScriptErrorReason,
  decideCall,
  script,
  scriptErrorReason,
} from "../src/index.ts";
import { type Tree, type TreeObject, canonical, parseTree, stringify } from "../src/json.ts";
import { haveProtocol, protocolDir } from "./paths.ts";

const skip = haveProtocol ? false : "the protocol directory is not next to the package";
const JOURNAL = join(protocolDir, "fixtures", "journal");

const USAGE = { input_tokens: 1, output_tokens: 1 };
const PLAN_SCHEMA = {
  type: "object",
  properties: { risk: { enum: ["low", "high"] }, steps: { type: "array", items: { type: "string" } } },
  required: ["risk", "steps"],
};
const DISCARD_TOOL = { name: "workspace.discard", description: "discard a fork", effects: ["fs.write"] };
const RUN_INFO = { tools: [DISCARD_TOOL], models: [{ role: "coder", features: ["structured"] }], grants: ["fs.write"] };

/** A plain JSON value (ordinary prototypes), for deepEqual against literals. */
function plain(value: unknown): any {
  return JSON.parse(stringify(value));
}

/** One decide request, through its wire form. */
function decide(controller: ScriptController, state: unknown, event: unknown, input: unknown = null, runInfo?: unknown): Promise<Decision> {
  const message: Record<string, unknown> = { v: 1, op: "decide", id: "run_1/1", run: "run_1", input, state, event };
  if (runInfo !== undefined) message["run_info"] = runInfo;
  return controller.decide(decideCall(parseTree(stringify(message)).value as TreeObject));
}

function digest(value: unknown): string {
  return "sha256:" + createHash("sha256").update(canonical(value), "utf8").digest("hex");
}

/** The error a decide call failed with. */
async function decideError(promise: Promise<Decision>): Promise<ReinsError> {
  try {
    await promise;
  } catch (error) {
    assert.ok(error instanceof ReinsError, String(error));
    return error;
  }
  assert.fail("the decide call did not fail");
}

describe("run information", () => {
  test("the script reads it and never journals it", async () => {
    const seen: unknown[] = [];
    const controller = script(async (ctx) => {
      seen.push([ctx.runInfo !== undefined, ctx.tools.map((spec) => spec.name), ctx.verifyRequire, ctx.features("coder"), ctx.features("other")]);
      await ctx.tool("lint");
      return ctx.success(null);
    });
    const info = { ...RUN_INFO, verify: { require: ["tests"] }, options: { depth: 2 } };
    const first = await decide(controller, {}, { type: "start" }, null, info);
    assert.deepEqual(seen.at(-1), [true, ["workspace.discard"], ["tests"], ["structured"], undefined]);
    assert.ok(!stringify(first.state).includes("run_info"));
    // The next request carries none (a recovery may do that): the journal continues.
    const second = await decide(controller, first.state, { type: "tool", name: "lint", value: null });
    assert.equal(second.action.type, "finish");
    assert.deepEqual(seen.at(-1), [false, [], [], undefined, undefined]);
    assert.ok(SCRIPT_CAPABILITIES.includes("run_info"));
  });

  test("a decide call reads it from the fixture", { skip }, () => {
    const fixture = parseTree(readFileSync(join(protocolDir, "fixtures", "valid", "controller", "DecideRequest", "run-info.json"), "utf8")).value as TreeObject;
    const call = decideCall(fixture);
    assert.deepEqual(plain(call.runInfo), plain(fixture["run_info"]));
    const without = Object.assign(Object.create(null) as TreeObject, fixture);
    delete without["run_info"];
    assert.equal(decideCall(without).runInfo, undefined);
    // A run_info that is not an object is not run information.
    const odd = Object.assign(Object.create(null) as TreeObject, fixture, { run_info: "tools" });
    assert.equal(decideCall(odd).runInfo, undefined);
  });
});

async function structuredScript(ctx: ScriptContext): Promise<Outcome> {
  const plan = (await ctx.structured("planner", "plan", { title: "Rename parse to read", files: ["src/lib.rs", "src/main.rs"] }, PLAN_SCHEMA)) as {
    risk: string;
  };
  let verdict: unknown;
  try {
    verdict = await ctx.structured("reviewer", "verdict", { risk: plan.risk }, { type: "boolean" });
  } catch (error) {
    if (!(error instanceof ReinsError)) throw error;
    verdict = { code: error.code, reason: error.data?.["reason"] };
  }
  return ctx.success({ plan, verdict });
}

describe("structured calls", () => {
  test("match the journal fixture echo-structured.jsonl and digest case 19", { skip }, async () => {
    const lines = readFileSync(join(JOURNAL, "echo-structured.jsonl"), "utf8").split("\n").filter((line) => line !== "");
    assert.equal(lines.length, 3);
    const controller = script(structuredScript);
    for (const [index, line] of lines.entries()) {
      const exchange = parseTree(line).value as TreeObject;
      const reply = exchange["reply"] as TreeObject;
      const decision = await controller.decide(decideCall(exchange["request"] as TreeObject));
      assert.equal(canonical(decision.state), canonical(reply["state"]), `line ${index + 1}: the state`);
      if (decision.action.type !== "finish") {
        assert.equal(canonical(decision.action), canonical(reply["action"]), `line ${index + 1}: the action`);
        continue;
      }
      assert.deepEqual(plain(decision.action).output, {
        plan: { risk: "low", steps: ["rename", "test"] },
        verdict: { code: "validation_failed", reason: "unsupported_feature" },
      });
    }
    const cases = parseTree(readFileSync(join(JOURNAL, "args-digests.json"), "utf8")).value as TreeObject[];
    const found = cases.find((item) => {
      const args = item["args"];
      return typeof args === "object" && args !== null && !Array.isArray(args) && Object.hasOwn(args, "structured");
    });
    assert.ok(found !== undefined, "args-digests.json has the structured case");
    assert.equal(found["digest"], "sha256:c1ccd189ac6fb017149d24c93a289aaf3df5f82b673a50934a6ce88e0a173a29");
    const first = ((parseTree(lines[0]!).value as TreeObject)["reply"] as TreeObject)["action"] as TreeObject;
    assert.equal(canonical(first["args"]), canonical(found["args"]));
    assert.equal(digest(first["args"]), found["digest"]);
  });

  const outputs: [string, Record<string, unknown>, unknown][] = [
    ["absent", { text: "low risk", tool_calls: [], stop: "end", usage: USAGE }, "no_structured_output"],
    ["null", { text: "", tool_calls: [], stop: "end", usage: USAGE, structured: null }, "no_structured_output"],
    ["false", { text: "", tool_calls: [], stop: "end", usage: USAGE, structured: false }, { value: false }],
    ["0", { text: "", tool_calls: [], stop: "end", usage: USAGE, structured: 0 }, { value: 0 }],
  ];
  for (const [label, output, expected] of outputs) {
    test(`an output with structured ${label}`, async () => {
      const controller = script(async (ctx) => {
        try {
          const value = await ctx.structured("reviewer", "verdict", undefined, true);
          return ctx.success({ value });
        } catch (error) {
          assert.ok(error instanceof ReinsError);
          assert.equal(error.code, "model_failed");
          assert.equal(error.message, "the model role reviewer answered the structured call verdict without a structured value");
          return ctx.success(error.data?.["reason"]);
        }
      });
      const first = await decide(controller, {}, { type: "start" });
      assert.deepEqual(plain(first.action).args, { messages: [{ role: "user", content: "null" }], structured: { name: "verdict", schema: true } });
      const second = await decide(controller, first.state, { type: "model", name: "reviewer", value: output });
      assert.equal(second.action.type, "finish");
      assert.deepEqual(plain(second.action).output, expected);
    });
  }

  const cyclic: Record<string, unknown> = {};
  cyclic["self"] = cyclic;
  const refusals: [string, string, unknown, unknown, string][] = [
    ["a bad name", "bad name", {}, {}, '"bad name" is not a valid name'],
    ["a string schema", "verdict", {}, "boolean", "the schema of the structured call verdict must be a JSON object or a boolean"],
    ["an array schema", "verdict", {}, [], "the schema of the structured call verdict must be a JSON object or a boolean"],
    ["a null schema", "verdict", {}, null, "the schema of the structured call verdict must be a JSON object or a boolean"],
    ["fields that cannot be encoded", "verdict", cyclic, {}, "the fields of the structured call verdict cannot be encoded"],
    ["a schema that cannot be encoded", "verdict", {}, { x: cyclic }, "the schema of the structured call verdict cannot be encoded"],
    ["a bad role", "verdict", {}, {}, '"bad role" is not a valid name'],
  ];
  for (const [label, name, fields, schema, message] of refusals) {
    test(`refuses ${label} (bad_arguments)`, async () => {
      const controller = script(async (ctx) => {
        try {
          await ctx.structured(label === "a bad role" ? "bad role" : "reviewer", name, fields, schema);
        } catch {
          return ctx.success("caught"); // never reached: bad arguments are not an error the script sees
        }
        return ctx.success(null);
      });
      const error = await decideError(decide(controller, {}, { type: "start" }));
      assert.equal(error.code, "internal");
      assert.equal(scriptErrorReason(error), ScriptErrorReason.BadArguments);
      assert.ok(error.message.includes(message), error.message);
    });
  }
});

// --- trials --------------------------------------------------------------------------------------

function forkValue(workspace = "ws_fork"): Record<string, unknown> {
  return { type: "tool", name: "workspace.fork", value: { workspace } };
}

const APPLY = { type: "tool", name: "workspace.apply_patch", value: { revision: "r1" } };
const DISCARDED = { type: "tool", name: "workspace.discard", value: { discarded: "ws_fork" } };

function check(value: unknown = "fail"): Record<string, unknown> {
  return { type: "tool", name: "check.run", value };
}

/** A trial held as `await using` holds it, written for runtimes without that syntax (Node 22). */
async function trialScript(ctx: ScriptContext, ending = "blocked"): Promise<Outcome> {
  const trial = await ctx.workspace.trial("--- a/x\n+++ b/x\n");
  try {
    const report = await trial.tool("check.run");
    if (ending === "success" && report.value === "ok") return trial.success({ ok: true });
    if (ending === "success-diff") return ctx.success({ diff: trial.diff });
    if (ending === "discard") await trial.discard();
  } finally {
    await trial[Symbol.asyncDispose]();
  }
  return ctx.blocked("checks fail");
}

/** Decides once per event, the state carried through; every request carries runInfo. */
async function play(controller: ScriptController, events: unknown[], runInfo: unknown, input: unknown = null): Promise<Decision[]> {
  let state: unknown = {};
  const decisions: Decision[] = [];
  for (const event of events) {
    const decision = await decide(controller, state, event, input, runInfo);
    decisions.push(decision);
    state = decision.state;
  }
  return decisions;
}

/**
 * The journal of a trial whose script discards the fork itself with the tool: the same journal, in
 * canonical JSON, as the Go and Python trials write for the same script and answers
 * (explicitDiscardJournal in bindings/go/script_helpers_test.go, EXPLICIT_DISCARD_JOURNAL in
 * bindings/python/tests/test_script_helpers.py).
 */
const EXPLICIT_DISCARD_JOURNAL = {
  journal: [
    { type: "tool", name: "workspace.fork", args: "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a", value: { workspace: "ws_2" } },
    { type: "tool", name: "workspace.apply_patch", args: "sha256:3952bb12b4ea202e221b3404c9cdfa19181870b70357b6b85a4b28755d699811", value: { files: ["x"] } },
    { type: "tool", name: "check.run", args: "sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac", value: { passed: true } },
    { type: "tool", name: "workspace.discard", args: "sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac", value: { discarded: "ws_2" } },
  ],
};

function names(decisions: Decision[]): string[] {
  return decisions.map((decision) => {
    const action = plain(decision.action);
    return action.name ?? action.type;
  });
}

describe("trials", () => {
  test("discard their fork at their end when the run has the tool", async () => {
    const decisions = await play(script(trialScript), [{ type: "start" }, forkValue(), APPLY, check(), DISCARDED], RUN_INFO);
    assert.deepEqual(names(decisions), ["workspace.fork", "workspace.apply_patch", "check.run", "workspace.discard", "fail"]);
    assert.deepEqual(plain(decisions[3]!.action), { type: "tool", name: "workspace.discard", args: {}, workspace: "ws_fork" });
    assert.equal(plain(decisions[4]!.action).error.message, "checks fail");
    // The discard is an ordinary journaled tool step on the fork.
    const entry = plain(decisions[4]!.state).journal[3];
    assert.equal(entry.name, "workspace.discard");
    assert.equal(entry.args, digest({ "\u0000workspace": "ws_fork" }));
  });

  test("keep their fork without run information or without the tool", async () => {
    const controller = script(trialScript);
    let decisions = await play(controller, [{ type: "start" }, forkValue(), APPLY, check()], undefined);
    assert.equal(decisions.at(-1)!.action.type, "fail");
    const other = { tools: [{ name: "check.run", description: "", effects: [] }], models: [], grants: [] };
    decisions = await play(controller, [{ type: "start" }, forkValue(), APPLY, check()], other);
    assert.equal(decisions.at(-1)!.action.type, "fail");
  });

  for (const ending of ["success", "success-diff"]) {
    test(`selected for the outcome (${ending}) are not discarded`, async () => {
      const decisions = await play(script((ctx) => trialScript(ctx, ending)), [{ type: "start" }, forkValue(), APPLY, check("ok")], RUN_INFO);
      const final = plain(decisions.at(-1)!.action);
      assert.equal(final.type, "finish");
      assert.equal(final.workspace, "ws_fork");
    });
  }

  test("discarded by the script are not discarded again", async () => {
    const decisions = await play(script((ctx) => trialScript(ctx, "discard")), [{ type: "start" }, forkValue(), APPLY, check(), DISCARDED], RUN_INFO);
    assert.deepEqual(names(decisions), ["workspace.fork", "workspace.apply_patch", "check.run", "workspace.discard", "fail"]);
  });

  for (const through of ["trial.tool", "ctx.toolIn"]) {
    for (const answered of ["value", "error"]) {
      test(`discarded by the script with the tool (${through}, answered with ${answered}) are not discarded again`, async () => {
        // As Go's TestTrialDiscardedByTheScriptIsNotDiscardedAgain and Python's
        // test_a_trial_the_script_discards_with_the_tool_is_not_discarded_again.
        const explicitDiscard = script(async (ctx) => {
          const trial = await ctx.workspace.trial("--- a/x\n+++ b/x\n");
          let discarded = false;
          try {
            await trial.tool("check.run");
            try {
              if (through === "trial.tool") await trial.tool("workspace.discard");
              else await ctx.toolIn(trial, "workspace.discard");
              discarded = true;
            } catch (error) {
              if (!(error instanceof ReinsError)) throw error;
            }
          } finally {
            await trial[Symbol.asyncDispose]();
          }
          return ctx.success({ tried: trial.workspace, discarded });
        });
        const answer =
          answered === "value"
            ? { type: "tool", name: "workspace.discard", value: { discarded: "ws_2" } }
            : { type: "tool", name: "workspace.discard", error: { code: "not_found", message: "no workspace ws_2" } };
        const events = [
          { type: "start" },
          forkValue("ws_2"),
          { type: "tool", name: "workspace.apply_patch", value: { files: ["x"] } },
          { type: "tool", name: "check.run", value: { passed: true } },
          answer,
        ];
        const decisions = await play(explicitDiscard, events, RUN_INFO);
        assert.deepEqual(plain(decisions[3]!.action), { type: "tool", name: "workspace.discard", args: {}, workspace: "ws_2" });
        const final = plain(decisions[4]!.action);
        assert.equal(final.type, "finish", JSON.stringify(final));
        assert.deepEqual(final.output, { tried: "ws_2", discarded: answered === "value" });
        const journal = plain(decisions[4]!.state).journal as { name: string }[];
        assert.deepEqual(
          journal.map((entry) => entry.name),
          ["workspace.fork", "workspace.apply_patch", "check.run", "workspace.discard"],
        );
        if (answered === "value") assert.equal(canonical(plain(decisions[4]!.state)), canonical(EXPLICIT_DISCARD_JOURNAL));
      });
    }
  }

  test("a failed discard does not change the outcome", async () => {
    const failed = { type: "tool", name: "workspace.discard", error: { code: "tool_failed", message: "busy" } };
    const decisions = await play(script(trialScript), [{ type: "start" }, forkValue(), APPLY, check(), failed], RUN_INFO);
    const final = plain(decisions.at(-1)!.action);
    assert.equal(final.type, "fail");
    assert.equal(final.error.message, "checks fail");
  });

  test("follow the journal while they replay", async () => {
    const controller = script(trialScript);
    // Written with run information that lists the tool: the journal records the discard.
    const written = await play(controller, [{ type: "start" }, forkValue(), APPLY, check()], RUN_INFO);
    assert.equal(plain(written.at(-1)!.action).name, "workspace.discard");
    // A request sent again after a recovery carries no run information: the replay still discards, as recorded.
    const replayed = await decide(controller, written.at(-1)!.state, DISCARDED);
    assert.equal(replayed.action.type, "fail");
    // Written without it: at the end of the journal, run information that lists the tool decides.
    const bare = await play(controller, [{ type: "start" }, forkValue(), APPLY], undefined);
    const later = await decide(controller, bare.at(-1)!.state, check(), null, RUN_INFO);
    assert.equal(plain(later.action).name, "workspace.discard");

    const twoSteps = script(async (ctx) => {
      const first = await ctx.workspace.trial();
      try {
        await first.tool("check.run");
      } finally {
        await first[Symbol.asyncDispose]();
      }
      await ctx.tool("lint");
      return ctx.success(null);
    });
    const recorded = await play(twoSteps, [{ type: "start" }, forkValue(), check()], undefined);
    assert.equal(plain(recorded.at(-1)!.action).name, "lint");
    // The journal records lint after the trial: with run information listing the tool, the replay
    // does not ask for a discard the journal does not have (that would not be deterministic).
    const done = await decide(twoSteps, recorded.at(-1)!.state, { type: "tool", name: "lint", value: null }, null, RUN_INFO);
    assert.equal(done.action.type, "finish");
  });

  test("a suspended trial discards nothing", async () => {
    const decisions = await play(script(trialScript), [{ type: "start" }, forkValue(), APPLY], RUN_INFO);
    // Suspended at check.run inside the trial: its end never runs, and nothing else is asked for.
    assert.deepEqual(plain(decisions.at(-1)!.action), { type: "tool", name: "check.run", args: {}, workspace: "ws_fork" });
    assert.equal(plain(decisions.at(-1)!.state).pending.name, "check.run");
  });

  test("Trial.discard is a journaled tool step on the fork", async () => {
    const controller = script(async (ctx) => {
      const trial = await ctx.workspace.trial();
      const outcome = await trial.discard();
      return ctx.success({ discarded: outcome.value as Tree });
    });
    const decisions = await play(controller, [{ type: "start" }, forkValue(), DISCARDED], undefined);
    assert.deepEqual(plain(decisions[1]!.action), { type: "tool", name: "workspace.discard", args: {}, workspace: "ws_fork" });
    assert.deepEqual(plain(decisions[2]!.action).output, { discarded: { discarded: "ws_fork" } });
  });
});

// --- the cross-binding recording of an ask and a trial (echo-trial-ask.jsonl) ----------------------

/** The fields of the ask in echo-trial-ask.jsonl: their RFC 8785 form needs escapes, a non-ASCII text and number forms. */
const ASK_FIELDS = { title: "Rename parse to read", files: ["src/lib.rs", "src/main.rs"], budget: 3, note: "na\u00efve \u2713 \u{1F600}", ratio: 0.5, cmp: "a<b & c>d" };
const TRIAL_ASK_PATCH = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn parse() {}\n+pub fn read() {}\n";

/**
 * Cases 20 to 24 of args-digests.json (numbered from 1, section 6.8.3): the requests the ask and
 * trial helpers write, which journal_fixtures.py pins for every binding. They are the ask of
 * echo-trial-ask.jsonl, the ask without fields, the fork, the patch on the fork and the fork's
 * discard.
 */
function helperDigestCases(): TreeObject[] {
  const cases = parseTree(readFileSync(join(JOURNAL, "args-digests.json"), "utf8")).value as TreeObject[];
  assert.ok(cases.length >= 24, `args-digests.json has ${cases.length} cases, not cases 20 to 24`);
  const helper = cases.slice(19, 24);
  assert.deepEqual(
    helper.map((item) => `${String(item["type"])} ${String(item["name"])}`),
    ["model planner", "model planner", "tool workspace.fork", "tool workspace.apply_patch", "tool workspace.discard"],
  );
  return helper;
}

/**
 * The decision asks for the action of the digest case: the pending args is the case's digest, and
 * the action's args and workspace are the case's.
 */
function assertPendingIs(at: string, decision: Decision, item: TreeObject): void {
  assert.equal(plain(decision.state).pending.args, item["digest"], `${at}: the pending digest`);
  const action = plain(decision.action);
  assert.equal(canonical(action.args), canonical(item["args"]), `${at}: the args`);
  assert.equal(action.workspace, item["workspace"], `${at}: the workspace`);
}

/**
 * The conversation of echo-trial-ask.jsonl written with the script helpers rather than
 * journal-echo's steps: ctx.ask the planner for a plan, a trial with the patch, the check in the
 * fork, and the fork discarded once the check fails, by trial.discard (explicit) or by the
 * trial's end (written for runtimes without `await using`, as trialScript is).
 */
function trialAskScript(explicit: boolean): ScriptController {
  return script(async (ctx) => {
    const answer = await ctx.ask("planner", "plan", ASK_FIELDS);
    let check: string | null = null;
    const trial = await ctx.workspace.trial(TRIAL_ASK_PATCH);
    try {
      await trial.tool("check");
    } catch (error) {
      if (!(error instanceof ReinsError)) throw error;
      check = error.code;
      if (explicit) await trial.discard();
    } finally {
      await trial[Symbol.asyncDispose]();
    }
    return ctx.success({ answer, trial: trial.workspace, check });
  });
}

describe("the ask and trial helpers against echo-trial-ask.jsonl", { skip }, () => {
  // The conversation of echo-trial-ask.jsonl (section 6.8.3, the cross-binding recording of the
  // ask tool convention and of a trial that discards), played through ctx.ask and
  // ctx.workspace.trial instead of journal-echo, writes every recorded decision. The state of each
  // reply (the journal and the pending action) is the recorded one as RFC 8785 bytes. The action
  // of each reply but the last is the recorded one too; the last is this script's own finish. The
  // pending action of lines 1, 2, 3 and 5 is digest case 20, 22, 23 and 24 of args-digests.json.
  // The fork is discarded both ways: by trial.discard with the requests as recorded, and by the
  // trial's end when every request carries run information that lists workspace.discard (never
  // journaled, so the replies are the same).
  for (const [label, explicit] of [
    ["trial.discard", true],
    ["the trial's end", false],
  ] as const) {
    test(`write the recorded decisions (${label})`, async () => {
      const cases = helperDigestCases();
      const pendingCase = new Map<number, TreeObject>([
        [0, cases[0]!],
        [1, cases[2]!],
        [2, cases[3]!],
        [4, cases[4]!],
      ]);
      const controller = trialAskScript(explicit);
      const lines = readFileSync(join(JOURNAL, "echo-trial-ask.jsonl"), "utf8").split("\n").filter((line) => line !== "");
      assert.equal(lines.length, 6);
      for (const [index, line] of lines.entries()) {
        const at = `line ${index + 1}`;
        const exchange = parseTree(line).value as TreeObject;
        let request = exchange["request"] as TreeObject;
        if (!explicit) request = Object.assign(Object.create(null) as TreeObject, request, { run_info: parseTree(stringify(RUN_INFO)).value });
        const reply = exchange["reply"] as TreeObject;
        const decision = await controller.decide(decideCall(request));
        assert.equal(canonical(decision.state), canonical(reply["state"]), `${at}: the state`);
        if (decision.action.type === "finish") {
          assert.equal(index, lines.length - 1, `${at}: finished early`);
          assert.equal(
            canonical(decision.action),
            canonical({ type: "finish", output: { answer: { steps: ["rename", "test"] }, trial: "ws_2", check: "tool_failed" } }),
          );
          continue;
        }
        assert.equal(canonical(decision.action), canonical(reply["action"]), `${at}: the action`);
        const item = pendingCase.get(index);
        if (item !== undefined) assertPendingIs(at, decision, item);
      }
    });
  }

  test("an ask without fields is digest case 21", async () => {
    // The request Go's Ask with nil fields and Python's ctx.model(role).<method>() write.
    const decision = await decide(script(async (ctx) => ctx.success(await ctx.ask("planner", "verdict"))), {}, { type: "start" });
    assertPendingIs("verdict", decision, helperDigestCases()[1]!);
  });
});
