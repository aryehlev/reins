// The cross-language script journal tests: the TypeScript script controller writes and reads the
// journal of reins_core::script and of the Go binding exactly. In every scenario Rust, Go and
// TypeScript decide each request identically (state, action and custom events, or the same
// error), each continuing from the others' states. Ports of bindings/go/script_journal_test.go
// and bindings/go/script_edge_test.go.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";

import { JsonNumber, type Tree, type TreeObject, argsHash, isTreeObject, jsonEqual, parseTree, stringify, toPlain, writeWire } from "../src/json.ts";
import { decideCall } from "../src/served.ts";
import {
  type Decided,
  type Helpers,
  type Responder,
  SCRIPTS,
  decideEverywhere,
  errorMessage,
  journalScenario,
  journalSkip,
  pythonHelperPath,
  requestText,
  resetUnstable,
  show,
  startHelpers,
} from "./journal.ts";
import { repoRoot } from "./paths.ts";

const skip = journalSkip();

function reply(decided: Decided): TreeObject | undefined {
  const value = decided["reply"];
  return isTreeObject(value) ? value : undefined;
}

function actionOf(decided: Decided): TreeObject {
  const action = reply(decided)?.["action"];
  assert.ok(isTreeObject(action), `no action in ${show(decided)}`);
  return action;
}

/** Every language decides one request; all must agree. */
async function decideAll(helpers: Helpers, name: string, request: string, label: string): Promise<Decided> {
  return (await decideEverywhere(helpers, name, request, label))[0]!;
}

const shoutFailure = "test_empty_input: expected '' but got '!'";

/** Answers like the repair exchange: the first patch fails its check, the second passes. */
function repairResponder(models: string[]): Responder {
  let attempt = 0;
  return (_step, action) => {
    if (action["type"] === "model") {
      const patch = models[attempt % models.length]!;
      attempt++;
      return `{"type":"model","name":"coder","value":{"patch":${JSON.stringify(patch)}}}`;
    }
    const args = action["args"] as TreeObject;
    if (args["patch"] === "second") {
      return `{"type":"tool","name":"check_patch","value":{"passed":true},"evidence":[{"name":"check_patch","passed":true,"summary":"2 of 2 passed","call":"call_4","effect":"run/3","tool":"check_patch","workspace":"ws_1","revision":"rev_1"}]}`;
    }
    return `{"type":"tool","name":"check_patch","value":{"passed":false,"failure":${JSON.stringify(shoutFailure)}},"evidence":[{"name":"check_patch","passed":false,"call":"call_2","effect":"run/1","tool":"check_patch","data":null}]}`;
  };
}

/** Answers every action of the probe script; the input request gets answer. */
function probeResponder(answer: string): Responder {
  return (_step, action) => {
    switch (action["type"]) {
      case "model": {
        const i = (action["args"] as TreeObject)["i"];
        return (
          `{"type":"model","name":"coder","value":{"note":"note ${String(i)}","float":1.50,"big":12345678901234567890,"tiny":-0,"exp":1E-7,` +
          `"text":"\\u0001\\u007f\u{e9}\u{2028}\\"\\\\"}}`
        );
      }
      case "tool":
        if (action["name"] === "missing") {
          return `{"type":"tool","name":"missing","error":{"code":"x_missing","message":"there is no such tool","data":{"tool":"missing"}}}`;
        }
        if (action["workspace"] === "ws_2") {
          return `{"type":"tool","name":"workspace.read","error":{"code":"not_found","message":"no a.txt","retryable":false,"data":{}}}`;
        }
        return `{"type":"tool","name":"workspace.read","value":{"text":"hello"},"evidence":[{"name":"read","passed":true,"call":"c1","effect":"run/3","tool":"workspace.read","data":null}]}`;
      case "checkpoint":
        return `{"type":"checkpoint","value":{}}`;
      case "input":
        return `{"type":"input","value":${JSON.stringify(answer)}}`;
    }
    throw new Error(`an unexpected action ${writeWire(action)}`);
  };
}

describe("script journals are shared with Rust and Go", { skip }, () => {
  let helpers: ReturnType<typeof startHelpers>;
  before(() => {
    helpers = startHelpers();
  });
  after(() => helpers.close());

  test("repair", async () => {
    const repairInput = `{"task":"Return an empty string if the input is empty.","max_attempts":2}`;
    let decisions = await journalScenario(helpers, "repair", repairInput, repairResponder(["first", "second"]));
    const last = decisions.at(-1)!;
    assert.equal(decisions.length, 5);
    assert.equal(actionOf(last)["type"], "finish");

    decisions = await journalScenario(helpers, "repair", `{"task":"t","max_attempts":1}`, repairResponder(["first"]));
    assert.match(writeWire(actionOf(decisions.at(-1)!)), /still fails after 1 attempts/);

    // max_attempts 2.0 is not an i64 for serde_json: one attempt.
    decisions = await journalScenario(
      helpers,
      "repair",
      `{"task":"t","max_attempts":2.0}`,
      () => `{"type":"model","name":"coder","error":{"code":"model_failed","message":"overloaded","retryable":true}}`,
    );
    assert.match(writeWire(actionOf(decisions.at(-1)!)), /model action failed/);
  });

  test("actions are asked for when they are awaited", async () => {
    // Two actions created first and awaited in the other order: b is the first step in Rust,
    // TypeScript and Python (their actions are lazy), and Go's version calls b first; an action
    // that is never awaited is never asked for.
    const decisions = await journalScenario(
      helpers,
      "deferred",
      "{}",
      (_step, action) => `{"type":"tool","name":${JSON.stringify(action["name"])},"value":${JSON.stringify(action["name"])}}`,
    );
    assert.equal(decisions.length, 3);
    const expected = [`{"type":"tool","name":"b","args":{"n":2}}`, `{"type":"tool","name":"a","args":{"n":1}}`, `{"type":"finish","output":{"a":"a","b":"b"}}`];
    for (const [index, want] of expected.entries()) {
      const action = actionOf(decisions[index]!);
      assert.ok(jsonEqual(action, parseTree(want).value), `step ${index}: ${writeWire(action)}, want ${want}`);
    }
  });

  test("the Python script runner takes part", { skip: pythonHelperPath().skip ?? false }, () => {
    assert.ok(helpers.python !== undefined);
  });

  test("probe", async () => {
    for (const answer of ["done", "blocked", "workspace", "fail", "tool error"]) {
      const decisions = await journalScenario(helpers, "probe", `{"n":2}`, probeResponder(answer));
      assert.ok(reply(decisions.at(-1)!), `probe ${answer}: ${show(decisions.at(-1)!)}`);
    }
    await journalScenario(helpers, "probe", `{"n":0}`, probeResponder("done"));
    await journalScenario(helpers, "probe", `null`, probeResponder("done"));
  });

  test("what each language rejects, with the same message", async () => {
    const firstModel = argsHash({ i: 0, ratio: 0.5, text: "\u{e9}\u{2028}<&>\u{1F600}" });
    const request = (input: string, state: string, event: string) => requestText("run/9", input, state, event);
    const probe = (state: string, event: string) => request(`{"n":1}`, state, event);
    const pending = `{"type":"model","name":"coder","args":"${firstModel}"}`;
    const otherPending = `{"type":"model","name":"coder","args":"sha256:0000"}`;
    const modelEvent = `{"type":"model","name":"coder","value":{"note":"x"}}`;
    const repairModel = argsHash({ task: "t" });
    const repairTool = argsHash({ patch: "p" });
    const cases: Record<string, [string, string]> = {
      "no journal": ["probe", probe(`{"journal":{"not":"an array"}}`, `{"type":"start"}`)],
      "null journal": ["probe", probe(`{"journal":null}`, `{"type":"start"}`)],
      "start twice": ["probe", probe(`{"journal":[],"pending":${pending}}`, `{"type":"start"}`)],
      "no pending": ["probe", probe(`{"journal":[]}`, modelEvent)],
      "wrong outcome": ["probe", probe(`{"journal":[],"pending":${pending}}`, `{"type":"checkpoint","value":{}}`)],
      "pending not an object": ["probe", probe(`{"journal":[],"pending":7}`, modelEvent)],
      "other arguments": ["probe", probe(`{"journal":[],"pending":${otherPending}}`, modelEvent)],
      "other name": ["probe", probe(`{"journal":[{"type":"model","name":"writer","args":"${firstModel}","value":1}]}`, `{"type":"start"}`)],
      "entry not an object": ["probe", probe(`{"journal":[5]}`, `{"type":"start"}`)],
      "error outcome": [
        "probe",
        probe(
          `{"journal":[],"pending":${pending}}`,
          `{"type":"model","name":"coder","error":{"code":"x_fine","message":"m","data":{"big":12345678901234567890}}}`,
        ),
      ],
      "unreadable error": [
        "probe",
        probe(`{"journal":[{"type":"model","name":"coder","args":"${firstModel}","error":{"code":"bogus","message":"m"}}]}`, `{"type":"start"}`),
      ],
      "ended early": [
        "repair",
        request(
          `{"task":"t"}`,
          `{"journal":[` +
            `{"type":"model","name":"coder","args":"${repairModel}","value":{"patch":"p"}},` +
            `{"type":"tool","name":"check_patch","args":"${repairTool}","value":{"passed":true}},` +
            `{"type":"tool","name":"check_patch","args":"${repairTool}","value":{"passed":true}}]}`,
          `{"type":"start"}`,
        ),
      ],
    };
    for (const [name, [script, line]] of Object.entries(cases)) {
      await decideAll(helpers, script, line, name);
    }
  });

  test("the journal bound is measured identically", async () => {
    // A model output that puts the state just over 1 MiB fails every language with the same size
    // in the message, and one just under passes them all.
    const first = await helpers.rust.decide("probe", requestText("run/9", `{"n":1}`, "{}", `{"type":"start"}`));
    const state = writeWire(reply(first)!["state"]!);
    const outcomes: string[] = [];
    for (const size of [(1 << 20) - 520, (1 << 20) - 260, 1 << 20]) {
      const text = "\u{e9}\u{2028}\"x".repeat(Math.floor(size / 8));
      const event = `{"type":"model","name":"coder","value":{"note":${JSON.stringify(text)},"n":[1.0,1e21,1.5e-7,100000000000000000000]}}`;
      const decided = await decideAll(helpers, "probe", requestText("run/9", `{"n":1}`, state, event), `journal bound at ${size}`);
      outcomes.push(errorMessage(decided));
    }
    assert.equal(outcomes[0], "");
    assert.match(outcomes[2]!, /^the script journal needs \d+ bytes, more than its limit of 1048576 bytes$/);
  });
});

describe("the repair script matches the recorded exchanges", () => {
  for (const name of ["repair", "repair-blocked", "repair-denied"]) {
    test(name, async () => {
      const lines = readFileSync(join(repoRoot, "protocol", "fixtures", "exchanges", `${name}.jsonl`), "utf8").trim().split("\n");
      const controller = SCRIPTS["repair"]!();
      let state = "{}";
      let request = "";
      for (const [index, line] of lines.entries()) {
        if (index % 2 === 0) {
          // The recorded request, with the script's own state in place of the hand-written one.
          const message = parseTree(line).value as TreeObject;
          message["state"] = parseTree(state).value;
          request = writeWire(message);
          continue;
        }
        const recorded = parseTree(line).value as TreeObject;
        const decision = await controller.decide(decideCall(request));
        assert.ok(jsonEqual(decision.action, recorded["action"]), `${name} line ${index}: the script proposes ${stringify(decision.action)}, the recording ${writeWire(recorded["action"]!)}`);
        assert.equal(decision.emit, undefined);
        assert.equal(recorded["emit"], undefined);
        state = stringify(decision.state);
      }
    });
  }
});

// edgeText holds every character class that the escaping rules treat differently: controls,
// quotes, the line separators that JavaScript and Go's encoder escape, HTML characters, a
// combining sequence, the last BMP character, a surrogate pair and right-to-left text.
const edgeText =
  "\u{0}\u{1}\u{1f}\u{7f}\"\\/\b\f\n\r\t\u{2028}\u{2029}<&>\u{e9}" + "e\u{301}\u{ffff}\u{1F600}\u{5e9}\u{5dc}\u{5d5}\u{5dd}";

// edgeKeys are object member names whose order differs between UTF-8, code points and UTF-16.
const edgeKeys: Record<string, unknown> = {
  "": 0,
  "\u{0}": 1,
  "\u{0}workspace": "not the workspace",
  a: 2,
  A: 3,
  "\u{e9}": 4,
  "e\u{301}": 5,
  "\u{e000}": 6,
  "\u{ffff}": 7,
  "\u{1F600}": 8,
  "\u{2028}": 9,
  "\u{5e9}\u{5dc}\u{5d5}\u{5dd}": 10,
  "~": 11,
};

// edgeNumbers are number literals at the edges of what every language keeps exactly.
const edgeNumbers =
  `{"u64max":18446744073709551615,"i64min":-9223372036854775808,` +
  `"two53plus1":9007199254740993,"negzero":-0,"negzerof":-0.0,"one":1.0,"onefifty":1.50,` +
  `"e21":1e21,"E21":1E+21,"tiny":5e-324,"max":1.7976931348623157e308,"sum":0.30000000000000004,` +
  `"small":1.5e-7,"frac":123456789.12345679,"neg":-1.5e300}`;

function nested(depth: number): string {
  return `{"a":[`.repeat(depth) + `"bottom"` + `]}`.repeat(depth);
}

const raw = (text: string) => parseTree(text).value;

function echoResponder(): Responder {
  return (step, action) => {
    const name = typeof action["name"] === "string" ? action["name"] : "";
    switch (action["type"]) {
      case "model":
        return `{"type":"model","name":${JSON.stringify(name)},"value":{"text":${JSON.stringify(edgeText)},"keys":${JSON.stringify(edgeKeys)},"numbers":${edgeNumbers},"deep":${nested(40)},"step":${step}}}`;
      case "tool":
        if (name.startsWith("fails")) {
          return `{"type":"tool","name":${JSON.stringify(name)},"error":{"code":"x_tool_broke","message":${JSON.stringify("it broke: " + edgeText)},"retryable":false,"data":{"text":${JSON.stringify(edgeText)},"numbers":${edgeNumbers}}}}`;
        }
        return (
          `{"type":"tool","name":${JSON.stringify(name)},"value":{"text":${JSON.stringify(edgeText)},"numbers":${edgeNumbers}},"evidence":[` +
          `{"name":"check","passed":true,"summary":${JSON.stringify(edgeText)},"call":"c_1","effect":"run/1","tool":${JSON.stringify(name)},"data":{"keys":${JSON.stringify(edgeKeys)}}},` +
          `{"name":"check.2","passed":false,"call":"c_2","effect":"run/2","tool":${JSON.stringify(name)},"workspace":"ws_2","revision":"rev_9","data":null}]}`
        );
      case "checkpoint":
        return `{"type":"checkpoint","value":{}}`;
      case "input":
        return `{"type":"input","value":${JSON.stringify(edgeText)}}`;
    }
    throw new Error(`an unexpected action ${writeWire(action)}`);
  };
}

function echoInput(...calls: unknown[]): string {
  return stringify({ calls });
}

function finalOutput(decisions: Decided[]): TreeObject {
  const action = actionOf(decisions.at(-1)!);
  assert.equal(action["type"], "finish", `the scenario ended with ${writeWire(action).slice(0, 400)}`);
  return action["output"] as TreeObject;
}

function resultMessages(output: TreeObject): string[] {
  const results = output["results"];
  return (Array.isArray(results) ? results : []).map((result) => {
    const error = isTreeObject(result) ? result["error"] : undefined;
    const message = isTreeObject(error) ? error["message"] : undefined;
    return typeof message === "string" ? message : "";
  });
}

describe("script edge cases match Rust and Go", { skip }, () => {
  let helpers: ReturnType<typeof startHelpers>;
  before(() => {
    helpers = startHelpers();
  });
  after(() => helpers.close());
  const long = "ab\u{e9}\u{1F600}\u{2028}\"".repeat(20000);

  test("unicode, numbers and nesting", async () => {
    const args = { keys: edgeKeys, text: edgeText, deep: raw(nested(40)), numbers: raw(edgeNumbers) };
    const decisions = await journalScenario(
      helpers,
      "echo",
      echoInput(
        { kind: "emit", name: "x_before", data: { text: edgeText } },
        { kind: "model", name: "coder", args },
        { kind: "tool", name: "fs.read-1", args },
        { kind: "tool_in", name: "fs.read-1", workspace: "ws_2", args },
        { kind: "tool", name: "fails.too", args: { "\u{0}workspace": "ws_2" } },
        { kind: "input", prompt: edgeText },
        { kind: "checkpoint", label: "\u{5d7}\u{5e6}\u{5d9} \u{1F600}" },
        { kind: "checkpoint" },
        { kind: "model", name: "coder", args: { long } },
      ),
      echoResponder(),
    );
    assert.equal(decisions.length, 9);
    assert.equal(resultMessages(finalOutput(decisions))[4], "it broke: " + edgeText);
  });

  test("custom events", async () => {
    const decisions = await journalScenario(
      helpers,
      "echo",
      echoInput(
        { kind: "emit", name: "x_none" },
        { kind: "emit", name: "x_null", data: null },
        { kind: "emit", name: "x_text", data: edgeText },
        { kind: "emit", name: "x_numbers", data: raw(edgeNumbers) },
        { kind: "checkpoint", label: "" },
        { kind: "emit", name: "x_after", data: [] },
      ),
      echoResponder(),
    );
    const emitted = reply(decisions[0]!)!["emit"] as TreeObject[];
    assert.equal(emitted.length, 4);
    assert.equal(Object.hasOwn(emitted[0]!, "data"), false, "an emit without data carries data");
    assert.equal(emitted[1]!["data"], null, "an emit with null data lost it");
    assert.equal(decisions.length, 2);
    const later = writeWire(reply(decisions[1]!)!["emit"] ?? null);
    assert.match(later, /x_after/);
    assert.doesNotMatch(later, /x_none/);
  });

  test("rejected arguments", async () => {
    const calls: unknown[] = [];
    const names = [
      "", "a b", "\u{e9}", "e\u{301}", "\u{0}", "a\u{200b}b", "\u{ad}", "a\u{9be}", "\u{ff9e}",
      "x\u{1F3FB}", "\u{378}", "a\"b\\c\n", "_ok", "x" + "y".repeat(128), "-a",
    ];
    for (const name of names) {
      calls.push({ kind: "model", name });
      calls.push({ kind: "tool", name });
    }
    for (const workspace of ["", "ws 1", "ws_\u{e9}", "\u{7f}", "w".repeat(201), "a\u{301}"]) {
      calls.push({ kind: "tool_in", name: "read", workspace });
    }
    for (const args of [
      new JsonNumber("5"), new JsonNumber("1.0"), new JsonNumber("1e21"), new JsonNumber("-0"),
      "\u{e9}\u{2028}\u{1}", [1, "x"], true, false, raw(`[{"a":{}}]`),
    ]) {
      calls.push({ kind: "model", name: "coder", args });
      calls.push({ kind: "tool", name: "read", args });
    }
    // An action the script cannot describe fails the decision with bad_arguments in every
    // language; the script does not see it as an error it could catch (section 6.8.7). Each call
    // comes after a checkpoint, so that the refusal comes when a journal is replayed too. "_ok" as
    // a model and as a tool are the only valid calls.
    let valid = 0;
    for (const call of calls) {
      const decisions = await journalScenario(helpers, "echo", echoInput({ kind: "checkpoint" }, call), echoResponder());
      const last = decisions.at(-1)!;
      const error = last["error"];
      if (error === undefined) {
        valid++;
        assert.equal(decisions.length, 3, stringify(call));
        assert.deepEqual(resultMessages(finalOutput(decisions)), ["", ""], stringify(call));
      } else {
        assert.equal(decisions.length, 2, stringify(call));
        assert.ok(isTreeObject(error) && error["code"] === "internal", show(last));
        assert.deepEqual(toPlain(error["data"]!), { reason: "bad_arguments" }, show(last));
      }
    }
    assert.equal(valid, 2);
  });

  test("an invalid custom event name fails the decision", async () => {
    for (const name of ["x \u{e9}", "", "x\u{301}"]) {
      const decisions = await journalScenario(
        helpers,
        "echo",
        echoInput({ kind: "emit", name, data: 1 }, { kind: "checkpoint" }),
        echoResponder(),
      );
      assert.match(errorMessage(decisions.at(-1)!), /is not a valid name$/);
    }
  });

  test("hand-written journals", async () => {
    const toolArgs = argsHash({});
    const inputArgs = argsHash({ prompt: "p" });
    // With one tool call the script finishes on the recorded entry, so the output shows what each
    // language read from it; with an input after it, how the second entry matched.
    const toolOnly = echoInput({ kind: "tool", name: "read" });
    const toolThenInput = echoInput({ kind: "tool", name: "read" }, { kind: "input", prompt: "p" });
    const start = `{"type":"start"}`;
    const withInput = (input: string, state: string) => requestText("run/5", input, state, start);
    const request = (state: string) => withInput(toolThenInput, state);
    const entry = (rest: string) => withInput(toolOnly, `{"journal":[{"type":"tool","name":"read","args":"${toolArgs}",${rest}}]}`);
    const evidence = (members: string) => entry(`"value":1,"evidence":[{"name":"c","passed":true,"call":"c1","effect":"run/1","tool":"read"${members}}]`);
    const cases: Record<string, string> = {
      "error with null retryable": entry(`"error":{"code":"x_a","message":"m","retryable":null}`),
      "error with null data": entry(`"error":{"code":"x_a","message":"m","data":null}`),
      "error with a stray member": entry(`"error":{"code":"x_a","message":"m","x_extra":1}`),
      "error without a message": entry(`"error":{"code":"x_a"}`),
      "error with a bad code": entry(`"error":{"code":"x_","message":"m"}`),
      "error that is a string": entry(`"error":"broken"`),
      "evidence with null members": evidence(`,"summary":null,"workspace":null,"revision":null`),
      "evidence with a stray member": evidence(`,"x_more":1`),
      "evidence that is not a list": entry(`"value":1,"evidence":{"name":"c"}`),
      "evidence with a workspace but no revision": evidence(`,"workspace":"ws_2"`),
      "evidence with a revision but no workspace": evidence(`,"revision":"rev_2"`),
      "evidence with a workspace and its revision": evidence(`,"workspace":"ws_2","revision":"rev_2"`),
      "no value": entry(`"evidence":[]`),
      "input with a name": request(
        `{"journal":[{"type":"tool","name":"read","args":"${toolArgs}","value":1},{"type":"input","name":"p","args":"${inputArgs}","value":2}]}`,
      ),
      "input with a null name": request(
        `{"journal":[{"type":"tool","name":"read","args":"${toolArgs}","value":1},{"type":"input","name":null,"args":"${inputArgs}","value":2}]}`,
      ),
      "name that is a number": request(`{"journal":[{"type":"tool","name":7,"args":"${toolArgs}","value":1}]}`),
      "args that are a number": request(`{"journal":[{"type":"tool","name":"read","args":7,"value":1}]}`),
    };
    for (const [name, line] of Object.entries(cases)) {
      await decideAll(helpers, "echo", line, name);
    }
  });

  test("the journal bound to the byte", async () => {
    const input = echoInput({ kind: "model", name: "coder" });
    const first = await helpers.rust.decide("echo", requestText("run/0", input, "{}", `{"type":"start"}`));
    const state = writeWire(reply(first)!["state"]!);
    const outcome = (padding: number) => {
      const value = `{"text":${JSON.stringify(edgeText)},"keys":${JSON.stringify(edgeKeys)},"numbers":${edgeNumbers},"pad":"${"a".repeat(padding)}"}`;
      return decideAll(helpers, "echo", requestText("run/1", input, state, `{"type":"model","name":"coder","value":${value}}`), `padding ${padding}`);
    };
    const over = await outcome(1 << 20);
    const match = /^the script journal needs (\d+) bytes, more than its limit of 1048576 bytes$/.exec(errorMessage(over));
    assert.ok(match, `a journal over 1 MiB: ${show(over)}`);
    const exact = (2 << 20) - Number(match[1]);
    assert.ok(reply(await outcome(exact)), "a journal of exactly 1 MiB was refused");
    assert.equal(
      errorMessage(await outcome(exact + 1)),
      "the script journal needs 1048577 bytes, more than its limit of 1048576 bytes",
    );
  });
});

describe("unstable scripts fail the same way in every language", { skip }, () => {
  const a = argsHash({ n: 1 });
  const b = argsHash({ n: 2 });
  const modes: Record<string, string> = {
    order: `the script is not deterministic: step 1 asked for tool b with arguments ${b}, but the journal records tool a with arguments ${a}`,
    args:
      `the script is not deterministic: step 1 asked for tool a with arguments ${argsHash({ n: 1, at: "second run" })}, ` +
      `but the journal records tool a with arguments ${a}`,
    fewer: "the script is not deterministic: the script ended after 0 steps, but the journal records 1",
    extra:
      `the script is not deterministic: step 1 asked for checkpoint - with arguments ${argsHash({ label: "extra" })}, ` +
      `but the journal records tool a with arguments ${a}`,
  };
  for (const [mode, want] of Object.entries(modes)) {
    test(mode, async () => {
      const helpers = startHelpers();
      try {
        resetUnstable();
        const decisions = await journalScenario(
          helpers,
          "unstable",
          `{"mode":${JSON.stringify(mode)}}`,
          (_step, action) => `{"type":"tool","name":${JSON.stringify(action["name"])},"value":null}`,
        );
        const last = decisions.at(-1)!;
        assert.equal(decisions.length, 2);
        assert.equal((last["error"] as TreeObject)["code"], "internal");
        assert.equal(errorMessage(last), want);
      } finally {
        await helpers.close();
      }
    });
  }

  test("an outcome for another action", async () => {
    const helpers = startHelpers();
    try {
      resetUnstable();
      const state = `{"journal":[],"pending":{"type":"tool","name":"a","args":"${a}"}}`;
      const events: [string, string][] = [
        [`{"type":"model","name":"a","value":1}`, "the outcome of model a arrived while the script waited for tool a"],
        [`{"type":"tool","name":"b","value":1}`, "the outcome of tool b arrived while the script waited for tool a"],
        [`{"type":"input","value":1}`, "the outcome of input - arrived while the script waited for tool a"],
        [`{"type":"checkpoint","value":{}}`, "the outcome of checkpoint - arrived while the script waited for tool a"],
        [`{"type":"tool","name":"a","value":"\u{e9}\u{2028}"}`, ""],
      ];
      for (const [event, want] of events) {
        const decided = await decideAll(helpers, "unstable", requestText("run/1", `{"mode":"order"}`, state, event), event);
        assert.equal(errorMessage(decided), want, `${event}: ${show(decided)}`);
        assert.equal(want === "", decided["error"] === undefined, `${event}: ${show(decided)}`);
        if (want !== "") {
          assert.deepEqual(toPlain((decided["error"] as TreeObject)["data"]!), { reason: "unexpected_event" }, show(decided));
        }
      }
    } finally {
      await helpers.close();
    }
  });
});

/** value with the members of every object in reverse order (a store or another language may write them in any order). */
function reversedMembers(value: Tree): Tree {
  if (Array.isArray(value)) return value.map(reversedMembers);
  if (!isTreeObject(value)) return value;
  const reversed: TreeObject = Object.create(null);
  for (const key of Object.keys(value).reverse()) reversed[key] = reversedMembers(value[key]!);
  return reversed;
}

describe("journals in another shape than the script's", { skip }, () => {
  let helpers: ReturnType<typeof startHelpers>;
  before(() => {
    helpers = startHelpers();
  });
  after(() => helpers.close());

  test("the member order of a journal does not matter", async () => {
    // Entries are read by member name and arguments are hashed in their canonical form, so a state,
    // its entries, their values and the next action's arguments in another member order give the
    // same decisions in every language.
    const calls = echoInput(
      raw(`{"kind":"model","name":"coder","args":{"b":1,"a":"\u{e9}","n":{"z":[1,{"y":2,"x":1}]}}}`),
      raw(`{"kind":"tool","name":"fs.read-1","args":{"path":"\u{1F600}.txt","mode":"r"}}`),
      raw(`{"kind":"tool","name":"fs.read-1","args":{"mode":"r","path":"\u{1F600}.txt"}}`),
      { kind: "checkpoint", label: "\u{5e9}\u{5dc}\u{5d5}\u{5dd}" },
    );
    const reorderedInput = writeWire(reversedMembers(raw(calls)));
    assert.notEqual(reorderedInput, calls);
    let state = "{}";
    let event = `{"type":"start"}`;
    for (let step = 0; step < 5; step++) {
      const plain = await decideAll(helpers, "echo", requestText(`run/${step}`, calls, state, event), `step ${step}`);
      const reordered = await decideAll(
        helpers,
        "echo",
        requestText(`run/${step}`, reorderedInput, writeWire(reversedMembers(raw(state))), event),
        `step ${step}, reordered`,
      );
      assert.ok(reply(plain) && reply(reordered), `step ${step}: ${show(plain)} / ${show(reordered)}`);
      assert.ok(jsonEqual(reply(plain)!["action"], reply(reordered)!["action"]), `step ${step}: ${show(plain)} / ${show(reordered)}`);
      assert.ok(jsonEqual(reply(plain)!["state"], reply(reordered)!["state"]), `step ${step}: ${show(plain)} / ${show(reordered)}`);
      const action = actionOf(plain);
      if (action["type"] === "finish") {
        assert.equal(((action["output"] as TreeObject)["results"] as Tree[]).length, 4);
        return;
      }
      state = writeWire(reply(plain)!["state"]!);
      event = echoResponder()(step, action);
    }
    assert.fail("the echo script did not finish");
  });

  test("strings are compared without normalization", async () => {
    // The journal recorded a tool call whose argument is "é" precomposed; the script now asks with
    // "é" decomposed: the hashes differ (section 2.6) and every language reports the same error.
    const recorded = argsHash({ text: "\u{e9}" });
    const asked = argsHash({ text: "e\u{301}" });
    assert.notEqual(recorded, asked);
    const decided = await decideAll(
      helpers,
      "echo",
      requestText(
        "run/1",
        echoInput({ kind: "tool", name: "t", args: { text: "e\u{301}" } }),
        `{"journal":[{"type":"tool","name":"t","args":"${recorded}","value":1}]}`,
        `{"type":"start"}`,
      ),
      "NFD after NFC",
    );
    assert.equal(
      errorMessage(decided),
      `the script is not deterministic: step 1 asked for tool t with arguments ${asked}, but the journal records tool t with arguments ${recorded}`,
    );
  });

  test("reordered effects in a journal", async () => {
    // Entries in another order than the script's actions (two tools with non-ASCII arguments
    // swapped, a model call moved before a tool call): a determinism error at the first entry that
    // differs, identical in every language; the same journal in order continues.
    const first = { path: "a/\u{1F600}", text: edgeText };
    const second = { path: "b/\u{fc}", big: 9007199254740991 };
    const calls = echoInput(
      { kind: "tool", name: "t", args: first },
      { kind: "model", name: "coder", args: second },
      { kind: "tool", name: "t", args: second },
    );
    const entries: Record<string, string> = {
      "tool-first": `{"type":"tool","name":"t","args":"${argsHash(first)}","value":1}`,
      model: `{"type":"model","name":"coder","args":"${argsHash(second)}","value":{"text":"x"}}`,
      "tool-second": `{"type":"tool","name":"t","args":"${argsHash(second)}","value":2}`,
    };
    const decide = (order: string[]) =>
      decideAll(
        helpers,
        "echo",
        requestText("run/3", calls, `{"journal":[${order.map((name) => entries[name]).join(",")}]}`, `{"type":"start"}`),
        order.join(", "),
      );
    assert.equal(actionOf(await decide(["tool-first", "model", "tool-second"]))["type"], "finish");
    const cases: [string[], string][] = [
      [
        ["model", "tool-first", "tool-second"],
        `step 1 asked for tool t with arguments ${argsHash(first)}, but the journal records model coder with arguments ${argsHash(second)}`,
      ],
      [
        ["tool-first", "tool-second", "model"],
        `step 2 asked for model coder with arguments ${argsHash(second)}, but the journal records tool t with arguments ${argsHash(second)}`,
      ],
      [
        ["tool-second", "model", "tool-first"],
        `step 1 asked for tool t with arguments ${argsHash(first)}, but the journal records tool t with arguments ${argsHash(second)}`,
      ],
    ];
    for (const [order, want] of cases) {
      const decided = await decide(order);
      assert.equal((decided["error"] as TreeObject | undefined)?.["code"], "internal", show(decided));
      assert.equal(errorMessage(decided), `the script is not deterministic: ${want}`);
    }
  });
});

describe("child runs and MCP input are journaled alike in every language", { skip }, () => {
  let helpers: ReturnType<typeof startHelpers>;
  before(() => {
    helpers = startHelpers();
  });
  after(() => helpers.close());

  const childrenInput =
    '{"children":[{"key":"lexer","input":{"part":"lexer","big":12345678901234567890}},' +
    '{"key":"ast","controller":"reviewer","input":[1,"\\u00e9"],"budget":{"max_steps":20,"max_cost_usd":0.5},"grants":[]}]}';

  for (const refuseFirst of [false, true]) {
    test(`spawn and join (the first join refused: ${refuseFirst})`, async () => {
      const decisions = await journalScenario(helpers, "children", childrenInput, (_step, action) => {
        if (action["type"] === "spawn") {
          return '{"type":"spawn","value":{"children":[{"key":"lexer","run":"run/0/lexer"},{"key":"ast","run":"run/0/ast"}]}}';
        }
        if (Object.hasOwn(action, "runs") && refuseFirst) {
          return '{"type":"join","error":{"code":"validation_failed","message":"run/0/lexer is not a child of this run","data":{"stage":"input","path":"/runs/0","reason":"not_a_child"}}}';
        }
        if (Object.hasOwn(action, "runs")) {
          return (
            '{"type":"join","value":{"children":[{"key":"lexer","run":"run/0/lexer","status":"completed","output":{"tokens":12},' +
            '"diffs":[{"ref":"diff_4","workspace":"ws_1","base_revision":"rev_1","revision":"rev_2","bytes":120,' +
            '"digest":"sha256:786176297c9eeed3eb1b3836e365ccbad88407049c07bb6e5484e1c80dcd9c9f","files":[{"path":"lexer.py","change":"modified"}]}],' +
            '"evidence":[{"name":"tests","passed":true,"summary":"3 passed","data":{"n":3},"call":"call_1","effect":"run/0/lexer/3","tool":"exec.run","workspace":"ws_1","revision":"rev_2"}]}]}}'
          );
        }
        return '{"type":"join","value":{"children":[{"key":"ast","run":"run/0/ast","status":"failed","diffs":[],"evidence":[],"error":{"code":"blocked","message":"no plan","data":{"why":1.50}}}]}}';
      });
      assert.equal(decisions.length, 4);
      assert.equal(actionOf(decisions.at(-1)!)["type"], "finish");
      assert.ok(writeWire(decisions[0]!).includes("12345678901234567890"));
    });
  }

  test("no children is refused, duplicate keys are proposed, alike", async () => {
    for (const input of ['{"children":[]}', '{"children":[{"key":"a","input":1},{"key":"a","input":2}]}']) {
      await decideAll(helpers, "children", requestText("run/0", input, "{}", '{"type":"start"}'), input);
    }
  });

  const requests =
    '{"\\ue000":{"kind":"elicitation","mode":"form","prompt":"File it now?","schema":{"type":"object"}},' +
    '"\\ud83d\\ude00":{"kind":"elicitation","prompt":"Add a label?","schema":null},' +
    '"draft":{"kind":"sampling","role":"writer","request":{"messages":[{"role":"user","content":"Describe it."}],"max_tokens":256}}}';
  const inputRequired = (name: string, continuation: string, asked: string) =>
    `{"type":"tool","name":"${name}","error":{"code":"tool_failed","message":"needs input","data":{"reason":"input_required","continuation":"${continuation}","input_requests":${asked}}}}`;

  for (const [input, ends] of [
    ['{"args":{"title":"Crash"}}', '"issue":42'],
    ['{"args":{"title":"Crash"},"rounds":1}', "kept asking for input after 1 rounds"],
    ['{"rounds":0}', "kept asking for input after 1 rounds"],
  ] as const) {
    test(`mcp_call ${input}`, async () => {
      const decisions = await journalScenario(helpers, "mcp", input, (step, action) => {
        if (action["type"] === "tool") {
          if (action["name"] === "mcp.tracker.create_issue" || step < 6) return inputRequired(String(action["name"]), `mc_${step}`, requests);
          return '{"type":"tool","name":"mcp.tracker","value":{"issue":42},"evidence":[{"name":"filed","passed":true,"call":"c","effect":"run/9","tool":"mcp.tracker"}]}';
        }
        if (action["type"] === "input") return '{"type":"input","value":{"action":"accept","content":{"n":1.50}}}';
        return '{"type":"model","name":"writer","value":{"text":"drafted"}}';
      });
      assert.ok(writeWire(actionOf(decisions.at(-1)!)).includes(ends), show(decisions.at(-1)!));
    });
  }

  test("an MCP failure whose requests cannot be read is returned", async () => {
    const decisions = await journalScenario(helpers, "mcp", "{}", (_step, action) =>
      inputRequired(String(action["name"]), "mc_1", '{"q":{"kind":"elicitation","prompt":"p","schema":"text"}}'),
    );
    assert.equal(decisions.length, 2);
    assert.ok(writeWire(actionOf(decisions.at(-1)!)).includes("needs input"));
  });
});
