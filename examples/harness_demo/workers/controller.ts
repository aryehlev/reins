// Controller worker in TypeScript, written against the wire protocol alone.
//
// It reads one JSON object per line on standard input and writes one reply per line on
// standard output (protocol/README.md, sections 2, 6 and 13). It imports nothing, and it
// uses only TypeScript syntax that Node erases, so there is no build step:
//
//     node --experimental-strip-types controller.ts [repair|one-pass]
//
// (Node 22.18 and later strip types without the flag.) The argument names the reference
// controller that answers a decide request without a `controller` member; the default is
// `repair`. The worker keeps no state between requests.

type Json = null | boolean | number | string | Json[] | { [name: string]: Json };
type Members = { [name: string]: Json };
type Decision = [Members, Members];
type Controller = (input: Json, state: Members, event: Members) => Decision;

const VERSION = 1;
const MAX_LINE_BYTES = 16 * 1024 * 1024;
const LINE_FEED = 10;
const WORKER = { name: "harness-demo-typescript", version: "0.1.0" };
const CAPABILITIES = ["model", "tool", "finish", "fail"];

class CannotDecide extends Error {}

function isObject(value: Json | undefined): value is Members {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function has(value: Members, name: string): boolean {
  return Object.prototype.hasOwnProperty.call(value, name);
}

// A member that is absent reads as null, as does a member of something that is not an object.
function get(value: Json | undefined, name: string): Json {
  return isObject(value) && has(value, name) ? value[name] : null;
}

function isNumber(value: Json): value is number {
  return typeof value === "number";
}

function numberText(value: Json): string {
  return isNumber(value) && Number.isInteger(value) ? String(value) : JSON.stringify(value);
}

function blocked(state: Members, event: Members): Decision {
  const error = { code: "blocked", message: event.type + " action failed", data: { cause: event.error } };
  return [state, { type: "fail", error }];
}

function repair(input: Json, state: Members, event: Members): Decision {
  if (has(event, "error")) return blocked(state, event);
  const task = get(input, "task");
  if (event.type === "start") {
    return [{ attempt: 1 }, { type: "model", name: "coder", args: { task } }];
  }
  if (event.type === "model") {
    const patch = get(get(event, "value"), "patch");
    return [{ ...state, patch }, { type: "tool", name: "check_patch", args: { patch } }];
  }
  if (event.type === "tool") {
    const report = get(event, "value");
    const attempt = get(state, "attempt");
    if (get(report, "passed") === true) {
      return [state, { type: "finish", output: { patch: get(state, "patch"), attempts: attempt } }];
    }
    const failure = get(report, "failure");
    const limit = get(input, "max_attempts");
    if (isNumber(attempt) && isNumber(limit) && attempt < limit) {
      return [{ attempt: attempt + 1 }, { type: "model", name: "coder", args: { task, feedback: failure } }];
    }
    const message = "check_patch still fails after " + numberText(attempt) + " attempts";
    return [state, { type: "fail", error: { code: "blocked", message, data: { failure } } }];
  }
  throw new CannotDecide();
}

function onePass(input: Json, state: Members, event: Members): Decision {
  if (has(event, "error")) return blocked(state, event);
  if (event.type === "start") {
    return [{ attempt: 1 }, { type: "model", name: "coder", args: { task: get(input, "task") } }];
  }
  if (event.type === "model") {
    return [state, { type: "finish", output: get(event, "value") }];
  }
  throw new CannotDecide();
}

const CONTROLLERS = new Map<string, Controller>([
  ["repair", repair],
  ["one-pass", onePass],
]);

function error(id: string, code: string, message: string, data?: Members): Members {
  const body: Members = { code, message };
  if (data !== undefined && Object.keys(data).length > 0) body.data = data;
  return { v: VERSION, id, error: body };
}

function decide(message: Members, fallback: string): Members {
  const id = message.id as string;
  const state = message.state;
  const event = message.event;
  if (!isObject(state)) return error(id, "invalid_message", "state is not an object", { path: "/state" });
  if (!isObject(event)) return error(id, "invalid_message", "event is not an object", { path: "/event" });
  if (typeof get(event, "type") !== "string") {
    return error(id, "invalid_message", "the event has no type", { path: "/event/type" });
  }
  if (!has(message, "input")) return error(id, "invalid_message", "the request has no input", { path: "/input" });
  const name = has(message, "controller") ? message.controller : fallback;
  const controller = typeof name === "string" ? CONTROLLERS.get(name) : undefined;
  if (controller === undefined) {
    return error(id, "not_found", "this worker provides no such controller", { controller: name });
  }
  try {
    const [nextState, action] = controller(message.input, state, event);
    return { v: VERSION, id, state: nextState, action };
  } catch (problem) {
    if (!(problem instanceof CannotDecide)) throw problem;
    return error(id, "internal", "the controller has no rule for this event");
  }
}

function hello(message: Members): Members {
  const id = message.id as string;
  const low = get(get(message, "protocol"), "min");
  const high = get(get(message, "protocol"), "max");
  if (!(isNumber(low) && isNumber(high) && low <= VERSION && VERSION <= high)) {
    const data = { supported: { min: VERSION, max: VERSION } };
    return error(id, "unsupported_version", "this worker speaks protocol version 1", data);
  }
  const provides = { controllers: Array.from(CONTROLLERS.keys(), (name) => ({ name })) };
  return { v: VERSION, id, result: { protocol: VERSION, worker: WORKER, capabilities: CAPABILITIES, provides } };
}

// The reply to one message, or null when the message is not answered.
function handle(message: Members, fallback: string): Members | null {
  const id = message.id as string;
  if (message.v !== VERSION) {
    const data: Members = has(message, "v") ? { received: message.v } : {};
    data.supported = { min: VERSION, max: VERSION };
    return error(id, "unsupported_version", "this worker speaks protocol version 1", data);
  }
  if (!has(message, "op")) {
    if (has(message, "event")) return decide(message, fallback);
    return error(id, "invalid_message", "the message has neither op nor event", { path: "/op" });
  }
  const op = message.op;
  if (op === "decide") return decide(message, fallback);
  if (op === "hello") return hello(message);
  if (op === "invoke") {
    const data = has(message, "capability") ? { capability: message.capability } : undefined;
    return error(id, "unsupported_capability", "this worker provides no adapters", data);
  }
  if (op === "cancel") return null;
  return error(id, "unsupported_op", "this worker does not know the operation", { op });
}

// ---------------------------------------------------------------------------- the line loop

// Node provides `process`, `Buffer` and `TextDecoder` as globals. They are reached through
// `globalThis` so that this file needs no type declarations and no import.
const node: any = globalThis;
const decoder = new node.TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const fallback: string = node.process.argv.length > 2 ? node.process.argv[2] : "repair";

function ignore(reason: string): void {
  node.process.stderr.write("controller.ts: line ignored: " + reason + "\n");
}

// `line` holds the bytes of one line without its line feed.
function receive(line: Uint8Array): void {
  let text: string;
  try {
    text = decoder.decode(line);
  } catch {
    return ignore("it is not valid UTF-8");
  }
  if (/^[ \t\r\n]*$/.test(text)) return;
  let message: Json;
  try {
    message = JSON.parse(text);
  } catch (problem) {
    return ignore("it is not a JSON text (" + (problem as Error).message + ")");
  }
  if (!isObject(message)) return ignore("it is not a JSON object");
  if (typeof get(message, "id") !== "string") return ignore("the message has no string id");
  const reply = handle(message, fallback);
  if (reply !== null) node.process.stdout.write(JSON.stringify(reply) + "\n");
}

// Standard input is split on the line feed byte only. A line longer than the limit is
// dropped as it arrives, so the worker never holds more than one legal line.
let pending: Uint8Array[] = [];
let pendingBytes = 0;
let dropping = false;

function take(chunk: Uint8Array): void {
  let start = 0;
  for (;;) {
    const end = chunk.indexOf(LINE_FEED, start);
    const piece = chunk.subarray(start, end < 0 ? chunk.length : end);
    if (!dropping) {
      pending.push(piece);
      pendingBytes += piece.length;
      if (pendingBytes + 1 > MAX_LINE_BYTES) {
        ignore("it is longer than 16 MiB");
        dropping = true;
      }
    }
    if (dropping) {
      pending = [];
      pendingBytes = 0;
    }
    if (end < 0) return;
    if (!dropping) {
      const line = node.Buffer.concat(pending, pendingBytes);
      pending = [];
      pendingBytes = 0;
      receive(line);
    }
    dropping = false;
    start = end + 1;
  }
}

node.process.stdin.on("data", take);
node.process.stdin.on("end", () => {
  if (!dropping && pendingBytes > 0) receive(node.Buffer.concat(pending, pendingBytes));
});
// The runtime may stop reading at any time; that ends the worker without a stack trace.
node.process.stdout.on("error", () => node.process.exit(0));
