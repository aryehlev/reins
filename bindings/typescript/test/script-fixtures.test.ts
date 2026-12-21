// The script controller against the protocol's journal fixtures (specification sections 6.8 and
// 14): every conversation of protocol/fixtures/journal that MANIFEST.json lists is replayed through
// ScriptController running the reference script journal-echo (section 6.8.8), one decide request
// at a time, with no runtime. Every reply must equal the recorded one as a JSON value; every
// recorded error must match by code and data. The digests of args-digests.json are recomputed
// with actionDigest. This is the TypeScript port of core/tests/script_fixtures.rs.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import { ReinsError } from "../src/errors.ts";
import { type Tree, type TreeObject, argsHash, canonical, isTreeObject, parseTree, serdeText, toPlain, utf8Length, writeWire } from "../src/json.ts";
import {
  DEFAULT_JOURNAL_LIMIT,
  DEFAULT_MCP_ROUNDS,
  MAX_JOURNAL_LIMIT,
  MIN_JOURNAL_LIMIT,
  type Outcome,
  SCRIPT_ERROR_REASONS,
  type ScriptContext,
  ScriptController,
  actionDigest,
  journalSize,
  script,
  scriptErrorReason,
} from "../src/script.ts";
import { decideCall, decisionReply } from "../src/served.ts";
import { validateOutbound } from "./helpers.ts";
import { haveProtocol, protocolDir } from "./paths.ts";

const skip = haveProtocol ? false : "the protocol directory is not next to the package";

interface JournalEntry {
  kind?: string;
  script?: string;
  pairs?: number;
  journal_limit?: number;
}

function manifestJournal(): Record<string, JournalEntry> {
  if (!haveProtocol) return {};
  const manifest = JSON.parse(readFileSync(join(protocolDir, "fixtures", "MANIFEST.json"), "utf8")) as { journal: Record<string, JournalEntry> };
  return manifest.journal;
}

function conversations(): [string, JournalEntry][] {
  return Object.entries(manifestJournal())
    .filter(([, entry]) => entry.kind !== "args-digests")
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
}

/** serde_json's value[key]: undefined unless value is an object with that member. */
function member(value: Tree | undefined, key: string): Tree | undefined {
  return isTreeObject(value) && Object.hasOwn(value, key) ? value[key] : undefined;
}

function text(value: Tree | undefined, key: string): string {
  const found = member(value, key);
  return typeof found === "string" ? found : "";
}

/** What an action's outcome adds to the results of journal-echo, or the error to throw. */
function record(outcome: TreeObject | undefined, failure: ReinsError | undefined, step: Tree, results: unknown[]): void {
  if (failure === undefined) results.push(outcome);
  else if (member(step, "on_error") === "raise") throw failure;
  else results.push({ error: failure.toJSON() });
}

/** Runs an action of journal-echo: its outcome, or the ReinsError it failed with. */
async function attempt(perform: () => Promise<TreeObject>): Promise<[TreeObject | undefined, ReinsError | undefined]> {
  try {
    return [await perform(), undefined];
  } catch (error) {
    if (error instanceof ReinsError) return [undefined, error];
    throw error;
  }
}

/** The reference script journal-echo (section 6.8.8). */
async function journalEcho(ctx: ScriptContext): Promise<Outcome> {
  const steps = member(ctx.rawTask, "steps");
  const results: unknown[] = [];
  for (const step of Array.isArray(steps) ? steps : []) {
    const args = member(step, "args");
    const kind = text(step, "do");
    switch (kind) {
      case "model": {
        const [outcome, failure] = await attempt(async () => ({ value: (await ctx.model(text(step, "name"), args)) as Tree }));
        record(outcome, failure, step, results);
        break;
      }
      case "tool": {
        const workspace = member(step, "workspace");
        const [outcome, failure] = await attempt(async () => {
          const output = typeof workspace === "string" ? await ctx.toolIn(workspace, text(step, "name"), args) : await ctx.tool(text(step, "name"), args);
          const out: TreeObject = Object.create(null);
          out["value"] = output.raw;
          if (output.evidence !== null) out["evidence"] = output.evidence as unknown as Tree;
          return out;
        });
        record(outcome, failure, step, results);
        break;
      }
      case "input": {
        const schema = member(step, "schema");
        const [outcome, failure] = await attempt(async () => ({
          value: (await (schema === undefined || schema === null ? ctx.input(text(step, "prompt")) : ctx.input(text(step, "prompt"), schema))) as Tree,
        }));
        record(outcome, failure, step, results);
        break;
      }
      case "checkpoint": {
        const label = member(step, "label");
        const [outcome, failure] = await attempt(async () => {
          await ctx.checkpoint(typeof label === "string" ? label : null);
          return { value: Object.create(null) as TreeObject };
        });
        record(outcome, failure, step, results);
        break;
      }
      case "spawn": {
        const children = member(step, "children");
        const [outcome, failure] = await attempt(async () => {
          const spawned = await ctx.spawn((Array.isArray(children) ? children : []) as never);
          return { value: { children: spawned } as unknown as Tree };
        });
        record(outcome, failure, step, results);
        break;
      }
      case "join": {
        const runs = member(step, "runs");
        const [outcome, failure] = await attempt(async () => {
          const joined = await ctx.join(runs === undefined || runs === null ? undefined : (runs as string[]));
          return { value: { children: joined } as unknown as Tree };
        });
        record(outcome, failure, step, results);
        break;
      }
      case "mcp_call": {
        const rounds = member(step, "max_rounds");
        const [outcome, failure] = await attempt(async () => {
          const output = await ctx.mcpCall(text(step, "server"), text(step, "tool"), args, {
            maxRounds: rounds === undefined ? DEFAULT_MCP_ROUNDS : Number(toPlain(rounds)),
          });
          const out: TreeObject = Object.create(null);
          out["value"] = output.raw;
          if (output.evidence !== null) out["evidence"] = output.evidence as unknown as Tree;
          return out;
        });
        record(outcome, failure, step, results);
        break;
      }
      case "emit":
        if (isTreeObject(step) && Object.hasOwn(step, "value")) ctx.emit(text(step, "name"), step["value"]);
        else ctx.emit(text(step, "name"));
        break;
      case "success": {
        const workspace = member(step, "workspace");
        const output = member(step, "output") ?? null;
        return typeof workspace === "string" ? ctx.successIn(workspace, output) : ctx.success(output);
      }
      case "blocked":
        return ctx.blocked(text(step, "reason"), member(step, "data") ?? null);
      case "fail":
        return ctx.fail(ReinsError.fromObject(toPlain(member(step, "error")!) as never));
      default:
        throw new Error(`journal-echo has no step ${JSON.stringify(kind)}`);
    }
  }
  return ctx.success({ results });
}

/** Replays one conversation; the number of request lines checked. */
async function replay(file: string, limit: number | undefined): Promise<number> {
  const controller = new ScriptController(journalEcho, limit === undefined ? {} : { journalLimit: limit });
  const lines = readFileSync(join(protocolDir, file), "utf8").split("\n").filter((line) => line !== "");
  let checked = 0;
  for (const [index, line] of lines.entries()) {
    const at = `${file}:${index + 1}`;
    const pair = parseTree(line).value as TreeObject;
    const request = pair["request"] as TreeObject;
    const call = decideCall(request);
    let decided;
    try {
      decided = await controller.decide(call);
    } catch (error) {
      assert.ok(error instanceof ReinsError, `${at}: ${String(error)}`);
      assert.ok(Object.hasOwn(pair, "error"), `${at}: expected a reply, failed with ${error.code}: ${error.message}`);
      const expected = pair["error"] as TreeObject;
      assert.equal(error.code, expected["code"], `${at}: ${error.message}`);
      assert.equal(canonical(error.data ?? null), canonical(expected["data"] ?? null), `${at}: the error data differs from the fixture: ${error.message}`);
      assert.ok(error.message !== "", `${at}: the error has no message`);
      assert.equal(scriptErrorReason(error), member(expected["data"], "reason"), at);
      checked++;
      continue;
    }
    assert.ok(Object.hasOwn(pair, "reply"), `${at}: expected an error, decided ${writeWire(decisionReply(call.id, decided)).slice(0, 400)}`);
    const reply = decisionReply(call.id, decided);
    const got = canonical(reply);
    const want = canonical(pair["reply"]);
    assert.equal(got, want, `${at}: the reply differs from the fixture\n got:  ${got.slice(0, 2000)}\n want: ${want.slice(0, 2000)}`);
    const problem = validateOutbound(writeWire(reply));
    assert.equal(problem, undefined, `${at}: the reply does not validate: ${problem}`);
    checked++;
  }
  return checked;
}

describe("the journal fixtures", { skip }, () => {
  for (const [file, entry] of conversations()) {
    test(`replays ${file.split("/").at(-1)}`, async () => {
      assert.equal(entry.script, "journal-echo", file);
      const checked = await replay(file, entry.journal_limit);
      assert.equal(checked, entry.pairs, `${file}: the number of request lines differs from MANIFEST.json`);
    });
  }

  test("every journal conversation is replayed", () => {
    // 26 since the spawn, join and mcp_call conversations of revision 1.4 (section 6.8.9), 27 with the
    // structured call (echo-structured.jsonl).
    assert.ok(conversations().length >= 27, `only ${conversations().length} journal conversations`);
  });

  test("action digests match the fixture", () => {
    const files = Object.entries(manifestJournal())
      .filter(([, entry]) => entry.kind === "args-digests")
      .map(([file]) => file);
    assert.equal(files.length, 1, files.join(", "));
    const cases = parseTree(readFileSync(join(protocolDir, files[0]!), "utf8")).value;
    assert.ok(Array.isArray(cases) && cases.length >= 19); // case 19 is the structured call (echo-structured.jsonl)
    for (const item of cases) {
      const action: TreeObject = Object.assign(Object.create(null) as TreeObject, item as TreeObject);
      const expected = action["digest"];
      delete action["digest"];
      assert.equal(actionDigest(action), expected, writeWire(item));
    }
    assert.equal(actionDigest({ type: "finish", output: null }), undefined);
  });

  test("the children digests of the fixture are what the script asks with", async () => {
    const files = Object.entries(manifestJournal())
      .filter(([, entry]) => entry.kind === "args-digests")
      .map(([file]) => file);
    const cases = (parseTree(readFileSync(join(protocolDir, files[0]!), "utf8")).value as TreeObject[]).filter(
      (item) => item["type"] === "spawn" || item["type"] === "join",
    );
    assert.ok(cases.length >= 4);
    for (const item of cases) {
      const controller = script(async (ctx) => {
        if (item["type"] === "spawn") await ctx.spawn(item["children"] as never);
        else await ctx.join(Object.hasOwn(item, "runs") ? (item["runs"] as string[]) : undefined);
        return ctx.success(null);
      });
      const decided = await controller.decide(start());
      const pending = member(decided.state as Tree, "pending");
      assert.equal(canonical(pending), canonical({ type: item["type"], args: item["digest"] }), writeWire(item));
    }
  });
});

// --- the limits and reasons around the fixtures ---------------------------------------------------

function start(steps: unknown[] = []): ReturnType<typeof decideCall> {
  return decideCall(`{"v":1,"op":"decide","id":"r/0","run":"r","input":${writeWire({ steps } as never)},"state":{},"event":{"type":"start"}}`);
}

describe("the script errors of section 6.8.7", () => {
  test("the reasons", () => {
    assert.deepEqual([...SCRIPT_ERROR_REASONS], [
      "not_deterministic",
      "unexpected_event",
      "bad_journal",
      "bad_arguments",
      "awaited_outside",
      "journal_limit",
    ]);
    assert.equal(scriptErrorReason(new ReinsError("internal", "m", { data: { reason: "bad_journal" } })), "bad_journal");
    assert.equal(scriptErrorReason(new ReinsError("internal", "m", { data: { reason: "other" } })), undefined);
    assert.equal(scriptErrorReason(new ReinsError("blocked", "m", { data: { reason: "bad_journal" } })), undefined);
    assert.equal(scriptErrorReason(new ReinsError("internal", "m")), undefined);
    assert.equal(scriptErrorReason("bad_journal"), undefined);
  });

  test("the journal bound is clamped", () => {
    assert.equal(script(journalEcho).journalLimit, DEFAULT_JOURNAL_LIMIT);
    assert.equal(DEFAULT_JOURNAL_LIMIT, 1 << 20);
    assert.equal(script(journalEcho, { journalLimit: 1 }).journalLimit, MIN_JOURNAL_LIMIT);
    assert.equal(script(journalEcho, { journalLimit: 2 ** 40 }).journalLimit, MAX_JOURNAL_LIMIT);
    assert.equal(script(journalEcho).withJournalLimit(-5).journalLimit, MIN_JOURNAL_LIMIT);
    assert.equal(script(journalEcho).withJournalLimit(4096.7).journalLimit, 4096);
  });

  test("the journal size is the RFC 8785 length", () => {
    // serde_json would write 1.0 as "1.0" and keep the member order; RFC 8785 writes "1" and sorts.
    const state = parseTree(`{"journal":[{"type":"model","name":"m","value":{"b":1.0,"a":"\u{e9}"},"args":"sha256:${"0".repeat(64)}"}]}`).value;
    assert.equal(journalSize(state), utf8Length(canonical(state)));
    assert.ok(journalSize(state) < utf8Length(serdeText(state)));
  });

  test("an action the script cannot describe is not an error it can catch", async () => {
    const caught: unknown[] = [];
    const stubborn = script(async (ctx) => {
      try {
        await ctx.tool("fs.read", "src/lib.rs");
      } catch (error) {
        caught.push(error);
        return ctx.success("caught");
      }
      return ctx.success("unreachable");
    });
    await assert.rejects(stubborn.decide(start()), (error: unknown) => scriptErrorReason(error) === "bad_arguments");
    assert.deepEqual(caught, []);
  });

  test("a pending action whose args is not a digest is a bad journal", async () => {
    const call = decideCall(
      `{"v":1,"op":"decide","id":"r/1","run":"r","input":{"steps":[{"do":"model","name":"plan"}]},` +
        `"state":{"journal":[],"pending":{"type":"model","name":"plan","args":{"not":"a digest"}}},"event":{"type":"model","name":"plan","value":"p"}}`,
    );
    await assert.rejects(script(journalEcho).decide(call), (error: unknown) => scriptErrorReason(error) === "bad_journal");
  });

  test("a tool entry with a null name is not deterministic at that step", async () => {
    const call = decideCall(
      `{"v":1,"op":"decide","id":"r/2","run":"r","input":{"steps":[{"do":"tool","name":"check"},{"do":"checkpoint"}]},` +
        `"state":{"journal":[{"type":"tool","name":null,"value":{},"args":"${argsHash({})}"}]},"event":{"type":"start"}}`,
    );
    await assert.rejects(script(journalEcho).decide(call), (error: unknown) => {
      assert.ok(error instanceof ReinsError);
      assert.deepEqual(error.data, { reason: "not_deterministic", step: 0 });
      return true;
    });
  });

  test("unreadable journaled outcomes are a bad journal", async () => {
    const entry = (rest: string) =>
      decideCall(
        `{"v":1,"op":"decide","id":"r/3","run":"r","input":{"steps":[{"do":"tool","name":"check"}]},` +
          `"state":{"journal":[{"type":"tool","name":"check","args":"${argsHash({})}",${rest}}]},"event":{"type":"start"}}`,
      );
    for (const [rest, message] of [
      [`"error":"broken"`, "journal entry 0 holds an unreadable error"],
      [`"error":{"code":"x_"}`, "journal entry 0 holds an unreadable error"],
      [`"value":1,"evidence":{"name":"c"}`, "journal entry 0 holds unreadable evidence"],
      [`"value":1,"evidence":[{"name":"c"}]`, "journal entry 0 holds unreadable evidence"],
    ] as const) {
      await assert.rejects(script(journalEcho).decide(entry(rest)), (error: unknown) => {
        assert.ok(error instanceof ReinsError);
        assert.equal(error.message, message, rest);
        assert.deepEqual(error.data, { reason: "bad_journal" }, rest);
        return true;
      });
    }
    // Null error and evidence are absent ones.
    const decided = await script(journalEcho).decide(entry(`"value":1,"error":null,"evidence":null`));
    assert.deepEqual(toPlain(decisionReply("r/3", decided)["action"]!), { type: "finish", output: { results: [{ value: 1 }] } });
  });

  test("a long journal replays in bounded time", async () => {
    const steps = Array.from({ length: 70000 }, () => ({ do: "checkpoint" }));
    const digest = argsHash({ label: null });
    const entries = Array.from({ length: 69999 }, () => `{"type":"checkpoint","args":"${digest}","value":{}}`).join(",");
    const call = decideCall(
      `{"v":1,"op":"decide","id":"r/4","run":"r","input":${writeWire({ steps } as never)},` +
        `"state":{"journal":[${entries}],"pending":{"type":"checkpoint","args":"${digest}"}},"event":{"type":"checkpoint","value":{}}}`,
    );
    const began = performance.now();
    const decided = await script(journalEcho, { journalLimit: MAX_JOURNAL_LIMIT }).decide(call);
    assert.ok(performance.now() - began < 30000);
    assert.equal(toPlain((decisionReply("r/4", decided)["action"] as TreeObject)["type"]!), "finish");
  });
});
