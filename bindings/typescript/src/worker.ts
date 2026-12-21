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
//
// serveHTTP runs the same handlers as a remote worker (protocol section 11.6): instead of being
// started by the runtime, the program connects to the runtime's HTTP endpoint, announces what it
// serves and leases the run's requests:
//
//     await serveHTTP({ tools: [parity], name: "parity-worker" }); // REINS_URL, REINS_TOKEN_FILE, REINS_WORKER
//
// Policies (options.policies) are served under the worker capability policies (revision 1.4):
// the worker lists it, and provides them, only when the runtime's hello offers it; a remote
// worker announces without them, then again with them once the runtime's answer lists it. Until
// then a policy query is answered with unsupported_capability. A run names such a policy with
// workerPolicy(worker, name) of "reins".
//
// Standard output is the protocol channel of a worker the runtime starts: a child process that
// inherits it writes into the protocol. Node cannot move the descriptor (it has no dup2 without a
// native addon), so give spawned children stdio childStdio (["ignore", 2, 2]: their output goes to
// standard error), or ["ignore", "pipe", "inherit"], never "inherit" for stdout. This holds on
// every platform.

import { readFileSync } from "node:fs";
import type { Readable, Writable } from "node:stream";

import { ReinsError } from "./errors.ts";
import { type JsonNumber, type TreeObject, blank, parseMessage, stringify, toPlain } from "./json.ts";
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
  versionError,
  versionOK,
} from "./internal/peer.ts";
import { def, validator } from "./internal/schema.ts";
import { Endpoint, type HttpTlsOptions, Leaser, NAME, announcement } from "./http.ts";
import {
  type Controller,
  type ControllerFunction,
  type ModelFunction,
  type ModelProvider,
  type Policy,
  type PolicyFunction,
  type Tool,
  normalizedSpec,
} from "./served.ts";
import { type HelloResult, POLICIES, PROTOCOL_VERSION, VERSION } from "./types.ts";

/** What a worker serves and how. */
export interface ServeOptions {
  /** Controllers by name (a script included); the runtime names one with fromWorker(name, worker). */
  controllers?: Readonly<Record<string, Controller | ControllerFunction>>;
  /** Tools; the runtime invokes them as tool:<name>. */
  tools?: readonly Tool[];
  /** Model providers by provider name; config.models.<role>.provider refers to them. */
  models?: Readonly<Record<string, ModelProvider | ModelFunction>>;
  /**
   * Policies by name; a run names one with workerPolicy(worker, name), and the runtime asks it
   * with invoke policy:<name> within the query's deadline_ms. They are served only when the
   * runtime's hello offers the worker capability policies (revision 1.4).
   */
  policies?: Readonly<Record<string, Policy | PolicyFunction>>;
  /** Names the worker in hello. Default "reins-ts-worker". */
  name?: string;
  /** Its version in hello. Default the binding's VERSION. */
  version?: string;
  /**
   * The capabilities the worker answers in hello. Absent means every capability of version 1,
   * narrowed to what every served controller that declares its capabilities handles (a script does).
   * The worker capability policies is not taken from here: it is listed when policies are served
   * and the runtime offers it.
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
 * Serves controllers, tools, models and policies on standard input and output (or options.input
 * and options.output) until input ends. It resolves with whether every handler returned within
 * graceMs of the end; with exit (the default for standard input) the process ends instead.
 */
export async function serve(options: ServeOptions = {}): Promise<boolean> {
  const served = servedMaps({ controllers: options.controllers, tools: options.tools, models: options.models, policies: options.policies });
  const name = options.name || "reins-ts-worker";
  const version = options.version || VERSION;
  const capabilities = (options.capabilities !== undefined ? [...options.capabilities] : servedCapabilities(served.controllers)).filter(
    (capability) => capability !== POLICIES,
  );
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
    // The worker capability policies (section 7.2): listed, with provides.policies, only when the
    // runtime offers it; a later hello without it withdraws them.
    const offered = message["capabilities"];
    const listed = served.policies.size > 0 && Array.isArray(offered) && offered.includes(POLICIES);
    const result = {
      protocol: PROTOCOL_VERSION,
      worker: { name, version },
      capabilities: listed ? [...capabilities, POLICIES] : capabilities,
      provides: listed ? { ...provides, policies: namedItems(served.policies) } : provides,
    };
    let line: string;
    try {
      line = encodeLine({ v: PROTOCOL_VERSION, id, result });
    } catch (error) {
      return responder.sendError(id, new ReinsError("internal", `the hello reply cannot be encoded: ${(error as Error).message}`));
    }
    responder.policiesListed = listed;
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
      responder.sendError(id, versionError(message["v"]));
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

/** The environment variable of serveHTTP's endpoint (url). */
export const URL_ENV = "REINS_URL";

/**
 * The stdio of a child process a worker spawns (child_process.spawn's stdio option): no input,
 * and its standard output and error both on the worker's standard error, so that nothing it writes
 * reaches the protocol channel (standard output of a worker the runtime starts).
 */
export const childStdio = ["ignore", 2, 2] as const;

/** What installStopHandlers listens on: the process, or a stand-in with its platform. */
export interface StopTarget {
  readonly platform: string;
  once(event: string, listener: () => void): unknown;
  off(event: string, listener: () => void): unknown;
}

/**
 * The signals that stop serveHTTP on the platform: SIGTERM and SIGINT, and on Windows also
 * SIGBREAK, the Ctrl-Break a supervisor sends to a console process group to stop it (Node raises
 * SIGINT for Ctrl-C and SIGBREAK for Ctrl-Break there; SIGTERM is never raised on Windows).
 */
export function stopSignals(platform: string): string[] {
  return platform === "win32" ? ["SIGTERM", "SIGINT", "SIGBREAK"] : ["SIGTERM", "SIGINT"];
}

/**
 * Calls onStop once when the process (proc) receives a signal that stops serveHTTP (stopSignals
 * of proc.platform); the returned function removes the listeners.
 */
export function installStopHandlers(onStop: () => void, proc: StopTarget = process): () => void {
  const signals = stopSignals(proc.platform);
  let stopped = false;
  const listener = () => {
    if (stopped) return;
    stopped = true;
    onStop();
  };
  for (const signal of signals) proc.once(signal, listener);
  return () => {
    for (const signal of signals) proc.off(signal, listener);
  };
}
/** The environment variable that names the file of serveHTTP's token (tokenFile). */
export const TOKEN_FILE_ENV = "REINS_TOKEN_FILE";
/**
 * The environment variable of serveHTTP's token when there is no token file. serveHTTP deletes it
 * from process.env, so that the processes its handlers start do not get it.
 */
export const TOKEN_ENV = "REINS_TOKEN";
/** The environment variable of serveHTTP's remote worker name (worker). */
export const WORKER_ENV = "REINS_WORKER";

/** What a remote worker serves and how (serveHTTP). */
export interface ServeHTTPOptions {
  /** Controllers by name; the runtime names one with fromWorker(name, worker). */
  controllers?: Readonly<Record<string, Controller | ControllerFunction>>;
  /** Tools; the runtime invokes them as tool:<name>. */
  tools?: readonly Tool[];
  /** Model providers by provider name. */
  models?: Readonly<Record<string, ModelProvider | ModelFunction>>;
  /**
   * Policies by name, served when the runtime's answer to the announcement lists the worker
   * capability policies: the worker then announces again with them (section 11.6).
   */
  policies?: Readonly<Record<string, Policy | PolicyFunction>>;
  /** The runtime's HTTP endpoint (https://, or http:// to a loopback address). Default $REINS_URL. */
  url?: string;
  /**
   * The bearer token of a principal allowed to serve the worker (the runtime's
   * http.principals.<p>.workers). Default the content of tokenFile, else $REINS_TOKEN. It is never
   * logged, and $REINS_TOKEN is deleted from process.env whether it was used or not.
   */
  token?: string;
  /** A file holding the token (surrounding white space is ignored). Default $REINS_TOKEN_FILE. */
  tokenFile?: string;
  /** The remote worker name the handlers are announced as; runs name it in workers. Default $REINS_WORKER. */
  worker?: string;
  /** Names the program in the announcement. Default "reins-ts-worker". */
  name?: string;
  /** Its version in the announcement. Default the binding's VERSION. */
  version?: string;
  /** The capabilities announced; absent means as for serve. */
  capabilities?: readonly string[];
  /** How many leased requests are handled at once. Default 16. */
  leases?: number;
  /** How long a request may take beyond the wait it asks for. Default 120 000 ms. */
  requestTimeoutMs?: number;
  /** TLS settings of an https endpoint. */
  tls?: HttpTlsOptions;
  /** Receives diagnostics. Default: standard error, prefixed with the name. */
  log?: (message: string) => void;
  /** Called with the runtime's answer to the announcement, before anything is leased. */
  ready?: (hello: HelloResult) => void;
  /**
   * Stops serving when it aborts. Without one, serveHTTP stops on SIGTERM or SIGINT (and on
   * Windows SIGBREAK, Ctrl-Break), which it then handles (stopSignals).
   */
  signal?: AbortSignal;
  /** How long the handlers have to return once serving stops. Default 5000 ms. */
  graceMs?: number;
  /**
   * Ends the process (exit status 0) once serving has stopped and the handlers have returned or
   * graceMs has passed. Default true when there is no signal.
   */
  exit?: boolean;
}

function httpSettings(options: ServeHTTPOptions): { url: string; token: string; worker: string } {
  const url = options.url || process.env[URL_ENV] || "";
  if (url === "") throw new TypeError(`reins: serveHTTP needs the endpoint: options.url or $${URL_ENV}`);
  let token = options.token;
  if (token === undefined) {
    const path = options.tokenFile ?? process.env[TOKEN_FILE_ENV];
    if (path !== undefined && path !== "") token = readFileSync(path, "utf8").trim();
    else token = process.env[TOKEN_ENV];
  }
  // The handlers' child processes must not inherit the token: delete it whether or not it was used.
  delete process.env[TOKEN_ENV];
  if (token === undefined || token === "") {
    throw new TypeError(`reins: serveHTTP needs a token: options.token, options.tokenFile, $${TOKEN_FILE_ENV} or $${TOKEN_ENV}`);
  }
  const worker = options.worker || process.env[WORKER_ENV] || "";
  if (!NAME.test(worker)) {
    throw new TypeError(`reins: serveHTTP needs the remote worker's name (options.worker or $${WORKER_ENV}); ${JSON.stringify(worker)} is not a name`);
  }
  return { url, token, worker };
}

/**
 * Serves controllers, tools, models and policies as a remote worker of the runtime's HTTP endpoint
 * (protocol section 11.6), with the same handlers as serve: it announces them (an announcement
 * that fails rejects), calls ready, then leases at most options.leases requests at a time until
 * options.signal aborts (without one, until SIGTERM, SIGINT or on Windows SIGBREAK). A failing endpoint is retried and
 * the announcement repeated when the runtime asks for it (after a restart). Each leased request's
 * handler gets an AbortSignal that the request's cancellation, its deadline or the stop aborts;
 * deltas and the reply go to its lease. Policies are announced in a second announcement once the
 * runtime's answer to the first lists the worker capability policies, and again after every
 * announcement the runtime asks for. Resolves with whether every handler returned within graceMs
 * of the stop; with exit (the default without a signal) the process ends instead.
 */
export async function serveHTTP(options: ServeHTTPOptions = {}): Promise<boolean> {
  const { url, token, worker } = httpSettings(options);
  const served = servedMaps({ controllers: options.controllers, tools: options.tools, models: options.models, policies: options.policies });
  const name = options.name || "reins-ts-worker";
  const version = options.version || VERSION;
  const capabilities = options.capabilities !== undefined ? [...options.capabilities] : servedCapabilities(served.controllers);
  const graceMs = options.graceMs ?? 5000;
  const exit = options.exit ?? options.signal === undefined;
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
  const endpoint = new Endpoint(url, token, { requestTimeoutMs: options.requestTimeoutMs, tls: options.tls });
  const leaser = new Leaser(
    endpoint,
    served,
    worker,
    announcement(served, name, version, capabilities),
    say,
    options.leases ?? 16,
    announcement(served, name, version, capabilities, true),
  );

  let stop: AbortSignal;
  let removeHandlers = () => {};
  if (options.signal !== undefined) {
    stop = options.signal;
  } else {
    const controller = new AbortController();
    removeHandlers = installStopHandlers(() => controller.abort(new DOMException("the worker received a signal to stop", "AbortError")));
    stop = controller.signal;
  }

  let returned: boolean;
  try {
    const answer = await leaser.announce(stop);
    options.ready?.(toPlain(answer) as unknown as HelloResult);
    if (!stop.aborted) {
      leaser.start();
      await new Promise<void>((resolve) => {
        if (stop.aborted) resolve();
        else stop.addEventListener("abort", () => resolve(), { once: true });
      });
    }
  } finally {
    returned = await leaser.stop(graceMs);
    endpoint.close();
    removeHandlers();
  }
  if (!returned) say(`reins: a handler did not return within ${graceMs} ms of the stop; its reply is not sent`);
  if (exit) process.exit(0);
  return returned;
}
