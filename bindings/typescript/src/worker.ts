// "reins/worker": the worker SDK. A worker is a process the runtime starts for a run (a
// `workers` entry of the run configuration) and talks to over its standard input and output
// (protocol sections 7 and 13):
//
//     import { tool } from "reins";
//     import { serve } from "reins/worker";
//
//     const parity = tool({ name: "parity", effects: ["fs.read"] }, async (call, progress) => {
//       progress({ step: "build" });
//       return { value: { passed: true }, evidence: [{ name: "parity", passed: true }] };
//     });
//
//     await serve({ tools: [parity], name: "parity-worker" });
//
// The worker answers hello with what it serves, then serves every decide and invoke request
// concurrently. A cancel notification aborts the handler's signal, and so does the request's
// deadline (the reply is then deadline_exceeded); deltas stream until the reply. A line that is
// not a request is described on standard error and the worker goes on. When standard input ends
// the worker aborts what is in flight, waits for the handlers (graceMs) and exits.

import type { Readable, Writable } from "node:stream";

import { ReinsError } from "./errors.ts";
import { type JsonNumber, type TreeObject, blank, parseMessage, stringify } from "./json.ts";
import {
  Responder,
  SUPPORTED,
  encodeLine,
  invalid,
  namedItems,
  servedCapabilities,
  servedMaps,
  splitLines,
  surrogateError,
  unsupportedVersion,
  versionOK,
} from "./internal/peer.ts";
import { def, validator } from "./internal/schema.ts";
import { type Controller, type ControllerFunction, type ModelFunction, type ModelProvider, type Tool, normalizedSpec } from "./served.ts";
import { PROTOCOL_VERSION, VERSION } from "./types.ts";

/** What a worker serves and how. */
export interface ServeOptions {
  /** Controllers by name (a script included); the runtime names one with fromWorker(name, worker). */
  controllers?: Readonly<Record<string, Controller | ControllerFunction>>;
  /** Tools; the runtime invokes them as tool:<name>. */
  tools?: readonly Tool[];
  /** Model providers by provider name; config.models.<role>.provider refers to them. */
  models?: Readonly<Record<string, ModelProvider | ModelFunction>>;
  /** Names the worker in hello. Default "reins-ts-worker". */
  name?: string;
  /** Its version in hello. Default the binding's VERSION. */
  version?: string;
  /**
   * The capabilities the worker answers in hello. Absent means every capability of version 1,
   * narrowed to what every served controller that declares its capabilities handles (a script does).
   */
  capabilities?: readonly string[];
  /** Where requests come from. Default process.stdin. */
  input?: Readable;
  /** Where replies go. Default process.stdout. */
  output?: Writable;
  /** Receives diagnostics. Default: standard error, prefixed with the worker's name. */
  log?: (message: string) => void;
  /** How long the handlers have to return once input has ended. Default 5000 ms. */
  graceMs?: number;
  /**
   * With the default output, sends what else this process writes to process.stdout (console.log,
   * for one) to standard error instead while serve runs, so that it cannot corrupt the protocol.
   * Default true. What is written before serve is called still goes to standard output, and so
   * does the output of a child process that inherits file descriptor 1: give it "pipe" or
   * "ignore" for its standard output.
   */
  protectStdout?: boolean;
  /**
   * Ends the process (exit status 0) once input has ended and the handlers have returned or
   * graceMs has passed. Default true when input is process.stdin.
   */
  exit?: boolean;
}

/**
 * Serves controllers, tools and models on standard input and output (or options.input and
 * options.output) until input ends. It resolves with whether every handler returned within
 * graceMs of the end; with exit (the default for standard input) the process ends instead.
 */
export async function serve(options: ServeOptions = {}): Promise<boolean> {
  const served = servedMaps({ controllers: options.controllers, tools: options.tools, models: options.models });
  const name = options.name || "reins-ts-worker";
  const version = options.version || VERSION;
  const capabilities = options.capabilities !== undefined ? [...options.capabilities] : servedCapabilities(served.controllers);
  const input = options.input ?? process.stdin;
  const exit = options.exit ?? options.input === undefined;
  const graceMs = options.graceMs ?? 5000;
  const log =
    options.log ??
    ((message: string) => {
      process.stderr.write(`${name}: ${message.replace(/^reins: /, "")}\n`);
    });
  const say = (message: string) => {
    try {
      log(message);
    } catch {
      // a failing log sink is ignored
    }
  };

  let output: Writable;
  let send: (line: string) => void;
  let restore = () => {};
  if (options.output !== undefined) {
    const given = options.output;
    output = given;
    send = (line) => void given.write(line);
  } else {
    const stdout = process.stdout;
    output = stdout;
    if (options.protectStdout === false) {
      send = (line) => void stdout.write(line);
    } else {
      const own = Object.hasOwn(stdout, "write");
      const original = stdout.write;
      const protocol = original.bind(stdout);
      stdout.write = ((...args: Parameters<typeof process.stderr.write>) => process.stderr.write(...args)) as typeof stdout.write;
      restore = () => {
        if (own) stdout.write = original;
        else delete (stdout as { write?: unknown }).write;
      };
      send = (line) => void protocol(line);
    }
  }

  let closed = false;
  const responder = new Responder(
    served,
    {
      write: (line) => {
        if (closed) return false;
        send(line);
        return true;
      },
      closed: () => closed,
      log: say,
    },
    "worker",
  );
  output.on("error", (error: Error) => {
    if (closed) return;
    say(`writing the replies failed: ${error.message}`);
    closed = true;
    responder.abortAll(new DOMException("the output of the worker failed", "AbortError"));
  });

  const provides: Record<string, unknown> = {};
  if (served.controllers.size > 0) provides["controllers"] = namedItems(served.controllers);
  if (served.tools.size > 0) provides["tools"] = [...served.tools.values()].map((tool) => normalizedSpec(tool.spec));
  if (served.models.size > 0) provides["models"] = namedItems(served.models);

  const hello = (message: TreeObject, id: string, surrogate: string | undefined) => {
    const problem = validator().validate(def("adapter.schema.json", "WorkerHelloRequest"), message);
    if (problem !== undefined) return responder.sendError(id, invalid(problem, ""));
    if (surrogate !== undefined) return responder.sendError(id, surrogateError(surrogate));
    const range = message["protocol"] as TreeObject;
    const low = Number((range["min"] as JsonNumber).text);
    const high = Number((range["max"] as JsonNumber).text);
    if (!(low <= PROTOCOL_VERSION && PROTOCOL_VERSION <= high)) {
      return responder.sendError(
        id,
        new ReinsError("unsupported_version", `this worker speaks protocol ${PROTOCOL_VERSION}, not ${low} to ${high}`, {
          data: { received: range, supported: SUPPORTED },
        }),
      );
    }
    const result = { protocol: PROTOCOL_VERSION, worker: { name, version }, capabilities, provides };
    let line: string;
    try {
      line = encodeLine({ v: PROTOCOL_VERSION, id, result });
    } catch (error) {
      return responder.sendError(id, new ReinsError("internal", `the hello reply cannot be encoded: ${(error as Error).message}`));
    }
    if (!closed) send(line);
  };

  const handle = (bytes: Uint8Array) => {
    if (closed || blank(bytes)) return;
    let message: TreeObject;
    let surrogate: string | undefined;
    try {
      ({ message, surrogate } = parseMessage(bytes));
    } catch (error) {
      say(`reins: discarded a malformed line: ${(error as Error).message}`);
      return;
    }
    const id = typeof message["id"] === "string" && surrogate !== "/id" ? message["id"] : undefined;
    if (id === undefined) {
      say(`reins: discarded a message without a readable string id: ${describe(message)}`);
      return;
    }
    const hasOp = Object.hasOwn(message, "op");
    const op = typeof message["op"] === "string" ? message["op"] : "";
    if (hasOp && op === "cancel") {
      if (!versionOK(message["v"])) say(`reins: discarded a cancel notification with v ${stringify(message["v"] ?? null)}`);
      else responder.cancel(id);
      return;
    }
    if (!versionOK(message["v"])) {
      responder.sendError(id, unsupportedVersion(message["v"]));
      return;
    }
    if (!hasOp && !Object.hasOwn(message, "event")) {
      responder.sendError(id, new ReinsError("invalid_message", "the message has no op and no event: a worker answers requests only"));
      return;
    }
    if (hasOp && op === "hello") {
      hello(message, id, surrogate);
      return;
    }
    responder.request(message, id, op, hasOp, surrogate);
  };

  let stopped: boolean;
  try {
    const error = await splitLines(input, handle, () => say("reins: discarded a line longer than 16 MiB"));
    if (error !== undefined) say(`reins: reading the requests failed: ${error.message}`);
    closed = true;
    responder.abortAll(new DOMException("the input of the worker ended", "AbortError"));
    stopped = await responder.waitHandlers(graceMs);
    if (!stopped) say(`reins: a handler did not return within ${graceMs} ms of the end of the input; its reply is not sent`);
  } finally {
    closed = true;
    restore();
  }
  if (exit) {
    await new Promise<void>((resolve) => {
      if (output.writableEnded || output.destroyed) resolve();
      else output.write("", () => resolve());
    });
    process.exit(0);
  }
  return stopped;
}

function describe(message: TreeObject): string {
  let text: string;
  try {
    text = stringify(message);
  } catch {
    return `an object with the members ${JSON.stringify(Object.keys(message))}`;
  }
  return text.length > 200 ? `${text.slice(0, 200)}...` : text;
}
