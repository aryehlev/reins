// The script controller on its own: replay, the context's calls and outcomes, trials, structured
// model requests, and what only TypeScript scripts can do wrong. The cross-language behaviour is
// in journal.test.ts.

import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  DEFAULT_JOURNAL_LIMIT,
  type Decision,
  type Outcome,
  ReinsError,
  SCRIPT_CAPABILITIES,
  type ScriptContext,
  Trial,
  TrialDiff,
  decideCall,
  script,
  stringify,
} from "../src/index.ts";
import { type TreeObject, argsHash, canonical, toPlain, toTree } from "../src/json.ts";
import { servedCapabilities } from "../src/client.ts";
import { requestText } from "./journal.ts";
import { sleep } from "./helpers.ts";

type Responder = (action: Record<string, any>) => unknown;

/** Decides one request. */
function decide(fn: (ctx: ScriptContext) => Promise<Outcome> | Outcome, state: unknown, event: unknown, input: unknown = {}): Promise<Decision> {
  return script(fn).decide(decideCall(requestText("run/1", stringify(input), stringify(state), stringify(event))));
}

/** Runs a script to its end, answering every action with the event respond returns. */
async function drive(
  fn: (ctx: ScriptContext) => Promise<Outcome> | Outcome,
  respond: Responder,
  input: unknown = {},
): Promise<{ decisions: Decision[]; actions: Record<string, any>[] }> {
  const controller = script(fn);
  let state = "{}";
  let event = `{"type":"start"}`;
  const decisions: Decision[] = [];
  const actions: Record<string, any>[] = [];
  for (let step = 0; step < 50; step++) {
    const decision = await controller.decide(decideCall(requestText(`run/${step}`, stringify(input), state, event)));
    decisions.push(decision);
    const action = toPlain(toTree(decision.action)) as Record<string, any>;
    actions.push(action);
    if (action["type"] === "finish" || action["type"] === "fail") return { decisions, actions };
    state = stringify(decision.state);
    event = stringify(respond(action));
  }
  throw new Error("the script did not end");
}

function internal(contains: string | RegExp) {
  return (error: unknown) => {
    assert.ok(error instanceof ReinsError, String(error));
    assert.equal(error.code, "internal");
    if (typeof contains === "string") assert.ok(error.message.includes(contains), error.message);
    else assert.match(error.message, contains);
    return true;
  };
}

describe("the script controller", () => {
  test("declares the script capabilities", () => {
    const controller = script(async (ctx) => ctx.success(null));
    assert.deepEqual([...controller.capabilities], ["model", "tool", "finish", "fail", "emit", "input", "checkpoint", "workspaces"]);
    assert.deepEqual(servedCapabilities([controller]).sort(), [...SCRIPT_CAPABILITIES].sort());
    assert.equal(controller.journalLimit, DEFAULT_JOURNAL_LIMIT);
    assert.equal(controller.withJournalLimit(10).journalLimit, 10);
  });

  test("replays recorded outcomes and stops at the first new action", async () => {
    let runs = 0;
    const counter = async (ctx: ScriptContext) => {
      runs++;
      let total = 0;
      for (let i = 0; i < 3; i++) {
        const out = (await ctx.tool("count", { i })).value as { n: number };
        total += out.n;
      }
      return ctx.success({ total });
    };
    const { decisions, actions } = await drive(counter, (action) => ({ type: "tool", name: "count", value: { n: action["args"]["i"] + 1 } }));
    assert.equal(runs, 4);
    assert.deepEqual(
      actions.map((action) => action["type"]),
      ["tool", "tool", "tool", "finish"],
    );
    assert.deepEqual(actions[3]!["output"], { total: 6 });
    const state = toPlain(toTree(decisions[2]!.state)) as Record<string, any>;
    assert.equal(state["journal"].length, 2);
    assert.deepEqual(state["pending"], { type: "tool", name: "count", args: argsHash({ i: 2 }) });
    assert.deepEqual(state["journal"][1], { type: "tool", name: "count", value: { n: 2 }, args: argsHash({ i: 1 }) });
    // The final state has no pending action.
    assert.equal(Object.hasOwn(decisions[3]!.state as object, "pending"), false);
  });

  test("a failed action can be caught, or passed up as blocked", async () => {
    const failing = { type: "tool", name: "t", error: { code: "x_broke", message: "it broke", data: { n: 1 } } };
    const caught = await drive(
      async (ctx) => {
        try {
          await ctx.tool("t", {});
        } catch (error) {
          return ctx.success({ caught: (error as ReinsError).code });
        }
        return ctx.success(null);
      },
      () => failing,
    );
    assert.deepEqual(caught.actions.at(-1), { type: "finish", output: { caught: "x_broke" } });
    const passed = await drive(
      async (ctx) => {
        await ctx.tool("t", {});
        return ctx.success(null);
      },
      () => failing,
    );
    assert.deepEqual(passed.actions.at(-1), {
      type: "fail",
      error: {
        code: "blocked",
        message: "a script action failed: it broke",
        data: { cause: { code: "x_broke", message: "it broke", data: { n: 1 } } },
      },
    });
  });

  test("the outcomes", async () => {
    const end = async (outcome: (ctx: ScriptContext) => Outcome) => (await decide(async (ctx) => outcome(ctx), {}, { type: "start" })).action;
    assert.deepEqual(await end((ctx) => ctx.success()), { type: "finish", output: null });
    assert.deepEqual(toPlain(toTree(await end((ctx) => ctx.successIn("ws_2", { a: 1n })))), { type: "finish", output: { a: 1 }, workspace: "ws_2" });
    assert.deepEqual(toPlain(toTree(await end((ctx) => ctx.blocked("stuck", "why")))), {
      type: "fail",
      error: { code: "blocked", message: "stuck", data: { detail: "why" } },
    });
    assert.deepEqual(toPlain(toTree(await end((ctx) => ctx.blocked("stuck")))), { type: "fail", error: { code: "blocked", message: "stuck" } });
    assert.deepEqual(toPlain(toTree(await end((ctx) => ctx.blocked("stuck", { at: 3 })))), {
      type: "fail",
      error: { code: "blocked", message: "stuck", data: { at: 3 } },
    });
    assert.deepEqual(toPlain(toTree(await end((ctx) => ctx.fail(new ReinsError("x_mine", "mine", { retryable: true }))))), {
      type: "fail",
      error: { code: "x_mine", message: "mine", retryable: true },
    });
    assert.deepEqual(toPlain(toTree(await end((ctx) => ctx.fail({ code: "x_obj", message: "an object" })))), {
      type: "fail",
      error: { code: "x_obj", message: "an object" },
    });
    // An invalid workspace or an output that cannot be encoded is a failed script call: blocked.
    const bad = toPlain(toTree(await end((ctx) => ctx.successIn("ws 2", null)))) as Record<string, any>;
    assert.equal(bad["error"]["code"], "blocked");
    assert.match(bad["error"]["message"], /"ws 2" is not a workspace ID/);
    const cyclic: Record<string, unknown> = {};
    cyclic["self"] = cyclic;
    const unencodable = toPlain(toTree(await end((ctx) => ctx.success(cyclic)))) as Record<string, any>;
    assert.equal(unencodable["error"]["code"], "blocked");
    assert.match(unencodable["error"]["message"], /a script action failed: the output cannot be encoded: .*cyclic/);
  });

  test("custom events go with the decision that follows them", async () => {
    const decision = await decide(
      async (ctx) => {
        await ctx.emit("x_a", { n: 1 });
        ctx.emit("x_b");
        ctx.emit("x_c", null);
        await ctx.checkpoint("one");
        ctx.emit("x_d");
        return ctx.success(null);
      },
      {},
      { type: "start" },
    );
    assert.deepEqual(toPlain(toTree(decision.emit)), [{ name: "x_a", data: { n: 1 } }, { name: "x_b" }, { name: "x_c", data: null }]);
    assert.deepEqual(toPlain(toTree(decision.action)), { type: "checkpoint", label: "one" });
    await assert.rejects(
      decide(
        async (ctx) => {
          ctx.emit("x_bad", { n: Number.NaN });
          return ctx.success(null);
        },
        {},
        { type: "start" },
      ),
      internal("the data of the custom event x_bad cannot be encoded"),
    );
  });

  test("a finish the verification gate rejected fails the run with the gate's error", async () => {
    const error = { code: "verification_failed", message: "no evidence named tests" };
    const decision = await decide(async (ctx) => ctx.success(null), { journal: [] }, { type: "finish", error });
    assert.deepEqual(toPlain(toTree(decision)), { state: { journal: [] }, action: { type: "fail", error } });
  });

  test("the journal bound", async () => {
    const big = script(async (ctx) => ctx.success(await ctx.model("coder", {}))).withJournalLimit(300);
    const first = await big.decide(decideCall(requestText("run/0", "{}", "{}", `{"type":"start"}`)));
    const event = stringify({ type: "model", name: "coder", value: "x".repeat(300) });
    await assert.rejects(
      big.decide(decideCall(requestText("run/1", "{}", stringify(first.state), event))),
      internal(/^the script journal needs \d+ bytes, more than its limit of 300 bytes$/),
    );
  });
});

describe("trials and structured requests", () => {
  test("a trial forks, applies the patch and finishes in the fork", async () => {
    const { actions } = await drive(
      async (ctx) => {
        let feedback: unknown = null;
        for (let attempt = 0; attempt < 3; attempt++) {
          const patch = await ctx.ask("editor", "propose_patch", { package: "ini", feedback });
          const trial = await ctx.workspace.trial(patch as { patch: string });
          const report = await trial.tool("parity", { baseline: "b" });
          await ctx.emit("x_parity.checked", (report.value as Record<string, unknown>)["summary"]);
          if ((report.value as Record<string, unknown>)["passed"] === true) {
            return ctx.success({ diff: trial.diff, evidence: report });
          }
          feedback = (report.value as Record<string, unknown>)["smallest_mismatch"];
        }
        return ctx.blocked("parity_failed", { evidence: feedback });
      },
      (action) => {
        switch (action["type"]) {
          case "model":
            return {
              type: "model",
              name: "editor",
              value: { text: "", tool_calls: [{ id: "c", name: "propose_patch", args: { patch: "--- a\n+++ b\n" } }], stop: "tool_calls", usage: { input_tokens: 1, output_tokens: 1 } },
            };
          case "tool":
            if (action["name"] === "workspace.fork") {
              return { type: "tool", name: "workspace.fork", value: { workspace: "ws_2", parent: "ws_1", revision: "rev_1" } };
            }
            if (action["name"] === "workspace.apply_patch") return { type: "tool", name: "workspace.apply_patch", value: { revision: "rev_2" } };
            return { type: "tool", name: "parity", value: { passed: true, summary: "12 of 12" } };
        }
        throw new Error(`unexpected ${JSON.stringify(action)}`);
      },
    );
    assert.deepEqual(actions, [
      {
        type: "model",
        name: "editor",
        args: {
          messages: [{ role: "user", content: canonical({ package: "ini", feedback: null }) }],
          tools: [{ name: "propose_patch", description: "Answer the request by calling propose_patch with the result.", input_schema: { type: "object" } }],
        },
      },
      { type: "tool", name: "workspace.fork", args: {} },
      { type: "tool", name: "workspace.apply_patch", args: { patch: "--- a\n+++ b\n" }, workspace: "ws_2" },
      { type: "tool", name: "parity", args: { baseline: "b" }, workspace: "ws_2" },
      { type: "finish", output: { diff: { workspace: "ws_2" }, evidence: { passed: true, summary: "12 of 12" } }, workspace: "ws_2" },
    ]);
  });

  test("trial and ask refuse what they cannot use", async () => {
    const forked = (action: Record<string, any>) =>
      action["name"] === "workspace.fork"
        ? { type: "tool", name: "workspace.fork", value: { nothing: true } }
        : { type: "model", name: "m", value: { tool_calls: [{ id: "1", name: "other", args: "{}" }] } };
    const noFork = await drive(async (ctx) => ctx.success(await ctx.workspace.trial()), forked);
    assert.match(stringify(noFork.actions.at(-1)), /workspace.fork returned no workspace/);
    const notCalled = await drive(async (ctx) => ctx.success(await ctx.ask("m", "answer")), forked);
    assert.match(stringify(notCalled.actions.at(-1)), /the model role m did not call answer/);
    const textArgs = await drive(
      async (ctx) => ctx.success(await ctx.ask("m", "other")),
      () => ({ type: "model", name: "m", value: { tool_calls: [{ id: "1", name: "other", args: `{"n": 1.0}` }] } }),
    );
    assert.deepEqual(textArgs.actions.at(-1), { type: "finish", output: { n: 1 } });
    const badPatch = await drive(
      async (ctx) => ctx.success(await ctx.workspace.trial({ patch: 7 } as unknown as string)),
      () => ({ type: "tool", name: "workspace.fork", value: { workspace: "ws_3" } }),
    );
    assert.match(stringify(badPatch.actions.at(-1)), /a trial patch is the text of a diff/);
    // Two trials in one output need an explicit workspace.
    const two = await decide(async (ctx) => {
      const a = new Trial(ctx, "ws_2");
      return ctx.success({ a: a.diff, b: new TrialDiff("ws_3") });
    }, {}, { type: "start" });
    assert.match(stringify(two.action), /more than one trial workspace/);
  });
});

describe("scripts that misuse their context", () => {
  const start = { type: "start" };

  test("a thrown value that is not a ReinsError fails the decision", async () => {
    await assert.rejects(
      decide(async () => {
        throw new TypeError("a script bug");
      }, {}, start),
      internal("the script threw TypeError: a script bug"),
    );
    await assert.rejects(
      decide(() => {
        throw "a string";
      }, {}, start),
      internal("the script threw a string"),
    );
  });

  test("returns no outcome", async () => {
    await assert.rejects(decide(async () => ({}) as Outcome, {}, start), internal("the script returned no outcome"));
  });

  test("awaits something other than its context", async () => {
    await assert.rejects(
      decide(async (ctx) => {
        await sleep(5);
        return ctx.success(null);
      }, {}, start),
      internal("the script awaited something other than its context"),
    );
    // A script that goes on after the decision changes nothing and is ignored.
    let late = false;
    await assert.rejects(
      decide(async (ctx) => {
        await sleep(5);
        await ctx.model("coder", {});
        late = true;
        return ctx.success(null);
      }, {}, start),
      internal("the script awaited something other than its context"),
    );
    await sleep(30);
    assert.equal(late, false);
  });

  test("arguments that cannot be encoded or are not objects", async () => {
    const decision = await decide(async (ctx) => {
      const errors: string[] = [];
      for (const args of [{ n: Number.NaN }, 5, "text", [1], true]) {
        try {
          await ctx.model("coder", args);
        } catch (error) {
          errors.push((error as ReinsError).message);
        }
      }
      try {
        await ctx.tool("a b", {});
      } catch (error) {
        errors.push((error as ReinsError).message);
      }
      return ctx.success(errors);
    }, {}, start);
    assert.deepEqual(toPlain(toTree(decision.action)), {
      type: "finish",
      output: [
        "the arguments of a model call cannot be encoded: /n: NaN is not a JSON number",
        "the arguments of a model call must be a JSON object, not 5",
        `the arguments of a model call must be a JSON object, not "text"`,
        "the arguments of a model call must be a JSON object, not [1]",
        "the arguments of a model call must be a JSON object, not true",
        `"a b" is not a valid name`,
      ],
    });
  });

  test("calls it does not await, in order, and journaled errors nobody awaits", async () => {
    const unhandled: unknown[] = [];
    const listener = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", listener);
    try {
      const both = async (ctx: ScriptContext) => {
        const [a, b] = await Promise.all([ctx.model("a", {}), ctx.tool("b", {})]);
        return ctx.success({ a, b: b.value });
      };
      const { actions } = await drive(both, (action) =>
        action["type"] === "model" ? { type: "model", name: "a", value: 1 } : { type: "tool", name: "b", value: 2 },
      );
      assert.deepEqual(
        actions.map((action) => `${action["type"]} ${action["name"] ?? ""}`),
        ["model a", "tool b", "finish "],
      );
      assert.deepEqual(actions.at(-1)!["output"], { a: 1, b: 2 });
      // A failed outcome that the script never awaits does not count as unhandled.
      await drive(
        async (ctx) => {
          void ctx.tool("t", {});
          await ctx.checkpoint();
          return ctx.success(null);
        },
        (action) => (action["type"] === "tool" ? { type: "tool", name: "t", error: { code: "x_e", message: "e" } } : { type: "checkpoint", value: {} }),
      );
      await sleep(20);
      assert.deepEqual(unhandled, []);
    } finally {
      process.off("unhandledRejection", listener);
    }
  });

  test("a state that is not a script's", async () => {
    const run = (state: unknown, event: unknown) => decide(async (ctx) => ctx.success(null), state, event);
    await assert.rejects(run({ journal: "no" }, start), internal("the script state has no journal"));
    await assert.rejects(run({}, { type: "tool", name: "t", value: 1 }), internal("a tool event without a pending script action"));
    await assert.rejects(run({ journal: [], pending: { type: "model", name: "m", args: "x" } }, start), internal("a start event for a script that already ran"));
    // A decide call without raw trees (made by hand) works from its plain values.
    const decision = await script(async (ctx) => ctx.success(ctx.task)).decide({
      id: "run/0",
      run: "run",
      input: { n: 1 },
      state: {},
      event: { type: "start" },
      signals: [],
      signal: new AbortController().signal,
    } as unknown as Parameters<ReturnType<typeof script>["decide"]>[0]);
    assert.deepEqual(toPlain(toTree(decision.action)), { type: "finish", output: { n: 1 } });
  });

  test("the task keeps its numbers in rawTask", async () => {
    const decision = await script(async (ctx) => ctx.success({ plain: ctx.task, raw: ctx.rawTask })).decide(
      decideCall(requestText("run/0", `{"one":1.0,"big":12345678901234567890}`, "{}", `{"type":"start"}`)),
    );
    const output = (decision.action as { output: TreeObject }).output as TreeObject;
    assert.equal(stringify(output["raw"]), `{"one":1.0,"big":12345678901234567890}`);
    assert.equal(stringify(output["plain"]), `{"one":1,"big":12345678901234567890}`);
  });
});
