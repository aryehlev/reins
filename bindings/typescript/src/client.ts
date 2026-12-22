// The host side of the protocol: a connection to a reins-runtime process over its standard input
// and output (sections 2, 3 and 8) or to its HTTP endpoint (section 11, see http.ts), the host
// operations, and the decide and invoke requests the runtime sends to what this host serves.

import { type ChildProcess, spawn } from "node:child_process";
import { accessSync, constants, existsSync, statSync } from "node:fs";
import { delimiter, join, sep } from "node:path";
import type { Readable, Writable } from "node:stream";

import { ClosedError, type ErrorObject, ReinsError } from "./errors.ts";
import type { ReinsEvent } from "./events.ts";
import { JsonNumber, type Tree, type TreeObject, blank, digest, isTreeObject, parseMessage, stringify, toPlain, toTree } from "./json.ts";
import { def, validator } from "./internal/schema.ts";
import { timeoutSignal } from "./internal/timer.ts";
import { Endpoint, HttpHost, type HttpClientOptions, Leaser, NAME } from "./http.ts";
import {
  KINDS,
  type Kind,
  Responder,
  SUPPORTED,
  type Selection,
  type Served,
  addServed,
  encodeLine,
  invalid,
  provisionFor,
  release,
  selectionOf,
  servedCapabilities,
  servedMaps,
  servedOf,
  servedProvides,
  servedProvision,
  shownNames,
  splitLines,
  surrogateError,
  versionError,
  versionOK,
  withhold,
  within,
} from "./internal/peer.ts";
import { type Controller, type ModelFunction, type ModelProvider, type Policy, type PolicyFunction, type Tool, type ControllerFunction } from "./served.ts";
import { MAX_QUEUED_BYTES, MAX_QUEUED_EVENTS, Subscription, type SubscriptionOwner } from "./subscription.ts";
import {
  ALL_CAPABILITIES,
  BASE_CAPABILITIES,
  ARTIFACTS,
  HOST_CAPABILITIES,
  PROVIDE,
  WORKER_POLICIES,
  type ArtifactChunk,
  type ArtifactRef,
  type DiffRef,
  type HelloResult,
  PROTOCOL_VERSION,
  type PeerInfo,
  type ResolveResult,
  type Response,
  type RunResult,
  type RunSnapshot,
  type RunStatus,
  type SignalReceipt,
  VERSION,
  type WorkspaceSpec,
  chunkBytes,
} from "./types.ts";
import type { RunConfig } from "./config.ts";
import {
  CallArtifacts,
  type ContextBuilder,
  type ContextBuilderFunction,
  type Observer,
  type ObserverFunction,
  type ProvidedNames,
  type Provision,
  type Withdrawal,
  provideParams,
} from "./extensions.ts";
import { type VerifiedDiff, verifiedDiffOf } from "./vdiff.ts";

/** The environment variable that names the reins-runtime executable when options.runtime is empty. */
export const RUNTIME_ENV = "REINS_RUNTIME";

/**
 * Flags of the runtime process (docs/reference/runtime.md, "Flags"). The allowlists are settings of the
 * runtime, not of a run: they decide which endpoint and which variable of the runtime's
 * environment a run configuration may name.
 */
export interface RuntimeFlags {
  /** `--settings FILE`: the settings file, read before the flags. */
  settings?: string;
  /** `--store memory` or `--store sqlite:PATH`: where runs are stored. */
  store?: string;
  /** `--state-dir DIR`: the state directory of the directory workspaces. */
  stateDir?: string;
  /** `--recover`: recover the store's non-final runs after hello. */
  recover?: boolean;
  /** `--lease-ms N`: the ownership lease of active runs. */
  leaseMs?: number;
  /** `--allow-endpoint URL`: endpoints a run configuration may name, which receive no credential. */
  allowEndpoint?: readonly string[];
  /**
   * `--allow-endpoint-key NAME=URL`: an endpoint a run configuration may name together with the
   * credential variable NAME (api_key_env) that may be sent to it.
   */
  allowEndpointKey?: Readonly<Record<string, string>> | readonly (readonly [string, string])[];
  /** `--allow-key-env NAME`: credential variables a binding of a provider's own endpoint may name. */
  allowKeyEnv?: readonly string[];
  /** `--allow-env-from NAME`: variables of the runtime's environment `envFrom(NAME)` may copy into a worker. */
  allowEnvFrom?: readonly string[];
  /**
   * `--isolation-claims accept|refuse` (revision 1.4): whether the runtime takes the isolation level
   * a host- or remote-served tool declares as the peer's claim (`accept`, the runtime's default) or
   * disables such a tool with isolation_unavailable and data.reason not_contained (`refuse`),
   * protocol sections 5.2 and 10.12.
   */
  isolationClaims?: "accept" | "refuse";
  /** `--log`: the runtime's diagnostics on standard error. */
  runtimeLog?: boolean;
}

/** Options of a connection to a runtime. */
export interface ClientOptions extends RuntimeFlags {
  /**
   * The reins-runtime executable. Absent means the environment variable REINS_RUNTIME, then
   * reins-runtime in PATH (see findRuntime). attach ignores it.
   */
  runtime?: string;
  /** More arguments of the runtime, after the flags above. */
  args?: readonly string[];
  /**
   * The runtime's whole environment. Absent means the environment of this process. Credentials
   * of model providers belong here (or in the inherited environment), never in a run configuration.
   */
  env?: Readonly<Record<string, string | undefined>>;
  /** The runtime's working directory. */
  cwd?: string;
  /** Receives the runtime's diagnostics; the last 8 KiB are kept either way for error messages. */
  stderr?: (text: string) => void;
  /**
   * Bounds close: how long it waits for the runtime to exit before it kills it, and then for the
   * handlers of served requests to return. Default 10 000. With attach it is how long close waits
   * for the peer to end its output (default 1 000).
   */
  shutdownTimeoutMs?: number;
  /** Names this program in hello. Default {"name": "reins-ts", "version": VERSION}. */
  host?: PeerInfo;
  /**
   * The capabilities offered in hello. The negotiated set governs every controller this host
   * serves. Absent means every capability of version 1, narrowed to what every served controller
   * that declares its capabilities handles (script controllers do), so that the runtime refuses
   * what such a controller would drop, and the host capabilities worker_policies, provide and
   * artifacts (revision 1.4): runs may name a policy a worker serves (workerPolicy), the handshake
   * provides what hello cannot carry (provision()) and served tools may put artifacts. A set given
   * here is offered as it is; host capabilities in it (HOST_CAPABILITIES) are negotiated for the
   * connection, not for controllers (hasCapability).
   */
  capabilities?: readonly string[];
  /** Controllers this host serves, by name; runs select one with hosted(name). */
  controllers?: Readonly<Record<string, Controller | ControllerFunction>>;
  /** Tools this host serves; runs list them by name. */
  tools?: readonly Tool[];
  /** Model providers this host serves, by provider name. */
  models?: Readonly<Record<string, ModelProvider | ModelFunction>>;
  /** Policies this host serves, by name; runs refer to one with hostPolicy(name). */
  policies?: Readonly<Record<string, Policy | PolicyFunction>>;
  /**
   * Context builders this host serves, by name (section 7.9, revision 1.4), as context:<name>. The
   * runtime learns of them through provide (provision()), which needs the host capability provide.
   */
  contextBuilders?: Readonly<Record<string, ContextBuilder | ContextBuilderFunction>>;
  /** Observers this host serves, by name (section 7.9, revision 1.4), as observer:<name>; see contextBuilders. */
  observers?: Readonly<Record<string, Observer | ObserverFunction>>;
  /**
   * Served items, by kind ({tools: ["note"]}), left out of hello and of the handshake's provide
   * until provide names them (revision 1.4): their handlers are ready, the runtime learns of them
   * later.
   */
  deferred?: Selection;
  /** Receives the binding's diagnostics: late and unknown replies, invalid messages, handler failures. */
  log?: (message: string) => void;
  /** Called with every line sent ("send") and received ("recv"), without the line feed. */
  trace?: (direction: "send" | "recv", line: string) => void;
  /** Bounds the start of the runtime and the handshake. */
  signal?: AbortSignal;
  /**
   * How many undelivered durable events a subscription holds (default MAX_QUEUED_EVENTS). Beyond
   * this, or maxQueuedBytes, it unsubscribes, and subscribes again once its consumer has read what
   * it holds, so that a slow consumer holds bounded memory and loses no durable event.
   */
  maxQueuedEvents?: number;
  /**
   * How many bytes of undelivered durable events a subscription holds, as their lines arrived
   * (default MAX_QUEUED_BYTES; always at least one event). Undelivered ephemeral events have a
   * budget of the same size, beyond which they are dropped and counted.
   */
  maxQueuedBytes?: number;
}

/** What a run does (section 8.3). */
export interface Task {
  /**
   * What to achieve, in words. When set, the controller input is input's members with "task" set
   * to the goal, the convention of the built-in controllers; input must then be absent or an object.
   */
  goal?: string;
  /** The task input; its shape is defined by the controller. Absent means null (or {} with a goal). */
  input?: unknown;
  /** The workspace the run works on. */
  workspace?: WorkspaceSpec;
  /** Overrides the name in the configuration's controller. */
  controller?: string;
}

/** The input a controller receives for a task. */
export function controllerInput(task: Task): Tree {
  if (task.goal === undefined || task.goal === "") return toTree(task.input);
  const input = task.input === undefined || task.input === null ? Object.create(null) : toTree(task.input);
  if (!isTreeObject(input)) {
    throw new TypeError("the input of a task with a goal must be a JSON object");
  }
  input["task"] = task.goal;
  return input;
}

/** The wire form of a task: {input, workspace?, controller?}. */
export function taskWire(task: Task): TreeObject {
  const wire: TreeObject = Object.create(null);
  wire["input"] = controllerInput(task);
  if (task.workspace !== undefined) wire["workspace"] = toTree(task.workspace);
  if (task.controller !== undefined && task.controller !== "") wire["controller"] = task.controller;
  return wire;
}

/** The parameters of start. */
export interface StartParams {
  /** What the run does. Absent means no input and no workspace. */
  task?: Task;
  config: RunConfig;
  /** The run ID to use. Absent means the runtime chooses one. */
  run?: string;
}

/** The reply to events. */
export interface EventsPage {
  /** Durable events in seq order. */
  events: ReinsEvent[];
  /** The cursor for the next read. */
  next: number;
  status: RunStatus;
  /** True when the run is in a final state and no durable event follows next. */
  done: boolean;
}

/** Options every operation takes. */
export interface CallOptions {
  /** Aborting it stops waiting for the reply. It never cancels a run: only cancel does. */
  signal?: AbortSignal;
}

const REPLY_DEFINITIONS: Record<string, string> = {
  hello: "HostHelloReply",
  start: "StartReply",
  events: "EventsReply",
  subscribe: "SubscribeReply",
  unsubscribe: "UnsubscribeReply",
  signal: "SignalReply",
  resolve: "ResolveReply",
  cancel: "CancelReply",
  resume: "ResumeReply",
  provide: "ProvideReply",
  put_artifact: "PutArtifactReply",
  result: "ResultReply",
  artifact: "ArtifactReply",
};

interface PendingCall {
  op: string;
  abandoned: boolean;
  sub: Subscription | undefined;
  settle(outcome: { result: Tree } | { error: Error }): void;
}

/**
 * Returns the reins-runtime executable to start: path when it is given, else the value of
 * REINS_RUNTIME, else reins-runtime looked up in PATH.
 */
export function findRuntime(path?: string): string {
  const named = path !== undefined && path !== "" ? path : (process.env[RUNTIME_ENV] ?? "");
  if (named === "") {
    const found = lookPath("reins-runtime");
    if (found === undefined) {
      throw new Error(`reins: no runtime: options.runtime and ${RUNTIME_ENV} are empty and reins-runtime is not in PATH`);
    }
    return found;
  }
  if (named.includes(sep) || named.includes("/")) {
    const file = programFiles(named).find((candidate) => existsSync(candidate)) ?? named;
    let info;
    try {
      info = statSync(file);
    } catch (error) {
      throw new Error(`reins: the runtime ${named}: ${(error as Error).message}`);
    }
    if (info.isDirectory()) throw new Error(`reins: the runtime ${named} is a directory`);
    return file;
  }
  const found = lookPath(named);
  if (found === undefined) throw new Error(`reins: the runtime ${named} is not in PATH`);
  return found;
}

function lookPath(name: string): string | undefined {
  for (const dir of (process.env["PATH"] ?? "").split(delimiter)) {
    if (dir === "") continue;
    for (const file of programFiles(name)) {
      const candidate = join(dir, file);
      try {
        if (statSync(candidate).isFile()) {
          accessSync(candidate, constants.X_OK);
          return candidate;
        }
      } catch {
        // not here
      }
    }
  }
  return undefined;
}

/** The files a program's name may stand for, the preferred one first: on Windows also with `.exe`. */
export function programFiles(name: string, windows = process.platform === "win32"): string[] {
  if (!windows || name.toLowerCase().endsWith(".exe")) return [name];
  return [`${name}.exe`, name];
}

/** The arguments of the runtime for the flags. */
export function runtimeArgs(flags: RuntimeFlags & { args?: readonly string[] }): string[] {
  const args: string[] = [];
  if (flags.settings !== undefined) args.push("--settings", flags.settings);
  if (flags.store !== undefined) args.push("--store", flags.store);
  if (flags.stateDir !== undefined) args.push("--state-dir", flags.stateDir);
  if (flags.recover === true) args.push("--recover");
  if (flags.leaseMs !== undefined) args.push("--lease-ms", String(flags.leaseMs));
  for (const url of flags.allowEndpoint ?? []) args.push("--allow-endpoint", url);
  const keyed = flags.allowEndpointKey;
  const pairs: (readonly [string, string])[] = Array.isArray(keyed)
    ? (keyed as readonly (readonly [string, string])[]).slice()
    : Object.entries((keyed ?? {}) as Record<string, string>);
  for (const [name, url] of pairs) args.push("--allow-endpoint-key", `${name}=${url}`);
  for (const name of flags.allowKeyEnv ?? []) args.push("--allow-key-env", name);
  for (const name of flags.allowEnvFrom ?? []) args.push("--allow-env-from", name);
  if (flags.isolationClaims !== undefined) args.push("--isolation-claims", flags.isolationClaims);
  if (flags.runtimeLog === true) args.push("--log");
  args.push(...(flags.args ?? []));
  return args;
}

/** A runtime process started by connect. */
class RuntimeProcess {
  readonly child: ChildProcess;
  readonly exited: Promise<void>;
  exit: { code: number | null; signal: NodeJS.Signals | null } | undefined;
  spawnError: Error | undefined;
  private tail = "";

  constructor(child: ChildProcess, stderr: ((text: string) => void) | undefined) {
    this.child = child;
    this.exited = new Promise((resolve) => {
      child.once("exit", (code, signal) => {
        this.exit = { code, signal };
        resolve();
      });
      child.once("error", (error) => {
        this.spawnError ??= error;
        if (child.pid === undefined) {
          this.exit ??= { code: null, signal: null };
          resolve();
        }
      });
    });
    child.stderr?.setEncoding("utf8");
    child.stderr?.on("data", (text: string) => {
      this.tail = (this.tail + text).slice(-8192);
      if (stderr !== undefined) {
        try {
          stderr(text);
        } catch {
          // a failing sink does not stop the runtime
        }
      }
    });
  }

  get hasExited(): boolean {
    return this.exit !== undefined;
  }

  kill(): void {
    if (!this.hasExited) this.child.kill("SIGKILL");
  }

  /** How the process ended, for an error message. */
  ending(): string {
    if (this.spawnError !== undefined && this.child.pid === undefined) return `it could not be started: ${this.spawnError.message}`;
    const exit = this.exit;
    if (exit === undefined) return "it is running";
    const how = exit.signal !== null ? `was killed by ${exit.signal}` : exit.code === 0 ? "exited" : `exited with code ${exit.code}`;
    return how + this.stderrNote();
  }

  stderrNote(): string {
    const text = this.tail.trim();
    return text === "" ? "" : `; its last diagnostics: ${text}`;
  }
}

const described = new WeakSet<Error>();

/** What Client.serve adds: the kinds of ClientOptions, by the same names. */
export interface ServeItems {
  controllers?: Readonly<Record<string, Controller | ControllerFunction>>;
  tools?: readonly Tool[];
  models?: Readonly<Record<string, ModelProvider | ModelFunction>>;
  policies?: Readonly<Record<string, Policy | PolicyFunction>>;
  contextBuilders?: Readonly<Record<string, ContextBuilder | ContextBuilderFunction>>;
  observers?: Readonly<Record<string, Observer | ObserverFunction>>;
}

/**
 * A connection to a runtime. Every operation returns a promise and takes an AbortSignal, which
 * stops waiting for the reply; aborting never cancels a run (only cancel does).
 */
export class Client implements SubscriptionOwner {
  private readonly options: ClientOptions;
  private readonly input: Readable | undefined;
  private readonly output: Writable | undefined;
  private readonly proc: RuntimeProcess | undefined;
  private readonly http: HttpHost | undefined;
  private next = 0;
  private readonly calls = new Map<string, PendingCall>();
  private readonly subs = new Map<string, Subscription>();
  private failure: Error | undefined;
  private readonly finished: Promise<Error>;
  private resolveFinished!: (error: Error) => void;
  private helloResult: HelloResult | undefined;
  private negotiated: string[] = [];
  /** The host capabilities offered in hello and answered (section 3.3). */
  private hostNegotiated: string[] = [];
  /** The capabilities each controller declared in a provide the runtime took (revision 1.4). */
  private readonly declared = new Map<string, string[]>();
  private readonly served: Served;
  private updating: Promise<unknown> = Promise.resolve();
  private readonly responder: Responder;
  private readonly readerDone: Promise<void>;
  private closing: Promise<void> | undefined;
  private outputEnded = false;
  private readonly limits: { events: number; bytes: number };

  private constructor(
    input: Readable | undefined,
    output: Writable | undefined,
    options: ClientOptions,
    proc: RuntimeProcess | undefined,
    http?: HttpHost,
  ) {
    this.options = options;
    this.input = input;
    this.output = output;
    this.proc = proc;
    this.http = http;
    this.finished = new Promise((resolve) => {
      this.resolveFinished = resolve;
    });
    if (http !== undefined) {
      this.served = http.served;
    } else {
      this.served = servedMaps(options);
      withhold(this.served, options.deferred);
    }
    const bound = (value: number | undefined, otherwise: number, name: string) => {
      if (value === undefined) return otherwise;
      if (!Number.isSafeInteger(value) || value < 1) throw new TypeError(`reins: ${name} must be a positive integer`);
      return value;
    };
    this.limits = {
      events: bound(options.maxQueuedEvents, MAX_QUEUED_EVENTS, "maxQueuedEvents"),
      bytes: bound(options.maxQueuedBytes, MAX_QUEUED_BYTES, "maxQueuedBytes"),
    };
    this.responder = new Responder(
      this.served,
      { write: (line) => this.write(line), closed: () => this.failure !== undefined, log: (message) => this.log(message) },
      "host",
    );
    // On the host connection a served tool puts with put_artifact and reads with artifact (section 7.10).
    this.responder.callArtifacts = (id, message, create) => {
      const run = typeof message["run"] === "string" ? message["run"] : "";
      return new CallArtifacts(
        id,
        run,
        create,
        async (put) => toPlain(await this.call("put_artifact", { invoke: id, ...put }, {})),
        async (params) => {
          const { run: ofRun, ...rest } = params;
          return toPlain(await this.call("artifact", { run: ofRun ?? run, ...rest }, {}));
        },
      );
    };
    output?.on("error", (error: Error) => {
      void this.end(new ClosedError(`writing to the runtime failed: ${error.message}`, { cause: error }));
    });
    this.readerDone = input === undefined ? Promise.resolve() : this.read();
  }

  /**
   * Starts a reins-runtime process (options.runtime, flags, args, env, cwd), connects to it over
   * its standard input and output, and sends hello. options.signal bounds the start and the
   * handshake only; the process lives until close or kill.
   */
  static async connect(options: ClientOptions = {}): Promise<Client> {
    const path = findRuntime(options.runtime);
    options.signal?.throwIfAborted();
    const child = spawn(path, runtimeArgs(options), {
      stdio: ["pipe", "pipe", "pipe"],
      env: (options.env ?? process.env) as NodeJS.ProcessEnv,
      ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
    });
    const proc = new RuntimeProcess(child, options.stderr);
    let client: Client;
    try {
      client = new Client(child.stdout!, child.stdin!, options, proc);
    } catch (error) {
      proc.kill();
      throw error;
    }
    child.once("error", (error) => {
      if (child.pid === undefined) client.fail(new ClosedError(`starting the runtime ${path} failed: ${error.message}`, { cause: error }));
    });
    await client.open();
    return client;
  }

  /**
   * Speaks the protocol over input (what the runtime writes) and output (what it reads) and sends
   * hello, for a runtime started some other way. close ends output.
   */
  static async attach(input: Readable, output: Writable, options: ClientOptions = {}): Promise<Client> {
    const client = new Client(input, output, options, undefined);
    await client.open();
    return client;
  }

  /**
   * Connects to the HTTP endpoint of a runtime (protocol section 11): url is its base URL
   * (https://, or http:// to a loopback address), token the bearer token of a principal of the
   * runtime's http settings. The token is sent in the Authorization header of every request and
   * appears nowhere else: not in errors, diagnostics or events.
   *
   * Operations keep their types and error codes; an answer outside the protocol (another status,
   * a body that is not JSON, a lost connection, no answer within waitMs + requestTimeoutMs) is a
   * TransportError, whose operation may or may not have taken effect. Subscriptions are event
   * streams resumed with Last-Event-ID and keep the queue bounds of a pipe. There is no hello for
   * hosts over HTTP and no runtime process: close aborts the requests in flight.
   *
   * Controllers, tools, models and policies in options are served over the remote-worker lease
   * protocol (section 11.6) as the remote worker options.worker, with the same handler code as on
   * a pipe; start rewrites a host controller or a host policy this client serves into that
   * worker's. Policies are announced in a second announcement once the runtime's answer lists the
   * worker capability policies (revision 1.4).
   */
  static async connectHTTP(url: string, token: string, options: HttpClientOptions = {}): Promise<Client> {
    const served = servedMaps(options);
    withhold(served, options.deferred);
    const serving = KINDS.some((kind) => servedOf(served, kind).size > 0);
    const worker = options.worker;
    if (serving && worker === undefined) {
      throw new TypeError(
        "reins: serving controllers, tools, models, policies, context builders or observers over HTTP needs options.worker, the name of the remote worker they are served as",
      );
    }
    if (worker !== undefined && !NAME.test(worker)) {
      throw new TypeError(`reins: the worker name ${JSON.stringify(worker)} is not a protocol name (letters, digits, _ . -, at most 128)`);
    }
    const log = (message: string) => {
      try {
        options.log?.(message);
      } catch {
        // a failing log sink is ignored
      }
    };
    const endpoint = new Endpoint(url, token, { requestTimeoutMs: options.requestTimeoutMs, tls: options.tls });
    const http = new HttpHost(endpoint, served, {
      log,
      streamIdleMs: options.streamIdleMs ?? 45_000,
      reconnectTimeoutMs: options.reconnectTimeoutMs ?? 60_000,
    });
    const clientOptions: ClientOptions = { shutdownTimeoutMs: options.shutdownTimeoutMs ?? 10_000, log };
    if (options.maxQueuedEvents !== undefined) clientOptions.maxQueuedEvents = options.maxQueuedEvents;
    if (options.maxQueuedBytes !== undefined) clientOptions.maxQueuedBytes = options.maxQueuedBytes;
    const client = new Client(undefined, undefined, clientOptions, undefined, http);
    if (worker === undefined) return client;
    const offered = options.capabilities !== undefined ? [...options.capabilities] : servedCapabilities(served.controllers);
    const peer = { name: options.host?.name || "reins-ts", version: options.host?.version || VERSION };
    const leaser = new Leaser(endpoint, served, worker, { ...peer, capabilities: offered }, log, options.leases ?? 16);
    leaser.onAnnounce = (result) => {
      const hello = toPlain(result) as unknown as HelloResult;
      client.helloResult = hello;
      client.negotiated = negotiate(offered, hello.capabilities);
    };
    http.worker = worker;
    http.leaser = leaser;
    try {
      await leaser.announce(options.signal);
    } catch (error) {
      await client.terminate(error as Error, false).catch(() => undefined);
      throw error;
    }
    if (serving) {
      http.serving = true;
      leaser.start();
    }
    return client;
  }

  private async open(): Promise<void> {
    try {
      await this.handshake();
    } catch (error) {
      let failure = error as Error;
      if (this.proc !== undefined) {
        // A runtime that failed on its own (bad arguments, a store it cannot open) exits at
        // once; give it a moment so that the error says how it ended.
        if (this.failure !== undefined) await within(this.proc.exited, 2000);
        failure = this.describe(failure);
      }
      await this.terminate(failure, true).catch(() => undefined);
      throw failure;
    }
  }

  private log(message: string): void {
    try {
      this.options.log?.(message);
    } catch {
      // a failing log sink is ignored
    }
  }

  // ---------------------------------------------------------------------------------------------
  // The handshake

  private async handshake(): Promise<void> {
    const host = { name: this.options.host?.name || "reins-ts", version: this.options.host?.version || VERSION };
    const offered =
      this.options.capabilities !== undefined
        ? [...this.options.capabilities]
        : [...servedCapabilities(this.served.controllers), WORKER_POLICIES, PROVIDE, ARTIFACTS];
    const params: Record<string, unknown> = { protocol: SUPPORTED, host, capabilities: offered };
    const provides = servedProvides(this.served, true, false);
    if (Object.keys(provides).length > 0) params["provides"] = provides;
    const result = toPlain(await this.call("hello", params, { signal: this.options.signal })) as unknown as HelloResult;
    if (result.protocol !== PROTOCOL_VERSION) {
      // The runtime chose a version outside the range this host offered (section 3.2): nothing it
      // sends can be read as version 1, so the connection is not used.
      throw new ReinsError(
        "unsupported_version",
        `the runtime chose protocol version ${String(result.protocol)}, outside the offered range ${PROTOCOL_VERSION}..${PROTOCOL_VERSION}`,
        { data: { received: result.protocol, supported: { min: PROTOCOL_VERSION, max: PROTOCOL_VERSION } } },
      );
    }
    this.helloResult = result;
    this.negotiated = negotiate(offered, result.capabilities);
    this.hostNegotiated = offered.filter((name) => HOST_CAPABILITIES.includes(name) && result.capabilities.includes(name));
    // What hello cannot carry (revision 1.4): the controllers' capabilities, the models' chat
    // features, the context builders and the observers, before anything else is sent.
    const provision = servedProvision(this.served);
    if (this.hostNegotiated.includes(PROVIDE) && Object.keys(provision).length > 0) {
      await this.provide(provision, undefined, { signal: this.options.signal });
    }
  }

  /** The runtime's answer to hello. */
  get hello(): HelloResult {
    if (this.helloResult === undefined) {
      throw new Error(
        this.http !== undefined
          ? "reins: there is no hello over HTTP; a client that announces a remote worker (options.worker) has the runtime's answer to the announcement"
          : "reins: the handshake has not completed",
      );
    }
    return this.helloResult;
  }

  /**
   * The negotiated capability set of the connection: what the controllers this host serves may
   * use. Host capabilities never govern a run and are not in it.
   */
  get capabilities(): string[] {
    return [...this.negotiated];
  }

  /**
   * Whether the capability was negotiated. For a host capability (HOST_CAPABILITIES): whether
   * hello offered it and the runtime answered it; over HTTP every host capability is in effect.
   */
  hasCapability(name: string): boolean {
    if (HOST_CAPABILITIES.includes(name)) return this.http !== undefined || this.hostNegotiated.includes(name);
    return this.negotiated.includes(name);
  }

  /** @internal Whether the runtime was told that this connection serves the item. */
  provides(kind: Kind, name: string): boolean {
    return shownNames(this.served, kind).includes(name);
  }

  /** @internal What this connection provides under the name, or undefined. */
  providedItem(kind: Kind, name: string): unknown {
    return this.provides(kind, name) ? servedOf(this.served, kind).get(name) : undefined;
  }

  /** Whether this connection serves a controller, tool, model provider, policy, context builder or observer of that name. */
  serves(kind: "controller" | "tool" | "model" | "policy" | "context_builder" | "observer", name: string): boolean {
    const served = this.served;
    switch (kind) {
      case "controller":
        return served.controllers.has(name);
      case "tool":
        return served.tools.has(name);
      case "model":
        return served.models.has(name);
      case "policy":
        return served.policies.has(name);
      case "context_builder":
        return served.contextBuilders.has(name);
      case "observer":
        return served.observers.has(name);
      default:
        return false;
    }
  }

  /**
   * What the handlers this client serves need beyond hello (revision 1.4): the controllers that
   * declare their capabilities, the models that declare chat features, the context builders and
   * the observers, each list sorted. Pass it to provide once provide is negotiated.
   */
  provision(): Provision {
    return servedProvision(this.served);
  }

  /**
   * Changes what this host serves on its connection (host operation provide, section 8.15,
   * revision 1.4): provision adds or replaces items, withdrawal removes names; the answer is what
   * the connection provides afterwards. It needs the host capability provide (offered by
   * default). The request is checked against the protocol schema before it is sent, so an item
   * that is not well-formed fails here with invalid_message; nothing to change is invalid_message
   * too. provide only tells the runtime: the handlers of what it adds must be served by this
   * client (ClientOptions, or serve()); provision() is what the served handlers need beyond
   * hello, provisionFor() the provision of some of them.
   *
   * Over HTTP there is no provide (section 11.6): a client that serves as the remote worker
   * options.worker announces again instead, with the served items that provision names (each must
   * be served, else not_found; the handlers' own descriptions are announced) and without the
   * names of withdrawal, and returns what it announces afterwards. Without a worker it fails with
   * unsupported_op.
   */
  async provide(provision?: Provision, withdrawal?: Withdrawal, options: CallOptions = {}): Promise<ProvidedNames> {
    const params = provideParams(provision, withdrawal);
    const leaser = this.http?.leaser;
    if (leaser !== undefined) return leaser.update(provision, withdrawal, options.signal);
    const problem = validator().validate(def("host.schema.json", "ProvideRequest"), toTree({ v: 1, id: "h0", op: "provide", params }));
    if (problem !== undefined) {
      throw new ReinsError("invalid_message", `the provide request does not validate: ${problem.message}`, { data: { path: problem.path } });
    }
    const result = toPlain(await this.call("provide", params, options)) as { provides?: ProvidedNames };
    if (result.provides === undefined || result.provides === null || typeof result.provides !== "object") {
      throw new ReinsError("invalid_message", "the reply to provide has no provides", { data: { path: "/result/provides" } });
    }
    release(this.served, selectionOf(provision));
    withhold(this.served, selectionOf(withdrawal));
    for (const item of provision?.controllers ?? []) {
      if (item.capabilities !== undefined) this.declared.set(item.name, [...item.capabilities]);
      else this.declared.delete(item.name);
    }
    for (const name of withdrawal?.controllers ?? []) this.declared.delete(name);
    return result.provides;
  }

  /**
   * The capabilities that govern the runs of the controller name this client serves (section
   * 3.3, revision 1.4): once its own capabilities were provided (on a pipe by a provide the
   * runtime took, over HTTP in the announcement the runtime took), the base capabilities and those
   * it declared that the runtime listed; otherwise the connection's capabilities.
   */
  controllerCapabilities(name: string): string[] {
    let declared: string[] | undefined;
    if (this.http !== undefined) {
      const provides = (this.http.leaser?.announced?.["provides"] ?? {}) as { controllers?: { name: string; capabilities?: string[] }[] };
      for (const item of provides.controllers ?? []) if (item.name === name && Array.isArray(item.capabilities)) declared = [...item.capabilities];
    } else {
      declared = this.declared.get(name);
    }
    if (declared === undefined || this.helloResult === undefined) return [...this.negotiated];
    const answered = new Set(this.helloResult.capabilities);
    const chosen = new Set([...BASE_CAPABILITIES, ...declared.filter((capability) => answered.has(capability))]);
    const out: string[] = [];
    for (const capability of [...ALL_CAPABILITIES, ...declared]) if (chosen.has(capability) && !out.includes(capability)) out.push(capability);
    return out;
  }

  /**
   * The provision of the served items that selection names per kind ({tools: ["note"]}), as hello
   * and the handshake's provide would send them together: a controller with its declared
   * capabilities, a tool with its spec, a model with its chat features. A name that is not served
   * is not_found (data.kind and data.name).
   */
  provisionFor(selection: Selection): Provision {
    return provisionFor(this.served, selection);
  }

  /**
   * Whether serve (and provide) can change what this client serves: on a pipe when the host
   * capability provide was negotiated, over HTTP when the client serves as a remote worker.
   */
  get canServe(): boolean {
    if (this.http !== undefined) return this.http.leaser !== undefined;
    return this.hostNegotiated.includes(PROVIDE);
  }

  /**
   * Serves more items on this connection after it is made and provides them (revision 1.4): the
   * handlers are added (an item of the same kind and name is replaced) and provide tells the
   * runtime with their provisionFor. It needs the host capability provide on a pipe, or a remote
   * worker over HTTP (else unsupported_op). When the provide fails, the handlers stay served but
   * not provided.
   */
  async serve(
    items: ServeItems,
    options: CallOptions = {},
  ): Promise<ProvidedNames> {
    return this.exclusive(() => this.serveNow(items, options));
  }

  /**
   * @internal Runs change once the changes of what this client serves before it have ended: before
   * the runtime took a provide, its handlers are in place, but a run that needs them is refused.
   */
  exclusive<T>(change: () => Promise<T>): Promise<T> {
    const turn = this.updating.then(change);
    this.updating = turn.catch(() => undefined);
    return turn;
  }

  /** @internal serve for a caller in exclusive. */
  async serveNow(items: ServeItems, options: CallOptions = {}): Promise<ProvidedNames> {
    const added = servedMaps(items);
    const names: Selection = {};
    for (const kind of KINDS) {
      const map = servedOf(added, kind);
      if (map.size > 0) names[kind as Kind] = [...map.keys()];
    }
    if (Object.keys(names).length === 0) throw new TypeError("reins: serve needs something to serve");
    if (this.http !== undefined && this.http.leaser === undefined) {
      throw new ReinsError("unsupported_op", "serving over HTTP needs a remote worker: connect with options.worker", { data: { op: "provide" } });
    }
    addServed(this.served, added);
    withhold(this.served, names);
    const result = await this.provide(provisionFor(this.served, names), undefined, options);
    if (this.http !== undefined && this.http.leaser !== undefined && !this.http.serving) {
      this.http.serving = true;
      this.http.leaser.start();
    }
    return result;
  }

  /** The process ID of the runtime connect started; undefined for attach. */
  get pid(): number | undefined {
    return this.proc?.child.pid;
  }

  /** Why the connection ended (a ClosedError), or undefined while it is open. */
  get error(): Error | undefined {
    return this.failure;
  }

  /** Resolves with the ClosedError of the connection when it has ended. */
  get done(): Promise<Error> {
    return this.finished;
  }

  // ---------------------------------------------------------------------------------------------
  // Host operations (section 8)

  /** Creates a run (section 8.3). */
  async start(params: StartParams, options: CallOptions = {}): Promise<RunSnapshot> {
    const wire: Record<string, unknown> = { task: taskWire(params.task ?? {}), config: configWire(params.config) };
    if (params.run !== undefined && params.run !== "") wire["run"] = params.run;
    return toPlain(await this.call("start", wire, options)) as unknown as RunSnapshot;
  }

  /**
   * Reads durable events after the cursor (section 8.4). limit bounds the number (default 100,
   * at most 1000); waitMs waits for a first event when none is available.
   */
  async events(run: string, after: number, options: CallOptions & { limit?: number; waitMs?: number } = {}): Promise<EventsPage> {
    const params: Record<string, unknown> = { run, after };
    if (options.limit !== undefined) params["limit"] = options.limit;
    if (options.waitMs !== undefined && options.waitMs > 0) params["wait_ms"] = Math.floor(options.waitMs);
    return toPlain(await this.call("events", params, options)) as unknown as EventsPage;
  }

  /**
   * Streams the run's events after the cursor (section 8.5). The subscription is live when the
   * promise resolves; close it when done (leaving a `for await` loop closes it).
   */
  async subscribe(run: string, after: number, options: CallOptions = {}): Promise<Subscription> {
    const subscription = new Subscription(this, run, after);
    await this.call("subscribe", { run, after }, options, subscription);
    return subscription;
  }

  /** Stops a subscription by its ID. Subscription.close calls it. */
  async unsubscribe(sub: string, options: CallOptions = {}): Promise<void> {
    await this.call("unsubscribe", { sub }, options);
  }

  /** @internal */
  forget(sub: string, subscription: Subscription): void {
    if (this.http !== undefined) this.http.forget(sub, subscription);
    else if (this.subs.get(sub) === subscription) this.subs.delete(sub);
  }

  /** @internal Subscribes a subscription whose queue overflowed again, after its last durable event. */
  async resubscribe(subscription: Subscription, after: number, options: CallOptions = {}): Promise<void> {
    await this.call("subscribe", { run: subscription.run, after }, options, subscription);
  }

  /** @internal */
  get queueLimits(): { events: number; bytes: number } {
    return this.limits;
  }

  /**
   * Supplies a correction or new constraint to a run (section 8.6); the controller receives input
   * verbatim with its next decide request. The controller must have negotiated signal.
   */
  async signal(run: string, input: unknown, options: CallOptions = {}): Promise<SignalReceipt> {
    return toPlain(await this.call("signal", { run, input: toTree(input) }, options)) as unknown as SignalReceipt;
  }

  /**
   * Satisfies exactly one pending request (section 8.7): an approval request with allow() or
   * deny(), an input request with value(v). Repeating the recorded response fails with
   * already_resolved, which callers treat as success.
   */
  async resolve(run: string, request: string, response: Response, options: CallOptions = {}): Promise<ResolveResult> {
    return toPlain(await this.call("resolve", { run, request, response: responseWire(response) }, options)) as unknown as ResolveResult;
  }

  /**
   * Stops a run and keeps its partial result (section 8.8); reason is reported in run.cancelled.
   * For a run in a final state it changes nothing and returns that state.
   */
  async cancel(run: string, options: CallOptions & { reason?: string } = {}): Promise<RunSnapshot> {
    const params: Record<string, unknown> = { run };
    if (options.reason !== undefined && options.reason !== "") params["reason"] = options.reason;
    return toPlain(await this.call("cancel", params, options)) as unknown as RunSnapshot;
  }

  /** Recovers a run from the store (section 8.9), for example one a crashed runtime was executing. */
  async resume(run: string, options: CallOptions = {}): Promise<RunSnapshot> {
    return toPlain(await this.call("resume", { run }, options)) as unknown as RunSnapshot;
  }

  /** Reads the result of a run (section 8.10). waitMs waits for the run to leave running. */
  async result(run: string, options: CallOptions & { waitMs?: number } = {}): Promise<RunResult> {
    const params: Record<string, unknown> = { run };
    if (options.waitMs !== undefined && options.waitMs > 0) params["wait_ms"] = Math.floor(options.waitMs);
    return toPlain(await this.call("result", params, options)) as unknown as RunResult;
  }

  /**
   * Reads part of an artifact (section 8.11). offset is the first byte (default 0) and limit the
   * number of bytes (default 65536, at most 1048576; 0 returns the descriptor only).
   */
  async artifact(run: string, ref: string, options: CallOptions & { offset?: number; limit?: number } = {}): Promise<ArtifactChunk> {
    const params: Record<string, unknown> = { run, ref };
    if (options.offset !== undefined) params["offset"] = options.offset;
    if (options.limit !== undefined) params["limit"] = options.limit;
    return toPlain(await this.call("artifact", params, options)) as unknown as ArtifactChunk;
  }

  /**
   * Reads a whole artifact, in chunks of 1 MiB, and checks what it read against the artifact's
   * descriptor: each chunk must hold exactly the bytes from its offset to its next offset, the
   * whole must have the descriptor's size and, when the descriptor names one, its digest. Content
   * that does not match is an internal error with data.reason "artifact_mismatch".
   */
  async readArtifact(run: string, ref: string, options: CallOptions = {}): Promise<{ content: Uint8Array; artifact: ArtifactRef }> {
    const parts: Uint8Array[] = [];
    let total = 0;
    let offset = 0;
    const mismatch = (message: string) =>
      new ReinsError("internal", `the artifact ${ref} ${message}`, { data: { ref, reason: "artifact_mismatch" } });
    for (;;) {
      const chunk = await this.artifact(run, ref, { ...options, offset, limit: 1 << 20 });
      let data: Uint8Array;
      try {
        data = chunkBytes(chunk);
      } catch (error) {
        throw new ReinsError("invalid_message", `the artifact content cannot be decoded: ${(error as Error).message}`);
      }
      if (chunk.offset !== offset || data.length !== chunk.next - chunk.offset) {
        throw mismatch(`was read at ${offset} with ${data.length} bytes of content, but the chunk says it runs from ${chunk.offset} to ${chunk.next}`);
      }
      parts.push(data);
      total += data.length;
      if (chunk.eof) {
        if (total !== chunk.artifact.bytes) throw mismatch(`has ${total} bytes; its descriptor says ${chunk.artifact.bytes}`);
        const content = new Uint8Array(total);
        let at = 0;
        for (const part of parts) {
          content.set(part, at);
          at += part.length;
        }
        if (chunk.artifact.digest !== undefined && chunk.artifact.digest !== "") {
          const got = digest(content);
          if (got !== chunk.artifact.digest) throw mismatch(`has the digest ${got}; its descriptor says ${chunk.artifact.digest}`);
        }
        return { content, artifact: chunk.artifact };
      }
      if (chunk.next <= offset) throw new ReinsError("internal", "the artifact read made no progress");
      offset = chunk.next;
    }
  }

  /**
   * Reads the verified diff of one of the run's results (a DiffRef of RunResult.diffs) with
   * readArtifact and parses it (protocol section 5.6). The content must have the reference's
   * digest and size when it states them, and a diff that is not empty must lead from the
   * reference's base revision to its revision; otherwise validation_failed with data.reason
   * "digest_mismatch" or "bad_format" and data.ref. Apply it with VerifiedDiff.applyTo.
   */
  async verifiedDiff(run: string, ref: DiffRef, options: CallOptions = {}): Promise<VerifiedDiff> {
    const { content } = await this.readArtifact(run, ref.ref, options);
    return verifiedDiffOf(content, ref);
  }

  /**
   * Follows a run until it is in a final state, or until it waits for the host
   * (awaiting_approval or awaiting_input), and returns its result. It asks for the result with a
   * wait of up to a minute at a time. timeoutMs bounds the whole wait (it then rejects with a
   * TimeoutError); close to that deadline (the last 50 ms, which a wait leaves for the reply) the
   * runtime is asked once more without a wait, and when the run is still running wait sleeps
   * until the deadline instead of asking again and again.
   */
  async wait(run: string, options: CallOptions & { timeoutMs?: number } = {}): Promise<RunResult> {
    const deadline = options.timeoutMs === undefined ? Infinity : Date.now() + options.timeoutMs;
    const timeout = options.timeoutMs === undefined ? undefined : timeoutSignal(Math.max(0, options.timeoutMs));
    const signal = combine(options.signal, timeout);
    for (;;) {
      const left = deadline - Date.now() - 50;
      const waitMs = Math.max(0, Math.min(60_000, left));
      const result = await this.result(run, { signal, waitMs });
      if (result.status !== "running") return result;
      signal?.throwIfAborted();
      if (waitMs === 0) {
        await abortion(signal!);
        signal!.throwIfAborted();
      }
    }
  }

  // ---------------------------------------------------------------------------------------------
  // Ending the connection

  /**
   * Ends the connection: it aborts the handlers of served requests, ends the runtime's input,
   * which makes the runtime shut down (runs stay in its store), and waits for the runtime to exit,
   * killing it after shutdownTimeoutMs, and then for the handlers to return, at most for that
   * timeout again (a handler that ignores its signal is left running and its reply is never sent).
   * Operations in flight fail at once with a ClosedError. It rejects when the runtime did not exit
   * cleanly. Every call returns the outcome of the first.
   */
  close(): Promise<void> {
    this.closing ??= this.terminate(new ClosedError("close was called"), false);
    return this.closing;
  }

  /**
   * Ends the connection by killing the runtime process at once, as a crash would. Runs it executed
   * stay in its store, as far as it wrote them, for another runtime to recover. Without a process
   * (attach) kill is close.
   */
  kill(): Promise<void> {
    if (this.proc === undefined) return this.close();
    this.closing ??= this.terminate(new ClosedError("kill was called"), true);
    return this.closing;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  private async terminate(cause: Error, kill: boolean): Promise<void> {
    this.fail(cause);
    if (this.http !== undefined) {
      const limit = this.options.shutdownTimeoutMs ?? 10_000;
      if (!(await this.http.shutdown(limit))) {
        this.log(`reins: a served handler did not return within ${limit} ms of close; it keeps running, and its reply is not sent`);
      }
      return;
    }
    const proc = this.proc;
    if (proc === undefined) {
      const timeout = this.options.shutdownTimeoutMs ?? 1000;
      const deadline = Date.now() + timeout;
      if (!(await within(this.readerDone, timeout))) this.input?.destroy();
      await this.waitHandlers(deadline - Date.now());
      return;
    }
    if (kill) proc.kill();
    const timeout = this.options.shutdownTimeoutMs ?? 10_000;
    if (!(await within(proc.exited, timeout))) {
      proc.kill();
      await proc.exited;
      await this.waitHandlers(1000);
      throw new Error(`reins: the runtime did not exit within ${timeout} ms of the end of its input and was killed`);
    }
    await this.waitHandlers(timeout);
    if (kill) return;
    const exit = proc.exit;
    if (exit !== undefined && (exit.code !== 0 || exit.signal !== null)) {
      throw new Error(`reins: the runtime ${proc.ending()}`);
    }
  }

  private async waitHandlers(limit: number): Promise<void> {
    const bound = Math.max(100, limit);
    if (!(await this.responder.waitHandlers(bound))) {
      this.log(`reins: a served handler did not return within ${bound} ms of the end of the connection; it keeps running, and its reply is not sent`);
    }
  }

  /** Ends the connection. The first cause wins. */
  private fail(cause: Error): void {
    if (this.failure !== undefined) return;
    const error = cause instanceof ClosedError ? cause : new ClosedError(`the connection to the runtime ended: ${cause.message}`, { cause });
    if (described.has(cause)) described.add(error);
    this.failure = error;
    const calls = [...this.calls.values()];
    this.calls.clear();
    for (const call of calls) call.settle({ error });
    const subs = [...this.subs.values()];
    this.subs.clear();
    for (const sub of subs) sub.finish(error, false);
    this.responder.abortAll(error);
    this.http?.fail(error);
    if (!this.outputEnded) {
      this.outputEnded = true;
      this.output?.end();
    }
    this.resolveFinished(error);
  }

  /** Adds how the process ended to an error, once. */
  private describe(error: Error): Error {
    const proc = this.proc;
    if (proc === undefined || !proc.hasExited || described.has(error)) return error;
    const message = `${error.message} (the runtime ${proc.ending()})`;
    const result =
      error instanceof ClosedError
        ? new ClosedError(message, { cause: error.cause ?? error })
        : error instanceof ReinsError
          ? error
          : new ClosedError(message, { cause: error });
    described.add(result);
    return result;
  }

  // ---------------------------------------------------------------------------------------------
  // Requests this host sends

  private write(line: string): boolean {
    if (this.outputEnded || this.output === undefined) return false;
    this.options.trace?.("send", line.slice(0, -1));
    this.output.write(line);
    return true;
  }

  private call(op: string, params: unknown, options: CallOptions, sub?: Subscription): Promise<Tree> {
    const signal = options.signal;
    if (signal?.aborted) return Promise.reject(signal.reason);
    if (this.failure !== undefined) return Promise.reject(this.failure);
    if (this.http !== undefined) {
      let tree: Tree;
      try {
        tree = toTree(params);
      } catch (error) {
        return Promise.reject(error);
      }
      return this.http.call(op, tree, { signal }, sub);
    }
    const id = `h${++this.next}`;
    let line: string;
    try {
      line = encodeLine({ v: PROTOCOL_VERSION, id, op, params });
    } catch (error) {
      return Promise.reject(error);
    }
    return new Promise<Tree>((resolve, reject) => {
      let settled = false;
      const onAbort = () => {
        if (settled) return;
        settled = true;
        call.abandoned = true;
        reject(signal!.reason);
      };
      const call: PendingCall = {
        op,
        abandoned: false,
        sub,
        settle: (outcome) => {
          signal?.removeEventListener("abort", onAbort);
          if (settled) return;
          settled = true;
          if ("error" in outcome) reject(outcome.error);
          else resolve(outcome.result);
        },
      };
      signal?.addEventListener("abort", onAbort, { once: true });
      this.calls.set(id, call);
      if (!this.write(line)) {
        this.calls.delete(id);
        call.settle({ error: this.failure ?? new ClosedError("the connection is closed") });
      }
    });
  }

  // ---------------------------------------------------------------------------------------------
  // Reading

  private async read(): Promise<void> {
    let cause: Error;
    try {
      cause = await this.readLines();
    } catch (error) {
      cause = new ClosedError(`reading from the runtime failed: ${(error as Error).message}`, { cause: error });
    }
    await this.end(cause);
  }

  /** Ends the connection, saying how the runtime's process ended when it does within a moment. */
  private async end(cause: Error): Promise<void> {
    if (this.proc !== undefined) {
      await within(this.proc.exited, 2000);
      cause = this.describe(cause);
    }
    this.fail(cause);
  }

  private async readLines(): Promise<Error> {
    let faulted = false;
    const fault = (error: Error) => {
      if (faulted) return;
      this.log(`reins: connection fault: ${error.message}`);
      this.fail(error);
      faulted = true;
    };
    const error = await splitLines(
      this.input!,
      (line) => {
        if (faulted) return;
        if (this.options.trace !== undefined) this.options.trace("recv", new TextDecoder().decode(line));
        if (blank(line)) return;
        const problem = this.handleLine(line);
        if (problem !== undefined) fault(problem);
      },
      () => fault(new ReinsError("invalid_message", "the runtime sent a line longer than 16 MiB")),
    );
    return error === undefined
      ? new ClosedError("the runtime closed its output")
      : new ClosedError(`reading from the runtime failed: ${error.message}`, { cause: error });
  }

  /** Classifies and handles one line (section 2.2, as a host); returns the error of a connection fault. */
  private handleLine(line: Uint8Array): Error | undefined {
    let message: TreeObject;
    let surrogate: string | undefined;
    try {
      ({ message, surrogate } = parseMessage(line));
    } catch (error) {
      return new ReinsError("invalid_message", `the runtime sent a malformed line: ${(error as Error).message}`);
    }
    const hasOp = Object.hasOwn(message, "op");
    const op = typeof message["op"] === "string" ? message["op"] : "";
    const hasEvent = Object.hasOwn(message, "event");
    const id = typeof message["id"] === "string" && surrogate !== "/id" ? message["id"] : undefined;
    if (hasOp && (op === "event" || op === "end")) {
      this.notification(message, op, surrogate, line.length);
      return undefined;
    }
    if (hasOp && op === "cancel") {
      if (id === undefined) return new ReinsError("invalid_message", "the runtime sent a cancel notification without a string id");
      if (!versionOK(message["v"])) {
        this.log(`reins: discarded a cancel notification with v ${stringify(message["v"] ?? null)}`);
        return undefined;
      }
      this.responder.cancel(id);
      return undefined;
    }
    if (hasOp || hasEvent) {
      if (id === undefined) return new ReinsError("invalid_message", "the runtime sent a request without a string id");
      this.responder.request(message, id, op, hasOp, surrogate);
      return undefined;
    }
    if (id === undefined) return new ReinsError("invalid_message", "the runtime sent a reply without a string id");
    this.reply(message, id, surrogate);
    return undefined;
  }

  private reply(message: TreeObject, id: string, surrogate: string | undefined): void {
    const call = this.calls.get(id);
    if (call === undefined) {
      this.log(`reins: discarded a reply whose id ${JSON.stringify(id)} matches no request in flight`);
      return;
    }
    this.calls.delete(id);
    const outcome = this.checkReply(message, call.op, surrogate);
    if (call.abandoned) {
      if (call.sub !== undefined && "result" in outcome) this.unsubscribeAbandoned(outcome.result);
      return;
    }
    if (call.sub !== undefined && "result" in outcome) {
      const result = outcome.result as TreeObject;
      const sub = result["sub"] as string;
      call.sub.start(sub);
      if (this.failure === undefined) this.subs.set(sub, call.sub);
      else call.sub.finish(this.failure, false);
    }
    call.settle(outcome);
  }

  /** Validates a reply in the order of section 2.7 and extracts its payload. */
  private checkReply(message: TreeObject, op: string, surrogate: string | undefined): { result: Tree } | { error: Error } {
    if (!versionOK(message["v"])) return { error: versionError(message["v"]) };
    if (Object.hasOwn(message, "error")) {
      const problem = validator().validate(def("common.schema.json", "ErrorReply"), message);
      if (problem !== undefined) return { error: invalid(problem, `the error reply to ${op} does not validate: `) };
      if (surrogate !== undefined) return { error: surrogateError(surrogate) };
      return { error: ReinsError.fromObject(toPlain(message["error"]!) as unknown as ErrorObject) };
    }
    const problem = validator().validate(def("host.schema.json", REPLY_DEFINITIONS[op]!), message);
    if (problem !== undefined) return { error: invalid(problem, `the reply to ${op} does not validate: `) };
    if (surrogate !== undefined) return { error: surrogateError(surrogate) };
    return { result: message["result"]! };
  }

  private unsubscribeAbandoned(result: Tree): void {
    if (!isTreeObject(result) || typeof result["sub"] !== "string" || this.failure !== undefined) return;
    this.unsubscribe(result["sub"], { signal: AbortSignal.timeout(5000) }).catch(() => undefined);
  }

  private notification(message: TreeObject, op: string, surrogate: string | undefined, size: number): void {
    const sub = typeof message["sub"] === "string" ? message["sub"] : "";
    const subscription = this.subs.get(sub);
    if (subscription === undefined) return;
    let problem: Error | undefined;
    if (!versionOK(message["v"])) {
      problem = versionError(message["v"]);
    } else {
      const issue = validator().validate(def("host.schema.json", op === "end" ? "EndNotification" : "EventNotification"), message);
      if (issue !== undefined) problem = invalid(issue, `an ${op} notification of subscription ${sub} does not validate: `);
      else if (surrogate !== undefined) problem = surrogateError(surrogate);
    }
    if (problem !== undefined) {
      this.log(`reins: ${problem.message}`);
      this.forget(sub, subscription);
      subscription.finish(problem, false);
      this.unsubscribe(sub, { signal: AbortSignal.timeout(5000) }).catch(() => undefined);
      return;
    }
    if (op === "end") {
      this.forget(sub, subscription);
      subscription.finish(undefined, true);
      return;
    }
    subscription.push(toPlain(message["event"]!) as unknown as ReinsEvent, size);
  }
}

/** Resolves when the signal aborts. */
function abortion(signal: AbortSignal): Promise<void> {
  if (signal.aborted) return Promise.resolve();
  return new Promise((resolve) => signal.addEventListener("abort", () => resolve(), { once: true }));
}

export { servedCapabilities };

/** A signal that aborts when either does. */
export function combine(a: AbortSignal | undefined, b: AbortSignal | undefined): AbortSignal | undefined {
  if (a === undefined) return b;
  if (b === undefined) return a;
  return AbortSignal.any([a, b]);
}

/**
 * base ∪ (offered ∩ answered) (section 3.2), in the order of ALL_CAPABILITIES and then of offered,
 * without the host capabilities, which never govern a run (section 3.3).
 */
export function negotiate(offered: readonly string[], answered: readonly string[]): string[] {
  const set = new Set(BASE_CAPABILITIES);
  const theirs = new Set(answered);
  for (const name of offered) if (theirs.has(name) && !HOST_CAPABILITIES.includes(name)) set.add(name);
  const list: string[] = [];
  for (const name of [...ALL_CAPABILITIES, ...offered]) {
    if (set.has(name) && !list.includes(name)) list.push(name);
  }
  return list;
}

function responseWire(response: Response): TreeObject {
  const wire: TreeObject = Object.create(null);
  if ("value" in response) {
    if ("reason" in response && (response as { reason?: unknown }).reason !== undefined) {
      throw new TypeError("reins: an input response has no reason");
    }
    wire["value"] = toTree(response.value);
    if (response.identity !== undefined && response.identity !== "") wire["identity"] = response.identity;
    return wire;
  }
  if (response.decision !== "allow" && response.decision !== "deny") {
    throw new TypeError("reins: a response is allow(), deny() or value(v)");
  }
  wire["decision"] = response.decision;
  if (response.reason !== undefined && response.reason !== "") wire["reason"] = response.reason;
  if (response.identity !== undefined && response.identity !== "") wire["identity"] = response.identity;
  return wire;
}

/** The wire form of a run configuration: version 1 by default, served implementations left out. */
export function configWire(config: RunConfig): Tree {
  const tree = toTree(config);
  if (isTreeObject(tree) && !Object.hasOwn(tree, "version")) {
    const ordered: TreeObject = Object.create(null);
    ordered["version"] = new JsonNumber("1");
    for (const key of Object.keys(tree)) ordered[key] = tree[key]!;
    return ordered;
  }
  return tree;
}
