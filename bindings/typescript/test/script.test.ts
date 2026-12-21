// The script controller on its own: replay, the context's calls and outcomes, trials, structured
// model requests, and what only TypeScript scripts can do wrong. The cross-language behaviour is
// in journal.test.ts.

import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  DEFAULT_JOURNAL_LIMIT,
  type Decision,
  MAX_JOURNAL_LIMIT,
  MIN_JOURNAL_LIMIT,
  type Outcome,
  ReinsError,
  SCRIPT_CAPABILITIES,
  type ScriptContext,
  ScriptErrorReason,
  Trial,
  TrialDiff,
  decideCall,
  script,
  scriptErrorReason,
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

/** An internal error whose message contains (or matches) contains, with that data.reason (none when undefined). */
function internal(contains: string | RegExp, reason?: ScriptErrorReason) {
  return (error: unknown) => {
    assert.ok(error instanceof ReinsError, String(error));
    assert.equal(error.code, "internal");
    if (typeof contains === "string") assert.ok(error.message.includes(contains), error.message);
    else assert.match(error.message, contains);
    assert.equal(scriptErrorReason(error), reason, error.message);
    if (reason === undefined) assert.equal(error.data, undefined);
    return true;
  };
}

describe("the script controller", () => {
  test("declares the script capabilities", () => {
    const controller = script(async (ctx) => ctx.success(null));
    assert.deepEqual([...controller.capabilities], ["model", "tool", "finish", "fail", "emit", "input", "checkpoint", "workspaces", "children", "run_info"]);
    assert.deepEqual(servedCapabilities([controller]).sort(), [...SCRIPT_CAPABILITIES].sort());
    assert.equal(controller.journalLimit, DEFAULT_JOURNAL_LIMIT);
    // The bound is clamped into 1 KiB to 8 MiB (section 6.8.7).
    assert.equal(controller.withJournalLimit(10).journalLimit, MIN_JOURNAL_LIMIT);
    assert.equal(controller.withJournalLimit(5000).journalLimit, 5000);
    assert.equal(controller.withJournalLimit(1 << 30).journalLimit, MAX_JOURNAL_LIMIT);
    assert.equal(controller.withJournalLimit(Number.POSITIVE_INFINITY).journalLimit, MAX_JOURNAL_LIMIT);
    assert.equal(MIN_JOURNAL_LIMIT, 1024);
    assert.equal(MAX_JOURNAL_LIMIT, 8 * 1024 * 1024);
    assert.throws(() => controller.withJournalLimit(Number.NaN), TypeError);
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
    // An ending the script cannot describe (an invalid workspace, an output that cannot be
    // encoded) fails the decision with bad_arguments, even when the script catches what it threw.
    const refused = (outcome: (ctx: ScriptContext) => Outcome) =>
      decide(
        async (ctx) => {
          try {
            return outcome(ctx);
          } catch {
            return ctx.success("caught");
          }
        },
        {},
        { type: "start" },
      );
    await assert.rejects(refused((ctx) => ctx.successIn("ws 2", null)), internal(`"ws 2" is not a workspace ID`, "bad_arguments"));
    await assert.rejects(refused((ctx) => ctx.success(null, { workspace: "" })), internal(`"" is not a workspace ID`, "bad_arguments"));
    const cyclic: Record<string, unknown> = {};
    cyclic["self"] = cyclic;
    await assert.rejects(refused((ctx) => ctx.success(cyclic)), internal(/^the output cannot be encoded: .*cyclic/, "bad_arguments"));
    await assert.rejects(refused((ctx) => ctx.blocked("stuck", { n: Number.NaN })), internal("the data cannot be encoded", "bad_arguments"));
    await assert.rejects(refused((ctx) => ctx.blocked(7 as unknown as string)), internal("the reason of blocked is a string", "bad_arguments"));
    await assert.rejects(refused((ctx) => ctx.fail("no" as unknown as ReinsError)), internal("ctx.fail needs an error", "bad_arguments"));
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
      internal("the data of the custom event x_bad cannot be encoded", "bad_arguments"),
    );
    // An invalid name fails the decision at once, also while a journal is replayed.
    const recorded = { journal: [{ type: "checkpoint", args: argsHash({ label: null }), value: {} }] };
    await assert.rejects(
      decide(
        async (ctx) => {
          ctx.emit("x é");
          await ctx.checkpoint();
          return ctx.success(null);
        },
        recorded,
        { type: "start" },
      ),
      internal(`"x \\u{e9}" is not a valid name`, "bad_arguments"),
    );
  });

  test("a finish the verification gate rejected fails the run with the gate's error", async () => {
    const error = { code: "verification_failed", message: "no evidence named tests" };
    const decision = await decide(async (ctx) => ctx.success(null), { journal: [] }, { type: "finish", error });
    assert.deepEqual(toPlain(toTree(decision)), { state: { journal: [] }, action: { type: "fail", error } });
    // Its null members are absent members, as for every error a journal reads.
    const withNulls = await decide(async (ctx) => ctx.success(null), {}, { type: "finish", error: { ...error, retryable: null, data: null } });
    assert.deepEqual(toPlain(toTree(withNulls.action)), { type: "fail", error });
    // Its state is measured too.
    const entry = { type: "model", name: "m", args: argsHash({}), value: "x".repeat(2000) };
    await assert.rejects(
      script(async (ctx) => ctx.success(null))
        .withJournalLimit(1024)
        .decide(decideCall(requestText("run/1", "{}", stringify({ journal: [entry] }), stringify({ type: "finish", error })))),
      internal("more than its limit of 1024 bytes", "journal_limit"),
    );
  });

  test("the journal bound", async () => {
    const big = script(async (ctx) => ctx.success(await ctx.model("coder", {}))).withJournalLimit(300);
    assert.equal(big.journalLimit, 1024);
    const first = await big.decide(decideCall(requestText("run/0", "{}", "{}", `{"type":"start"}`)));
    const event = stringify({ type: "model", name: "coder", value: "x".repeat(1100) });
    let caught: unknown;
    try {
      await big.decide(decideCall(requestText("run/1", "{}", stringify(first.state), event)));
    } catch (error) {
      caught = error;
    }
    internal(/^the script journal needs \d+ bytes, more than its limit of 1024 bytes$/, "journal_limit")(caught);
    const data = (caught as ReinsError).data!;
    assert.equal(data["limit"], 1024);
    assert.ok((data["size"] as number) > 1024);
    assert.match((caught as ReinsError).message, new RegExp(`needs ${data["size"]} bytes`));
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
    await assert.rejects(
      decide(async (ctx) => {
        const a = new Trial(ctx, "ws_2");
        return ctx.success({ a: a.diff, b: new TrialDiff("ws_3") });
      }, {}, { type: "start" }),
      internal("more than one trial workspace", "bad_arguments"),
    );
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
      internal("the script awaited something other than its context", "awaited_outside"),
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
      internal("the script awaited something other than its context", "awaited_outside"),
    );
    await sleep(30);
    assert.equal(late, false);
  });

  test("arguments that cannot be encoded or are not objects", async () => {
    // An action the script cannot describe fails the decision with bad_arguments: the script
    // cannot catch it, and the replay stops there.
    const cases: [(ctx: ScriptContext) => Promise<unknown>, string][] = [
      [(ctx) => ctx.model("coder", { n: Number.NaN }), "the arguments of a model call cannot be encoded: /n: NaN is not a JSON number"],
      [(ctx) => ctx.model("coder", 5), "the arguments of a model call must be a JSON object, not 5"],
      [(ctx) => ctx.model("coder", "text"), `the arguments of a model call must be a JSON object, not "text"`],
      [(ctx) => ctx.model("coder", [1]), "the arguments of a model call must be a JSON object, not [1]"],
      [(ctx) => ctx.tool("read", true), "the arguments of a tool call must be a JSON object, not true"],
      [(ctx) => ctx.tool("a b", {}), `"a b" is not a valid name`],
      [(ctx) => ctx.toolIn("ws 2", "read", {}), `"ws 2" is not a workspace ID`],
      [(ctx) => ctx.input(7 as unknown as string), "the prompt of an input action is a string"],
      [(ctx) => ctx.input("p", [1]), `the schema of an input: invalid JSON Schema "[1]": expected a JSON object or a boolean`],
      [(ctx) => ctx.input("p", "caf\u00e9"), String.raw`the schema of an input: invalid JSON Schema "\"caf\u{e9}\"": expected a JSON object or a boolean`],
      [(ctx) => ctx.checkpoint(7 as unknown as string), "the label of a checkpoint is a string"],
      [(ctx) => ctx.ask("a b", "answer"), `"a b" is not a valid name`],
    ];
    for (const [call, message] of cases) {
      let after = false;
      await assert.rejects(
        decide(async (ctx) => {
          try {
            await call(ctx);
          } catch {
            // Never reached: the refusal is not an error the script sees.
          }
          after = true;
          return ctx.success(null);
        }, {}, start),
        (error: unknown) => {
          assert.ok(error instanceof ReinsError && error.message === message, `${message}: ${String(error)}`);
          assert.deepEqual(error.data, { reason: "bad_arguments" });
          return true;
        },
      );
      assert.equal(after, false, message);
    }
    // A schema of more than 80 characters is shown cut.
    const long = Array.from({ length: 50 }, (_, index) => index);
    await assert.rejects(
      decide(async (ctx) => ctx.success(await ctx.input("p", long)), {}, start),
      internal(`invalid JSON Schema "${JSON.stringify(long).slice(0, 80)}"\u2026: expected`, "bad_arguments"),
    );
    // An action the script creates but never awaits is never described.
    const decision = await decide(async (ctx) => {
      void ctx.model("coder", 5);
      return ctx.success(null);
    }, {}, start);
    assert.deepEqual(toPlain(toTree(decision.action)), { type: "finish", output: null });
  });

  test("input with a schema", async () => {
    const schema = { type: "object", properties: { ok: { type: "boolean" } } };
    const asked = await decide(async (ctx) => ctx.success(await ctx.input("approve?", schema)), {}, start);
    assert.deepEqual(toPlain(toTree(asked.action)), { type: "input", prompt: "approve?", schema });
    assert.deepEqual(toPlain(toTree(asked.state)), { journal: [], pending: { type: "input", args: argsHash({ prompt: "approve?", schema }) } });
    const plain = await decide(async (ctx) => ctx.success(await ctx.input("approve?", null)), {}, start);
    assert.deepEqual(toPlain(toTree(plain.state)), { journal: [], pending: { type: "input", args: argsHash({ prompt: "approve?" }) } });
    const never = await decide(async (ctx) => ctx.success(await ctx.input("approve?", false)), {}, start);
    assert.deepEqual(toPlain(toTree(never.action)), { type: "input", prompt: "approve?", schema: false });
    assert.deepEqual(toPlain(toTree(never.state)), { journal: [], pending: { type: "input", args: argsHash({ prompt: "approve?", schema: false }) } });
    const answered = await decide(async (ctx) => ctx.success(await ctx.input("approve?", schema)), asked.state, { type: "input", value: { ok: true } });
    assert.deepEqual(toPlain(toTree(answered.action)), { type: "finish", output: { ok: true } });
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
    const args = argsHash({});
    await assert.rejects(run({ journal: "no" }, start), internal("the script journal is not an array", "bad_journal"));
    await assert.rejects(
      run({ journal: [], z: 1, b: 2 }, start),
      internal(`the script state has the member "b"; it holds journal and pending only`, "bad_journal"),
    );
    // Rust reads the state into a sorted map: it names the first stray member in code point order.
    await assert.rejects(
      run({ "\u{1F600}": 1, journal: [], "\u{ff21}": 2 }, start),
      internal(`the script state has the member "\\u{ff21}"; it holds journal and pending only`, "bad_journal"),
    );
    await assert.rejects(run({ journal: [7] }, start), internal("an entry of the script journal is not an entry", "bad_journal"));
    await assert.rejects(
      run({ journal: [{ type: "finish", args }] }, start),
      internal("an entry of the script journal is not an entry", "bad_journal"),
    );
    await assert.rejects(
      run({ journal: [], pending: { type: "model", name: "m", args: "x" } }, start),
      internal("the pending action of the script is not an action", "bad_journal"),
    );
    await assert.rejects(run({ pending: null }, start), internal("the pending action of the script is not an action", "bad_journal"));
    await assert.rejects(run({}, { type: "tool", name: "t", value: 1 }), internal("a tool event without a pending script action", "unexpected_event"));
    await assert.rejects(
      run({ journal: [], pending: { type: "model", name: "m", args } }, start),
      internal("a start event for a script that already ran", "unexpected_event"),
    );
    await assert.rejects(
      run({ journal: [], pending: { type: "model", name: "m", args } }, { type: "model", name: "n", value: 1 }),
      internal("the outcome of model n arrived while the script waited for model m", "unexpected_event"),
    );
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
