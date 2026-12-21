// The TypeScript script runner of the cross-language journal tests of the other bindings
// (bindings/python/tests/test_script_journal.py): it runs the scripts of journal-scripts.ts with
// this binding's script controller. It reads one JSON object per line on standard input and
// writes one per line on standard output, as the Rust and Go helpers do:
//
// * in: {"script": "repair" | "probe" | "echo" | "unstable" | "deferred" | "children" | "mcp", "request": <DecideRequest>}
// * out: {"reply": <DecideReply>} or {"error": <ErrorObject>}
//
// Run it with node 22.18 or later (type stripping): node test/journal-helper.ts.

import { createInterface } from "node:readline";

import { ReinsError } from "../src/errors.ts";
import { type TreeObject, isTreeObject, parseTree, toTree, writeWire } from "../src/json.ts";
import { decideCall, decisionReply } from "../src/served.ts";
import { SCRIPTS } from "./journal-scripts.ts";

async function decide(line: string): Promise<string> {
  const message = parseTree(line, Number.MAX_SAFE_INTEGER).value;
  if (!isTreeObject(message) || typeof message["script"] !== "string" || !isTreeObject(message["request"])) {
    throw new Error(`a line that is not {"script", "request"}: ${line.slice(0, 200)}`);
  }
  const make = SCRIPTS[message["script"]];
  if (make === undefined) throw new Error(`unknown script ${message["script"]}`);
  const request = message["request"] as TreeObject;
  const call = decideCall(writeWire(request));
  const out: TreeObject = Object.create(null);
  try {
    out["reply"] = parseTree(writeWire(decisionReply(call.id, await make().decide(call))), Number.MAX_SAFE_INTEGER).value;
  } catch (error) {
    if (!(error instanceof ReinsError)) throw error;
    out["error"] = toTree(error.toJSON());
  }
  return writeWire(out);
}

const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of lines) {
  if (line.trim() === "") continue;
  process.stdout.write((await decide(line)) + "\n");
}
