// Child runs and MCP servers that ask for input in a script controller (sections 6.8.8 and
// 6.8.9): ctx.spawn, ctx.join and ctx.mcpCall against hand-written events, with no runtime. The
// TypeScript twin of bindings/go/script_children_test.go; the shared journal fixtures are replayed
// by script-fixtures.test.ts.

import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  type ChildResult,
  type ChildSpec,
  DEFAULT_MCP_ROUNDS,
  MAX_MCP_ROUNDS,
  type Outcome,
  ReinsError,
  SCRIPT_CAPABILITIES,
  type ScriptContext,
  ScriptErrorReason,
  type SpawnedChild,
  ToolOutcome,
  decideCall,
  script,
  scriptErrorReason,
  stringify,
} from "../src/index.ts";
import { argsHash, toPlain, toTree, writeWire } from "../src/json.ts";
import { requestText } from "./journal.ts";

interface Step {
  action?: Record<string, any>;
  /** The action as written on the wire, numbers kept exactly. */
  wire?: string;
  state?: Record<string, any>;
  error?: ReinsError;
}

type Responder = (step: number, action: Record<string, any>) => string;

/** Decides until the script ends or a decide call fails; respond gives the event (its JSON text) for each action. */
async function play(fn: (ctx: ScriptContext) => Promise<Outcome>, respond: Responder, input = "{}"): Promise<Step[]> {
  const controller = script(fn);
  let state = "{}";
  let event = `{"type":"start"}`;
  const steps: Step[] = [];
  for (let step = 0; step < 400; step++) {
    let decision;
    try {
      decision = await controller.decide(decideCall(requestText(`r/${step}`, input, state, event)));
    } catch (error) {
      assert.ok(error instanceof ReinsError, String(error));
      steps.push({ error });
      return steps;
    }
    const action = toPlain(toTree(decision.action)) as Record<string, any>;
    steps.push({ action, wire: writeWire(toTree(decision.action)), state: toPlain(toTree(decision.state)) as Record<string, any> });
    if (action["type"] === "finish" || action["type"] === "fail") return steps;
    state = stringify(decision.state);
    event = respond(step, action);
  }
  throw new Error("the script did not end in 400 decisions");
}

function pendingArgs(step: Step): string {
  return step.state!["pending"]["args"];
}

function finishOutput(steps: Step[]): any {
  const last = steps.at(-1)!;
  assert.ok(last.error === undefined && last.action?.["type"] === "finish", JSON.stringify(last, (_, v) => (typeof v === "bigint" ? String(v) : v)));
  return last.action["output"];
}

function badArguments(steps: Step[]): boolean {
  const last = steps.at(-1)!;
  return last.error !== undefined && scriptErrorReason(last.error) === ScriptErrorReason.BadArguments;
}

const JOINED_TWO =
  '{"type":"join","value":{"children":[' +
  '{"key":"lexer","run":"r/0/lexer","status":"completed","output":{"tokens":12345678901234567890},"diffs":[{"ref":"diff_4",' +
  '"workspace":"ws_1","base_revision":"rev_1","revision":"rev_2","bytes":120,"files":[{"path":"lexer.py","change":"modified"}]}],' +
  '"evidence":[{"name":"tests","passed":true,"call":"call_1","effect":"r/3","tool":"exec.run","workspace":"ws_1","revision":"rev_2"}]},' +
  '{"key":"ast","run":"r/0/ast","status":"failed","error":{"code":"blocked","message":"no plan"},"diffs":[],"evidence":[]}]}}';

describe("spawn and join", () => {
  test("a script spawns and joins children", async () => {
    let spawnedSeen: SpawnedChild[] = [];
    let refused: unknown;
    const steps = await play(
      async (ctx) => {
        const spawned = await ctx.spawn([
          { key: "lexer", input: { part: "lexer" }, grants: [] },
          { key: "ast", controller: "reviewer", input: [1, "\u00e9"], budget: { max_steps: 20, max_cost_usd: 0.5 }, grants: ["fs.read"] },
        ]);
        spawnedSeen = spawned;
        // The refusal of a join is an error the script handles.
        try {
          await ctx.join([spawned[0]!.run]);
        } catch (error) {
          refused = error;
        }
        const rest = await ctx.join();
        return ctx.success({ rest: rest.length });
      },
      (step) => {
        if (step === 0) return '{"type":"spawn","value":{"children":[{"key":"lexer","run":"r/0/lexer"},{"key":"ast","run":"r/0/ast"}]}}';
        if (step === 1) return '{"type":"join","error":{"code":"validation_failed","message":"later","data":{"reason":"not_a_child"}}}';
        return JOINED_TWO;
      },
    );
    assert.equal(steps.length, 4);
    // The spawn: an empty grants list is written (no grants), an absent one is not (the parent's).
    const children = [
      { key: "lexer", input: { part: "lexer" }, grants: [] },
      { key: "ast", controller: "reviewer", input: [1, "\u00e9"], budget: { max_steps: 20, max_cost_usd: 0.5 }, grants: ["fs.read"] },
    ];
    assert.deepEqual(steps[0]!.action, { type: "spawn", children });
    assert.equal(pendingArgs(steps[0]!), argsHash({ children }));
    // The join of one run names it; its digest is over {"runs"}.
    assert.deepEqual(steps[1]!.action, { type: "join", runs: ["r/0/lexer"] });
    assert.equal(pendingArgs(steps[1]!), argsHash({ runs: ["r/0/lexer"] }));
    assert.ok(refused instanceof ReinsError && refused.code === "validation_failed" && refused.data?.["reason"] === "not_a_child");
    assert.deepEqual(steps[2]!.action, { type: "join" });
    assert.deepEqual(finishOutput(steps), { rest: 2 });
    assert.deepEqual(spawnedSeen, [
      { key: "lexer", run: "r/0/lexer" },
      { key: "ast", run: "r/0/ast" },
    ]);
  });

  test("a join of every child returns the results as recorded", async () => {
    let joinedSeen: ChildResult[] = [];
    const steps = await play(
      async (ctx) => {
        // An input that is undefined is null.
        await ctx.spawn([{ key: "lexer" } as ChildSpec]);
        joinedSeen = await ctx.join();
        return ctx.success({ joined: joinedSeen });
      },
      (step, action) => {
        if (step === 0) {
          assert.deepEqual(action, { type: "spawn", children: [{ key: "lexer", input: null }] });
          return '{"type":"spawn","value":{"children":[{"key":"lexer","run":"r/0/lexer"}]}}';
        }
        assert.ok(!Object.hasOwn(action, "runs"), JSON.stringify(action));
        return JOINED_TWO;
      },
    );
    assert.equal(pendingArgs(steps[1]!), argsHash({}));
    const [lexer, ast] = joinedSeen;
    assert.equal(lexer!.status, "completed");
    assert.deepEqual(lexer!.output, { tokens: 12345678901234567890n });
    assert.equal(lexer!.diffs[0]!.bytes, 120);
    assert.equal(lexer!.evidence[0]!.revision, "rev_2");
    assert.equal(ast!.error?.code, "blocked");
    assert.ok(!Object.hasOwn(ast!, "output"));
    // The output keeps the number exact.
    assert.ok(writeWire(toTree(finishOutput(steps))).includes("12345678901234567890"));
  });

  const bad: [string, (ctx: ScriptContext) => Promise<unknown>][] = [
    ["spawn of an empty list", (ctx) => ctx.spawn([])],
    ["spawn of a child that is not in an array", (ctx) => ctx.spawn({ key: "a", input: 1 } as never)],
    ["a key that is not a name", (ctx) => ctx.spawn([{ key: "no spaces", input: 1 }])],
    ["a controller that is not a name", (ctx) => ctx.spawn([{ key: "a", controller: ".hidden", input: 1 }])],
    ["a grant that is not an effect class", (ctx) => ctx.spawn([{ key: "a", input: 1, grants: ["fs.everything"] }])],
    ["a negative cost", (ctx) => ctx.spawn([{ key: "a", input: 1, budget: { max_cost_usd: -1 } }])],
    ["no steps", (ctx) => ctx.spawn([{ key: "a", input: 1, budget: { max_steps: 0 } }])],
    ["an input that cannot be encoded", (ctx) => ctx.spawn([{ key: "a", input: Number.NaN }])],
    ["a child with another member", (ctx) => ctx.spawn([{ key: "a", input: 1, task: "x" } as ChildSpec])],
    ["a child that is text", (ctx) => ctx.spawn(["a"] as never)],
    ["a join of an empty list", (ctx) => ctx.join([])],
    ["a join of text", (ctx) => ctx.join("r/0/a" as never)],
    ["a join that names a run twice", (ctx) => ctx.join(["r/0/a", "r/0/b", "r/0/a"])],
    ["a join of a value that is not a run ID", (ctx) => ctx.join(["r/0/a b"])],
    ["a join of a number", (ctx) => ctx.join([7] as never)],
    ["rounds that are text", (ctx) => ctx.mcpCall("tracker", "create_issue", {}, { maxRounds: "8" as never })],
    ["rounds that are not an integer", (ctx) => ctx.mcpCall("tracker", "create_issue", {}, { maxRounds: 2.5 })],
    ["a server that is not a name", (ctx) => ctx.mcpCall("bad server", "create_issue")],
  ];
  for (const [name, call] of bad) {
    test(`${name} fails the decide call with bad_arguments`, async () => {
      let handled = false;
      const steps = await play(
        async (ctx) => {
          try {
            await call(ctx);
          } catch {
            handled = true;
          }
          return ctx.success(null);
        },
        () => "{}",
      );
      assert.ok(badArguments(steps) && steps.length === 1, JSON.stringify(steps.at(-1)?.error?.message));
      assert.equal(handled, false);
    });
  }
});

describe("child entries", () => {
  function spawnOneAndJoin(key: string) {
    return script(async (ctx) => {
      await ctx.spawn([{ key, input: { n: 1 } }]);
      await ctx.join();
      return ctx.success(null);
    });
  }
  const spawnDigest = argsHash({ children: [{ key: "a", input: { n: 1 } }] });
  const joinDigest = argsHash({});
  const spawnedA = '{"children":[{"key":"a","run":"r/0/a"}]}';
  const pendingJoin = `{"type":"join","args":"${joinDigest}"}`;
  const emptyJoin = '{"type":"join","value":{"children":[]}}';
  const spawnEntry = (value: string) => `[{"type":"spawn","value":${value},"args":"${spawnDigest}"}]`;

  async function replay(key: string, journal: string, pending: string, event: string) {
    return spawnOneAndJoin(key).decide(decideCall(requestText("r/9", "{}", `{"journal":${journal},"pending":${pending}}`, event)));
  }

  async function reason(key: string, journal: string, pending: string, event: string): Promise<string | undefined> {
    try {
      await replay(key, journal, pending, event);
    } catch (error) {
      return scriptErrorReason(error);
    }
    return undefined;
  }

  function joinResult(extra: string, run = "r/0/a", status = "completed"): string {
    return (
      `{"type":"join","value":{"children":[{"key":"a","run":"${run}","status":"${status}","diffs":[{"ref":"d","workspace":"w",` +
      '"base_revision":"r1","revision":"r2","bytes":null,"digest":null,"files":null}],"evidence":[{"name":"t","passed":true,' +
      '"call":"c","effect":"e","tool":"x","summary":null,"workspace":null,"revision":null}]' +
      extra +
      "}]}}"
    );
  }

  test("are read as recorded", async () => {
    // A replay that spawns other children is not deterministic, at the spawn's step.
    await assert.rejects(replay("b", spawnEntry(spawnedA), pendingJoin, emptyJoin), (error) => {
      return scriptErrorReason(error) === ScriptErrorReason.NotDeterministic && (error as ReinsError).data?.["step"] === 0;
    });
    // The same script replays the journal and ends.
    assert.equal((await replay("a", spawnEntry(spawnedA), pendingJoin, emptyJoin)).action.type, "finish");
    // A spawn entry whose value is not the children of a spawn is a bad journal.
    for (const value of ['{"children":[{"key":"a"}]}', '{"children":"a"}', "null", '{"children":[],"more":1}']) {
      assert.equal(await reason("a", spawnEntry(value), pendingJoin, emptyJoin), ScriptErrorReason.BadJournal, value);
    }
    // A join value that is not the results of a join is a bad journal; null optional members inside
    // one count as absent, and the journal keeps the event as it came.
    const decided = await replay("a", spawnEntry(spawnedA), pendingJoin, joinResult(',"error":null'));
    assert.equal(decided.action.type, "finish");
    const journal = (toPlain(toTree(decided.state)) as any)["journal"];
    assert.equal(journal[1]["value"]["children"][0]["diffs"][0]["bytes"], null);
    for (const event of [
      joinResult("", "r/0/a", "done"),
      joinResult("", "has space"),
      '{"type":"join","value":{"children":[{"key":"a"}]}}',
      '{"type":"join","value":{}}',
    ]) {
      assert.equal(await reason("a", spawnEntry(spawnedA), pendingJoin, event), ScriptErrorReason.BadJournal, event);
    }
    // A pending spawn and a spawn entry are recordable (section 6.8.2): the outcome completes it.
    const pending = await replay("a", "[]", `{"type":"spawn","args":"${spawnDigest}"}`, `{"type":"spawn","value":${spawnedA}}`);
    assert.deepEqual(toPlain(toTree(pending.action)), { type: "join" });
    // An entry of an unknown type is not.
    assert.equal(await reason("a", `[{"type":"fork","args":"${spawnDigest}"}]`, pendingJoin, emptyJoin), ScriptErrorReason.BadJournal);
  });

  test("the script capabilities include children", () => {
    assert.ok(SCRIPT_CAPABILITIES.includes("children"));
    assert.equal(DEFAULT_MCP_ROUNDS, 8);
    assert.equal(MAX_MCP_ROUNDS, 64);
  });
});

/** The event of an MCP tool that needs input; requests is the JSON object of data.input_requests. */
function inputRequired(name: string, continuation: string, requests: string): string {
  return (
    `{"type":"tool","name":"${name}","error":{"code":"tool_failed","message":"needs input","data":` +
    `{"reason":"input_required","continuation":"${continuation}","input_requests":${requests}}}}`
  );
}

function mcpScript(results: unknown[], maxRounds?: number) {
  return async (ctx: ScriptContext) => {
    try {
      const outcome = await ctx.mcpCall("tracker", "create_issue", { title: "t" }, maxRounds === undefined ? {} : { maxRounds });
      results.push(outcome);
      return ctx.success({ value: outcome.raw, evidence: outcome.evidence });
    } catch (error) {
      if (!(error instanceof ReinsError)) throw error;
      results.push(error);
      return ctx.success({ error });
    }
  };
}

describe("mcpCall", () => {
  test("answers the requests in UTF-16 order of their keys", async () => {
    // U+1F600 is a surrogate pair (0xD83D 0xDE00) and sorts before U+E000 in UTF-16, after it in
    // code points and in UTF-8 bytes; "b" sorts after "B".
    const requests =
      '{"\\ue000":{"kind":"elicitation","prompt":"private use"},' +
      '"\\ud83d\\ude00":{"kind":"elicitation","prompt":"emoji","schema":true},' +
      '"b":{"kind":"sampling","role":"writer","request":{"n":1.50}},' +
      '"B":{"kind":"elicitation","prompt":"upper","schema":null}}';
    const asked: string[] = [];
    const results: unknown[] = [];
    const steps = await play(mcpScript(results), (_, action) => {
      if (action["type"] === "tool") {
        if (action["name"] === "mcp.tracker.create_issue") {
          assert.deepEqual(action["args"], { title: "t" });
          return inputRequired("mcp.tracker.create_issue", "mc_1", requests);
        }
        assert.equal(action["name"], "mcp.tracker");
        assert.deepEqual(action["args"], {
          continuation: "mc_1",
          responses: { B: "upper!", b: { text: "drafted" }, "\ue000": "private use!", "\u{1f600}": "emoji!" },
        });
        return '{"type":"tool","name":"mcp.tracker","value":{"issue":42},"evidence":[{"name":"filed","passed":true,"call":"c","effect":"e","tool":"mcp.tracker"}]}';
      }
      if (action["type"] === "input") {
        asked.push(action["prompt"]);
        assert.equal(Object.hasOwn(action, "schema"), action["prompt"] === "emoji", JSON.stringify(action));
        return `{"type":"input","value":${JSON.stringify(action["prompt"] + "!")}}`;
      }
      assert.equal(action["type"], "model");
      assert.deepEqual(action["args"], { n: 1.5 });
      asked.push(`model ${action["name"]}`);
      return '{"type":"model","name":"writer","value":{"text":"drafted"}}';
    });
    assert.deepEqual(asked, ["upper", "model writer", "emoji", "private use"]);
    const output = finishOutput(steps);
    assert.deepEqual(output["value"], { issue: 42 });
    assert.equal(output["evidence"][0]["name"], "filed");
    assert.ok(results[0] instanceof ToolOutcome);
  });

  test("keeps the numbers of a sampling request exactly", async () => {
    const steps = await play(mcpScript([]), (step, action) => {
      if (step === 0) {
        return inputRequired("mcp.tracker.create_issue", "mc_1", '{"q":{"kind":"sampling","role":"writer","request":{"big":12345678901234567890123,"t":1.50}}}');
      }
      if (action["type"] === "model") return '{"type":"model","name":"writer","value":{"text":"drafted"}}';
      return '{"type":"tool","name":"mcp.tracker","value":{"issue":42}}';
    });
    // The model action carries the request as the server wrote it.
    assert.ok(steps[1]!.wire!.includes('"big":12345678901234567890123'), steps[1]!.wire);
    assert.ok(steps[1]!.wire!.includes('"t":1.50'), steps[1]!.wire);
    finishOutput(steps);
  });

  for (const [asked, answered] of [
    [0, 1],
    [-3, 1],
    [1, 1],
    [3, 3],
    [MAX_MCP_ROUNDS + 1, MAX_MCP_ROUNDS],
    [undefined, DEFAULT_MCP_ROUNDS],
  ] as [number | undefined, number][]) {
    test(`gives up after the rounds it may answer (asked ${asked})`, async () => {
      const results: unknown[] = [];
      let companions = 0;
      const steps = await play(mcpScript(results, asked), (step, action) => {
        if (action["type"] === "tool") {
          if (action["name"] === "mcp.tracker") companions++;
          return inputRequired(action["name"], `mc_${step}`, '{"q":{"kind":"elicitation","prompt":"again?"}}');
        }
        assert.equal(action["type"], "input");
        return '{"type":"input","value":"yes"}';
      });
      finishOutput(steps);
      const failure = results.at(-1);
      assert.ok(failure instanceof ReinsError && failure.code === "blocked" && failure.data === undefined);
      assert.equal(failure.message, `the MCP server tracker kept asking for input after ${answered} rounds`);
      assert.equal(companions, answered);
    });
  }

  const unreadable: [string, string][] = [
    ["no continuation", '{"reason":"input_required","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}'],
    ["a continuation that is not text", '{"reason":"input_required","continuation":7,"input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}'],
    ["no requests", '{"reason":"input_required","continuation":"c","input_requests":{}}'],
    ["requests that are a list", '{"reason":"input_required","continuation":"c","input_requests":[{"kind":"elicitation","prompt":"p"}]}'],
    ["a request that is not an object", '{"reason":"input_required","continuation":"c","input_requests":{"q":"p"}}'],
    ["an unknown kind", '{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"url","prompt":"p"}}}'],
    ["an elicitation without a prompt", '{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"elicitation"}}}'],
    [
      "a schema that is text",
      '{"reason":"input_required","continuation":"c","input_requests":{"a":{"kind":"elicitation","prompt":"p"},"q":{"kind":"elicitation","prompt":"p","schema":"object"}}}',
    ],
    ["a role that is not a name", '{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"sampling","role":"no role","request":{}}}}'],
    ["a sampling request that is not an object", '{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"sampling","role":"writer","request":[]}}}'],
    ["another reason", '{"reason":"not_found","continuation":"c","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}'],
    ["no data", "null"],
  ];
  for (const [name, data] of unreadable) {
    test(`rejects with what it cannot answer: ${name}`, async () => {
      const results: unknown[] = [];
      const steps = await play(mcpScript(results), (step) => {
        assert.equal(step, 0);
        return `{"type":"tool","name":"mcp.tracker.create_issue","error":{"code":"tool_failed","message":"cannot","data":${data}}}`;
      });
      finishOutput(steps);
      const failure = results[0];
      assert.equal(steps.length, 2);
      assert.ok(failure instanceof ReinsError && failure.code === "tool_failed" && failure.message === "cannot");
    });
  }

  test("rejects with another error code that has input_required data", async () => {
    const results: unknown[] = [];
    finishOutput(
      await play(mcpScript(results), (step) => {
        assert.equal(step, 0);
        return '{"type":"tool","name":"mcp.tracker.create_issue","error":{"code":"blocked","message":"no","data":{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}}}';
      }),
    );
    assert.ok(results[0] instanceof ReinsError && results[0].code === "blocked");
  });

  test("rejects with the error of an input", async () => {
    const results: unknown[] = [];
    const steps = await play(mcpScript(results), (step, action) => {
      if (action["type"] === "tool") {
        assert.equal(step, 0);
        return inputRequired("mcp.tracker.create_issue", "mc_1", '{"q":{"kind":"elicitation","prompt":"which?"}}');
      }
      return '{"type":"input","error":{"code":"cancelled","message":"no answer"}}';
    });
    finishOutput(steps);
    assert.equal(steps.length, 3);
    assert.ok(results[0] instanceof ReinsError && results[0].code === "cancelled");
  });

  test("starts when it is first awaited", async () => {
    const steps = await play(
      async (ctx) => {
        const later = ctx.mcpCall("tracker", "later");
        const first = await ctx.tool("first", {});
        const second = await later;
        void ctx.mcpCall("tracker", "never");
        return ctx.success({ first: first.raw, second: second.raw });
      },
      (_, action) => `{"type":"tool","name":"${action["name"]}","value":${JSON.stringify(action["name"])}}`,
    );
    assert.deepEqual(
      steps.map((step) => step.action!["name"] ?? step.action!["type"]),
      ["first", "mcp.tracker.later", "finish"],
    );
  });
});
